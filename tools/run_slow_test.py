#! /usr/bin/env python3
import argparse
import os
import sys
import time

from run_util import run_pytest

python_executable = sys.executable


def python_sdk_test(python_test_dir: str, pytest_mark: str):
    print(f"python test path is {python_test_dir}")
    print(f"start pysdk test with {pytest_mark}")
    args = [
        sys.executable,
        "-m",
        "pytest",
        "--tb=short",
        "-x",
        "-m",
        pytest_mark,
        f"{python_test_dir}",
    ]
    run_pytest(args)


if __name__ == "__main__":
    print("Note: this script must be run under root directory of the project.")
    current_path = os.getcwd()
    python_test_dir = current_path + "/python/"
    parser = argparse.ArgumentParser(description="Python SDK Test For Infinity")
    parser.add_argument(
        "-m",
        "--pytest_mark",
        type=str,
        default="skipif",
        dest="pytest_mark",
    )
    args = parser.parse_args()

    print("Start Python SDK testing...")
    start = time.time()
    try:
        python_sdk_test(current_path + "/python/test", args.pytest_mark)
        python_sdk_test(current_path + "/python/test_http_api", args.pytest_mark)
    except Exception as e:
        print(e)
        sys.exit(-1)
    end = time.time()
    print("Test finished.")
    print(f"Time cost: {end - start}s")
