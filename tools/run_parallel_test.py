import os

from run_util import parse_pytest_args, run_cli, run_pytest_case


def python_sdk_test(python_test_dir: str, pytest_mark: str, test_case: str = ""):
    run_pytest_case(
        python_test_dir,
        pytest_mark,
        test_case,
        flags_before=("-W", "error"),
    )


if __name__ == "__main__":
    print("Note: this script must be run under root directory of the project.")
    current_path = os.getcwd()
    python_test_dir = current_path + "/python/"
    args = parse_pytest_args("Python SDK Test For Infinity", "not complex and not slow")
    if args.test_case:
        test_case = f"{python_test_dir}/parallel_test/{args.test_case}"
    else:
        test_case = f"{python_test_dir}/parallel_test"
    run_cli(
        "Start Python SDK testing...",
        lambda: python_sdk_test(python_test_dir, args.pytest_mark, test_case),
    )
