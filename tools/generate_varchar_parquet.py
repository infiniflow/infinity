import os

import numpy as np
import pyarrow as pa
import pyarrow.parquet as pq
from generate_util.cli import run_generate
from generate_util.slt import write_parquet_import_slt


def generate(generate_if_exists: bool, copy_dir: str):
    parquet_dir = "./test/data/parquet"
    import_slt_dir = "./test/sql/dml/import"

    table_name = "parquet_varchar_table"
    table_name1 = "parquet_varchar_table1"
    table_name_err = "parquet_varchar_table_err"
    parquet_filename = "gen_varchar.parquet"
    parquet_filename1 = "gen_varchar1.parquet"
    parquet_path = parquet_dir + "/" + parquet_filename
    import_slt_path = import_slt_dir + "/test_import_gen_parquet_varchar.slt"
    copy_path = copy_dir + "/" + parquet_filename
    copy_path1 = copy_dir + "/tmp/" + parquet_filename1

    os.makedirs(parquet_dir, exist_ok=True)
    os.makedirs(import_slt_dir, exist_ok=True)
    if (
        os.path.exists(parquet_path)
        and os.path.exists(import_slt_path)
        and not generate_if_exists
    ):
        print(
            f"File {parquet_path} and {import_slt_path} already existed. Skip Generating."
        )
        return

    row_n = 10
    max_len = 2000
    min_len = 100
    data = []
    for _ in range(row_n):
        len = np.random.randint(min_len, max_len)
        data.append("".join([chr(np.random.randint(32, 127)) for _ in range(len)]))

    col1 = pa.array(range(row_n), type=pa.int32())
    col2 = pa.array(data, type=pa.string())
    table = pa.table({"c1": col1, "c2": col2})

    with pq.ParquetWriter(parquet_path, table.schema) as writer:
        writer.write_table(table)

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
