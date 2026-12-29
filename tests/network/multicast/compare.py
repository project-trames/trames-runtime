#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Compare the same static Linux multicast program in Hosted and Guest."""
import argparse
import difflib
import json
from pathlib import Path
import runpy
import shutil
import subprocess
import tempfile
import time
from types import SimpleNamespace


def prepare(args, tmp):
    bundle = Path(tmp, "bundle")
    shutil.copytree(args.rootfs, bundle / "rootfs", symlinks=True)
    binary = [args.binary.resolve(), "--root", Path(tmp, "run")]
    subprocess.run([*binary, "spec", "-b", bundle], check=True, timeout=10)
    config = bundle / "config.json"
    spec = json.loads(config.read_bytes())
    spec["process"]["args"] = ["/tmp/listeners"]
    spec["process"]["capabilities"] = {}
    spec["mounts"].append(dict(type="bind", options=["bind", "ro"],
                               source=str(args.probe.resolve()), destination="/tmp/listeners"))
    config.write_text(json.dumps(spec))
    return bundle, binary


def measure(args, mode):
    with tempfile.TemporaryDirectory(prefix="trames-mcast-") as tmp:
        bundle, binary = prepare(args, tmp)
        return subprocess.run([*binary, "run", "--backend", mode, "--cpus", "2",
                               "--network", "virtual", "-b", bundle, "groups"],
                              timeout=60, stdin=subprocess.DEVNULL,
                              stdout=subprocess.PIPE, text=True)


def measure_mac(args, mode):
    directory = Path(__file__).resolve().parent
    environment = runpy.run_path(str(directory.parent / "run-packetdrill.py"))["MacEnvironment"]
    with tempfile.TemporaryDirectory(prefix="trames-mcast-mac-") as tmp:
        work = Path(tmp)
        bins = work / "bins"
        bins.mkdir()
        shutil.copy2(args.probe, bins / "listeners")
        shutil.copy2(directory / "links.sh", bins / "links.sh")
        options = SimpleNamespace(runner=args.binary, rootfs=args.rootfs.resolve(),
                                  cpus=2, memory_mib=1024, platform="mac-" + mode)
        sandbox = environment(options, work, bins)
        cmd = sandbox.command(["/bin/sh", "/opt/gvisor/links.sh", "/opt/gvisor/listeners", "virtual"])
        return subprocess.run(cmd, env=sandbox.env, timeout=90, stdin=subprocess.DEVNULL,
                              stdout=subprocess.PIPE, text=True)


def segment(args, listener):
    with tempfile.TemporaryDirectory(prefix="trames-mcast-link-") as tmp:
        bundle, binary = prepare(args, tmp)
        config = bundle / "config.json"
        spec = json.loads(config.read_bytes())
        log = Path(tmp, "segment.log")

        def run(*cmd, out=subprocess.PIPE):
            return subprocess.run([*binary, *cmd], timeout=30, check=True, stdout=out,
                                  stderr=subprocess.STDOUT, stdin=subprocess.DEVNULL).stdout

        try:
            for n, (mode, action) in enumerate(((listener, "listen"), ("hosted", "3"),
                                                 ("guest", "4")), 2):
                spec["process"]["args"] = ["/tmp/listeners", action]
                config.write_text(json.dumps(spec))
                with log.open("ab") as out:
                    run("create", "--backend", mode, "--cpus", "2", "--network", "virtual",
                        "--segment", "multicast", "-b", bundle, f"node{n}", out=out)
                net = json.loads(run("network", "-f", "json", f"node{n}"))
                if net["ipv4"] != f"10.0.0.{n}" or net["ipv6"] != f"fd00::{n}":
                    raise RuntimeError(net)
            run("start", "node2")
            deadline = time.monotonic() + 10
            while b"listeners ready\n" not in log.read_bytes():
                if time.monotonic() > deadline:
                    raise RuntimeError("listener did not join")
                time.sleep(.02)
            for name in ("node3", "node4"):
                run("start", name)
            for name in ("node3", "node4", "node2"):
                if run("wait", name) != b"0\n":
                    raise RuntimeError(name)
            for line in (b"zero-hop ipv4 0 0 0 0", b"zero-hop ipv6 0 0 0 0",
                         b"segment multicast ok"):
                if line not in log.read_bytes().splitlines():
                    raise RuntimeError(f"missing {line!r}")
            print(f"hosted + guest -> {listener} matched 8 deliveries, no extra packets")
        except BaseException:
            if log.exists():
                print(log.read_text(errors="replace")[-2000:])
            raise
        finally:
            for name in ("node4", "node3", "node2"):
                if Path(tmp, "run", name).exists():
                    run("delete", "-f", name)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ["binary", "rootfs", "probe", "reference"]:
        parser.add_argument("--" + name, type=Path, required=True)
    parser.add_argument("--mac", action="store_true",
                        help="run local socket comparisons with the Mac runner and a rootfs archive")
    args = parser.parse_args()
    expected = args.reference.read_text().splitlines()
    if (len(expected) != 11 or any(len(row.split("\t")) != 7 for row in expected[:4])
            or not all(row.endswith("\tok") for row in expected[4:])):
        parser.error("expected the complete native Linux output")
    failed = []
    for mode in ("hosted", "guest"):
        result = measure_mac(args, mode) if args.mac else measure(args, mode)
        actual = result.stdout.splitlines()
        if not result.returncode and actual == expected:
            print(f"{mode} matched all 24 membership results and 7 functional checks")
        else:
            failed.append(mode)
            print(f"{mode} exited with {result.returncode}")
            print("\n".join(difflib.unified_diff(expected, actual, "linux", mode, lineterm="")))
    if failed:
        raise SystemExit("multicast mismatch in " + ", ".join(failed))
    if not args.mac:
        for mode in ("hosted", "guest"):
            segment(args, mode)


if __name__ == "__main__":
    main()
