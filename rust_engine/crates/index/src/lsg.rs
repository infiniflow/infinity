// Copyright(C) 2026 InfiniFlow, Inc. All rights reserved.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Local scaling graph (LSG) support for HNSW.
//!
//! Port of `src/storage/knn_index/knn_hnsw/hnsw_lsg_builder.cppm` and
//! `dist_func_lsg_wrapper.cppm`. Every row gets an average distance to its
//! `ls_k` nearest sampled vectors; HNSW distances are divided by
//! `sqrt(avg_i * avg_j)^alpha`, which adapts the graph to non-uniform density.

/// C++ `LSGConfig`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LsgConfig {
    pub sample_ratio: f32,
    pub ls_k: usize,
    pub alpha: f32,
}

impl Default for LsgConfig {
    fn default() -> Self {
        Self {
            sample_ratio: Self::DEFAULT_SAMPLE_RATIO,
            ls_k: Self::DEFAULT_LS_K,
            alpha: Self::DEFAULT_ALPHA,
        }
    }
}

impl LsgConfig {
    const DEFAULT_SAMPLE_RATIO: f32 = 0.01;
    const DEFAULT_LS_K: usize = 10;
    const DEFAULT_ALPHA: f32 = 1.0;

    /// C++ `LSGConfig::FromString`: `key=value` pairs separated by commas
    /// (`sample_raito`, `ls_k`, `alpha`).
    ///
    /// The reference spells the ratio key `sample_raito` (a typo it has kept,
    /// `index_hnsw_impl.cpp:115`) and rejects anything else with
    /// `InvalidIndexParam`. That spelling is what its catalogue record carries
    /// (`LSGConfig::ToString`) and what `C++` re-reads, so a port that only
    /// accepted `sample_ratio` could write records the reference aborts on.
    /// `sample_ratio` is additionally accepted here: statements written
    /// against this port before the spelling was aligned used it.
    pub fn parse(text: &str) -> Option<Self> {
        let mut config = Self::default();
        for part in text.split(',') {
            let (key, value) = part.split_once('=')?;
            let key = key.trim().to_ascii_lowercase();
            let value = value.trim();
            match key.as_str() {
                "sample_raito" | "sample_ratio" => config.sample_ratio = value.parse().ok()?,
                "ls_k" => config.ls_k = value.parse().ok()?,
                "alpha" => config.alpha = value.parse().ok()?,
                _ => return None,
            }
        }
        Some(config)
    }
}

/// C++ `LSGConfig::ToString`: `sample_raito = <f>, ls_k = <n>, alpha = <f>`.
///
/// The spacing and the misspelt key are both the reference's; `show_index`
/// reports this text and the catalogue stores it, so a port that wrote
/// `sample_ratio=...` would hand the reference a record it refuses to parse.
impl std::fmt::Display for LsgConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "sample_raito = {}, ls_k = {}, alpha = {}",
            self.sample_ratio, self.ls_k, self.alpha
        )
    }
}

/// The metric used for the per-row average distance (same as the index).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Metric {
    L2,
    Ip,
    Cos,
}

/// The same values as C++ `KnnDistance1`: squared L2 (smaller is closer),
/// inner product and cosine similarity (larger is closer).
fn distance(a: &[f32], b: &[f32], metric: Metric) -> f32 {
    match metric {
        Metric::L2 => crate::simd::l2_sq(a, b),
        Metric::Ip => crate::simd::ip(a, b),
        Metric::Cos => crate::simd::cosine(a, b),
    }
}

/// Per-row scaling factors and the shared alpha.
#[derive(Clone, Debug, PartialEq)]
pub struct LsgIndex {
    avg: Vec<f32>,
    alpha: f32,
    metric: Metric,
}

impl LsgIndex {
    /// Builds the sample set and the average distances.
    ///
    /// C++ `InsertSampleVec` samples each row independently with probability
    /// `sample_ratio` (`rand() % 1000 / 1000.0 <= ratio`); the deterministic LCG
    /// here keeps a build reproducible.
    pub fn build<V: AsRef<[f32]> + Sync>(vectors: &[V], metric: Metric, config: LsgConfig) -> Self {
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        let mut samples: Vec<&[f32]> = Vec::new();
        if config.sample_ratio >= 1.0 {
            samples.extend(vectors.iter().map(|v| v.as_ref()));
        } else if config.sample_ratio > 0.0 {
            for v in vectors {
                state = state
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                // The top 32 bits scaled to `[0, 1)`. Taking `>> 33` and
                // dividing by `u32::MAX` only reached `[0, 0.5)`, so a
                // `sample_ratio` of 0.01 sampled 2% of the rows - twice the
                // sample set (and twice the build's dominant cost) the
                // statement asked for.
                let r = ((state >> 32) as u32) as f32 / (u32::MAX as f32 + 1.0);
                if r <= config.sample_ratio {
                    samples.push(v.as_ref());
                }
            }
        }
        if samples.is_empty() {
            // A too-small ratio must not leave the graph unscaled.
            samples.extend(vectors.iter().map(|v| v.as_ref()));
        }
        let ls_k = config.ls_k.min(samples.len()).max(1);
        // Each row's average is independent of the others, and this loop is the
        // dominant cost of an LSG build: `rows x samples x dims` distance
        // computations (100k rows x 25k samples x 128 dims is ~3e11 flops). The
        // rows are split over the machine's cores; every row keeps its own
        // sample order, so the averages - and the build - stay reproducible.
        let row_avg =
            |v: &[f32]| -> f32 {
                let mut distances: Vec<f32> = samples
                    .iter()
                    .map(|sample| distance(v, sample, metric))
                    .collect();
                match metric {
                    Metric::L2 => distances
                        .sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal)),
                    Metric::Ip | Metric::Cos => distances
                        .sort_by(|a, b| b.partial_cmp(a).unwrap_or(std::cmp::Ordering::Equal)),
                }
                distances.iter().take(ls_k).sum::<f32>() / ls_k as f32
            };
        let workers = std::thread::available_parallelism()
            .map(|count| count.get())
            .unwrap_or(1)
            .clamp(1, 16);
        let avg: Vec<f32> = if workers == 1 || vectors.len() < 2048 {
            vectors.iter().map(|v| row_avg(v.as_ref())).collect()
        } else {
            let chunk = vectors.len().div_ceil(workers);
            let mut avg = vec![0.0f32; vectors.len()];
            std::thread::scope(|scope| {
                for (slots, part) in avg.chunks_mut(chunk).zip(vectors.chunks(chunk)) {
                    let row_avg = &row_avg;
                    scope.spawn(move || {
                        for (slot, v) in slots.iter_mut().zip(part) {
                            *slot = row_avg(v.as_ref());
                        }
                    });
                }
            });
            avg
        };
        Self {
            avg,
            alpha: config.alpha,
            metric,
        }
    }

    pub fn avg(&self) -> &[f32] {
        &self.avg
    }

    pub fn alpha(&self) -> f32 {
        self.alpha
    }

    pub fn metric(&self) -> Metric {
        self.metric
    }

    /// C++ `LSGDistWrapper::Inner`: `d / sqrt(avg_i * avg_j)^alpha`.
    pub fn adjust(&self, d: f32, i: usize, j: usize) -> f32 {
        let (Some(a), Some(b)) = (self.avg.get(i), self.avg.get(j)) else {
            return d;
        };
        let k = (a * b).sqrt().powf(self.alpha);
        if k == 0.0 {
            return f32::MAX;
        }
        d / k
    }
}

#[cfg(test)]
#[path = "lsg_tests_ut.rs"]
mod tests;
