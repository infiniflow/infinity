# generate 'test/sql/dml/compact/test_big_many_import_drop.slt'


from generate_util.cli import run_generate
from generate_util.import_case import prepare_import_case


def generate(generate_if_exists: bool, copy_dir: str):
    row_n = 100
    import_n = 100
    loop_n = 100
    table_name = "test_big_many_import_drop"
    csv_name, _, slt_path = prepare_import_case(
        generate_if_exists, table_name, "./test/sql/dml/cleanup", row_n
    )
    if slt_path is None:
        return
    with open(slt_path, "w") as slt_file:
        for i in range(loop_n):
            slt_file.write("statement ok\n")
            slt_file.write(f"DROP TABLE IF EXISTS {table_name};\n")
            slt_file.write("\n")

            slt_file.write("statement ok\n")
            slt_file.write(f"CREATE TABLE {table_name} (c1 INTEGER);\n")
            slt_file.write("\n")

            for _ in range(import_n):
                slt_file.write("statement ok\n")
                slt_file.write(
                    f"COPY {table_name} FROM '{copy_dir}{csv_name}' WITH ( DELIMITER ',', FORMAT CSV );\n"
                )
                slt_file.write("\n")

            slt_file.write("statement ok\n")
            slt_file.write(f"DROP TABLE {table_name};\n")
            slt_file.write("\n")
        # # The delete will throw exception when compacting, so add this to wait for sometime
        # slt_file.write("statement ok\n")
        # slt_file.write("SELECT * FROM {};\n".format(table_name))
        # slt_file.write("\n")

        # for v in range(max_v):
        #     slt_file.write("statement ok\n")
        #     slt_file.write("DELETE FROM {} WHERE c1 = {};\n".format(table_name, v))
        #     slt_file.write("\n")

        # slt_file.write("query I\n")
        # slt_file.write("SELECT * FROM {};\n".format(table_name))
        # slt_file.write("----\n")
        # slt_file.write("\n")


if __name__ == "__main__":
    run_generate(generate)
