import argparse
import itertools
import os
import subprocess
import sys
import threading
import time
from shutil import copyfile

from generate_aggregate import generate as generate5
from generate_big import generate as generate1
from generate_big_point_query_test_fastroughfilter import generate as generate12
from generate_big_sparse import generate as generate15
from generate_bvecs import generate as generate17
from generate_compact import generate as generate8
from generate_csr import generate as generate16
from generate_embedding_parquet import generate as generate22
from generate_emvb_test_data import generate as generate18
from generate_fvecs import generate as generate2
from generate_groupby1 import generate as generate29
from generate_hnsw_with_delete import generate as generate9
from generate_index_scan import generate as generate10
from generate_large_import import generate as generate31
from generate_limit import generate as generate4
from generate_many_import import generate as generate11
from generate_many_import_drop import generate as generate13
from generate_mem_hnsw import generate as generate14
from generate_multivector_knn_scan import generate as generate28
from generate_multivector_parquet import generate as generate27
from generate_sort import generate as generate3
from generate_sparse_parquet import generate as generate21
from generate_tensor_array_parquet import generate as generate26
from generate_tensor_parquet import generate as generate25
from generate_test_parquet import generate as generate20
from generate_test_parquet import generate as generate24
from generate_top import generate as generate6
from generate_top_varchar import generate as generate7
from generate_unnest import generate as generate30
from generate_varchar_parquet import generate as generate23


class SpinnerThread(threading.Thread):
    def __init__(self):
        super().__init__()
        self.stop = False

    def run(self):
        spinner = itertools.cycle(["-", "/", "|", "\\"])
        while not self.stop:
            print(next(spinner), end="\r")
            time.sleep(0.1)

    def stop_spinner(self):
        self.stop = True


def process_test(
    sqllogictest_bin: str,
    slt_dir: str,
    data_dir: str,
    copy_dir: str,
    test_file_name: str = None,
    loop: int = 1,
):
    print(f"sqlllogictest-bin path is {sqllogictest_bin}")
    print(f"slt_dir path is {slt_dir}")
    print(f"data_dir path is {data_dir}")

    test_cnt = 0
    skipped_files = {
        # Rust-engine column patch feature: `SET CONFIG patch_update` is not
        # implemented by the C++ engine, which reuses this suite. The Rust
        # engine runs it through Gate A's `cli conformance` step.
        "update_patches.slt": "Rust-only column patch feature",
    }
    for i in range(loop):
        print(f"Start running test loop: {i + 1}")
        for dirpath, dirnames, filenames in os.walk(slt_dir):
            for filename in filenames:
                file = os.path.join(dirpath, filename)

                filename = os.path.basename(file)
                if filename in skipped_files:
                    continue

                if test_file_name is not None and filename != test_file_name:
                    continue

                print("Start running test file: " + file)
                process = subprocess.run(
                    [sqllogictest_bin, file],
                    stdout=subprocess.PIPE,
                    stderr=subprocess.PIPE,
                )
                output, error = process.stdout, process.stderr
                print(f"Output: {output.decode()}")  # Prints the output.
                if process.returncode != 0:
                    raise Exception(
                        f"An error occurred: {error.decode()}"
                    )  # Prints the error message.
                print("=" * 99)
                test_cnt += 1
        print(f"Finish running test loop: {i + 1}")

    print(f"Finished {test_cnt} tests.")


# Flatten files under data_dir into copy_dir, ignoring symlinks
def copy_all(data_dir, copy_dir):
    if not os.path.exists(copy_dir):
        os.makedirs(copy_dir)
    for dirpath, dirnames, filenames in os.walk(data_dir):
        # Filter out symlink directories so os.walk will not recurse into them
        dirnames[:] = [
            d for d in dirnames if not os.path.islink(os.path.join(dirpath, d))
        ]
        for filename in filenames:
            src_path = os.path.join(dirpath, filename)
            # Skip symbolic links to avoid copying link targets or broken links
            if os.path.islink(src_path):
                continue
            dest_path = os.path.join(copy_dir, filename)
            copyfile(src_path, dest_path)
            print(f"Copied file from {src_path} to {dest_path}")
    print("Finished copying all files.")


# main
def parse_bool_flag(value: str) -> bool:
    """`1`/`true`/`yes`/`on` are true; anything else is false.

    Used for `-jc`: the flag is also written `-jc=1`, which `store_true`
    rejects and `type=bool` misreads (`bool("0")` is true).
    """
    return value.strip().lower() in {"1", "true", "yes", "on"}


if __name__ == "__main__":
    print("Note: this script must be run under root directory of the project.")

    current_path = os.getcwd()

    test_dir = current_path + "/test/sql"
    data_dir = current_path + "/test/data"
    copy_dir = "/var/infinity/test_data"

    parser = argparse.ArgumentParser(description="SQL Logic Test For Infinity")

    parser.add_argument(
        "-g", "--generate", type=bool, default=False, dest="generate_if_exists"
    )
    parser.add_argument(
        "-p",
        "--path",
        help="path of sqllogictest-rs",
        type=str,
        default="sqllogictest",
        dest="path",
    )
    parser.add_argument(
        "-t",
        "--test",
        help="path of test directory",
        type=str,
        default=test_dir,
        dest="test",
    )
    parser.add_argument("--test_case", help="test_case", type=str, default=None)
    parser.add_argument("--loop", type=int, required=False, default=1)
    parser.add_argument("-d", "--data", type=str, default=data_dir, dest="data")
    parser.add_argument("-c", "--copy", type=str, default=copy_dir, dest="copy")
    # The flag means "generate and copy the fixtures, run nothing". It has to
    # accept both spellings the repo uses: the bare `-jc` and the historical
    # `-jc=1` / `-jc=0`, which eight CI steps still pass. `nargs="?"` with a
    # small value parser gives that; `action="store_true"` alone rejects
    # `-jc=1` with argparse exit code 2, which killed every job that warms the
    # fixtures before its suite. `type=bool` was wrong for the opposite
    # reason: every non-empty string, `0` included, was true.
    parser.add_argument(
        "-jc",
        "--just_copy",
        nargs="?",
        const="1",
        default="0",
        type=parse_bool_flag,
        dest="just_copy_all_data",
    )

    args = parser.parse_args()

    print("Generating file...")
    generate1(args.generate_if_exists, args.copy)
    generate2(args.generate_if_exists, args.copy)
    generate3(args.generate_if_exists, args.copy)
    generate4(args.generate_if_exists, args.copy)
    generate5(args.generate_if_exists, args.copy)
    generate6(args.generate_if_exists, args.copy)
    generate7(args.generate_if_exists, args.copy)
    generate8(args.generate_if_exists, args.copy)
    generate9(args.generate_if_exists, args.copy)
    generate10(args.generate_if_exists, args.copy)
    generate11(args.generate_if_exists, args.copy)
    generate12(args.generate_if_exists, args.copy)
    generate13(args.generate_if_exists, args.copy)
    generate14(args.generate_if_exists, args.copy)
    generate15(args.generate_if_exists, args.copy)
    generate16(args.generate_if_exists, args.copy)
    generate17(args.generate_if_exists, args.copy)
    generate18(args.generate_if_exists, args.copy)
    # generate19(args.generate_if_exists, args.copy)
    # generate_wiki_embedding.generate()
    generate20(args.generate_if_exists, args.copy)
    generate21(args.generate_if_exists, args.copy)
    generate22(args.generate_if_exists, args.copy)
    generate23(args.generate_if_exists, args.copy)
    generate24(args.generate_if_exists, args.copy)
    generate25(args.generate_if_exists, args.copy)
    generate26(args.generate_if_exists, args.copy)
    generate27(args.generate_if_exists, args.copy)
    generate28(args.generate_if_exists, args.copy)
    generate29(args.generate_if_exists, args.copy)
    generate30(args.generate_if_exists, args.copy)
    generate31(args.generate_if_exists, args.copy)

    print("Generate file finished.")

    # remove all file in tmp directory and create an empty tmp
    if os.path.exists("/var/infinity/test_data/tmp"):
        os.system("rm -rf /var/infinity/test_data/tmp")
    os.makedirs("/var/infinity/test_data/tmp")

    print("Start copying data...")
    if args.just_copy_all_data:
        copy_all(args.data, args.copy)
    else:
        copy_all(args.data, args.copy)
        print("Start testing...")
        start = time.time()
        try:
            process_test(
                args.path, args.test, args.data, args.copy, args.test_case, args.loop
            )
        except Exception as e:
            print(e)
            sys.exit(-1)
        end = time.time()
        print("Test finished.")
        print(f"Time cost: {end - start}s")
