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
        args_after_test_case=("--http",),
        finish_message="http api test finished.",
        error_message="An error occurred, pytest exit code: {code}",
    )


if __name__ == "__main__":
    project_root = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
    python_test_dir = os.path.join(project_root, "python")
    args = parse_pytest_args("Http API Test For Infinity", "not complex and not slow")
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
