#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Compare a native Linux reference with both virtual-network backends."""
import argparse
import difflib
import json
from pathlib import Path
import shutil
import subprocess
import tempfile

LINKS = Path(__file__).resolve().with_name("links.sh")


def measure(args, mode):
    with tempfile.TemporaryDirectory(prefix="trames-source-") as tmp:
        bundle = Path(tmp, "bundle")
        root = Path(tmp, "run")
        shutil.copytree(args.rootfs, bundle / "rootfs", symlinks=True)

        def run(*cmd):
            return subprocess.run(
                [args.binary.resolve(), "--root", root, *cmd],
                check=True, timeout=45, stdin=subprocess.DEVNULL,
                stdout=subprocess.PIPE, text=True,
            ).stdout

        run("spec", "-b", bundle)
        config = bundle / "config.json"
        spec = json.loads(config.read_bytes())
        spec["process"]["args"] = ["/bin/sh", "/tmp/links.sh", "/tmp/select", "virtual"]
        spec["process"]["capabilities"] = {
            key: ["CAP_NET_ADMIN"]
            for key in ["bounding", "permitted", "effective"]
        }
        for src, dest in [(LINKS, "links.sh"), (args.probe.resolve(), "select")]:
            spec["mounts"].append(dict(
                type="bind", options=["bind", "ro"],
                source=str(src), destination=f"/tmp/{dest}",
            ))
        config.write_text(json.dumps(spec))
        return run("run", "--backend", mode, "--cpus", "2",
                   "--network", "virtual", "-b", bundle, "src6")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ["binary", "rootfs", "probe", "reference"]:
        parser.add_argument("--" + name, type=Path, required=True)
    args = parser.parse_args()
    expected = args.reference.read_text().splitlines()
    if (len(expected) != 10 or len({row.split("\t")[0] for row in expected}) != 10
            or any(not row.endswith("\tok") for row in expected)):
        parser.error("need ten successful native Linux measurements")
    failures = []
    for mode in ("hosted", "guest"):
        actual = measure(args, mode).splitlines()
        if actual == expected:
            print(f"{mode} matched all {len(expected)} Linux source selections")
        else:
            failures.append(mode)
            print("\n".join(difflib.unified_diff(expected, actual, "linux", mode, lineterm="")))
    if failures:
        raise SystemExit("IPv6 source mismatch in " + ", ".join(failures))


if __name__ == "__main__":
    main()
