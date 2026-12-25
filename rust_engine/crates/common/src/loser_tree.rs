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

//! Loser tree for k-way merges.
//!
//! C++: `LoserTreeBase` / `LoserTree`
//! (`src/storage/invertedindex/common/loser_tree.cppm`, derived from
//! tlx/container/loser_tree.hpp). A tournament tree over `ik` sorted runs:
//! `init` computes the winner once, then `delete_top_insert` replaces the
//! current minimum in O(log k).

/// C++: `round_up_to_power_of_two` (`LoserTreeBase`).
pub fn round_up_to_power_of_two(n: u32) -> u32 {
    if n == 0 {
        return 0;
    }
    n.next_power_of_two()
}

/// C++: `LoserTreeBase::Loser`.
#[derive(Debug, Clone)]
struct Loser<T> {
    /// A virtual maximum sentinel: this source has no current key.
    sup: bool,
    source: u32,
    key: T,
}

/// C++: `LoserTreeBase` + `LoserTree`.
///
/// `cmp(a, b)` is the reference's strict comparator (`std::less` for a
/// min-merge). Sources without a key are inserted with `sup = true`.
#[derive(Debug, Clone)]
pub struct LoserTree<T, F>
where
    T: Clone + Default,
    F: Fn(&T, &T) -> bool,
{
    /// The requested number of sources (`ik_` in the reference; not used by
    /// the tournament itself).
    _ik: u32,
    k: u32,
    losers: Vec<Loser<T>>,
    cmp: F,
    first_insert: bool,
}

impl<T, F> LoserTree<T, F>
where
    T: Clone + Default,
    F: Fn(&T, &T) -> bool,
{
    /// C++: `LoserTreeBase::invalid_`.
    pub const INVALID: u32 = u32::MAX;

    /// C++: `LoserTreeBase::LoserTreeBase`.
    pub fn new(k: u32, cmp: F) -> Self {
        let rounded = Self::round_up_to_power_of_two(k);
        Self {
            _ik: k,
            k: rounded,
            losers: vec![
                Loser {
                    sup: true,
                    source: Self::INVALID,
                    key: T::default(),
                };
                2 * rounded as usize
            ],
            cmp,
            first_insert: true,
        }
    }

    /// C++: `round_up_to_power_of_two`.
    pub fn round_up_to_power_of_two(n: u32) -> u32 {
        round_up_to_power_of_two(n)
    }

    /// C++: `InsertStart`.
    pub fn insert_start(&mut self, key: Option<&T>, source: u32, sup: bool) {
        let pos = (self.k + source) as usize;
        self.losers[pos].source = source;
        self.losers[pos].sup = sup;
        if self.first_insert {
            let value = key.cloned().unwrap_or_default();
            for loser in &mut self.losers {
                loser.key = value.clone();
            }
            self.first_insert = false;
        } else {
            self.losers[pos].key = key.cloned().unwrap_or_default();
        }
    }

    /// C++: `InitWinner`.
    fn init_winner(&mut self, root: u32) -> u32 {
        if root >= self.k {
            return root;
        }
        let left = self.init_winner(2 * root);
        let right = self.init_winner(2 * root + 1);
        let right_loser = self.losers[right as usize].clone();
        let left_loser = self.losers[left as usize].clone();
        if right_loser.sup || (!left_loser.sup && !(self.cmp)(&right_loser.key, &left_loser.key)) {
            self.losers[root as usize] = right_loser;
            left
        } else {
            self.losers[root as usize] = left_loser;
            right
        }
    }

    /// C++: `Init`.
    pub fn init(&mut self) {
        if self.k == 0 {
            return;
        }
        let winner = self.init_winner(1);
        self.losers[0] = self.losers[winner as usize].clone();
    }

    /// C++: `TopSource` (`None` for `invalid_`).
    pub fn top_source(&self) -> Option<u32> {
        let source = self.losers[0].source;
        (source != Self::INVALID).then_some(source)
    }

    /// C++: `TopKey`.
    pub fn top_key(&self) -> T {
        self.losers[0].key.clone()
    }

    /// C++: `DeleteTopInsert`.
    pub fn delete_top_insert(&mut self, key: Option<&T>, sup: bool) {
        assert_eq!(sup, key.is_none(), "sup must match the missing key");
        let mut source = self.losers[0].source;
        let mut key = key.cloned().unwrap_or_default();
        let mut sup = sup;
        let mut pos = (self.k + source) / 2;
        while pos > 0 {
            let loser = &mut self.losers[pos as usize];
            if sup {
                std::mem::swap(&mut loser.sup, &mut sup);
                std::mem::swap(&mut loser.source, &mut source);
                std::mem::swap(&mut loser.key, &mut key);
            } else if loser.sup {
                // The incumbent is a sentinel: keep it.
            } else if (self.cmp)(&loser.key, &key) {
                std::mem::swap(&mut loser.source, &mut source);
                std::mem::swap(&mut loser.key, &mut key);
            }
            pos /= 2;
        }
        self.losers[0].source = if sup { Self::INVALID } else { source };
        self.losers[0].sup = sup;
        self.losers[0].key = key;
    }
}

#[cfg(test)]
#[path = "loser_tree_tests_ut.rs"]
mod tests;
