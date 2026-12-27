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

//! The engine: Engine state, its transactions, and the helpers the
//! statement paths share.
//!
//! Split out of a single 30k-line lib.rs; the files follow the areas of
//! the reference src/executor/ rather than one file per struct.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use storage::mapped_block::MappedBlock;

use ::common::{Error, Result};
use catalog::{Catalog, SparseStore as CatalogSparseStore};
use expression::Expr;
pub use expression::Value;
use index::{Index, SecondaryIndex};
use parser::{
    parse, AggFunc, CmpOp, ColumnDef, ExprAst, JoinClause, Literal, MatchClause, Predicate,
    SearchClause, SelectItem, SparseStore as ParserSparseStore, Statement,
};
use planner::LogicalPlan;

// The optimized plan captured by the last `run_plan` call, for tests that
// must prove the production optimizer pipeline actually ran.
#[cfg(test)]
thread_local! {
    static LAST_PLAN_DEBUG: std::cell::RefCell<Option<String>> =
        const { std::cell::RefCell::new(None) };
}
use ::common::TxnTimeStamp;
use storage::secondary_segment::{Key, KeyKind};
use storage::MetaStore;
use txn::{Txn, TxnManager, TxnOp};

use crate::invertedindex::search::query_builder::SearchDriver;
use crate::query_builder::QueryNode;

// Names from the crate root the engine files reach for.
pub(crate) use crate::invertedindex::search::blockmax_wand_iterator as wand;
pub(crate) use crate::knn_scan;
pub(crate) use crate::{
    deferred_catalog, diagnostics, variables, BGTaskProcessor, Batch, BgTask, ColumnData, Scope,
};

pub(crate) fn phase_mark(label: &str, profile: bool, phase: &mut std::time::Instant, name: &str) {
    if profile {
        eprintln!("{label} {name}: {:?}", phase.elapsed());
    }
    *phase = std::time::Instant::now();
}

pub(crate) mod admin;
mod cleanup;
pub(crate) mod ddl;
pub(crate) mod dml;
#[cfg(test)]
mod float_secondary_ut;
#[cfg(test)]
mod fulltext_big_ut;

#[cfg(test)]
mod bad_tail_ut;
#[cfg(test)]
mod index_gap_ut;

#[cfg(test)]
mod integer_key_order_ut;
#[cfg(test)]
mod patch_scale_ut;
#[cfg(test)]
mod patch_ut;
pub mod pg_compat;
pub(crate) mod statements;
#[cfg(test)]
mod tests_ut;
#[cfg(test)]
mod varchar_readback_ut;
#[cfg(test)]
mod vector_gap_ut;

pub(crate) mod export;
pub(crate) mod import;
pub(crate) mod index_build;
pub(crate) mod query;
pub(crate) mod recall;
pub(crate) mod reclaim;
pub(crate) mod state;
pub(crate) mod tasks;
pub(crate) mod text_index;
pub(crate) mod text_query;
pub(crate) mod types;

pub(crate) use index_build::{chunk_commit_ts, with_chunk_ts, RecordedChunk};
pub(crate) use recall::RecallMonitor;

pub use state::*;
pub(crate) use tasks::*;
pub(crate) use text_index::*;
pub(crate) use types::*;
