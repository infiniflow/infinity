#! /usr/bin/env python3
import argparse
import os
import sys
import time

from run_util import run_pytest

python_executable = sys.executable


def python_sdk_test(python_test_dir: str, pytest_mark: str, test_case: str = ""):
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
        test_case,
        "--http",
    ]
    run_pytest(
        args,
        finish_message="http api test finished.",
        error_message="An error occurred, pytest exit code: {code}",
    )


if __name__ == "__main__":
    # Resolve the test tree from this file so the script works from any cwd.
    # Passing a non-existent path makes pytest skip the conftest.py that
    # registers --http, which then fails with "unrecognized arguments: --http".
    project_root = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
    python_test_dir = os.path.join(project_root, "python")
    parser = argparse.ArgumentParser(description="Http API Test For Infinity")
    parser.add_argument(
        "-m",
        "--pytest_mark",
        type=str,
        default="not complex and not slow",
        dest="pytest_mark",
    )
    parser.add_argument(
        "--test_case",
        type=str,
        required=False,
    )
    args = parser.parse_args()

    test_case = ""
    if args.test_case:
        test_case = f"{python_test_dir}/test_pysdk/{args.test_case}"
    else:
        test_case = f"{python_test_dir}/test_pysdk"
    if not os.path.exists(test_case):
        print(f"Test case path not found: {test_case}")
        sys.exit(-1)
    print("Start Http API testing...")
    start = time.time()
    try:
        python_sdk_test(python_test_dir, args.pytest_mark, test_case)
    except Exception as e:
        print(e)
        sys.exit(-1)
    end = time.time()
    print("Test finished.")
    print(f"Time cost: {end - start}s")
