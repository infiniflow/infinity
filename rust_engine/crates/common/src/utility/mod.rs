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

//! Small utilities shared across the engine.
//!
//! C++: `src/common/utility/utility.cppm` / `utility_impl.cpp`.

/// C++: `TrimPath` (`utility.cppm:78`) — keeps everything from `/src/` onward,
/// so a `__FILE__`-style absolute path becomes repository-relative.
pub fn trim_path(path: &str) -> String {
    match path.find("/src/") {
        Some(pos) => path[pos + 1..].to_string(),
        None => path.to_string(),
    }
}

/// C++: `ExtractU64FromStringSuffix` (`utility_impl.cpp:155`) — parses the
/// digits starting at `offset`; a non-alphanumeric byte yields
/// `(u64::MAX, false)`, exactly as the reference reports failure.
pub fn extract_u64_from_string_suffix(src: &str, offset: usize) -> (u64, bool) {
    let mut res: u64 = 0;
    for &ch in src.as_bytes().get(offset..).unwrap_or_default() {
        if ch.is_ascii_alphanumeric() {
            res = res.wrapping_mul(10).wrapping_add((ch - b'0') as u64);
        } else {
            return (u64::MAX, false);
        }
    }
    (res, true)
}

/// Inner product of two sparse vectors sorted by dimension.
pub fn sparse_ip(a: &[(u32, f32)], b: &[(u32, f32)]) -> f32 {
    let (mut i, mut j, mut dot) = (0usize, 0usize, 0.0f32);
    while i < a.len() && j < b.len() {
        match a[i].0.cmp(&b[j].0) {
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
            std::cmp::Ordering::Equal => {
                dot += a[i].1 * b[j].1;
                i += 1;
                j += 1;
            }
        }
    }
    dot
}

/// Sorts `(id, score)` hits descending by score, ascending by id on ties.
pub fn sort_desc_then_id<K: Ord, S: PartialOrd>(items: &mut [(K, S)]) {
    items.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.0.cmp(&b.0))
    });
}

/// Orders `(id, score)` hits by descending score, then ascending id.
pub fn sort_desc_f32_then_id<K: Ord>(items: &mut [(K, f32)]) {
    items.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
}

/// Number of logical CPUs available to this process, at least one.
pub fn available_parallelism() -> usize {
    std::thread::available_parallelism()
        .map(|count| count.get())
        .unwrap_or(1)
}

/// A scored row id held in a candidate min-heap, with score first and id second.
pub trait RankedScore {
    fn into_ranked(self) -> (usize, f32);
}

/// Drains a `Reverse` candidate heap into rows ordered by descending score,
/// ascending id.
pub fn sorted_ranked_heap<I, T>(best: I) -> Vec<(usize, f32)>
where
    I: IntoIterator<Item = std::cmp::Reverse<T>>,
    T: RankedScore,
{
    let mut out: Vec<(usize, f32)> = best
        .into_iter()
        .map(|entry| entry.0.into_ranked())
        .collect();
    sort_desc_f32_then_id(&mut out);
    out
}

/// Reads one `key=value` option out of a `;`/`,`-separated string.
pub fn option_value(
    params: &str,
    key: &str,
    separators: &[char],
    keep_empty: bool,
) -> Option<String> {
    let raw = params.split(separators).find_map(|p| {
        let (k, v) = p.split_once('=')?;
        k.trim()
            .eq_ignore_ascii_case(key)
            .then(|| v.trim().to_string())
    });
    if keep_empty {
        raw
    } else {
        raw.filter(|v| !v.is_empty())
    }
}

#[cfg(test)]
#[path = "mod_tests_ut.rs"]
mod tests;

/// Sums duplicate adjacent terms of an already term-sorted sparse query.
pub fn merge_adjacent_terms<T: Copy + PartialEq>(query: &[(T, f32)]) -> Vec<(T, f32)> {
    let mut merged: Vec<(T, f32)> = Vec::with_capacity(query.len());
    for &(term, value) in query {
        match merged.last_mut() {
            Some(last) if last.0 == term => last.1 += value,
            _ => merged.push((term, value)),
        }
    }
    merged
}

/// Keeps the largest `topk` entries of a min-heap of `Reverse<T>`.
pub fn push_topk<T: Ord>(
    best: &mut std::collections::BinaryHeap<std::cmp::Reverse<T>>,
    entry: T,
    topk: usize,
) {
    if best.len() < topk {
        best.push(std::cmp::Reverse(entry));
    } else if let Some(worst) = best.peek() {
        if entry > worst.0 {
            if let Some(mut top) = best.peek_mut() {
                *top = std::cmp::Reverse(entry);
            }
        }
    }
}

/// Whether bit `row` is set in a dense little-endian row bitmap.
pub fn bitmap_bit(bytes: &[u8], row: usize) -> bool {
    bytes
        .get(row / 8)
        .is_some_and(|byte| byte & (1 << (row % 8)) != 0)
}

/// Advances `*pos` past a borrowed `len`-byte slice of `buf`.
pub fn take_slice<'a>(buf: &'a [u8], pos: &mut usize, len: usize) -> Option<&'a [u8]> {
    let end = pos.checked_add(len)?;
    let slice = buf.get(*pos..end)?;
    *pos = end;
    Some(slice)
}
