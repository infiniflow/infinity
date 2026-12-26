"""Generate the embedding parquet import/export fixture."""

import numpy as np
import pyarrow as pa
from generate_util.cli import run_generate
from generate_util.parquet import (
    prepare_parquet_case,
    write_int_list,
    write_two_column_parquet,
)
from generate_util.slt import write_parquet_import_slt


def generate(generate_if_exists: bool, copy_dir: str):
    case = prepare_parquet_case(generate_if_exists, copy_dir, "embedding")
    if case is None:
        return
    table_name = case.table_name
    table_name1 = case.table_name1
    table_name_err = case.table_name_err
    parquet_path = case.parquet_path
    import_slt_path = case.import_slt_path
    copy_path = case.copy_path
    copy_path1 = case.copy_path1

    row_n = 10
    dim = 128
    max_x = 1000
    min_x = 0
    data = []
    for i in range(row_n):
        data.append([int(np.random.uniform(min_x, max_x)) for _ in range(dim)])

    write_two_column_parquet(parquet_path, data, pa.list_(pa.int32(), dim))

    def write_rows(slt_file):
        for row_id in range(row_n):
            slt_file.write(f"{row_id} [")

            write_int_list(slt_file, data[row_id])
            slt_file.write("]\n")
        slt_file.write("\n")

    write_parquet_import_slt(
        import_slt_path,
        table_name=table_name,
        table_name1=table_name1,
        table_name_err=table_name_err,
        copy_path=copy_path,
        copy_path1=copy_path1,
        column_def=f"c2 EMBEDDING(INT, {dim})",
        column_def_err=f"c2 EMBEDDING(INT, {dim + 1})",
        write_rows=write_rows,
    )


if __name__ == "__main__":
    run_generate(generate)
