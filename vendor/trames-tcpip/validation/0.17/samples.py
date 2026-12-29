"""Read one complete compare_loaded_links run from stdin and write CSV."""
import csv
import itertools
import sys

FIELDS = (
    "queue family speed peer first_mbps second_mbps sum_mbps jain "
    "delivered missing p50_us p95_us p99_us max_us overflow codel_drop ce"
).split()


def decode(lines):
    pending = set(itertools.product(
        ("Fifo", "FairDrop", "FairEcn"), ("4", "6"), ("8", "32"), ("Cubic", "Bbr")
    ))
    rows = []
    for line in lines:
        # libtest can put the name of the test before its first result.
        _, marker, body = line.partition("queue=")
        if not marker:
            continue
        row = dict(field.split("=", 1) for field in (marker + body).split())
        key = tuple(row[k] for k in FIELDS[:4])
        if key not in pending or set(row) != set(FIELDS):
            raise ValueError(f"Unexpected or duplicate sample {key}")
        if int(row["delivered"]) + int(row["missing"]) != 300:
            raise ValueError(f"Incomplete probe count for {key}")
        pending.remove(key)
        rows.append(row)
    if pending:
        raise ValueError(f"Missing samples {sorted(pending)}")
    return rows


if __name__ == "__main__":
    data = decode(sys.stdin)
    writer = csv.DictWriter(sys.stdout, FIELDS, lineterminator="\n")
    writer.writeheader()
    writer.writerows(data)
