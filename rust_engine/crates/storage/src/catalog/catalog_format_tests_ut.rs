use super::*;

#[test]
fn new_catalog_keys_match_the_cpp_encoders() {
    assert_eq!(catalog_db_key("db1", 7), "catalog|db|db1|7");
    assert_eq!(catalog_db_prefix("db1"), "catalog|db|db1|");
    assert_eq!(
        catalog_db_tag_key("1", "next_table_id"),
        "db|1|next_table_id"
    );
    assert_eq!(catalog_table_key("1", "t", 7), "catalog|tbl|1|t|7");
    assert_eq!(catalog_table_prefix("1", "t"), "catalog|tbl|1|t|");
    assert_eq!(catalog_db_table_prefix("1"), "catalog|tbl|1|");
    assert_eq!(
        catalog_table_tag_key("1", "2", "next_segment_id"),
        "tbl|1|2|next_segment_id"
    );
    assert_eq!(table_column_key("1", "2", "c", 7), "tbl|col|1|2|c|7");
    assert_eq!(table_column_prefix("1", "2"), "tbl|col|1|2|");
    assert_eq!(column_tag_key("1", "2", "3", "x"), "col|1|2|3|x");
}

#[test]
fn segment_and_block_keys() {
    assert_eq!(catalog_segment_key("1", "2", 3), "catalog|seg|1|2|3");
    assert_eq!(catalog_segment_prefix("1", "2"), "catalog|seg|1|2|");
    assert_eq!(
        catalog_segment_tag_key("1", "2", 3, "first_delete_ts"),
        "seg|1|2|3|first_delete_ts"
    );
    assert_eq!(catalog_block_key("1", "2", 3, 4), "catalog|blk|1|2|3|4");
    assert_eq!(catalog_block_prefix("1", "2", 3), "catalog|blk|1|2|3|");
    assert_eq!(
        catalog_block_tag_key("1", "2", 3, 4, "lock"),
        "blk|1|2|3|4|lock"
    );
    assert_eq!(
        catalog_block_column_tag_key("1", "2", 3, 4, "5", "t"),
        "blk_col|1|2|3|4|5|t"
    );
}

#[test]
fn index_keys() {
    assert_eq!(
        catalog_index_key("1", "2", "idx", 7),
        "catalog|idx|1|2|idx|7"
    );
    assert_eq!(catalog_table_index_prefix("1", "2"), "catalog|idx|1|2|");
    assert_eq!(
        catalog_index_tag_key("1", "2", "3", "index_base"),
        "idx|1|2|3|index_base"
    );
    assert_eq!(
        catalog_index_segment_key("1", "2", "3", 4),
        "idx_seg|1|2|3|4"
    );
    assert_eq!(
        catalog_index_segment_prefix("1", "2", "3"),
        "idx_seg|1|2|3|"
    );
    assert_eq!(
        catalog_index_segment_tag_key("1", "2", "3", 4, "next_chunk_id"),
        "idx_seg|1|2|3|4|next_chunk_id"
    );
    assert_eq!(
        catalog_index_chunk_key("1", "2", "3", 4, 5),
        "idx_chunk|1|2|3|4|5"
    );
    assert_eq!(
        catalog_index_chunk_prefix("1", "2", "3", 4),
        "idx_chunk|1|2|3|4|"
    );
    assert_eq!(
        catalog_index_chunk_tag_key("1", "2", "3", 4, 5, "chunk_info"),
        "idx_chunk|1|2|3|4|5|chunk_info"
    );
}

#[test]
fn global_keys_and_drop_markers() {
    assert_eq!(NEXT_DATABASE_ID, "next_database_id");
    assert_eq!(NEXT_TABLE_ID, "next_table_id");
    assert_eq!(META_VERSION, "meta|version");

    assert_eq!(drop_table_marker("db", "t", 9), "tbl|db|t|9");
    assert_eq!(drop_segment_marker("db", "t", 1, 9), "seg|db|t|1|9");
    assert_eq!(drop_block_marker("db", "t", 1, 2, 9), "blk|db|t|1|2|9");
    assert_eq!(
        drop_column_marker("db", "t", 1, 2, "3", 9),
        "col|db|t|1|2|3|9"
    );
}

#[test]
fn prefixes_are_true_prefixes_of_their_keys() {
    assert!(catalog_db_key("db1", 7).starts_with(&catalog_db_prefix("db1")));
    assert!(catalog_table_key("1", "t", 7).starts_with(&catalog_table_prefix("1", "t")));
    assert!(catalog_segment_key("1", "2", 3).starts_with(&catalog_segment_prefix("1", "2")));
    assert!(catalog_block_key("1", "2", 3, 4).starts_with(&catalog_block_prefix("1", "2", 3)));
    assert!(catalog_index_key("1", "2", "i", 7).starts_with(&catalog_table_index_prefix("1", "2")));
    assert!(catalog_index_segment_key("1", "2", "3", 4)
        .starts_with(&catalog_index_segment_prefix("1", "2", "3")));
    assert!(catalog_index_chunk_key("1", "2", "3", 4, 5)
        .starts_with(&catalog_index_chunk_prefix("1", "2", "3", 4)));
}

/// `src/unit_test/storage/common/kv_code_ut.cpp::KVCodeTest/kv_code1`.
#[test]
fn catalog_keys_match_the_reference() {
    assert_eq!(catalog_db_key("db1", 123), "catalog|db|db1|123");
    assert_eq!(catalog_db_prefix("db1"), "catalog|db|db1|");
    assert_eq!(catalog_db_tag_prefix("3", "comment"), "db|3|comment|");
    assert_eq!(
        catalog_table_key("3", "tbl1", 123),
        "catalog|tbl|3|tbl1|123"
    );
    assert_eq!(
        table_column_key("3", "10", "col1", 123),
        "tbl|col|3|10|col1|123"
    );
    assert_eq!(catalog_segment_key("3", "10", 2), "catalog|seg|3|10|2");
}

/// `src/unit_test/storage/common/kv_code_ut.cpp::KVCodeTest/kv_code2`.
#[test]
fn name_keyed_catalog_keys_match_the_reference() {
    assert_eq!(database_key("db1", 123), "db|db1|123");
    assert_eq!(database_prefix("db1"), "db|db1|");
    assert_eq!(table_key("db1", "tbl1", 123), "tbl|db1|tbl1|123");
    assert_eq!(table_key_prefix("db1", "tbl1"), "tbl|db1|tbl1|");
    assert_eq!(
        table_column_key("3", "10", "col1", 123),
        "tbl|col|3|10|col1|123"
    );
    assert_eq!(table_column_prefix("3", "10"), "tbl|col|3|10|");
    assert_eq!(column_tag_key("3", "10", "4", "tag1"), "col|3|10|4|tag1");
    assert_eq!(
        table_segment_key("db1", "tbl1", 2, 123),
        "seg|db1|tbl1|2|123"
    );
    assert_eq!(
        table_segment_key_prefix("db1", "tbl1", 2),
        "seg|db1|tbl1|2|"
    );
    assert_eq!(
        table_segment_block_key("db1", "tbl1", 2, 3, 123),
        "blk|db1|tbl1|2|3|123"
    );
    assert_eq!(
        table_segment_block_key_prefix("db1", "tbl1", 2, 3),
        "blk|db1|tbl1|2|3|"
    );
    assert_eq!(
        table_segment_block_column_key("db1", "tbl1", 2, 3, 4, 123),
        "col|db1|tbl1|2|3|4|123"
    );
    assert_eq!(
        table_segment_block_column_key_prefix("db1", "tbl1", 2, 3, 4),
        "col|db1|tbl1|2|3|4|"
    );
    assert_eq!(
        table_index_key("db1", "tbl1", "idx1", 123),
        "idx|db1|tbl1|idx1|123"
    );
    assert_eq!(
        table_index_key_prefix("db1", "tbl1", "idx1"),
        "idx|db1|tbl1|idx1|"
    );
    assert_eq!(
        table_index_segment_key("db1", "tbl1", "idx1", 2, 123),
        "idx_seg|db1|tbl1|idx1|2|123"
    );
    assert_eq!(
        table_index_segment_key_prefix("db1", "tbl1", "idx1"),
        "idx_seg|db1|tbl1|idx1|"
    );
    assert_eq!(
        table_index_chunk_key("db1", "tbl1", "idx1", 2, 5, 123),
        "idx_chunk|db1|tbl1|idx1|2|5|123"
    );
    assert_eq!(
        table_index_chunk_key_prefix("db1", "tbl1", "idx1"),
        "idx_chunk|db1|tbl1|idx1|"
    );
}
