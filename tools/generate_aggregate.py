import os

import numpy as np
from generate_util.cli import run_generate, skip_if_exists
from generate_util.slt import write_ok, write_query


def generate(generate_if_exists: bool, copy_dir: str):
    row_n = 5000
    sort_dir = "./test/data/csv"
    slt_dir = "./test/sql/dql/aggregate"

    table_name = "test_simple_agg_big_cpp"
    agg_path = sort_dir + "/test_simple_agg_big.csv"
    slt_path = slt_dir + "/test_simple_agg_big.slt"
    copy_path = copy_dir + "/test_simple_agg_big.csv"

    os.makedirs(sort_dir, exist_ok=True)
    os.makedirs(slt_dir, exist_ok=True)
    if skip_if_exists(agg_path, slt_path, generate_if_exists):
        return

    sequence = np.arange(1, row_n + 1)
    with open(agg_path, "w") as agg_file, open(slt_path, "w") as slt_file:
        # write to csv
        for i in sequence:
            agg_file.write(str(i) + "," + str(i))
            agg_file.write("\n")

        # write to slt
        write_ok(slt_file, f"DROP TABLE IF EXISTS {table_name};\n")

        slt_file.write("statement ok\n")
        slt_file.write(f"CREATE TABLE {table_name} (c1 int, c2 float);\n")

        # select count(*) from test_simple_agg_big
        write_query(slt_file, f"SELECT count(*) FROM {table_name};\n", str(0))

        slt_file.write("\n")
        slt_file.write("query I\n")
        slt_file.write(
            f"COPY {table_name} FROM '{copy_path}' WITH ( DELIMITER ',', FORMAT CSV );\n"
        )

        slt_file.write("\n")
        slt_file.write("query I\n")
        slt_file.write(
            f"COPY {table_name} FROM '{copy_path}' WITH ( DELIMITER ',', FORMAT CSV );\n"
        )

        slt_file.write("\n")
        slt_file.write("query I\n")
        slt_file.write(f"SELECT * FROM {table_name};\n")
        slt_file.write("----\n")
        for _ in range(2):
            for i in sequence:
                slt_file.write(str(i) + " " + str(i) + ".000000")
                slt_file.write("\n")
        slt_file.write("\n")

        # select max(c1) from test_simple_agg_big
        write_query(slt_file, f"SELECT max(c1) FROM {table_name};\n", str(row_n))

        # select min(c2) from test_simple_agg_big

        write_query(slt_file, f"SELECT min(c1) FROM {table_name};\n", str(1))

        # select sum(c1) from test_simple_agg_big

        write_query(
            slt_file, f"SELECT sum(c1) FROM {table_name};\n", str(np.sum(sequence) * 2)
        )

        # select avg(c1) from test_simple_agg_big
        write_query(
            slt_file,
            f"SELECT AVG(c1) FROM {table_name};\n",
            str(np.mean(sequence)) + "00000",
        )

        # select count(c1) from test_simple_agg_big
        write_query(slt_file, f"SELECT count(c1) FROM {table_name};\n", str(row_n * 2))

        # select count(*) from test_simple_agg_big
        write_query(slt_file, f"SELECT count(*) FROM {table_name};\n", str(row_n * 2))

        # select avg(distinct c1) from test_simple_agg_big
        write_query(
            slt_file,
            f"SELECT AVG(distinct c1) FROM {table_name};\n",
            str(np.mean(sequence)) + "00000",
        )

        # select count(distinct c1, c2) from test_simple_agg_big
        write_query(
            slt_file, f"SELECT count(distinct c1, c2) FROM {table_name};\n", str(row_n)
        )

        # select sum(distinct c1), count(distinct c1) from test_simple_agg_big
        write_query(
            slt_file,
            f"SELECT sum(distinct c1), count(distinct c1) FROM {table_name};\n",
            str(np.sum(sequence)) + " " + str(row_n),
        )

        # select sum(distinct c1), count(distinct c2) from test_simple_agg_big
        write_query(
            slt_file,
            f"SELECT sum(distinct c1), count(distinct c2) FROM {table_name};\n",
            str(np.sum(sequence)) + " " + str(row_n),
        )

        # select sum(distinct c1), count(c2), sum(c1), count(distinct c2) from test_simple_agg_big
        write_query(
            slt_file,
            f"SELECT sum(distinct c1), count(c2), sum(c1), avg(distinct c2) FROM {table_name};\n",
            str(np.sum(sequence))
            + " "
            + str(row_n * 2)
            + " "
            + str(np.sum(sequence) * 2)
            + " "
            + str(np.mean(sequence))
            + "00000",
        )

        # select count(distinct c1, c2), count(c2) from test_simple_agg_big
        write_query(
            slt_file,
            f"SELECT count(distinct c1, c2), count(c2) FROM {table_name};\n",
            str(row_n) + " " + str(row_n * 2),
        )

        slt_file.write("\n")
        slt_file.write("statement ok\n")
        slt_file.write(f"DROP TABLE {table_name};\n")

        # -------------------------------------
        slt_file.write("\n")
        slt_file.write("statement ok\n")
        slt_file.write(f"CREATE TABLE {table_name} (c1 SMALLINT, c2 TINYINT);\n")

        # select count(*) from test_simple_agg_big
        write_query(slt_file, f"SELECT count(*) FROM {table_name};\n", str(0))

        slt_file.write("\n")
        slt_file.write("query I\n")
        slt_file.write(
            f"COPY {table_name} FROM '{copy_path}' WITH ( DELIMITER ',', FORMAT CSV );\n"
        )

        sequence = np.arange(1, row_n + 1)

        # select max(c1) from test_simple_agg_big
        # c2 is tinyint
        write_query(
            slt_file, f"SELECT max(c2) FROM {table_name};\n", str(pow(2, 7) - 1)
        )

        # select min(c2) from test_simple_agg_big

        write_query(slt_file, f"SELECT min(c1) FROM {table_name};\n", str(1))

        # select sum(c1) from test_simple_agg_big

        write_query(
            slt_file,
            f"SELECT sum(c2) FROM {table_name};\n",
            str(np.sum(np.arange(1, 128))),
        )

        # select avg(c1) from test_simple_agg_big
        write_query(
            slt_file,
            f"SELECT AVG(c2) FROM {table_name};\n",
            f"{np.around(np.sum(np.arange(1, 128)) / row_n, 6):.6f}",
        )

        # select count(c1) from test_simple_agg_big
        write_query(slt_file, f"SELECT count(c2) FROM {table_name};\n", str(row_n))

        # select count(*) from test_simple_agg_big
        write_query(slt_file, f"SELECT count(*) FROM {table_name};\n", str(row_n))

        slt_file.write("\n")
        slt_file.write("statement ok\n")
        slt_file.write(f"DROP TABLE {table_name};\n")


if __name__ == "__main__":
    run_generate(generate)
