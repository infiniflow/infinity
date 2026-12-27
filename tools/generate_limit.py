import random

from generate_util.cli import prepare_dirs_and_skip, run_generate
from generate_util.slt import write_csv_import_query


def generate(generate_if_exists: bool, copy_dir: str):
    row_n = 9000
    limit = 8500
    offset = 20
    limit_dir = "./test/data/csv"
    slt_dir = "./test/sql/dql"

    table_name = "test_big_limit"
    limit_path = limit_dir + "/test_big_limit.csv"
    slt_path = slt_dir + "/big_limit.slt"
    copy_path = copy_dir + "/test_big_limit.csv"

    if prepare_dirs_and_skip(
        limit_dir, slt_dir, limit_path, slt_path, generate_if_exists
    ):
        return
    with open(limit_path, "w") as limit_file, open(slt_path, "w") as slt_file:
        write_csv_import_query(slt_file, table_name, copy_path)
        slt_file.write("query I\n")
        slt_file.write(
            f"SELECT * FROM {table_name} order by c1 limit {limit} offset {offset};\n"
        )
        slt_file.write("----\n")

        for i in range(row_n):
            limit_file.write(f"{i},0")
            limit_file.write("\n")

        for i in range(limit):
            slt_file.write(f"{offset + i} 0")
            slt_file.write("\n")

        slt_file.write("\n")
        slt_file.write("statement ok\n")
        slt_file.write(f"DROP TABLE {table_name};\n")
    random.random()


if __name__ == "__main__":
    run_generate(generate)
