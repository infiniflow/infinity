import os

import numpy as np
import pyarrow as pa
import pyarrow.parquet as pq
from generate_util.cli import run_generate
from generate_util.slt import write_parquet_import_slt


def generate(generate_if_exists: bool, copy_dir: str):
    parquet_dir = "./test/data/parquet"
    import_slt_dir = "./test/sql/dml/import"

    table_name = "parquet_multivector_table"
    table_name1 = "parquet_multivector_table1"
    table_name_err = "parquet_multivector_table_err"
    parquet_filename = "gen_multivector.parquet"
    parquet_filename1 = "gen_multivector1.parquet"
    parquet_path = parquet_dir + "/" + parquet_filename
    import_slt_path = import_slt_dir + "/test_import_gen_parquet_multivector.slt"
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

    col1 = pa.array(range(row_n), type=pa.int32())
    col2 = pa.array(data, type=pa.list_(pa.list_(pa.int32(), dim)))
    table = pa.table({"c1": col1, "c2": col2})

    with pq.ParquetWriter(parquet_path, table.schema) as writer:
        writer.write_table(table)

    # t = pq.read_table(parquet_path)
    # print(t)
    def write_rows(slt_file):
        for row_id in range(row_n):
            slt_file.write(f"{row_id} [")
            for i in range(len(data[row_id])):
                slt_file.write("[")
                for j in range(dim):
                    slt_file.write(f"{data[row_id][i][j]}")
                    if j != dim - 1:
                        slt_file.write(",")
                slt_file.write("]")
                if i != len(data[row_id]) - 1:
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
        column_def=f"c2 MULTIVECTOR(INT, {dim})",
        column_def_err=f"c2 MULTIVECTOR(INT, {dim + 1})",
        write_rows=write_rows,
    )


if __name__ == "__main__":
    run_generate(generate)
