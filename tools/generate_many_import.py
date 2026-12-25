# generate 'test/sql/dml/compact/test_big_many_import.slt'


from generate_util.cli import run_generate
from generate_util.import_case import prepare_import_case
from generate_util.slt import write_ok


def generate(generate_if_exists: bool, copy_dir: str):
    row_n = 10000
    import_n = 100
    table_name = "test_big_many_import"
    csv_name, _, slt_path = prepare_import_case(
        generate_if_exists, table_name, "./test/sql/dml/compact", row_n
    )
    if slt_path is None:
        return
    with open(slt_path, "w") as slt_file:
        write_ok(slt_file, f"DROP TABLE IF EXISTS {table_name};\n")

        write_ok(slt_file, f"CREATE TABLE {table_name} (c1 INTEGER);\n")

        for _ in range(import_n):
            write_ok(
                slt_file,
                f"COPY {table_name} FROM '{copy_dir}{csv_name}' WITH ( DELIMITER ',', FORMAT CSV );\n",
            )

        write_ok(slt_file, f"COMPACT TABLE {table_name};\n")

        write_ok(slt_file, f"COMPACT TABLE {table_name};\n")

        write_ok(slt_file, f"DROP TABLE {table_name};\n")


if __name__ == "__main__":
    run_generate(generate)
