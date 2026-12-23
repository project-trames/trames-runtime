# SPDX-License-Identifier: GPL-3.0-or-later
"""Alternate two unmodified memory-hot-bench builds, checking the actual work."""
import argparse
import csv
from decimal import Decimal
from pathlib import Path
import subprocess


MODES = ("guarded", "exclusive", "readonly")


def measure(binary, n):
    output = subprocess.check_output([binary, "b2", str(n)], text=True, timeout=30)
    results = {}
    for line in output.splitlines():
        if not line.startswith("B2 "):
            continue
        row = dict(field.split("=", 1) for field in line.split()[1:])
        mode = row["mode"]
        if mode in results or mode not in MODES:
            raise ValueError(line)
        ops = n if mode == "readonly" else 2 * n
        # The eight independent counters start at 42, including a partial lap.
        laps, tail = divmod(n, 8)
        expected = n * 42
        if mode != "readonly":
            expected += 4 * laps * (laps - 1) + tail * laps
        checksum = expected % (1 << 64)
        ns = int(Decimal(row["seconds"]) * 10**9)
        if (ns <= 0 or int(row["iterations"]) != n or int(row["operations"]) != ops
                or int(row["checksum"]) != checksum or row["forced_cpu_alias"] != "0"
                or int(row["private_qualification"]) != MODES.index(mode)):
            raise ValueError(line)
        results[mode] = (ns, ops, checksum, row["original_cpu_alias"])
    if tuple(results) != MODES:
        raise ValueError(output)
    return results


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for key in ("before", "after", "csv"):
        parser.add_argument("--" + key, required=True, type=Path)
    parser.add_argument("--pairs", type=int, default=60)
    parser.add_argument("--iterations", type=int, default=1_200_000)
    args = parser.parse_args()
    if min(args.pairs, args.iterations) < 1:
        parser.error("expected positive counts")
    binaries = (args.before.resolve(), args.after.resolve())
    with args.csv.open("x", newline="") as output:
        writer = csv.writer(output, lineterminator="\n")
        writer.writerow(["case", "pair", "first", "before_ns", "after_ns", "ops", "checksum"])
        for i in range(args.pairs):
            order = (i % 2, 1 - i % 2)
            pair = {j: measure(binaries[j], args.iterations) for j in order}
            for mode in MODES:
                before, after = pair[0][mode], pair[1][mode]
                if before[1:] != after[1:]:
                    raise ValueError((mode, before, after))
                writer.writerow([mode, i + 1, ("before", "after")[order[0]],
                                 before[0], after[0], *after[1:3]])
            output.flush()


if __name__ == "__main__":
    main()
