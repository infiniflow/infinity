# Copyright(C) 2023 InfiniFlow, Inc. All rights reserved.
#
# Licensed under the Apache License, Version 2.0 (the "License");
# you may not use this file except in compliance with the License.
# You may obtain a copy of the License at
#
#      https://www.apache.org/licenses/LICENSE-2.0
#
# Unless required by applicable law or agreed to in writing, software
# distributed under the License is distributed on an "AS IS" BASIS,
# WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
# See the License for the specific language governing permissions and
# limitations under the License.

import os
import subprocess
import sys

# This file lives in `python/`, so the suites are addressed relative to it.
# `os.system("cd ...")` only changes the shell it spawns, and the paths the
# script used (`python/test`, `test_http_api`) do not exist from the repo
# root: the script ran nothing and exited 0.
PYTHON_DIR = os.path.dirname(os.path.abspath(__file__))


def _run(relative_path: str, test_file: str, extra_args: tuple[str, ...] = ()) -> int:
    cwd = os.path.join(PYTHON_DIR, relative_path)
    mark = "not complex and not slow"
    args = [sys.executable, "-m", "pytest", "-m", mark, test_file, *extra_args]
    shown = " ".join(f"'{a}'" if " " in a else a for a in args[1:])
    print(f"$ cd {cwd} && {shown}")
    return subprocess.call(args, cwd=cwd)


def run_sdk() -> int:
    return _run("test_pysdk", "test_database.py")


def run_http() -> int:
    # The HTTP transport is exercised by the same `test_pysdk` cases with
    # `--http`; there is no separate `test_http_api` directory. Without the
    # flag the lane re-ran the Thrift path, so an HTTP-only regression stayed
    # green.
    return _run("test_pysdk", "test_update.py", ("--http",))


if __name__ == "__main__":
    exit_codes = [run_sdk(), run_http()]
    sys.exit(0 if all(code == 0 for code in exit_codes) else 1)
