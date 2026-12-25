"""Shared setup for the multi-import compact/cleanup CSV fixtures."""

import os
import random


def prepare_import_case(
    generate_if_exists: bool,
    table_name: str,
    slt_dir: str,
    row_n: int,
):
    csv_dir = "./test/data/csv"
    csv_name = f"/{table_name}.csv"
    slt_name = f"/{table_name}.slt"
    csv_path = csv_dir + csv_name
    slt_path = slt_dir + slt_name
    os.makedirs(csv_dir, exist_ok=True)
    os.makedirs(slt_dir, exist_ok=True)
    if os.path.exists(csv_path) and os.path.exists(slt_path) and not generate_if_exists:
        print(
            f"File {slt_path} and {csv_path} already existed exists. Skip Generating."
        )
        return None, None, None
    p = 1000
    max_v = row_n // p
    with open(csv_path, "w") as csv_file:
        for _ in range(p):
            x = [i for i in range(max_v)]
            random.shuffle(x)
            csv_file.writelines(f"{x1}\n" for x1 in x)
    return csv_name, csv_path, slt_path
