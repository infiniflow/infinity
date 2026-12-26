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

//! Linear-scan sparse index.
//!
//! C++: `LinScan` (`src/storage/knn_index/sparse/linscan_alg.cppm`). An
//! inverted list per term; `SearchBF` scores every matching document, and
//! `SearchKnn` reads the query's heaviest terms until a posting budget is
//! exhausted (the caller re-ranks the candidates).

use std::collections::HashMap;

use common::{Error, Result};

/// C++: `Posting<DataType>`.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Posting {
    doc_id: u32,
    val: f32,
}

/// C++: `LinScan<f32, i32>`.
#[derive(Debug, Clone, Default)]
pub struct LinScan {
    inverted: Vec<Vec<Posting>>,
    row_num: u32,
}

impl LinScan {
    /// C++: `LinScan(size_t max_col)`.
    pub fn new(max_col: usize) -> Self {
        Self {
            inverted: vec![Vec::new(); max_col],
            row_num: 0,
        }
    }

    /// C++: `Insert(vec, doc_id)`.
    pub fn insert(&mut self, vec: &[(u32, f32)], doc_id: u32) -> Result<()> {
        for &(index, value) in vec {
            if value == 0.0 {
                continue;
            }
            let list = self
                .inverted
                .get_mut(index as usize)
                .ok_or_else(|| Error::Invalid(format!("sparse index {index} out of range")))?;
            list.push(Posting { doc_id, val: value });
        }
        self.row_num += 1;
        Ok(())
    }

    pub fn row_num(&self) -> u32 {
        self.row_num
    }

    /// C++: `SearchBF(query, top_k)` — exact inner-product top-k (negative
    /// scores are dropped).
    pub fn search_bf(&self, query: &[(u32, f32)], top_k: usize) -> (Vec<u32>, Vec<f32>) {
        let mut scores: HashMap<u32, f32> = HashMap::new();
        for &(index, value) in query {
            let Some(list) = self.inverted.get(index as usize) else {
                continue;
            };
            for posting in list {
                *scores.entry(posting.doc_id).or_insert(0.0) += value * posting.val;
            }
        }
        let mut hits: Vec<(u32, f32)> = scores
            .into_iter()
            .filter(|(_, score)| *score >= 0.0)
            .collect();
        hits.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
        hits.truncate(top_k.min(self.row_num as usize));
        (
            hits.iter().map(|(id, _)| *id).collect(),
            hits.iter().map(|(_, score)| *score).collect(),
        )
    }

    /// C++: `SearchKnn(query, top_k, budget)` — candidates in posting order
    /// (the caller re-ranks), plus the postings actually read.
    pub fn search_knn(
        &self,
        query: &[(u32, f32)],
        top_k: usize,
        budget: i64,
    ) -> (Vec<u32>, Vec<f32>, i64) {
        if budget <= 0 {
            return (Vec::new(), Vec::new(), 0);
        }
        let mut order: Vec<usize> = (0..query.len()).collect();
        order.sort_by(|&a, &b| {
            query[b]
                .1
                .abs()
                .total_cmp(&query[a].1.abs())
                .then(a.cmp(&b))
        });
        let mut scores: HashMap<u32, f32> = HashMap::new();
        let mut used = 0i64;
        for &at in &order {
            if used >= budget {
                break;
            }
            let (index, value) = query[at];
            let Some(list) = self.inverted.get(index as usize) else {
                continue;
            };
            used += list.len() as i64;
            for posting in list {
                *scores.entry(posting.doc_id).or_insert(0.0) += value * posting.val;
            }
        }
        let mut hits: Vec<(u32, f32)> = scores
            .into_iter()
            .filter(|(_, score)| *score >= 0.0)
            .collect();
        // `HeapResultHandler` keeps the best `top_k`; `EndWithoutSort` only
        // skips the final ordering, so select by score before truncating.
        hits.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
        hits.truncate(top_k.min(self.row_num as usize));
        (
            hits.iter().map(|(id, _)| *id).collect(),
            hits.iter().map(|(_, score)| *score).collect(),
            used,
        )
    }

    /// C++: `LinScan::Save`.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&self.row_num.to_le_bytes());
        out.extend_from_slice(&(self.inverted.len() as u64).to_le_bytes());
        for (index, list) in self.inverted.iter().enumerate() {
            out.extend_from_slice(&(index as u32).to_le_bytes());
            out.extend_from_slice(&(list.len() as u64).to_le_bytes());
            for posting in list {
                out.extend_from_slice(&posting.doc_id.to_le_bytes());
                out.extend_from_slice(&posting.val.to_le_bytes());
            }
        }
        out
    }

    /// C++: `LinScan::Load` (`ReadAdv`'s duplicate/ordering checks included).
    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        let mut at = 0usize;
        let row_num = read_linscan_u32(bytes, &mut at)?;
        let terms = read_linscan_u64(bytes, &mut at)? as usize;
        let mut scan = Self::new(terms);
        scan.row_num = row_num;
        for _ in 0..terms {
            let index = read_linscan_u32(bytes, &mut at)? as usize;
            let count = read_linscan_u64(bytes, &mut at)? as usize;
            let list = read_linscan_list(bytes, &mut at, count)?;
            insert_linscan_term(&mut scan, index, list)?;
        }
        Ok(scan)
    }
}

fn read_linscan_u32(bytes: &[u8], at: &mut usize) -> Result<u32> {
    crate::plaid::read_u32_le_at(bytes, at, "LinScan: truncated")
}

fn read_linscan_u64(bytes: &[u8], at: &mut usize) -> Result<u64> {
    let v = bytes
        .get(*at..*at + 8)
        .ok_or_else(|| Error::Invalid("LinScan: truncated".into()))?;
    *at += 8;
    Ok(u64::from_le_bytes(v.try_into().unwrap()))
}

fn read_linscan_f32(bytes: &[u8], at: &mut usize) -> Result<f32> {
    let v = bytes
        .get(*at..*at + 4)
        .ok_or_else(|| Error::Invalid("LinScan: truncated".into()))?;
    *at += 4;
    Ok(f32::from_le_bytes(v.try_into().unwrap()))
}

fn read_linscan_list(bytes: &[u8], at: &mut usize, count: usize) -> Result<Vec<Posting>> {
    let mut list = Vec::with_capacity(count);
    for j in 0..count {
        let doc_id = read_linscan_u32(bytes, at)?;
        let val = read_linscan_f32(bytes, at)?;
        if j > 0 && doc_id <= list.last().map(|p: &Posting| p.doc_id).unwrap_or(0) {
            return Err(Error::Invalid(
                "LinScan: duplicate doc_id in posting list".into(),
            ));
        }
        list.push(Posting { doc_id, val });
    }
    Ok(list)
}

fn insert_linscan_term(scan: &mut LinScan, index: usize, list: Vec<Posting>) -> Result<()> {
    if scan.inverted[index].is_empty() {
        scan.inverted[index] = list;
        return Ok(());
    }
    if list.is_empty() {
        return Ok(());
    }
    Err(Error::Invalid(
        "LinScan: duplicate term in inverted index".into(),
    ))
}

#[cfg(test)]
#[path = "linscan_tests_ut.rs"]
mod tests;
