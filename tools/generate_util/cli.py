import argparse
import os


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
