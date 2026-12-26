# generate 'test/sql/dml/import/test_import_big_sparse.slt' & 'test/sql/dml/import/test_insert_big_sparse.slt' & 'test/sql/dql/knn/sparse/test_knn_sparse_bmp_big.slt'
# genrate 'test/data/csv/test_sparse/big_sparse.csv'

import os

from generate_util.cli import run_generate
from generate_util.format_data import sparse_format_float
from generate_util.generate_sparse_data import find_topk, generate_sparse_data


def _sparse_values(indices, data, start, end, fmt):
    return ",".join(f"{indices[j]}:{fmt(data[j])}" for j in range(start, end))


def _write_sparse_csv_rows(csv_file, indptr, indices, data, row_n):
    for row_id in range(row_n):
        start, end = indptr[row_id], indptr[row_id + 1]
        values = _sparse_values(indices, data, start, end, str)
        csv_file.write(f'{row_id},"[{values}]"\n')


def _write_sparse_import_rows(import_slt_file, indptr, indices, data, row_n):
    for row_id in range(row_n):
        start, end = indptr[row_id], indptr[row_id + 1]
        values = _sparse_values(indices, data, start, end, sparse_format_float)
        import_slt_file.write(f"{row_id} [{values}]\n")


def _write_sparse_insert_batches(
    insert_slt_file, indptr, indices, data, row_n, table_name, insert_batch
):
    for i in range(0, row_n, insert_batch):
        insert_slt_file.write("statement ok\n")
        insert_slt_file.write(f"INSERT INTO {table_name} VALUES\n")
        limit = min(i + insert_batch, row_n)
        for j in range(i, limit):
            start, end = indptr[j], indptr[j + 1]
            values = _sparse_values(indices, data, start, end, sparse_format_float)
            insert_slt_file.write(f"({j},[{values}])")
            if j != limit - 1:
                insert_slt_file.write(",\n")
        insert_slt_file.write(";\n")
        insert_slt_file.write("\n")


def _write_sparse_expected_rows(insert_slt_file, indptr, indices, data, row_n):
    for i in range(row_n):
        start, end = indptr[i], indptr[i + 1]
        values = _sparse_values(indices, data, start, end, sparse_format_float)
        insert_slt_file.write(f"{i} [{values}]\n")


def _write_sparse_knn_queries(
    bmp_knn_slt_file,
    indptr,
    indices,
    data,
    qindptr,
    qindices,
    qdata,
    table_name,
    topk,
    query_n,
):
    for i in range(query_n):
        bmp_knn_slt_file.write("query I\n")
        start, end = qindptr[i], qindptr[i + 1]
        query = ",".join(
            f"{idx}:{d}" for idx, d in zip(qindices[start:end], qdata[start:end])
        )
        bmp_knn_slt_file.write(
            f"SELECT c1 FROM {table_name} SEARCH MATCH SPARSE (c2, [{query}], 'ip', {topk}) WITH (alpha = 1.0, beta = 1.0);\n"
        )
        res = find_topk(
            indptr, indices, data, topk, qindices[start:end], qdata[start:end]
        )
        bmp_knn_slt_file.write("----\n")
        bmp_knn_slt_file.writelines(f"{r}\n" for r in res)
        bmp_knn_slt_file.write("\n")


def generate(generate_if_exists: bool, copy_dir: str):
    row_n = 10000
    max_dim = 30000
    sparsity = 0.01

    csv_dir = "./test/data/csv/test_sparse"
    import_slt_dir = "./test/sql/dml/import"
    insert_slt_dir = "./test/sql/dml/insert"
    knn_slt_dir = "./test/sql/dql/knn/sparse"

    table_name = "big_sparse_table"
    csv_filename = "big_sparse.csv"
    csv_path = csv_dir + "/" + csv_filename
    import_slt_path = import_slt_dir + "/test_import_big_sparse.slt"
    insert_slt_path = insert_slt_dir + "/test_insert_big_sparse.slt"
    bmp_knn_slt_path = knn_slt_dir + "/test_knn_sparse_bmp_big.slt"
    copy_path = copy_dir + "/" + csv_filename

    os.makedirs(csv_dir, exist_ok=True)
    os.makedirs(import_slt_dir, exist_ok=True)
    os.makedirs(insert_slt_dir, exist_ok=True)
    if (
        os.path.exists(csv_path)
        and os.path.exists(import_slt_path)
        and os.path.exists(insert_slt_path)
        and os.path.exists(bmp_knn_slt_path)
        and not generate_if_exists
    ):
        print(
            f"File {csv_path} and {import_slt_path} and {insert_slt_path} and {bmp_knn_slt_path} already existed. Skip Generating."
        )
        return

    indptr, indices, data = generate_sparse_data(row_n, max_dim, sparsity)

    with open(import_slt_path, "w") as import_slt_file, open(csv_path, "w") as csv_file:
        import_slt_file.write("statement ok\n")
        import_slt_file.write(f"DROP TABLE IF EXISTS {table_name};\n")
        import_slt_file.write("\n")

        import_slt_file.write("statement ok\n")
        import_slt_file.write(
            f"CREATE TABLE {table_name} ( c1 INT, c2 SPARSE(FLOAT, {max_dim}) WITH (SORTED));\n"
        )
        import_slt_file.write("\n")

        import_slt_file.write("statement ok\n")
        import_slt_file.write(
            f"COPY {table_name} FROM '{copy_path}' WITH ( DELIMITER ',', FORMAT CSV);\n"
        )
        import_slt_file.write("\n")

        import_slt_file.write("query I\n")
        import_slt_file.write(f"SELECT * FROM {table_name};\n")
        import_slt_file.write("----\n")
        _write_sparse_csv_rows(csv_file, indptr, indices, data, row_n)
        _write_sparse_import_rows(import_slt_file, indptr, indices, data, row_n)

        import_slt_file.write("\n")
        import_slt_file.write("statement ok\n")
        import_slt_file.write(f"DROP TABLE {table_name};\n")
        import_slt_file.write("\n")

    insert_batch = 10

    with open(insert_slt_path, "w") as insert_slt_file:
        insert_slt_file.write("statement ok\n")
        insert_slt_file.write(f"DROP TABLE IF EXISTS {table_name};\n")
        insert_slt_file.write("\n")

        insert_slt_file.write("statement ok\n")
        insert_slt_file.write(
            f"CREATE TABLE {table_name} ( c1 INT, c2 SPARSE(FLOAT, {max_dim}));\n"
        )
        insert_slt_file.write("\n")

        _write_sparse_insert_batches(
            insert_slt_file, indptr, indices, data, row_n, table_name, insert_batch
        )

        insert_slt_file.write("query I\n")
        insert_slt_file.write(f"SELECT * FROM {table_name};\n")
        insert_slt_file.write("----\n")
        _write_sparse_expected_rows(insert_slt_file, indptr, indices, data, row_n)

    index_name = "bmp_index"
    topk = 3
    query_n = 10
    qsparsity = 0.005
    qindptr, qindices, qdata = generate_sparse_data(query_n, max_dim, qsparsity)

    with open(bmp_knn_slt_path, "w") as bmp_knn_slt_file:
        bmp_knn_slt_file.write("statement ok\n")
        bmp_knn_slt_file.write(f"DROP TABLE IF EXISTS {table_name};\n")
        bmp_knn_slt_file.write("\n")

        bmp_knn_slt_file.write("statement ok\n")
        bmp_knn_slt_file.write(
            f"CREATE TABLE {table_name} ( c1 INT, c2 SPARSE(FLOAT, {max_dim}));\n"
        )
        bmp_knn_slt_file.write("\n")

        bmp_knn_slt_file.write("statement ok\n")
        bmp_knn_slt_file.write(
            f"COPY {table_name} FROM '{copy_path}' WITH ( DELIMITER ',', FORMAT CSV);\n"
        )
        bmp_knn_slt_file.write("\n")

        bmp_knn_slt_file.write("statement ok\n")
        bmp_knn_slt_file.write(
            f"CREATE INDEX {index_name} ON {table_name} (c2) USING Bmp WITH (block_size = 8, compress_type = compress);\n"
        )
        bmp_knn_slt_file.write("\n")

        bmp_knn_slt_file.write("statement ok\n")
        bmp_knn_slt_file.write(
            f"ALTER {index_name} ON {table_name} WITH (bp_reorder, topk = {topk});\n"
        )
        bmp_knn_slt_file.write("\n")

        _write_sparse_knn_queries(
            bmp_knn_slt_file,
            indptr,
            indices,
            data,
            qindptr,
            qindices,
            qdata,
            table_name,
            topk,
            query_n,
        )

        bmp_knn_slt_file.write("statement ok\n")
        bmp_knn_slt_file.write(f"DROP TABLE {table_name};\n")
        bmp_knn_slt_file.write("\n")


if __name__ == "__main__":
    run_generate(generate)
