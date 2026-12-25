#! /usr/bin/env python3
import os
import sys
import time

from run_util import parse_pytest_args, run_pytest_case


def python_sdk_test(python_test_dir: str, pytest_mark: str, test_case: str = ""):
    run_pytest_case(
        python_test_dir,
        pytest_mark,
        test_case,
        test_case_first=True,
    )


if __name__ == "__main__":
    print("Note: this script must be run under root directory of the project.")
    args = parse_pytest_args("Python SDK Test For Infinity", "not complex and not slow")
    current_path = os.getcwd()
    python_test_dir = current_path + "/python"
    if args.test_case:
        test_case = f"{python_test_dir}/test_pysdk/{args.test_case}"
    else:
        test_case = f"{python_test_dir}/test_pysdk"
    print("Start Python SDK testing...")
    start = time.time()
    try:
        python_sdk_test(python_test_dir, args.pytest_mark, test_case)
    except Exception as e:
        print(e)
        sys.exit(-1)
    end = time.time()
    print("Test finished.")
    print(f"Time cost: {end - start}s")
