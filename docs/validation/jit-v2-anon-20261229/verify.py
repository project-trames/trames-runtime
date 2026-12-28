#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Check the saved AArch64 JIT measurements offline. No APK, guest or network required."""
from collections import defaultdict
import csv
import hashlib
from itertools import groupby
import json
from pathlib import Path
import re
from statistics import median

if not __debug__:
    raise SystemExit("Run without -O so that the checks are enabled.")

root = Path(__file__).resolve().parent
report = root.with_suffix(".md").read_text()
data = json.loads((root / "measurements.json").read_text())
diagnostics = json.loads((root / "diagnostics.json").read_text())
boots = json.loads((root / "boot.json").read_text())
runs = data["runs"]
names = data["order"][1:]
assert len(set(names)) == len(names) == 16
assert names[3] == "PDF Renderer" and names[13] == "Photo Filter"
assert data["gzip_output_sha256"] == {
    "919304": "cd0171216d1797c63d08de4b2890b9a8a26ed8f57175c8ecf31d74cab22dfca1",
    "3677216": "c75e9c8d27eff840f5a063e8b3b08af917c3053e0242e2317c9377c8afd3e004",
}
assert data["fixture_sha256"] == {
    "fixture": "c3fafa633250d3eed9ea0d4c549006052bb5e8337ec28af0f82a97b75022bfa0",
    "gzip": "4aedda8e3e57a7eb445ec17fce5fddb26ca3b3df6edb43e749233e4fb9b21994",
}
for revision in data["revisions"].values():
    assert re.fullmatch("[0-9a-f]{40}", revision)
    assert revision[:8] in report


def digest(value):
    return re.fullmatch("[a-f0-9]{64}", value)


assert boots["seed"]["files"] == 7560
assert boots["seed"]["sha"] == "b6669ff9434f3054209e9109a29979d441e1268ef5e41686ac83820f6b43b72f"
assert digest(boots["seed"]["manifest"])
boot = {row["label"]: row for row in boots["linux"]}
assert len(boot) == len(boots["linux"])
for label, row in boot.items():
    assert digest(row["probe_sha256"])
    assert row["min_linux_available_kib"] > 790000
    assert 0 < row["server_seconds"] < row["ready_seconds"] < row["cancel_seconds"]
    events = row["events"]
    assert events == sorted(events)
    for ms, what, a, b, *more in events:
        assert 0 < ms < 1000 * row["cancel_seconds"]
        if what == "tap":
            assert not more and (a, b) in ((380, 694), (512, 742))
        else:
            assert len(more) == 1 and digest(more[0])
            assert 0 <= a <= 1 and 0 <= b <= 1
            assert b > .92 if what == "calendar" else a > .91
            assert f"{ms / 1000:.3f}" in report
    if "limits" in row:
        assert row["probe_sha256"] == boot["disabled"]["probe_sha256"]
        assert "90" in row["snapshots"]
        for counters in row["snapshots"].values():
            assert len(counters) == 44 and min(counters) >= 0
            assert counters[38] >= counters[37] >= counters[36]
            assert counters[42] >= counters[41] > 0
    if "import_policy" in row:
        assert row["probe_sha256"] == boot["ext0"]["probe_sha256"]
        assert row["import_policy"] == int(label[-1])
        for counters in row["snapshots"].values():
            assert len(counters) == 58 and min(counters) >= 0
            assert counters[38] >= counters[37] >= counters[36]
        t = row["snapshots"]["90"]
        assert t[49] > 0 and t[53] == (0 if row["import_policy"] else t[49])
        assert f"{t[49]:,} | {t[53]:,}" in report
    print("boot", label, row["ready_seconds"], [e[:2] for e in events], row["focus"])
for label in ("base", "base-2", "base-3", "disabled", "4096+4096", "4096+0",
              "warm", "warm-2", "warm-3", "reader", "ext0", "ext1", "pilot",
              "final", "final-2", "final-3"):
    row = boot[label]
    assert row["boot_watch"] and row["focus"] == [True, True]
    assert [e[1] for e in row["events"]] == ["home", "tap", "calendar", "tap", "back"]
    assert row["events"][1][2:] == [380, 694] and row["events"][3][2:] == [512, 742]
    assert not any(row["matches"][k] for k in ("anr", "crash", "fatal", "fork"))
for revision in ("base", "warm", "final"):
    samples = [boot[revision + suffix] for suffix in ("", "-2", "-3")]
    assert len({item["probe_sha256"] for item in samples}) == 1
    values = []
    for item in samples:
        t = [e[0] for e in item["events"]]
        values.append([t[0], t[2], t[4], t[2] - t[1], t[4] - t[3],
                       item["peak_vmas"], item["peak_pss_kib"]])
    for sample in values + [list(map(median, zip(*values)))]:
        formatted = [f"{n/1000:.3f}" if i < 5 else f"{n:,}" for i, n in enumerate(sample)]
        assert " | ".join(formatted) in report
assert boot["op"]["matches"]["anr"] and not boot["op"]["focus"][1]
assert not boot["hot"]["events"] and boot["hot"]["boot_watch"]
assert not boot["32+32"]["events"] and boot["32+32"]["cancel_seconds"] < 100


pressure = json.loads((root / "pressure.json").read_text())
assert pressure["as_limit_kib"] == 840 * 1024**2 and pressure["timeout_s"] == 85
assert pressure["initial_store_sha256"] == boots["seed"]["sha"]
assert [r["label"] for r in pressure["linux"]] == ["final", "base", "reader"]
for row in pressure["linux"]:
    assert row["probe_sha256"] == boot[row["label"]]["probe_sha256"]
    assert digest(row["boot_sha256"]) and digest(row["memory_sha256"])
    server, ready, resume = [row[k + "_seconds"] for k in ("server", "ready", "resume")]
    assert 0 < server < ready < resume < pressure["timeout_s"] <= row["cancel_seconds"]
    assert row["min_available_kib"] > 790000
    assert 0 < row["peak_pss_kib"] < row["peak_vm_kib"] < pressure["as_limit_kib"]
    assert 0 < row["major"] < row["minor"] and min(row["last_user_ticks"], row["last_system_ticks"]) > 0
    values = [f"{x:.3f}" for x in (server, ready, resume)]
    values.extend([f"{row['peak_vm_kib'] / 1024**2:.1f}", f"{row['peak_vmas']:,}", f"{row['peak_pss_kib']:,}"])
    assert " | ".join(values) in report

phone = json.loads((root / "phone.json").read_text())
assert phone["initial_store_sha256"] == boots["seed"]["sha"]
assert phone["revision"] == data["revisions"]["mirror"]
assert phone["apk_sha256"] == "9343531850ccf50a449604ab737795079e83f9711a318bd29ddcd5b9b9b6e4a7"
assert all(digest(phone[name + "_sha256"]) for name in ("samples", "kernel-end", "boot.log"))
assert phone["signal6_process"] == "traced_probes" and phone["last_frames"] == 6003
shots = phone["captured"]
assert [s[1] for s in shots] == ["startup", "afteranim", "launcher", "calendar", "back"]
assert len({s[4] for s in shots}) == len(shots)
assert all(s[2:4] == [2400, 1080] and digest(s[4]) and str(s[0]) in report for s in shots)
startup, black, home, calendar, back = [s[0] for s in shots]
init = phone["init_seconds"]
assert init["bootanim_start"] < init["boot_action"] < startup < init["bootanim_stop"] < black
assert all(f"{s:.3f}" in report for s in init.values())
previous = phone["previous"]
assert previous["apk_sha256"] in (root.parent / "android-jit-phone-20261228.md").read_text()
assert all(digest(previous[k + "_sha256"]) for k in ("boot.log", "kernel-end"))
intervals = []
for timings in [previous["init_seconds"], init]:
    fields = [timings[k] for k in ("health_check_exit", "bootanim_start", "boot_action", "bootanim_stop")]
    assert fields == sorted(fields)
    intervals.append(fields + [fields[3] - fields[1]])
    assert " | ".join(f"{v:.3f}" for v in intervals[-1]) in report
for column in (0, 1, 4):
    assert f"{intervals[1][column] - intervals[0][column]:.3f}" in report
events = phone["events"]
assert sorted(events, key=lambda e: e[0]) == events
assert not {"fatal", "crash", "anr", "fork_failure", "half"}.intersection(e[1] for e in events)
assert [t for t, event, *_ in events if event == "guest_signal"] == [65]
assert [e[0] for e in events if e[1] in ("system_server", "services")] == [320, 385]
focus = (e[2] for e in events if e[1] == "focus")
assert [name for name, _ in groupby(focus)] == ["fallback", "home", "calendar", "home"]
first, second = [e for e in events if e[1] == "tap"]
assert first[3:] == [1, 380, 694] and second[3:] == [1, 512, 742]
assert all(0 <= e[2] - e[0] * 1000 < 5000 and f"{e[2] / 1000:.3f}" in report for e in (first, second))
assert [496, "resumed", "home"] in events and [666, "resumed", "calendar"] in events
assert [591, "boot_complete"] in events and [591, "focus", "home"] in events
assert [786, "focus", "calendar"] in events and [801, "focus", "home"] in events
assert black < 591 <= home < first[2] / 1000 < 666 < calendar < 786 < second[2] / 1000
assert second[2] / 1000 < 801 <= back < phone["stopped_s"] and f"{phone['stopped_s']:.3f}" in report
samples = phone["samples"]
assert len(samples) == 158 and samples == sorted(samples, key=lambda s: s[0])
assert all(len(s) == 6 and min(s) > 0 and s[0] <= phone["stopped_s"] for s in samples)
_, rss, hwm, threads, available, maps = zip(*samples)
assert max(rss) <= max(hwm) and max(threads) == 31
for number in (next(s[1] for s in samples if s[0] == home), max(hwm), min(available), max(maps)):
    assert f"{number:,}" in report
print(f"Android 13. {len(boot)} Linux runs, {len(pressure['linux'])} with limited VA, "
      f"{len(shots)} phone screenshots and {len(samples)} phone samples.")


def gzip_ms(times):
    assert len(times) == 16 and min(times) > 0
    return median(times[9:]) / 1e6


for row in data["native"].values():
    assert gzip_ms(row["gzip_ns"]) == row["gzip_4_median_ms"]
repeats = defaultdict(list)
for name, times in data["gzip_linux_repeats_ns"].items():
    _, _, stage = name.split("-")
    gzip_ms(times)
    repeats[stage].extend(times[9:])
assert len(repeats["native"]) == 28
for stage, values in repeats.items():
    if stage != "native":
        assert len(values) == 14
    print("gzip", stage, f"{median(values)/1e6:.3f} ms",
          f"{median(values)/median(repeats['native']):.3f}x")

assert set(runs) == {
    "rx2", "p16", "p17", "op", "op-quiet", "hot", "warm", "reader", "mirror",
    "x40-rx2", "x40-p16", "x40-p17", "x40-p18", "x40-hot", "x40-warm", "x40-reader", "x40-mirror",
}
assert runs["op"]["artifacts"] == runs["op-quiet"]["artifacts"]
links = set()
for name, row in runs.items():
    assert row["name"] == name and row["completed"] and row["tests"] == 32
    assert len(row["seconds_between_markers"]) == 31
    assert min(row["seconds_between_markers"]) > 0
    assert gzip_ms(row["gzip_ns"]) == row["gzip_4_median_ms"]
    assert len(row["vma_samples"]) == row["samples"]
    assert max(row["vma_samples"]) == row["vmas"]
    assert row["geekbench_sha256"] == runs["rx2"]["geekbench_sha256"]
    assert len(row["geekbench_sha256"]) == 4 and len(row["artifacts"]) == 2
    assert all(re.fullmatch("[a-f0-9]{64}", digest)
               for group in ("geekbench_sha256", "artifacts")
               for digest in row[group].values())
    if name.startswith("x40-"):
        cpu = row["cpu"]
        assert cpu["status"] == 0 and cpu["native_instructions"] == cpu["instructions"] == 5
        assert cpu["host_page_size"] == cpu["guest_page_size"] == 4096
        peaks = row["stage_peaks"]
        assert max(r[0] for r in peaks.values()) == row["vmas"] == peaks[row["peak_at"]][0]
        assert all(len(r) == 14 and sum(r[1:4]) + sum(r[6:10]) == r[0] for r in peaks.values())
    else:
        assert len(row["vma_sample_seconds"]) == row["samples"]
        assert row["vma_sample_seconds"] == sorted(row["vma_sample_seconds"])
    single, multi = (row["scores"][c] for c in ("single", "multi"))
    assert len(single) == len(multi) == 17 and min(single + multi) > 0
    link, = row["links"]
    assert link not in links and re.fullmatch(r"https://browser.geekbench.com/v6/cpu/\d+", link)
    links.add(link)
    result = f"[{single[0]} / {multi[0]}]({link})"
    cells = [result] + [f"{single[i]} / {multi[i]}" for i in (4, 14, 6, 7)]
    cells.extend([f"{row['vmas']:,}", f"{row['gzip_4_median_ms']:.2f}"])
    assert " | ".join(cells) in report, result
    print(name, result, "PDF", single[4], multi[4], "Photo", single[14], multi[14],
          "VMA", row["vmas"], "gzip", round(row["gzip_4_median_ms"], 2))

assert set(diagnostics) == {
    "lifetime", "blocks-p17", "blocks-windows", "blocks-p18", "blocks-operands", "blocks-hot",
    "blocks-warm", "blocks-reader",
}
for name, d in diagnostics.items():
    assert (root / (name + ".patch")).is_file()
    assert re.fullmatch(r"[a-f0-9]{64}", d["binary_sha256"])
    total = d["total"]
    steps = d["intervals"]
    assert [s[1] for s in steps] == (names * 2)[:-1]
    assert all(s[0] == i // 16 + 1 and len(s[2]) == len(total) and min(s[2]) >= 0
               for i, s in enumerate(steps))
    assert all(sum(s[2][k] for s in steps) <= value for k, value in enumerate(total))
    if name == "lifetime":
        assert len(total) == 22
        assert 0 < total[9] <= total[19] <= total[4] <= total[2]
        for i in (3, 13, 19, 29):
            a = steps[i][2]
            assert 0 < a[3] <= a[2] and 0 < a[9] <= a[4]
            assert 0 < a[12] <= a[10] and 0 < a[15] <= a[13]
            cells = [f"{a[3]:,} / {a[2]:,}", f"{a[9]:,} / {a[4]:,}", f"{a[9]/a[4]:.5%}",
                     f"{a[12]/a[10]:.2%}", f"{a[15]/a[13]:.2%}"]
            assert " | ".join(cells) in report
        print(name, "clean share", f"{total[9]/total[4]:.5%}")
        continue
    # Exit counters are sampled separately from successful binds.
    assert total[44] == 0
    if name in ("blocks-warm", "blocks-reader"):
        assert len(total) == 60 and total[53] + total[57] == total[3]
        assert 0 < total[54] <= total[53] and total[55] == total[56] == total[58] == 0
        assert 0 <= total[59] <= total[4] and (total[59] == 0) == (name == "blocks-warm")
        assert " | ".join(f"{total[i]:,}" for i in (3, 53, 54, 57, 5, 59)) in report
        if name == "blocks-reader":
            assert steps[19][2][59] == 624 and steps[29][2][59] == 0
    grants, pages, present, direct, preserved, copied = (sum(total[k:44:6]) for k in range(8, 14))
    assert 0 < grants <= total[3] and 0 < present <= pages <= total[4]
    assert 0 <= copied <= direct <= total[5] <= total[4]
    assert copied <= preserved <= pages
    if len(total) >= 49:
        assert sum(total[45:49]) == copied
    pdf, photo = steps[19][2], steps[29][2]
    cells = [f"{n:,}" for n in (total[0], total[4], direct, copied)]
    cells.extend([f"{copied/direct:.3%}", f"{sum(pdf[13:44:6]):,}", f"{sum(photo[13:44:6]):,}"])
    assert " | ".join(cells) in report, name
    print(name, "calls", total[0], "paid", total[4],
          "resident", f"{present / pages:.2%}", "copied", f"{copied}/{direct} ({copied/direct:.3%})")


samples = defaultdict(list)
seen = set()
counts = defaultdict(int)
with (root / "micro.csv").open() as f:
    for row in csv.DictReader(f):
        scenario = row["case"]
        threads = int(row["threads"])
        trial = int(row["trial"])
        stage = row["stage"]
        batch = row["source"]
        probe = row["probe"]
        reverse = int(row["round"])
        group = (batch, probe, stage, threads, scenario)
        key = (*group, reverse, trial)
        assert key not in seen
        seen.add(key)
        counts[batch] += 1
        assert reverse in (0, 1) and threads in (1, 6)
        assert int(row["failures"]) == 0 and row["projections"] == row["faults"]
        assert all(int(row[k]) > 0 for k in ("charged_pages", "vmas", "write_ns", "cleanup_ns", "read_ns"))
        if probe == "copy":
            assert scenario == "copy" and int(row["fill_ns"]) > 0
        if batch != "linux-pilots":
            charge = {"copy": 24577, "pairs": 769, "sparse": 1537}.get(scenario, 12289)
            if scenario == "triples":
                charge = {"rx2": 1153, "p16": 6913, "p17": 6913, "p18": 1513,
                          "op": 1153 + threads * 15}[stage]
            assert int(row["charged_pages"]) == charge, key
        if trial:
            samples[group].append(row)
assert dict(counts) == {
    "linux-cross": 800, "x40-micro": 640, "x40-op": 320,
    "linux-copy": 64, "x40-copy": 64, "linux-pilots": 250,
}
for (batch, probe, stage, threads, scenario), rows in sorted(samples.items()):
    expected = 8 if batch == "linux-pilots" and stage != "p16pre" else 6
    assert len(rows) == expected
    if batch != "linux-pilots":
        assert {(r["round"], int(r["trial"])) for r in rows} == {
            (n, i) for n in ("0", "1") for i in (1, 2, 3)
        }
    if scenario == "copy" or (threads == 6 and probe == "lab" and scenario == "sequential"):
        ms = median(int(r["write_ns"]) for r in rows) / 1e6
        faults = median(int(r["faults"]) for r in rows)
        print(batch, stage, threads, scenario, f"{ms:.2f} ms", int(faults))


def midpoint(group, field):
    return median(int(row[field]) for row in samples[group])


for stage in ("rx2", "p16", "p17", "op"):
    groups = [(batch, "copy", stage, n, "copy") for batch in ("linux-copy", "x40-copy") for n in (1, 6)]
    times = [f"{midpoint(g, 'write_ns') / 1e6:.2f}" for g in groups]
    assert midpoint(groups[1], "faults") == midpoint(groups[3], "faults")
    times.extend([f"{midpoint(groups[3], 'faults'):,.0f}", f"{midpoint(groups[3], 'cleanup_ns') / 1e6:.2f}"])
    assert " | ".join(times) in report, stage

for probe, scenario in (("lab", "sequential"), ("pressure", "stp"), ("lab", "sparse"), ("pressure", "triples")):
    cells = []
    for batch in ("linux-cross", "x40-op"):
        groups = [(batch, probe, stage, 6, scenario) for stage in ("rx2", "op")]
        cells.append(" → ".join(f"{midpoint(g, 'write_ns') / 1e6:.2f}" for g in groups))
    cells.append(" → ".join(f"{midpoint(g, 'charged_pages'):,.0f}" for g in groups))
    assert " | ".join(cells) in report, scenario


# Target VMA only. The trace reducer checks that each signal corresponds
# to exactly one grant, including the clipped tail of the first region.
calls = defaultdict(list)
with (root / "trace.csv").open() as source:
    for entry in csv.DictReader(source):
        group = entry["stage"], int(entry["threads"])
        calls[group].append((int(entry["start_page"]), entry["call"],
                             int(entry["pages_per_call"]), int(entry["count"])))
assert set(calls) == {(s, n) for s in ("rx2", "mirror") for n in (1, 6)}
for (stage, threads), events in calls.items():
    cursor = 0
    sizes = defaultdict(int)
    for at, op, pages, count in events:
        assert at == cursor and count > 0
        assert (op == "mremap" and pages in (1, 16, 46)) or (op == "mprotect" and pages in (64, 512))
        assert at % 512 + pages <= 512
        cursor += pages * count
        sizes[pages] += count
    assert cursor == 12288
    signal_count = sum(sizes.values())
    assert signal_count == (12288 if stage == "rx2" else 24 + 10 * threads)
    columns = [threads, signal_count] + [sizes[n] for n in (1, 16, 46, 64, 512, 512)]
    assert " | ".join(f"{n:,}" for n in columns) in report

sparse_count = 0
sparse_ms = {}
for platform in ("x40", "linux"):
    trials = defaultdict(list)
    with (root / (platform + "-sparse.csv")).open() as f:
        for r in csv.DictReader(f):
            sparse_count += 1
            width = int(r["threads"])
            label = r["stage"]
            case = r["case"]
            assert width in (1, 6) and label in ("rx2", "op", "hot")
            assert case in ("alternate", "sparse", "pairs", "triples")
            accessed = {"sparse": 1536, "pairs": 768, "alternate": 6144, "triples": 1152}[case]
            extra = 15 * width if case == "triples" and label != "rx2" else 0
            assert int(r["charged_pages"]) == accessed + 1 + extra
            assert int(r["faults"]) == accessed == int(r["projections"])
            assert int(r["failures"]) == 0
            trials[width, case, label].append(r)
    assert len(trials) == 24
    for (width, case, label), records in trials.items():
        assert len(records) == 16
        assert {(int(r["round"]), int(r["trial"])) for r in records} == {
            (n, i) for n in range(4) for i in range(4)
        }
        ms = [median(int(r[k]) for r in records if r["trial"] != "0") / 1e6
              for k in ("write_ns", "cleanup_ns")]
        sparse_ms[platform, width, case, label] = " / ".join(f"{t:.2f}" for t in ms)
    for width in (1, 6):
        for case in (["sparse"] if width == 1 else ["sparse", "pairs", "triples", "alternate"]):
            values = [sparse_ms[platform, width, case, k] for k in ("rx2", "op", "hot")]
            assert " | ".join(values) in report, (platform, width, case, values)

read_digests = json.loads((root / "read-digests.json").read_text())
assert set(read_digests) == {"probe", "Linux-warm", "Linux-reader", "X40-warm", "X40-reader"}
assert all(map(digest, read_digests.values())) and len(set(read_digests.values())) == 5
read_runs = defaultdict(list)
touches = {"sequential": 12288, "reverse": 12288, "sparse": 1536, "pairs": 768, "triples": 1152}
with (root / "reads.csv").open() as source:
    for row in csv.DictReader(source):
        host, stage, width, case = row["host"], row["stage"], int(row["threads"]), row["case"]
        assert host in ("Linux", "X40") and stage in ("warm", "reader") and width in (1, 6)
        read_runs[host, width, case, stage].append(row)
        extra = 15 * width if case == "triples" and stage == "reader" else 0
        assert int(row["charged_pages"]) == touches[case] + extra + 1
        assert int(row["faults"]) == int(row["projections"]) > 0
        assert int(row["failures"]) == int(row["fallback"]) == 0
        assert min(int(row[k]) for k in ("first_ns", "again_ns", "cleanup_ns", "vmas")) > 0
        if case in ("sequential", "reverse") and stage == "reader":
            # A worker can inherit a neighbour's frontier before its first
            # fault. Each of the 24 windows needs one fault, each new scan
            # needs ten more. No inter-thread ordering is required.
            assert int(row["faults"]) in {24 + 10 * n for n in range(1, width + 1)}
        else:
            assert int(row["faults"]) == touches[case]
assert len(read_runs) == 40
for key, rows in read_runs.items():
    assert len(rows) == 8
    assert {(int(r["round"]), int(r["trial"])) for r in rows} == {
        (order, n) for order in (0, 1) for n in range(4)
    }
    platform, width, case, stage = key
    if stage == "warm" and (width == 6 or case == "sequential"):
        revised = read_runs[platform, width, case, "reader"]
        fields = []
        for column in ("first_ns", "faults", "charged_pages"):
            values = [median(int(r[column]) for r in g if int(r["trial"])) for g in (rows, revised)]
            fields.append(" → ".join(f"{x/1e6:.3f}" if column == "first_ns" else f"{int(x):,}"
                                     for x in values))
        assert " | ".join(fields) in report, key
# Direct paired rerun using public production sources, including the final changes.
digests = json.loads((root / "final-digests.json").read_text())
probes = {"copy": {"copy"}, "read": set(touches), "sparse": {"sparse", "pairs", "triples", "alternate"}}
assert set(digests) == set(probes) | {
    f"{host}-{probe}-{stage}"
    for host in ("Linux", "X40") for probe in probes for stage in ("rx2", "mirror")
}
assert all(map(digest, digests.values())) and len(set(digests.values())) == len(digests)
assert digests["read"] == read_digests["probe"]
assert digests["copy"] == hashlib.sha256((root / "anon-copy.rs").read_bytes()).hexdigest()
paired = defaultdict(list)
with (root / "final.csv").open() as source:
    for r in csv.DictReader(source):
        host, stage, probe, width, case = r["host"], r["stage"], r["probe"], int(r["threads"]), r["case"]
        assert stage in ("rx2", "mirror") and host in ("Linux", "X40")
        assert case in probes[probe] and width in ((6,) if probe == "sparse" else (1, 6))
        paired[probe, case, width, host, stage].append(r)
        count = {**touches, "alternate": 6144, "copy": 12288}[case]
        extra = 15 * width if case == "triples" and stage == "mirror" else 0
        assert int(r["charged_pages"]) == (count * 2 if case == "copy" else count) + extra + 1
        assert r["projections"] == r["faults"] and int(r["failures"]) == 0
        assert all(int(r[k]) > 0 for k in ("active_ns", "check_ns", "cleanup_ns", "vmas"))
        if stage == "mirror" and case in ("copy", "sequential", "reverse"):
            assert int(r["faults"]) in {24 + 10 * n for n in range(1, width + 1)}
        else:
            assert int(r["faults"]) == count
        if case == "copy":
            assert int(r["fill_ns"]) > 0
assert len(paired) == 64
for key, rows in paired.items():
    assert len(rows) == 8
    assert {(int(r["round"]), int(r["trial"])) for r in rows} == {
        (i, t) for i in (0, 1) for t in range(4)
    }
    probe, case, width, host, stage = key
    if host != "Linux" or stage != "rx2":
        continue
    if probe == "read" and not (case == "sequential" or (case == "reverse" and width == 6)):
        continue
    summary = []
    for platform, column in (("Linux", "active_ns"), ("X40", "active_ns"),
                             ("X40", "faults"), ("X40", "charged_pages")):
        pair = [median(int(r[column]) for r in paired[probe, case, width, platform, version]
                       if r["trial"] != "0") for version in ("rx2", "mirror")]
        summary.append(" → ".join(f"{m/1e6:.3f}" if column == "active_ns" else f"{m:,.0f}" for m in pair))
    assert " | ".join(summary) in report, key

print(f"OK. {len(links)} official results, {len(diagnostics)} diagnostic runs, "
      f"{len(seen)} microbenchmark, {sparse_count} sparse, {sum(map(len, read_runs.values()))} read, "
      f"{sum(map(len, paired.values()))} paired rows and {len(calls)} traces.")
