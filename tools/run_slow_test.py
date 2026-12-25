#! /usr/bin/env python3
import os
import sys
import time

from run_util import parse_pytest_args, run_pytest_case


def python_sdk_test(python_test_dir: str, pytest_mark: str):
    run_pytest_case(python_test_dir, pytest_mark)


if __name__ == "__main__":
    print("Note: this script must be run under root directory of the project.")
    current_path = os.getcwd()
    args = parse_pytest_args(
        "Python SDK Test For Infinity", "skipif", with_test_case=False
    )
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
