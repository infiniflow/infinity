"""Shared runner for the pytest wrapper scripts under tools/."""

import subprocess
import sys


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
