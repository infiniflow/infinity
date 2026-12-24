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

//! The fragment source operator (C++ `PhysicalScan`).
//!
//! In the reference the scan is not part of the operator chain that runs
//! `Execute` on an `OperatorState`: `FragmentTask::OnExecute` calls
//! `source_op->Execute(query_context, source_state_.get())` first and the chain
//! then pulls from that source state. This module mirrors that: the source owns
//! the relation (a `VALUES` list, a table scan, or a join) and hands it to the
//! chain one [`DataChunk`] at a time.
//!
//! Moving the table materialisation here is what lets `run_plan` stop
//! branching on the source kind: it lowers the plan, builds a source, and runs.

use ::common::Result;
use expression::Value;
use planner::index_scan::IndexScanCandidate;

use super::{ChunkSource, SourceState};
use crate::chunk::DataChunk;
use crate::Engine;

/// A table scan's parameters.
///
/// Everything here is decided during planning (column pruning, the index-scan
/// candidate, the pre-`LazyLoad` column layout) and consumed when the scan
/// actually reads the table.
#[derive(Debug, Clone)]
pub struct TableScan {
    pub table: String,
    /// Columns the scan emits, hidden `#_row_id`/`#_score` included.
    pub columns: Vec<String>,
    /// The unpruned column list the caller materialised its rows from
    /// (`BindingRemapper` rewrites the scan output down to `columns`).
    pub source_columns: Option<Vec<String>>,
    /// Rows the caller already materialised (SEARCH, index lookups, …).
    pub override_rows: Option<Vec<Vec<Value>>>,
    /// The index scan the planner selected for this scan.
    pub candidate: Option<IndexScanCandidate>,
    /// Maps `candidate`'s columns onto the unpruned row layout.
    pub index_positions: Option<Vec<usize>>,
    /// The candidate's columns, in the evaluator's own order: the secondary
    /// filter asks the engine for `index_columns[column_id]`.
    pub index_columns: Option<Vec<String>>,
    /// Full-text `(column id, column name, named index)` pairs read by the filter.
    pub fulltext_index_columns: Vec<(usize, String, Option<String>)>,
    pub fulltext_substring: bool,
    /// The predicate's comparisons, for the block prefilter: a block whose
    /// `blk|…|fast_rough_filter` record refutes one of them is not read.
    pub prune: Vec<crate::fast_rough_filter::PruneCond>,
}

impl TableScan {
    /// Schema column indices this scan actually needs (its pruned `columns`
    /// plus any columns read by `candidate`). `None` means all schema columns
    /// are needed (or a non-schema column is present).
    fn wanted_schema_columns(&self, engine: &Engine) -> Option<Vec<usize>> {
        if self.columns.iter().any(|c| crate::is_search_hidden(c)) {
            return None;
        }
        let schema = engine.table_schema(&self.table).ok()?;
        let mut wanted: Vec<usize> = self
            .columns
            .iter()
            .map(|c| schema.iter().position(|s| s == c))
            .collect::<Option<Vec<_>>>()?;
        if let Some(candidate) = &self.candidate {
            let mut expr_cols = std::collections::BTreeSet::new();
            planner::column::collect_expr_columns(&candidate.index_filter, &mut expr_cols);
            if let planner::index_scan::IndexFilterEvaluator::Secondary(sec) = &candidate.evaluator
            {
                expr_cols.insert(sec.column_id);
            }
            for ci in expr_cols {
                let col_name = self
                    .index_columns
                    .as_deref()
                    .and_then(|cols| cols.get(ci))
                    .or_else(|| {
                        self.index_positions
                            .as_deref()
                            .and_then(|pos| pos.get(ci))
                            .and_then(|&p| self.source_columns.as_deref().and_then(|s| s.get(p)))
                    })?;
                let schema_idx = schema.iter().position(|s| s == col_name)?;
                wanted.push(schema_idx);
            }
            for (_, ft_col, _) in &self.fulltext_index_columns {
                let schema_idx = schema.iter().position(|s| s == ft_col)?;
                wanted.push(schema_idx);
            }
        }
        wanted.sort_unstable();
        wanted.dedup();
        if wanted.len() == schema.len() {
            return None;
        }
        Some(wanted)
    }

    /// Reads the relation. The index filter runs over the pre-`LazyLoad` layout
    /// and the rows are then aligned onto the pruned one.
    fn rows<'a>(&'a mut self, engine: &'a Engine) -> super::SourceFuture<'a, Vec<Vec<Value>>> {
        Box::pin(async move {
            // A full-text index filter answers from the column's inverted index,
            // which is keyed by the storage row id (C++ `IndexFilterEvaluatorFulltext`
            // queries the `ColumnIndexReader`), so the scan needs the ids alongside
            // the rows.
            // The secondary filter reads its index, which is keyed by the storage row
            // id, so an index scan carries the ids as well; the full-text filter has
            // always needed them for the same reason.
            let needs_ids = self.candidate.is_some();
            // Only a plain full scan of the node is cacheable: an override or an
            // index filter answers a *predicate*, not the node's rows.
            let cacheable = self.override_rows.is_none() && self.candidate.is_none();
            let wanted = if self.override_rows.is_none() {
                self.wanted_schema_columns(engine)
            } else {
                None
            };
            let (mut rows, row_ids) = match self.override_rows.take() {
                Some(rows) => (rows, None),
                None if needs_ids => {
                    // Ask the indexes for the matching rows **before** reading
                    // them. The filter's evaluator is exact over row ids, so a
                    // disjunction (`filter_text(a) OR num > 2`) costs its two
                    // sides instead of the whole table: the full-text side is a
                    // posting set and the other side is a key range when its
                    // column is indexed, or a scan of that one column when it is
                    // not.
                    //
                    // A shape the row-set pass cannot answer exactly returns
                    // `None`, and this falls back to reading every row - the
                    // same answer, only slower.
                    let preselected = match (&self.candidate, &self.index_positions) {
                        (Some(candidate), Some(positions)) => {
                            engine
                                .index_filter_row_ids(&self.table, candidate, positions)
                                .await
                        }
                        _ => None,
                    };
                    let (rows, ids) = match preselected {
                        // Only the rows the indexes named: the filter then
                        // confirms them, and nothing else is decoded.
                        Some(ids) => {
                            let rows = engine.fetch_rows_by_ids_wanted(
                                &self.table,
                                &ids,
                                wanted.as_deref(),
                            )?;
                            (rows, ids.iter().map(|id| *id as usize).collect::<Vec<_>>())
                        }
                        None => {
                            let pairs = engine
                                .fetch_rows_with_ids_wanted(&self.table, &[], wanted.as_deref())
                                .await?;
                            let ids: Vec<usize> = pairs.iter().map(|(id, _)| *id).collect();
                            (pairs.into_iter().map(|(_, row)| row).collect(), ids)
                        }
                    };
                    (rows, Some(ids))
                }
                None => (
                    engine
                        .fetch_rows_pruned_wanted(&self.table, &self.prune, wanted.as_deref())
                        .await?,
                    None,
                ),
            };
            // The index filter refers to the pre-`LazyLoad` scan layout, so it maps
            // back onto the unpruned row before the rows compact.
            if let (Some(candidate), Some(positions)) = (&self.candidate, &self.index_positions) {
                let mut fulltext_indexes = std::collections::BTreeMap::new();
                if row_ids.is_some() {
                    for (column_id, column, index_name) in &self.fulltext_index_columns {
                        let (index, tokenizer) = match index_name {
                            Some(index_name) => {
                                let options = format!("index={index_name}");
                                match engine.fulltext_filter_record(
                                    &self.table,
                                    column,
                                    &options,
                                )? {
                                    Some((record_id, tokenizer)) => {
                                        engine
                                            .text_index_with_tokenizer_of_id(
                                                &self.table,
                                                record_id,
                                                column,
                                                tokenizer,
                                            )
                                            .await?
                                    }
                                    None => {
                                        let tokenizer = engine.index_tokenizer(&self.table, column);
                                        let index = engine
                                            .text_index_for(&self.table, column, tokenizer.clone())
                                            .await?;
                                        (index, tokenizer)
                                    }
                                }
                            }
                            None => {
                                let tokenizer = engine.index_tokenizer(&self.table, column);
                                let index = engine
                                    .text_index_for(&self.table, column, tokenizer.clone())
                                    .await?;
                                (index, tokenizer)
                            }
                        };
                        fulltext_indexes
                            .insert((*column_id, index_name.clone()), (index, tokenizer));
                    }
                }
                // Only threshold scoring needs a pre-held guard: `score` is
                // synchronous, while other filters keep their `try_read` path.
                // Logical keys can name the same cached index (the default
                // selection and a named one), so lock each physical index once
                // and in a fixed order; acquiring the same RwLock twice with a
                // writer queued between the reads deadlocks.
                let locked_fulltext =
                    if candidate.evaluator.fulltext_needs_score() && !fulltext_indexes.is_empty() {
                        Some(
                            crate::engine::text_query::LockedTextIndexes::read(
                                fulltext_indexes.values().map(|(shared, _)| shared),
                            )
                            .await,
                        )
                    } else {
                        None
                    };
                let fulltext_views: Option<
                    std::collections::BTreeMap<(usize, Option<String>), &crate::engine::TextIndex>,
                > = locked_fulltext.as_ref().map(|locked| {
                    fulltext_indexes
                        .iter()
                        .map(|(key, (shared, _))| (key.clone(), locked.get(shared)))
                        .collect()
                });
                rows = crate::apply_index_filter(
                    rows,
                    row_ids.as_deref(),
                    &fulltext_indexes,
                    fulltext_views.as_ref(),
                    candidate,
                    positions,
                    self.fulltext_substring,
                    Some(engine),
                    &self.table,
                    self.index_columns.as_deref(),
                )?;
            }
            if let Some(full) = &self.source_columns {
                rows = crate::align_rows(rows, &self.columns, full);
            }
            if cacheable {
                engine.cache_scan_rows(&self.table, &self.columns, &rows);
            }
            Ok(rows)
        })
    }
}

/// A join's parameters (the cross product is kept where the keys match).
#[derive(Debug, Clone)]
pub struct JoinScan {
    pub columns: Vec<String>,
    pub left: String,
    pub right: String,
    pub left_columns: Vec<String>,
    pub right_columns: Vec<String>,
    pub left_key: usize,
    pub right_key: usize,
    pub left_width: usize,
    /// The left rows the caller already materialised (a dependent join fills
    /// its hidden columns before the join runs). In `source_columns` order.
    pub left_rows: Option<Vec<Vec<Value>>>,
    /// The layout `left_rows` is in when it is not `left_columns` itself.
    pub left_source_columns: Option<Vec<String>>,
}

/// What the fragment's source produces.
///
/// `Table` carries the plan's scan parameters and dwarfs the other variants, so
/// every source spec is boxed: the source is created once per fragment, and
/// keeping the variants small keeps the enum cheap to move.
#[derive(Debug, Clone)]
pub enum SourceSpec {
    Values {
        columns: Vec<String>,
        rows: Vec<Vec<Value>>,
    },
    CrossProduct {
        columns: Vec<String>,
        factors: Vec<Vec<Vec<Value>>>,
    },
    Table(Box<TableScan>),
    Join(Box<JoinScan>),
}

/// Advance the last input fastest. Only the input relations and one output row
/// are resident, even when a LIMIT stops a many-table product early.
fn product_rows(factors: Vec<Vec<Vec<Value>>>) -> impl Iterator<Item = Vec<Value>> {
    let mut positions = vec![0; factors.len()];
    let mut done = factors.is_empty() || factors.iter().any(Vec::is_empty);
    std::iter::from_fn(move || {
        if done {
            return None;
        }
        let row = factors
            .iter()
            .zip(&positions)
            .flat_map(|(rows, &i): (_, &usize)| rows[i].iter().cloned())
            .collect();
        for (position, rows) in positions.iter_mut().zip(&factors).rev() {
            *position += 1;
            if *position < rows.len() {
                return Some(row);
            }
            *position = 0;
        }
        done = true;
        Some(row)
    })
}

type SourceRows = Box<dyn Iterator<Item = Vec<Value>> + Send>;

/// The source operator of one fragment.
pub struct PhysicalSource<'a> {
    engine: &'a Engine,
    spec: SourceSpec,
    columns: Vec<String>,
    /// Rows still to hand out; filled by the first pull.
    rows: Option<std::iter::Peekable<SourceRows>>,
    batch: usize,
    /// The predicate cannot match anything, so the source yields no row.
    unmatchable: bool,
}

impl<'a> PhysicalSource<'a> {
    pub fn new(engine: &'a Engine, spec: SourceSpec, batch: usize) -> Self {
        let columns = match &spec {
            SourceSpec::Values { columns, .. } | SourceSpec::CrossProduct { columns, .. } => {
                columns.clone()
            }
            SourceSpec::Table(scan) => scan.columns.clone(),
            SourceSpec::Join(join) => join.columns.clone(),
        };
        Self {
            engine,
            spec,
            columns,
            rows: None,
            batch: batch.max(1),
            unmatchable: false,
        }
    }

    /// Marks the source as yielding no row (the planner proved the predicate
    /// cannot match).
    pub fn set_unmatchable(&mut self, unmatchable: bool) {
        self.unmatchable = unmatchable;
    }

    /// The columns the source emits.
    pub fn columns(&self) -> &[String] {
        &self.columns
    }

    async fn materialise(&mut self) -> Result<SourceRows> {
        if self.unmatchable {
            return Ok(Box::new(std::iter::empty()));
        }
        let rows = match &mut self.spec {
            SourceSpec::Values { rows, .. } => std::mem::take(rows),
            SourceSpec::CrossProduct { factors, .. } => {
                return Ok(Box::new(product_rows(std::mem::take(factors))))
            }
            SourceSpec::Table(scan) => scan.rows(self.engine).await?,
            SourceSpec::Join(join) => {
                let lrows = match join.left_rows.take() {
                    Some(rows) => match join.left_source_columns.as_ref() {
                        Some(source) => crate::align_rows(rows, &join.left_columns, source),
                        None => rows,
                    },
                    None => {
                        let schema = self.engine.table_schema(&join.left)?;
                        let wanted = schema_subset(&schema, &join.left_columns);
                        let rows = self
                            .engine
                            .fetch_rows_pruned_wanted(&join.left, &[], wanted.as_deref())
                            .await?;
                        crate::align_rows(rows, &join.left_columns, &schema)
                    }
                };
                let rschema = self.engine.table_schema(&join.right)?;
                let rwanted = schema_subset(&rschema, &join.right_columns);
                let rraw = self
                    .engine
                    .fetch_rows_pruned_wanted(&join.right, &[], rwanted.as_deref())
                    .await?;
                let rrows = crate::align_rows(rraw, &join.right_columns, &rschema);
                crate::nested_loop_join(
                    &lrows,
                    &rrows,
                    join.left_key,
                    join.right_key,
                    join.left_width,
                )
            }
        };
        Ok(Box::new(rows.into_iter()))
    }
}

pub(crate) fn schema_subset(schema: &[String], columns: &[String]) -> Option<Vec<usize>> {
    let mut wanted: Vec<usize> = columns
        .iter()
        .map(|c| schema.iter().position(|s| s == c))
        .collect::<Option<Vec<_>>>()?;
    wanted.sort_unstable();
    wanted.dedup();
    if wanted.len() == schema.len() {
        return None;
    }
    Some(wanted)
}

impl ChunkSource for PhysicalSource<'_> {
    fn width(&self) -> usize {
        self.columns.len()
    }

    fn next<'a>(&'a mut self, state: &'a mut SourceState) -> super::SourceFuture<'a, ()> {
        Box::pin(async move {
            state.data_blocks = Vec::new();
            if self.rows.is_none() {
                let mut rows = self.materialise().await?.peekable();
                state.empty_source = rows.peek().is_none();
                self.rows = Some(rows);
            }
            let width = self.columns.len();
            let mut chunk = DataChunk::with_capacity(width, self.batch);
            let mut any = false;
            for row in self
                .rows
                .as_mut()
                .expect("filled above")
                .by_ref()
                .take(self.batch)
            {
                let mut row = row;
                row.resize(width, Value::Null);
                chunk.push_row(&row)?;
                any = true;
            }
            let exhausted = self
                .rows
                .as_mut()
                .map(|rows| rows.peek().is_none())
                .unwrap_or(true);
            if any {
                chunk.finalize();
                state.data_blocks.push(chunk);
            }
            state.complete = exhausted;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use expression::Value;

    async fn engine() -> (tempfile::TempDir, Engine) {
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap();
        (dir, engine)
    }

    #[tokio::test]
    async fn a_values_source_hands_out_chunks_and_completes() {
        let (_dir, engine) = engine().await;
        let rows = (0..5).map(|i| vec![Value::Int(i)]).collect();
        let spec = SourceSpec::Values {
            columns: vec!["a".into()],
            rows,
        };
        let mut source = PhysicalSource::new(&engine, spec, 2);
        let mut state = SourceState::default();
        { source.next(&mut state) }.await.unwrap();
        assert_eq!(state.data_blocks.len(), 1);
        assert_eq!(state.data_blocks[0].row_count(), 2);
        assert!(!state.complete);
        { source.next(&mut state) }.await.unwrap();
        { source.next(&mut state) }.await.unwrap();
        assert_eq!(state.data_blocks[0].row_count(), 1);
        assert!(state.complete);
        assert_eq!(source.columns(), &["a".to_string()]);
    }

    #[tokio::test]
    async fn an_empty_values_source_is_remembered_as_empty() {
        let (_dir, engine) = engine().await;
        let spec = SourceSpec::Values {
            columns: vec!["a".into()],
            rows: Vec::new(),
        };
        let mut source = PhysicalSource::new(&engine, spec, 4);
        let mut state = SourceState::default();
        { source.next(&mut state) }.await.unwrap();
        assert!(state.empty_source);
        assert!(state.complete);
        assert!(state.data_blocks.is_empty());
    }

    #[tokio::test]
    async fn a_table_scan_reads_the_table_and_aligns_the_pruned_layout() {
        let (_dir, engine) = engine().await;
        engine
            .execute("CREATE TABLE s (a INT, b INT);")
            .await
            .unwrap();
        engine
            .execute("INSERT INTO s VALUES (1, 10), (2, 20);")
            .await
            .unwrap();
        let scan = TableScan {
            table: "default_db.s".into(),
            columns: vec!["b".into()],
            source_columns: Some(vec!["a".into(), "b".into()]),
            override_rows: None,
            candidate: None,
            index_positions: None,
            index_columns: None,
            fulltext_index_columns: Vec::new(),
            fulltext_substring: false,
            prune: Vec::new(),
        };
        let mut source = PhysicalSource::new(&engine, SourceSpec::Table(Box::new(scan)), 8192);
        assert_eq!(
            { source.collect() }.await.unwrap(),
            vec![vec![Value::Int(10)], vec![Value::Int(20)]]
        );
    }

    #[tokio::test]
    async fn an_unmatchable_scan_yields_no_row() {
        let (_dir, engine) = engine().await;
        engine.execute("CREATE TABLE s (a INT);").await.unwrap();
        engine.execute("INSERT INTO s VALUES (1);").await.unwrap();
        let scan = TableScan {
            table: "default_db.s".into(),
            columns: vec!["a".into()],
            source_columns: None,
            override_rows: Some(vec![vec![Value::Int(1)]]),
            candidate: None,
            index_positions: None,
            index_columns: None,
            fulltext_index_columns: Vec::new(),
            fulltext_substring: false,
            prune: Vec::new(),
        };
        let mut source = PhysicalSource::new(&engine, SourceSpec::Table(Box::new(scan)), 8192);
        source.set_unmatchable(true);
        assert!({ source.collect() }.await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_override_supplies_the_rows_instead_of_the_table() {
        let (_dir, engine) = engine().await;
        engine.execute("CREATE TABLE s (a INT);").await.unwrap();
        engine.execute("INSERT INTO s VALUES (1);").await.unwrap();
        let scan = TableScan {
            table: "default_db.s".into(),
            columns: vec!["a".into()],
            source_columns: None,
            override_rows: Some(vec![vec![Value::Int(42)]]),
            candidate: None,
            index_positions: None,
            index_columns: None,
            fulltext_index_columns: Vec::new(),
            fulltext_substring: false,
            prune: Vec::new(),
        };
        let mut source = PhysicalSource::new(&engine, SourceSpec::Table(Box::new(scan)), 8192);
        assert_eq!(
            { source.collect() }.await.unwrap(),
            vec![vec![Value::Int(42)]]
        );
    }

    #[tokio::test]
    async fn table_scan_wanted_schema_columns_excludes_unneeded_columns() {
        let (_dir, engine) = engine().await;
        engine
            .execute("CREATE TABLE s (a INT, b INT, c VARCHAR);")
            .await
            .unwrap();
        engine
            .execute("INSERT INTO s VALUES (1, 10, 'x'), (2, 20, 'y');")
            .await
            .unwrap();
        engine.execute("FLUSH DATA;").await.unwrap();
        let scan = TableScan {
            table: "default_db.s".into(),
            columns: vec!["b".into()],
            source_columns: Some(vec!["a".into(), "b".into(), "c".into()]),
            override_rows: None,
            candidate: None,
            index_positions: None,
            index_columns: None,
            fulltext_index_columns: Vec::new(),
            fulltext_substring: false,
            prune: Vec::new(),
        };
        assert_eq!(scan.wanted_schema_columns(&engine), Some(vec![1]));
        let mut source = PhysicalSource::new(&engine, SourceSpec::Table(Box::new(scan)), 8192);
        assert_eq!(
            { source.collect() }.await.unwrap(),
            vec![vec![Value::Int(10)], vec![Value::Int(20)]]
        );

        let res = engine
            .execute("SELECT b FROM s WHERE a > 1 ORDER BY b LIMIT 1;")
            .await
            .unwrap();
        match &res[0] {
            crate::QueryResult::Rows { columns, rows, .. } => {
                assert_eq!(columns, &vec!["b".to_string()]);
                assert_eq!(rows.rows(), vec![vec![Value::Int(20)]]);
            }
            other => panic!("expected rows, got {other:?}"),
        }
    }
}
