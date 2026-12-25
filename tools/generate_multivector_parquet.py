from generate_util.cli import run_generate
from generate_util.parquet import generate_nested_parquet


def generate(generate_if_exists: bool, copy_dir: str):
    generate_nested_parquet(
        generate_if_exists,
        copy_dir,
        kind="multivector",
        column_type="MULTIVECTOR",
    )


if __name__ == "__main__":
    run_generate(generate)
