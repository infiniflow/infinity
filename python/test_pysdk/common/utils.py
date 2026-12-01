#! /usr/bin/env python3
import csv
import os
import subprocess
import time
from shutil import copyfile

import numpy as np

from common import common_values

current_path = os.getcwd()
data_dir = current_path + common_values.TEST_DATA_DIR
copy_dir = common_values.TEST_TMP_DIR


# read fvecs file
def read_fvecs_file(filename):
    file_int32 = np.fromfile(filename, dtype="int32")
    d = file_int32[0]
    ivecs = file_int32.reshape(-1, d + 1)[:, 1:].copy()
    fvecs = ivecs.view("float32")
    return fvecs


def start_infinity_service_in_subporcess():
    shell = os.getcwd() + "/build/src/infinity"
    with open("./tmp.txt", "w") as f:
        infinity = subprocess.Popen(shell, stdout=f)
    time.sleep(1)
    return infinity


def copy_data(file_name):
    """Copies a fixture from the data tree into `TEST_TMP_DIR`.

    Skipped when the two are the same file. `/var/infinity/test_data` is a
    deploy-time copy of `test/data` in CI and a bind of it in the isolated test
    harness, so the source and the destination are frequently one inode;
    `copyfile` raises `SameFileError` for that, and it turned every export and
    import case into a failure on such a host while the engine was fine.
    """
    data_dir = os.getcwd() + common_values.TEST_DATA_DIR
    for dirpath, dirnames, filenames in os.walk(data_dir):
        for filename in filenames:
            if filename == file_name:
                src_path = os.path.join(dirpath, filename)
                dest_path = os.path.join(common_values.TEST_TMP_DIR, filename)
                if os.path.exists(dest_path) and os.path.samefile(src_path, dest_path):
                    continue
                copyfile(src_path, dest_path)


def generate_big_int_csv(num, filename):
    with open(os.getcwd() + common_values.TEST_DATA_DIR + "csv/" + filename, "w") as f:
        f.writelines(str(i) + "," + str(i) + "\n" for i in range(num))
    f.close()


def generate_big_rows_csv(num, filename):
    with open(os.getcwd() + common_values.TEST_DATA_DIR + "csv/" + filename, "w") as f:
        f.writelines(str(i) + ",asdasdlk中fjio@!#!@asd #$%$23\n" for i in range(num))
    f.close()


def generate_big_columns_csv(num, filename):
    with open(os.getcwd() + common_values.TEST_DATA_DIR + "csv/" + filename, "w") as f:
        data = "".join(str(i) + "," for i in range(num - 1))
        data += str(num - 1)
        f.write(data)
    f.close()


def generate_fvecs(num, dim, filename):
    with open(
        os.getcwd() + common_values.TEST_DATA_DIR + "fvecs/" + filename, "wb"
    ) as fvecs_file:
        for _ in range(num):
            fvecs_file.write((dim).to_bytes(4, byteorder="little"))
            fvec = np.random.random(dim).astype(np.float32)
            fvec.tofile(fvecs_file)
    fvecs_file.close()


def generate_commas_enwiki(in_filename, out_filename, is_embedding):
    with (
        open(
            os.getcwd() + common_values.TEST_DATA_DIR + "csv/" + in_filename, "r"
        ) as infile,
        open(
            os.getcwd() + common_values.TEST_DATA_DIR + "csv/" + out_filename, "w"
        ) as outfile,
    ):
        reader = csv.reader(infile, delimiter="\t")
        writer = csv.writer(outfile, delimiter=",")

        if is_embedding:
            i = 0
            for row in reader:
                suffix = [i, f"[{i},{i},{i},{i}]"]
                writer.writerow(row + suffix)
                i += 1
        else:
            for row in reader:
                writer.writerow(row)
