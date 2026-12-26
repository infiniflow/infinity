import random

import numpy as np
from generate_util.cli import prepare_dirs_and_skip, run_generate
from generate_util.slt import write_csv_import_query


def generate(generate_if_exists: bool, copy_dir: str):
    row_n = 9000
    sort_dir = "./test/data/csv"
    slt_dir = "./test/sql/dql/sort_top"

    table_name = "test_sort"
    sort_path = sort_dir + "/test_big_sort.csv"
    slt_path = slt_dir + "/big_sort.slt"
    copy_path = copy_dir + "/test_big_sort.csv"

    if prepare_dirs_and_skip(
        sort_dir, slt_dir, sort_path, slt_path, generate_if_exists
    ):
        return
    with open(sort_path, "w") as sort_file, open(slt_path, "w") as slt_file:
        write_csv_import_query(slt_file, table_name, copy_path)
        slt_file.write("query I\n")
        slt_file.write(f"SELECT * FROM {table_name} order by c1, c2;\n")
        slt_file.write("----\n")

        random_integers = np.random.randint(low=1, high=row_n, size=row_n)

        for i in random_integers:
            sort_file.write("0," + str(i))
            sort_file.write("\n")
        for i in sorted(random_integers):
            slt_file.write("0 " + str(i))
            slt_file.write("\n")

        slt_file.write("\n")
        slt_file.write("statement ok\n")
        slt_file.write(f"DROP TABLE {table_name};\n")
    random.random()


if __name__ == "__main__":
    run_generate(generate)
