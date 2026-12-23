# SPDX-License-Identifier: GPL-3.0-or-later
"""Rebuild the R2az five-pair report from the three formal measurement tables."""

import csv
from pathlib import Path
from statistics import median

ROOT = Path(__file__).resolve().parent
PAGES = ("png", "bili", "batch", "wheel")
FIELDS = "os page metric n guest hosted guest_min guest_max hosted_min hosted_max guest_higher guest_lower paired_change_pct".split()


def formal(table):
    with (ROOT / f"firefox-{table}.csv").open() as source:
        for row in csv.DictReader(source):
            if row["mode"] == "fx":
                assert row["build"] == "R2az"
                yield row


def measurements():
    records = {}
    for row in formal("perf"):
        key = row["boot"], row["page"]
        assert key not in records and row["valid"] == "1"
        assert row["browser_exit_s"] and row["kernel"].startswith(row["boot"][0])
        assert PAGES[int(row["order"]) - 1] == row["page"]
        if row["page"] == "bili":
            # Subtract timestamps within the same run, before pairing.
            for name in ("session_ready", "navigated"):
                row[name + "_to_cards_s"] = round(
                    float(row["homepage_cards_s"]) - float(row[name + "_s"]), 3
                )
        records[key] = row
    assert len(records) == 80
    for row in formal("scroll"):
        record = records[row["boot"], row["page"]]
        prefix = f"lap{row['lap']}_"
        assert row["lap"] in ("1", "2") and prefix + "acks" not in record
        for k, v in row.items():
            if k not in record and k != "lap":
                record[prefix + k] = v
    wheel = list(formal("wheel"))
    for (boot, page), record in records.items():
        if page in ("png", "bili"):
            assert record["lap1_acks"] and record["lap2_acks"]
        if page != "wheel":
            continue
        events = [r for r in wheel if r["boot"] == boot]
        assert sorted(int(r["index"]) for r in events) == list(range(10))
        for field in ("marker_ack", "dom", "raf", "marker_submit"):
            times = [int(e[field + "_us"]) / 1000 for e in events if e[field + "_us"]]
            record[field + "_matched"] = len(times)
            if times:
                record[field + "_ms"] = median(times)
                record[field + "_max"] = max(times)
    return records


def summarize(records):
    metadata = set("os build run mode boot kernel page valid order start_us fixture storage_ioerr".split())
    for system, start in (("Alpine", 111), ("Debian", 121)):
        for page in PAGES:
            pairs = [(records[f"g{i}", page], records[f"h{i}", page]) for i in range(start, start + 5)]
            for i, (g, h) in enumerate(pairs):
                assert g["os"] == h["os"] == system and g["fixture"] == h["fixture"]
                assert (int(g["start_us"]) < int(h["start_us"])) == (i % 2 == 0)
            for key in pairs[0][0]:
                if key in metadata or any(r.get(key, "") == "" for pair in pairs for r in pair):
                    continue
                values = [(float(g[key]), float(h[key])) for g, h in pairs]
                guest, hosted = zip(*values)
                change = ""
                if min(hosted) > 0:
                    change = round(median(100 * (g / h - 1) for g, h in values), 2)
                yield (system, page, key, len(values), median(guest), median(hosted),
                       min(guest), max(guest), min(hosted), max(hosted),
                       sum(g > h for g, h in values), sum(g < h for g, h in values), change)


if __name__ == "__main__":
    result = list(summarize(measurements()))
    with (ROOT / "firefox-pairs.csv").open("w") as output:
        report = csv.writer(output, lineterminator="\n")
        report.writerow(FIELDS)
        report.writerows(result)
