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

//! Recall monitoring and the query-time budget knobs (`SPANN_DESIGN.md` §11.3
//! items 4 and 5, §11.4).
//!
//! The index answers an *approximate* top-k, so the only honest way to keep a
//! recall promise is to measure it: a small fraction of the queries are also
//! answered exactly, and the gap between the two drives the search width.
//!
//! * window: the estimate is the mean of the samples the last seven days saw
//!   (§11.3 item 4), so one pathological query cannot move the beam;
//! * widen: `est < target` -> `beam *= 1.5` (up to `4x` the base) and
//!   `rebuild_suggested = true` - a beam that has to grow this far means the
//!   tree itself aged, and §9.4's rebuild is the real fix;
//! * shrink: `est > target + 0.03` **and** p99 over the latency budget ->
//!   `beam *= 0.9`, never below the base. Latency alone does not narrow the
//!   search: trading recall for speed is what §11.3 item 3 forbids.
//!
//! Item 5 (`WITH (recall_target = …, latency_budget_ms = …)`) overrides the
//! monitor's target and budget for one statement.

use std::collections::VecDeque;

/// The sliding window: seven days.
const WINDOW_SECS: u64 = 7 * 24 * 60 * 60;
/// One query in a hundred is answered exactly as well.
pub(crate) const DEFAULT_SAMPLE_RATE: u64 = 100;
/// Latency samples the p99 is taken over.
const LATENCY_SAMPLES: usize = 128;
/// §11.3 item 4's ceiling on the widening: `base * 4`.
const WIDEN_CAP: usize = 4;
/// How much better than the target the estimate has to be before narrowing.
const SHRINK_MARGIN: f32 = 0.03;
/// Width of one window bucket, in seconds.
///
/// The window needs a mean, not the samples: an hour per bucket bounds it at
/// `WINDOW_SECS / BUCKET_SECS` = 168 entries whatever the query rate, where keeping
/// every sample meant a `VecDeque` that grew with traffic for seven days.
const BUCKET_SECS: u64 = 3_600;

/// Identity of one monitor: the table's key plus its catalog index id.
///
/// An index id is unique **within a table** (`drop_index_storage` relies on that),
/// not across the engine: without the table, a second table's index with the same
/// id inherited the first one's target, budget and width.
pub(crate) type RecallKey = (String, u64);

/// Per-index recall state.
///
/// Kept in memory (`MemoryContext::recall`): the target is a policy that a
/// restart re-learns in a few sampled queries, while a per-index catalog field
/// would be a format change for a number that tunes one search parameter.
#[derive(Debug)]
pub(crate) struct RecallMonitor {
    target: f32,
    /// `latency_budget_ms` of the last statement that named one (`None` = never
    /// shrink, only widen).
    budget_ms: Option<f32>,
    sample_rate: u64,
    seen: u64,
    window: VecDeque<Bucket>,
    latency: VecDeque<f32>,
    base_beam: usize,
    beam: usize,
    max_beam: usize,
    rebuild_suggested: bool,
}

impl RecallMonitor {
    pub(crate) fn new(base_beam: usize) -> Self {
        let base = base_beam.max(1);
        Self {
            target: 0.95,
            budget_ms: None,
            sample_rate: DEFAULT_SAMPLE_RATE,
            seen: 0,
            window: VecDeque::new(),
            latency: VecDeque::new(),
            base_beam: base,
            beam: base,
            max_beam: base * WIDEN_CAP,
            rebuild_suggested: false,
        }
    }

    /// `WITH (recall_target = …)`.
    pub(crate) fn set_target(&mut self, target: f32) {
        if target > 0.0 && target <= 1.0 {
            self.target = target;
        }
    }

    /// `WITH (latency_budget_ms = …)`.
    pub(crate) fn set_budget(&mut self, budget_ms: f32) {
        if budget_ms > 0.0 {
            self.budget_ms = Some(budget_ms);
        }
    }

    #[cfg(test)]
    pub(crate) fn target(&self) -> f32 {
        self.target
    }

    /// The search width this query should use.
    pub(crate) fn beam(&self) -> usize {
        self.beam
    }

    #[cfg(test)]
    pub(crate) fn base_beam(&self) -> usize {
        self.base_beam
    }

    pub(crate) fn rebuild_suggested(&self) -> bool {
        self.rebuild_suggested
    }

    /// Whether this query is one of the sampled ones. Advances the counter, so
    /// exactly one in `sample_rate` queries takes the expensive exact path.
    pub(crate) fn sample(&mut self) -> bool {
        self.seen += 1;
        self.seen.is_multiple_of(self.sample_rate)
    }

    /// Feeds one sampled query. Returns the new beam when it changed.
    pub(crate) fn observe(&mut self, now_secs: u64, est: f32, latency_ms: f32) -> Option<usize> {
        let est = est.clamp(0.0, 1.0);
        let cutoff = now_secs.saturating_sub(WINDOW_SECS);
        // A bucket is dropped once its first sample is older than the window, so the
        // estimate never spans more than seven days (it can span one hour less).
        while self
            .window
            .front()
            .is_some_and(|bucket| bucket.start < cutoff)
        {
            self.window.pop_front();
        }
        let start = now_secs - now_secs % BUCKET_SECS;
        match self.window.back_mut() {
            Some(last) if last.start == start => {
                last.sum += est;
                last.count += 1;
            }
            _ => self.window.push_back(Bucket {
                start,
                sum: est,
                count: 1,
            }),
        }
        self.latency.push_back(latency_ms);
        while self.latency.len() > LATENCY_SAMPLES {
            self.latency.pop_front();
        }
        let estimate = self.estimate()?;
        let before = self.beam;
        if estimate < self.target {
            // 1.5x, rounded up so it always grows; capped at 4x the base.
            self.beam = (self.beam * 3).div_ceil(2).min(self.max_beam);
            self.rebuild_suggested = true;
        } else if estimate > self.target + SHRINK_MARGIN {
            if let (Some(budget), Some(p99)) = (self.budget_ms, self.p99()) {
                if p99 > budget {
                    self.beam = (self.beam * 9 / 10).max(self.base_beam);
                }
            }
        }
        (self.beam != before).then_some(self.beam)
    }

    /// The window's mean estimate, `None` before the first sample.
    pub(crate) fn estimate(&self) -> Option<f32> {
        let count: u32 = self.window.iter().map(|bucket| bucket.count).sum();
        if count == 0 {
            return None;
        }
        let sum: f32 = self.window.iter().map(|bucket| bucket.sum).sum();
        Some(sum / count as f32)
    }

    /// The p99 of the sampled end-to-end latencies.
    pub(crate) fn p99(&self) -> Option<f32> {
        if self.latency.is_empty() {
            return None;
        }
        let mut sorted: Vec<f32> = self.latency.iter().copied().collect();
        sorted.sort_by(f32::total_cmp);
        let at = ((sorted.len() as f32 * 0.99).ceil() as usize).saturating_sub(1);
        sorted.get(at.min(sorted.len() - 1)).copied()
    }

    #[cfg(test)]
    pub(crate) fn samples(&self) -> usize {
        self.window.iter().map(|bucket| bucket.count as usize).sum()
    }

    /// How many buckets the window holds right now (the memory bound).
    #[cfg(test)]
    pub(crate) fn buckets(&self) -> usize {
        self.window.len()
    }
}

/// One hour of samples: the running sum and the count that produced it.
#[derive(Clone, Copy, Debug)]
struct Bucket {
    /// Start of the hour, in the same seconds scale as `observe`'s `now_secs`.
    start: u64,
    sum: f32,
    count: u32,
}

#[cfg(test)]
#[path = "recall_tests_ut.rs"]
mod tests;
