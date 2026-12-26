"""Generate the varchar parquet import/export fixture."""

import numpy as np
import pyarrow as pa
from generate_util.cli import run_generate
from generate_util.parquet import prepare_parquet_case, write_two_column_parquet
from generate_util.slt import write_parquet_import_slt


def generate(generate_if_exists: bool, copy_dir: str):
    case = prepare_parquet_case(generate_if_exists, copy_dir, "varchar")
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
    max_len = 2000
    min_len = 100
    data = []
    for _ in range(row_n):
        len = np.random.randint(min_len, max_len)
        data.append("".join([chr(np.random.randint(32, 127)) for _ in range(len)]))

    write_two_column_parquet(parquet_path, data, pa.string())

    def write_rows(slt_file):
        slt_file.writelines(f"{row_id} {data[row_id]}\n" for row_id in range(row_n))
        slt_file.write("\n")

    write_parquet_import_slt(
        import_slt_path,
        table_name=table_name,
        table_name1=table_name1,
        table_name_err=table_name_err,
        copy_path=copy_path,
        copy_path1=copy_path1,
        column_def="c2 VARCHAR",
        column_def_err="c2 INT",
        write_rows=write_rows,
        drop_table1=False,
    )


if __name__ == "__main__":
    run_generate(generate)
