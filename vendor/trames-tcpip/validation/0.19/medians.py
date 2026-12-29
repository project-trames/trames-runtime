"""Check the alternating 10k connection samples and print each column's median."""
from pathlib import Path
from statistics import median
import sys


COLUMNS = ("setup_us", "lookup_ns", "message_ns", "rss_delta_kib", "remove_us", "tcp", "slot")


def read_samples(path):
    lines = path.read_text(encoding="ascii").splitlines()
    if len(lines) != 7 * 2 * 2 * 3:
        raise ValueError("expected seven pairs of samples for each admission mode")
    rows = {}
    lines = iter(lines)
    for number in range(1, 8):
        order = ("reference", "stack") if number % 2 else ("stack", "reference")
        for mode, queued in (("forward", "false"), ("listen", "true")):
            for version in order:
                record = " ".join(next(lines) for _ in range(3))
                fields = dict(field.split("=", 1) for field in record.split())
                expected = dict(version=version, run=str(number), pairs="10000", queued=queued,
                                active="64", rounds="256", removed="20000", stale_handle_rejected="true")
                if any(fields[key] != value for key, value in expected.items()):
                    raise ValueError(f"unexpected sample {number} for {mode} {version}")
                rows.setdefault((mode, version), []).append([int(fields[k]) for k in COLUMNS])
    return rows


if __name__ == "__main__":
    source = Path(sys.argv[1]) if len(sys.argv) > 1 else Path(__file__).with_name("samples.txt")
    print("mode version", *COLUMNS)
    for key, results in read_samples(source).items():
        print(*key, *map(median, zip(*results)))
