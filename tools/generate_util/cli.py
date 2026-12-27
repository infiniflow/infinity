import argparse
import os
from contextlib import contextmanager


def run_generate(generate):
    """Parse the common generator flags and run `generate`."""
    parser = argparse.ArgumentParser(description="Generate test data")
    parser.add_argument(
        "-g",
        "--generate",
        type=bool,
        default=False,
        dest="generate_if_exists",
    )
    parser.add_argument(
        "-c",
        "--copy",
        type=str,
        default="/var/infinity/test_data",
        dest="copy_dir",
    )
    args = parser.parse_args()
    generate(args.generate_if_exists, args.copy_dir)


def skip_if_exists(first_path, second_path, generate_if_exists):
    """Print the generator's standard skip message and return True when both outputs exist."""
    if (
        os.path.exists(first_path)
        and os.path.exists(second_path)
        and not generate_if_exists
    ):
        print(
            f"File {second_path} and {first_path} already existed exists. Skip Generating."
        )
        return True
    return False


def prepare_dirs_and_skip(
    first_dir, second_dir, first_path, second_path, generate_if_exists
):
    """Create both output directories and apply the shared skip-if-exists rule."""
    os.makedirs(first_dir, exist_ok=True)
    os.makedirs(second_dir, exist_ok=True)
    return skip_if_exists(first_path, second_path, generate_if_exists)


def prepare_named_case(
    csv_dir: str,
    slt_dir: str,
    csv_name: str,
    slt_name: str,
    generate_if_exists: bool,
):
    """Prepare both fixture paths, or `None` when the outputs already exist."""
    csv_path = csv_dir + csv_name
    slt_path = slt_dir + slt_name
    if prepare_dirs_and_skip(csv_dir, slt_dir, csv_path, slt_path, generate_if_exists):
        return None
    return csv_path, slt_path


@contextmanager
def open_named_case(
    csv_dir: str,
    slt_dir: str,
    csv_name: str,
    slt_name: str,
    generate_if_exists: bool,
    copy_dir: str,
):
    """Open both fixture outputs, or yield `None` when they already exist."""
    paths = prepare_named_case(csv_dir, slt_dir, csv_name, slt_name, generate_if_exists)
    if paths is None:
        yield None
        return
    csv_path, slt_path = paths
    with open(csv_path, "w") as csv_file, open(slt_path, "w") as slt_file:
        yield csv_file, slt_file, copy_dir + csv_name
