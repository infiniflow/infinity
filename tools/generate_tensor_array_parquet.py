"""Generate the tensor-array parquet import/export fixture."""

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
    case = prepare_parquet_case(generate_if_exists, copy_dir, "tensor_array")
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
    dim = 5
    tensor_num_min = 1
    tensor_num_max = 5
    embedding_num_min = 1
    embedding_num_max = 5
    min_x = 0
    max_x = 100
    data = []
    for _ in range(row_n):
        tensor_num = np.random.randint(tensor_num_min, tensor_num_max)
        tensor_array = []
        for _ in range(tensor_num):
            embedding_num = np.random.randint(embedding_num_min, embedding_num_max)
            tensor = []
            for _ in range(embedding_num):
                tensor.append(
                    [int(np.random.uniform(min_x, max_x)) for _ in range(dim)]
                )
            tensor_array.append(tensor)
        data.append(tensor_array)

    write_two_column_parquet(
        parquet_path, data, pa.list_(pa.list_(pa.list_(pa.int32(), dim)))
    )

    # t = pq.read_table(parquet_path)
    # print(t)
    def write_rows(slt_file):
        for row_id in range(row_n):
            slt_file.write(f"{row_id} [")
            for i in range(len(data[row_id])):
                slt_file.write("[")
                for j in range(len(data[row_id][i])):
                    slt_file.write("[")
                    write_int_list(slt_file, data[row_id][i][j])
                    slt_file.write("]")
                    if j != len(data[row_id][i]) - 1:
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
        column_def=f"c2 TENSORARRAY(INT, {dim})",
        column_def_err=f"c2 TENSORARRAY(INT, {dim + 1})",
        write_rows=write_rows,
    )


if __name__ == "__main__":
    run_generate(generate)
