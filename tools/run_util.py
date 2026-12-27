"""Shared runner for the pytest wrapper scripts under tools."""

import argparse
import subprocess
import sys
import time


def run_pytest(args, *, finish_message="pysdk test finished.", error_message=None):
    quoted_args = ['"' + arg + '"' if " " in arg else arg for arg in args]
    print(" ".join(quoted_args))
    process = subprocess.Popen(
        args,
        stdout=sys.stdout,
        stderr=sys.stderr,
        universal_newlines=True,
    )
    process.wait()
    if process.returncode != 0:
        if error_message is None:
            raise Exception(f"An error occurred: {process.stderr}")
        raise Exception(error_message.format(code=process.returncode))
    print(finish_message)


def run_pytest_case(
    python_test_dir,
    pytest_mark,
    test_case="",
    *,
    flags_before=(),
    args_after_test_case=(),
    test_case_first=False,
    finish_message="pysdk test finished.",
    error_message=None,
):
    print(f"python test path is {python_test_dir}")
    print(f"start pysdk test with {pytest_mark}")
    args = [sys.executable, "-m", "pytest", *flags_before, "--tb=short"]
    if test_case_first:
        args += [test_case, "-x", "-m", pytest_mark]
    else:
        args += ["-x", "-m", pytest_mark]
        args.append(test_case if test_case else str(python_test_dir))
    args += list(args_after_test_case)
    run_pytest(
        args,
        finish_message=finish_message,
        error_message=error_message,
    )


def parse_pytest_args(description, default_mark, *, with_test_case=True):
    parser = argparse.ArgumentParser(description=description)
    parser.add_argument(
        "-m",
        "--pytest_mark",
        type=str,
        default=default_mark,
        dest="pytest_mark",
    )
    if with_test_case:
        parser.add_argument("--test_case", type=str, required=False)
    return parser.parse_args()


def run_cli(start_message, action):
    print(start_message)
    start = time.time()
    try:
        action()
    except Exception as e:
        print(e)
        sys.exit(-1)
    print("Test finished.")
    print(f"Time cost: {time.time() - start}s")
