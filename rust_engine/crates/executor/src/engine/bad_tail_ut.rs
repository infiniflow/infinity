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

//! A chunk record whose range overlaps a sibling must be **rejected** by the
//! coverage check without rewriting the catalog.
//!
//! `recovery_prefixes` is a read path shared by recovery and online
//! maintenance (HNSW dump, IVF write, secondary merge): repairing records
//! from inside it would race the writers the check is meant to vouch for.
//! The overlap contract is the write path's job (chunk recording is ordered
//! by the index's own gate); this test pins the read side to its contract —
//! the broken list is rejected, the catalog is untouched, and the index is
//! simply not mounted for this run.

use super::*;

#[tokio::test]
async fn an_overlapping_chunk_record_is_rejected_and_the_catalog_is_untouched() {
    let scratch = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../.scratch");
    tokio::fs::create_dir_all(&scratch).await.unwrap();
    let dir = tempfile::tempdir_in(scratch).unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    e.execute("CREATE TABLE hv (id INT, v EMBEDDING(FLOAT,4));")
        .await
        .unwrap();
    e.execute("CREATE INDEX hv_i ON hv (v) USING HNSW WITH (metric = l2);")
        .await
        .unwrap();
    let mut sql = String::from("INSERT INTO hv VALUES ");
    for i in 0..8 {
        sql.push_str(&format!("({i}, [{i}.0, 0.0, 0.0, 0.0]),"));
    }
    sql.pop();
    sql.push(';');
    e.execute(&sql).await.unwrap();
    e.dump_index_transaction("hv", "hv_i").await.unwrap();

    let set = e.index_segment_set("hv");
    let qualified = e.qualified_table("hv");
    let index_id = e
        .storage
        .catalog
        .indexes_of_table(&qualified)
        .unwrap()
        .into_iter()
        .find(|im| im.index_type.eq_ignore_ascii_case("HNSW"))
        .unwrap()
        .id;

    // A healthy chunk record is on file (the dump wrote it). Hand-write a
    // second one for the same segment whose range overlaps it — the shape a
    // double-publish leaves behind.
    let overlap = catalog::layout::IndexChunk {
        chunk_id: e
            .storage
            .catalog
            .take_next_chunk_id(&set.db_id, &set.table_id, index_id, 0)
            .unwrap() as u32,
        base_name: format!("ft_{:016x}", 0),
        base_row_id: 0,
        row_count: 4,
        term_count: 0,
        index_size: 0,
        commit_ts: 0,
    };
    let overlap2 = catalog::layout::IndexChunk {
        chunk_id: e
            .storage
            .catalog
            .take_next_chunk_id(&set.db_id, &set.table_id, index_id, 0)
            .unwrap() as u32,
        base_name: format!("ft_{:016x}", 2),
        base_row_id: 2,
        row_count: 4,
        term_count: 0,
        index_size: 0,
        commit_ts: 0,
    };
    let count_before = catalog::layout::read_index_chunks(
        e.storage.catalog.store().as_ref(),
        &set.db_id,
        &set.table_id,
        &index_id.to_string(),
    )
    .unwrap()
    .iter()
    .map(|(_, chunks)| chunks.len())
    .sum::<usize>();
    for (seg, record) in [(0u32, &overlap), (0u32, &overlap2)] {
        let index = catalog::layout::IndexSegment {
            index_id,
            segment_id: seg,
            chunks: vec![record.clone()],
        };
        e.storage
            .catalog
            .append_index_chunk(&set, &index, record)
            .unwrap();
    }

    drop(e);
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();

    // The read contract: the broken list is rejected (the index is skipped for
    // this run) and the catalog is left exactly as it was found.
    let count_after = catalog::layout::read_index_chunks(
        e.storage.catalog.store().as_ref(),
        &set.db_id,
        &set.table_id,
        &index_id.to_string(),
    )
    .unwrap()
    .iter()
    .map(|(_, chunks)| chunks.len())
    .sum::<usize>();
    assert_eq!(
        count_after, count_before,
        "the recovery rewrote a catalog it only reads"
    );
    // The rejected index must not pretend to be loaded: the memory graph is
    // empty for the run, which is what keeps a broken list from answering.
    let indexed = e
        .index_tail("hv", "v", storage::wal::index_def::IndexType::Hnsw)
        .map(|(_, rows)| rows)
        .unwrap_or(0);
    assert_eq!(indexed, 0, "a rejected index must not mount a graph");
}
