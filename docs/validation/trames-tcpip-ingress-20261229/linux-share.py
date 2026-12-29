#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Four streams sharing one FIFO with Linux TCP in an isolated TUN namespace."""
import argparse
import hashlib
import json
from pathlib import Path
import platform
import runpy
import subprocess
import sys
import tempfile


def checked(path, expected):
    contents = path.read_bytes()
    if hashlib.sha256(contents).hexdigest() != expected:
        raise ValueError(f"unexpected test fixture in {path}")
    return contents


def timed_driver(source):
    # Keep the recorded 0.9 driver and both implementations untouched.
    # Give its return queue an optional service period, in microseconds.
    # Delaying all reverse traffic in FIFO order also keeps FIN ordered.
    code = source.decode()
    changes = [
        ("    link: Service<N>,", "    link: Service<N>,\n    slot: u64,"),
        ("        link: Service::new(", "        slot: args[8].parse().unwrap(),\n        link: Service::new("),
        ("self.reverse.push_back((now + HALF_RTT, to_linux, packet));",
         """let due = now + HALF_RTT;
            let at = if self.slot != 0 && now >= 2_000_000 {
                due.div_ceil(self.slot) * self.slot
            } else {
                due
            };
            self.reverse.push_back((at, to_linux, packet));"""),
    ]
    for old, new in changes:
        assert code.count(old) == 1
        code = code.replace(old, new)
    return code.encode()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("old", type=Path, help="trames-tcpip 59f4e3fe archive")
    parser.add_argument("output", type=Path)
    parser.add_argument("--current", type=Path,
                        default=Path(__file__).resolve().parents[3] / "vendor/trames-tcpip")
    parser.add_argument("--pairs", type=int, default=4)
    parser.add_argument("--seconds", type=int, choices=(12, 120), default=12)
    parser.add_argument("--slot-ms", type=int, choices=(0, 40, 80))
    parser.add_argument("--first", choices=("Linux", "Bbr"))
    parser.add_argument("--sudo-netns", action="store_true",
                        help="use sudo -n for unshare -n and TUN setup, then drop privileges")
    args = parser.parse_args()
    if args.pairs < 1:
        parser.error("need at least one pair")
    fixture = args.old.resolve() / "validation/0.9"
    checked(fixture / "share.py", "26116ff09fae2ed29e26b3d7d60df415c317289714233fb4a92ddf97c75738b0")
    code = timed_driver(checked(fixture / "share.rs",
                                "0924710f3011028b940ca13e3719237595714cc778372de77c71ca44fe36ea14"))
    setup = args.current.resolve() / "tests/linux-interop.py"
    checked(setup, "2898169d9c2df94ec3c7c79c8f6e6a8d96cd7e9540f793753216916da8de8e25")
    service = checked(args.current / "crates/trames-tcpip-core/tests/streams/bottleneck/service.rs",
                      "8bc7f1d37bcaff73b86b008004a448bb7bd91039180efc20619c669511a9f60f")
    driver = runpy.run_path(str(fixture / "share.py"))
    common = dict(kernel=platform.release(), machine=platform.machine(),
                  rustc=subprocess.check_output(["rustc", "-V"], text=True).strip(),
                  driver_sha256=hashlib.sha256(code).hexdigest())
    slots = (0, 40, 80) if args.slot_ms is None else (args.slot_ms,)
    starts = ("Linux", "Bbr") if args.first is None else (args.first,)
    cases = [(slot, first) for slot in slots for first in starts]
    with tempfile.TemporaryDirectory(prefix="share14-") as tmp, args.output.open("x") as out:
        builds = [(v, driver["compile_one"](Path(tmp), root, v, code, service))
                  for v, root in (("0.13", args.old), ("0.14", args.current))]
        for pair in range(args.pairs):
            for index, (slot, first) in enumerate(cases[::-1] if pair % 2 else cases):
                second = "Linux" if first == "Bbr" else "Bbr"
                params = (first, second, 1, 500, args.seconds, "constant", 4, slot * 1000)
                order = builds[::-1] if (pair + index // 2) % 2 else builds
                for position, (version, binary) in enumerate(order):
                    result = driver["experiment"](binary, setup, params, args.sudo_netns)
                    bins = result["samples"]
                    assert len(bins) == args.seconds + 1 and result["sent"] == result["received"]
                    rates = [(b - a) / (args.seconds * 125_000)
                             for a, b in zip(bins[0], bins[-1])]
                    assert len(rates) == 4 and min(rates) > 0
                    jain = sum(rates)**2 / (len(rates) * sum(x*x for x in rates))
                    row = dict(common, **result, first=first, slot_ms=slot, version=version,
                               pair=pair+1, order=position+1, Mbps=rates, jain=jain)
                    print(json.dumps(row, separators=(",", ":")), file=out, flush=True)
                    print(pair+1, slot, first, version, [round(x, 2) for x in rates],
                          round(jain, 4), result["drops"], file=sys.stderr, flush=True)


if __name__ == "__main__":
    main()
