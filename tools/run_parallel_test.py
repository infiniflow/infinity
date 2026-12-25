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
        "-W",
        "error",
        "--tb=short",
        "-x",
        "-m",
        pytest_mark,
        test_case,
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
        test_case = f"{python_test_dir}/parallel_test/{args.test_case}"
    else:
        test_case = f"{python_test_dir}/parallel_test"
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
