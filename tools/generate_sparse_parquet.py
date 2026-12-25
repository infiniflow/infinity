"""Generate the sparse parquet import/export fixture."""

import pyarrow as pa
import pyarrow.parquet as pq
from generate_util.cli import run_generate
from generate_util.format_data import sparse_format_float
from generate_util.generate_sparse_data import generate_sparse_data
from generate_util.parquet import prepare_parquet_case
from generate_util.slt import write_parquet_import_slt


def generate(generate_if_exists: bool, copy_dir: str):
    case = prepare_parquet_case(generate_if_exists, copy_dir, "sparse")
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
    max_dim = 30000
    sparsity = 0.01
    indptr, indices, data = generate_sparse_data(row_n, max_dim, sparsity)
    col1 = pa.array(range(row_n), type=pa.int32())
    col2_vec = []

    def write_rows(slt_file):
        for row_id in range(row_n):
            start, end = indptr[row_id], indptr[row_id + 1]
            slt_file.write(f"{row_id} [")
            for j in range(start, end):
                slt_file.write(f"{indices[j]}:{sparse_format_float(data[j])}")
                if j != end - 1:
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
        column_def=f"c2 SPARSE(FLOAT, {max_dim}) WITH (SORTED)",
        column_def_err=f"c2 SPARSE(DOUBlE, {max_dim}) WITH (SORTED)",
        write_rows=write_rows,
    )
    for row_id in range(row_n):
        start, end = indptr[row_id], indptr[row_id + 1]
        col2_vec.append(
            {
                "index": indices[start:end],
                "value": data[start:end],
            }
        )
    col2 = pa.array(
        col2_vec,
        type=pa.struct(
            [
                pa.field("index", pa.list_(pa.int16())),
                pa.field("value", pa.list_(pa.float32())),
            ]
        ),
    )
    table = pa.table(
        {
            "col1": col1,
            "col2": col2,
        }
    )

    with pq.ParquetWriter(
        parquet_path,
        table.schema,
    ) as writer:
        writer.write_table(table)


if __name__ == "__main__":
    run_generate(generate)
