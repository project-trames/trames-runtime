"""Compare two high_bdp_ack_trains logs, optionally checking a third (WASI)."""
import csv
import re
import statistics
import sys
from pathlib import Path


def parse(path):
    rows = {}
    pending = None
    for line in Path(path).read_text().splitlines():
        train = re.search(r"interval_ms=(\d+) spread=(true|false) asymmetric=(true|false)", line)
        if train:
            assert pending is None
            slot, spread, asymmetric = train.groups()
            profile = ("asymmetric" if asymmetric == "true" else "spread" if spread == "true"
                       else "slotted" if int(slot) else "smooth")
            pending = (profile, int(slot))
            continue
        result = re.search(
            r"(\d+)Mbps (\d+)ms (\d+)BDP \[Bbr, (Bbr|Cubic)\] tick=1us stagger=(\d+)ms "
            r"Mbps=([\d.]+),([\d.]+) J=([\d.]+) drops=(\d+),(\d+) windows=1$", line)
        if result:
            rate, rtt, depth, peer, stagger, x, y, jain, a, b = result.groups()
            key = (*pending, int(rate), int(rtt), int(depth), peer, int(stagger))
            assert key not in rows
            rows[key] = float(x), float(y), float(jain), int(a), int(b)
            pending = None
    assert pending is None and len(rows) == 216, (path, len(rows))
    return rows


def compare(old, new, wasm=None):
    before, after = parse(old), parse(new)
    assert before.keys() == after.keys()
    if wasm:
        assert after == parse(wasm), "native and WASI differ"
    out = csv.writer(sys.stdout, lineterminator="\n")
    fields = "bbr_Mbps peer_Mbps jain bbr_drops peer_drops".split()
    out.writerow("profile slot_ms link_Mbps rtt_ms fifo_BDP peer offset_ms".split()
                 + [v + f for v in ("old_", "new_") for f in fields])
    for case, result in before.items():
        out.writerow([*case, *result, *after[case]])
    for name, size in [("smooth", 24), ("slotted", 96), ("spread", 48), ("asymmetric", 48)]:
        for peer in ("Bbr", "Cubic"):
            selected = [k for k in before if k[0] == name and k[5] == peer]
            assert len(selected) == size // 2
            for tag, data in (("old", before), ("new", after)):
                usage, fairness, dropped = [], [], 0
                for k in selected:
                    x, y, j, a, b = data[k]
                    usage.append((x + y) / k[2])
                    fairness.append(j)
                    dropped += a + b
                print(name, peer, tag, len(selected),
                      f"util={statistics.mean(usage):.4f} min={min(usage):.4f}",
                      f"J={statistics.mean(fairness):.4f} min={min(fairness):.4f}",
                      f"drops={dropped}", file=sys.stderr)


if __name__ == "__main__":
    compare(*sys.argv[1:])
