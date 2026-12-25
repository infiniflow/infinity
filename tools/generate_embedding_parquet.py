import os

import numpy as np
import pyarrow as pa
import pyarrow.parquet as pq
from generate_util.cli import run_generate
from generate_util.slt import write_parquet_import_slt


def generate(generate_if_exists: bool, copy_dir: str):
    parquet_dir = "./test/data/parquet"
    import_slt_dir = "./test/sql/dml/import"

    table_name = "parquet_embedding_table"
    table_name1 = "parquet_embedding_table1"
    table_name_err = "parquet_embedding_table_err"
    parquet_filename = "gen_embedding.parquet"
    parquet_filename1 = "gen_embedding1.parquet"
    parquet_path = parquet_dir + "/" + parquet_filename
    import_slt_path = import_slt_dir + "/test_import_gen_parquet_embedding.slt"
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
    dim = 128
    max_x = 1000
    min_x = 0
    data = []
    for i in range(row_n):
        data.append([int(np.random.uniform(min_x, max_x)) for _ in range(dim)])

    col1 = pa.array(range(row_n), type=pa.int32())
    col2 = pa.array(data, type=pa.list_(pa.int32(), dim))
    table = pa.table({"c1": col1, "c2": col2})

    with pq.ParquetWriter(parquet_path, table.schema) as writer:
        writer.write_table(table)

    def write_rows(slt_file):
        for row_id in range(row_n):
            slt_file.write(f"{row_id} [")

            for i in range(dim):
                slt_file.write(f"{data[row_id][i]}")
                if i != dim - 1:
                    slt_file.write(",")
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
