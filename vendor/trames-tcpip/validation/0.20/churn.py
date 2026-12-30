#!/usr/bin/env python3
"""Validate every connection_scale soak checkpoint before emitting CSV."""
import argparse
import csv
from pathlib import Path
import re
import sys

LINE = re.compile(r"(done )?elapsed_s=(\d+) waves=(\d+) short=(\d+) "
                  r"protocol_ms=(\d+)( streams=0)? slots=(\d+)")
FIELDS = ("elapsed_s", "waves", "short", "protocol_ms", "slots")


def check(log, pairs, seconds):
    # Two persistent streams take one four-tick batch to establish. Each
    # wave has an open phase, a bidirectional exchange and one FIN drain.
    # The final drain retires the two persistent streams.
    def phase(n):
        return 4 * ((n + 127) // 128)

    wave_ms = phase(pairs) + phase(pairs + 2) + 60_006
    rows = []
    done = False
    for line in log.splitlines():
        m = LINE.fullmatch(line)
        if done or not m or bool(m[1]) != bool(m[6]):
            raise ValueError(f"unexpected record {line!r}")
        done = bool(m[1])
        t, waves, short, ms, slots = map(int, m.group(2, 3, 4, 5, 7))
        if (not waves or short != waves * pairs
                or ms != phase(2) + wave_ms * waves + 60_006 * done):
            raise ValueError(f"inconsistent wave counters {line}")
        if done:
            if slots or not rows or t < seconds:
                raise ValueError(f"incomplete run {line}")
        elif (slots != 2 if waves % 32 == 1 else slots < pairs + 2):
            raise ValueError(f"unexpected slot count {line}")
        if rows:
            last_t, last_wave = rows[-1][:2]
            if t < last_t or waves < last_wave or (not done and waves == last_wave):
                raise ValueError(f"non-monotonic progress {line}")
        elif waves != 1:
            raise ValueError("missing first wave")
        rows.append((t, waves, short, ms, slots))
    if not done:
        raise ValueError("missing final drain")
    return rows


if __name__ == "__main__":
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("log", type=Path)
    p.add_argument("--pairs", type=int, required=True)
    p.add_argument("--seconds", type=int, required=True)
    p.add_argument("--interval", type=int, default=0, help="minimum spacing of retained rows in seconds")
    args = p.parse_args()
    if not (128 <= args.pairs <= 100_000 and 1 <= args.seconds <= 86_400 and args.interval >= 0):
        p.error("invalid population, duration or interval")
    samples = check(args.log.read_text(), args.pairs, args.seconds)
    writer = csv.writer(sys.stdout, lineterminator="\n")
    writer.writerow(FIELDS)
    next_t = 0
    for row in samples:
        if row[0] >= next_t or row[-1] == 0:
            writer.writerow(row)
            next_t = row[0] + args.interval
