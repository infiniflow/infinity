#! /usr/bin/env python3
import os

from run_util import parse_pytest_args, run_cli, run_pytest_case


def python_sdk_test(python_test_dir: str, pytest_mark: str):
    run_pytest_case(python_test_dir, pytest_mark)


if __name__ == "__main__":
    print("Note: this script must be run under root directory of the project.")
    current_path = os.getcwd()
    args = parse_pytest_args(
        "Python SDK Test For Infinity", "skipif", with_test_case=False
    )

    def run():
        python_sdk_test(current_path + "/python/test", args.pytest_mark)
        python_sdk_test(current_path + "/python/test_http_api", args.pytest_mark)

    run_cli("Start Python SDK testing...", run)
