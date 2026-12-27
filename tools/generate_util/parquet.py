"""Shared generator for the nested-list parquet fixtures."""

import os
from typing import NamedTuple

import numpy as np
import pyarrow as pa
import pyarrow.parquet as pq

from generate_util.slt import write_parquet_import_slt


class ParquetCase(NamedTuple):
    table_name: str
    table_name1: str
    table_name_err: str
    parquet_path: str
    import_slt_path: str
    copy_path: str
    copy_path1: str


def write_two_column_parquet(parquet_path: str, data, pa_type) -> None:
    """Write the shared `c1`/`c2` two-column parquet fixture."""
    col1 = pa.array(range(len(data)), type=pa.int32())
    col2 = pa.array(data, type=pa_type)
    table = pa.table({"c1": col1, "c2": col2})
    with pq.ParquetWriter(parquet_path, table.schema) as writer:
        writer.write_table(table)


def write_int_list(slt_file, values) -> None:
    """Write one comma-separated integer list (no brackets)."""
    for i, value in enumerate(values):
        if i:
            slt_file.write(",")
        slt_file.write(f"{value}")


def prepare_parquet_case(
    generate_if_exists: bool,
    copy_dir: str,
    stem: str,
) -> ParquetCase | None:
    parquet_dir = "./test/data/parquet"
    import_slt_dir = "./test/sql/dml/import"
    case = ParquetCase(
        table_name=f"parquet_{stem}_table",
        table_name1=f"parquet_{stem}_table1",
        table_name_err=f"parquet_{stem}_table_err",
        parquet_path=f"{parquet_dir}/gen_{stem}.parquet",
        import_slt_path=f"{import_slt_dir}/test_import_gen_parquet_{stem}.slt",
        copy_path=f"{copy_dir}/gen_{stem}.parquet",
        copy_path1=f"{copy_dir}/tmp/gen_{stem}1.parquet",
    )
    os.makedirs(parquet_dir, exist_ok=True)
    os.makedirs(import_slt_dir, exist_ok=True)
    if (
        os.path.exists(case.parquet_path)
        and os.path.exists(case.import_slt_path)
        and not generate_if_exists
    ):
        print(
            f"File {case.parquet_path} and {case.import_slt_path} already existed. Skip Generating."
        )
        return None
    return case


def generate_nested_parquet(
    generate_if_exists: bool,
    copy_dir: str,
    *,
    kind: str,
    column_type: str,
) -> None:
    case = prepare_parquet_case(generate_if_exists, copy_dir, kind)
    if case is None:
        return
    parquet_path = case.parquet_path
    import_slt_path = case.import_slt_path
    copy_path = case.copy_path
    copy_path1 = case.copy_path1

    row_n = 10
    dim = 10
    embedding_num_min = 1
    embedding_num_max = 10
    min_x = 0
    max_x = 100
    data = []
    for i in range(row_n):
        embedding_num = np.random.randint(embedding_num_min, embedding_num_max)
        tensor = []
        for j in range(embedding_num):
            tensor.append([int(np.random.uniform(min_x, max_x)) for _ in range(dim)])
        data.append(tensor)

    write_two_column_parquet(parquet_path, data, pa.list_(pa.list_(pa.int32(), dim)))

    def write_rows(slt_file):
        for row_id in range(row_n):
            slt_file.write(f"{row_id} [")
            for i in range(len(data[row_id])):
                slt_file.write("[")
                write_int_list(slt_file, data[row_id][i])
                slt_file.write("]")
                if i != len(data[row_id]) - 1:
                    slt_file.write(",")
            slt_file.write("]\n")
        slt_file.write("\n")

    write_parquet_import_slt(
        import_slt_path,
        table_name=case.table_name,
        table_name1=case.table_name1,
        table_name_err=case.table_name_err,
        copy_path=copy_path,
        copy_path1=copy_path1,
        column_def=f"c2 {column_type}(INT, {dim})",
        column_def_err=f"c2 {column_type}(INT, {dim + 1})",
        write_rows=write_rows,
    )
