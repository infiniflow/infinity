"""Shared SLT fixture writer for the parquet COPY generators."""


def write_parquet_import_slt(
    import_slt_path: str,
    *,
    table_name: str,
    table_name1: str,
    table_name_err: str,
    copy_path: str,
    copy_path1: str,
    column_def: str,
    column_def_err: str,
    write_rows,
    drop_table1: bool = True,
) -> None:
    with open(import_slt_path, "w") as slt_file:

        def ok(sql: str) -> None:
            slt_file.write(f"statement ok\n{sql}\n\n")

        ok(f"DROP TABLE IF EXISTS {table_name};")
        ok(f"CREATE TABLE {table_name} (c1 INT, {column_def});")
        ok(f"COPY {table_name} FROM '{copy_path}' WITH (FORMAT PARQUET);")
        slt_file.write(f"query I\nSELECT * FROM {table_name};\n----\n")
        write_rows(slt_file)
        ok(f"COPY {table_name} TO '{copy_path1}' WITH (FORMAT PARQUET);")
        if drop_table1:
            ok(f"DROP TABLE IF EXISTS {table_name1};")
        ok(f"CREATE TABLE {table_name1} (c1 INT, {column_def});")
        ok(f"COPY {table_name1} FROM '{copy_path1}' WITH (FORMAT PARQUET);")
        slt_file.write(f"query II\nSELECT * FROM {table_name1};\n----\n")
        write_rows(slt_file)
        ok(f"DROP TABLE {table_name1};")
        ok(f"DROP TABLE {table_name};")
        ok(f"DROP TABLE IF EXISTS {table_name_err};")
        ok(f"CREATE TABLE {table_name_err} (c1 INT, {column_def_err});")
        slt_file.write(
            f"statement error\nCOPY {table_name_err} FROM '{copy_path}' WITH (FORMAT PARQUET);\n\n"
        )
        ok(f"DROP TABLE {table_name_err};")


def write_query(slt_file, query: str, expected: str, query_type: str = "I") -> None:
    slt_file.write(f"\nquery {query_type}\n{query}\n----\n{expected}\n")


def write_ok(slt_file, sql: str) -> None:
    slt_file.write(f"statement ok\n{sql}\n")
