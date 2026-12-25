#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Stage validated ALSA plugins produced by build-audio-guest.py."""
import argparse
import hashlib
import json
from pathlib import Path
import shutil

args = argparse.ArgumentParser(description=__doc__)
args.add_argument("arch", choices=["amd64", "aarch64"])
args.add_argument("sdk", type=Path)
args.add_argument("guest", type=Path)
a = args.parse_args()
plugin = "libasound_module_pcm_trames.so"
root = Path(__file__).resolve().parents[1]
for libc in ("glibc", "musl"):
    folder = a.sdk / libc
    manifest = json.loads((folder / "manifest.json").read_text())
    source = folder / plugin
    data = source.read_bytes()
    machine = 62 if a.arch == "amd64" else 183
    if (manifest["arch"] != a.arch or manifest["profile"] != 0x10008
            or b"libasound.so.2\0" not in data
            or int.from_bytes(data[18:20], "little") != machine
            or hashlib.sha256(data).hexdigest() != manifest["sha256"][plugin]
            or (b"libc.so.6\0" in data) != (libc == "glibc")):
        args.error(f"invalid {a.arch} {libc} audio plugin")
    for name, expected in manifest["source_sha256"].items():
        content = (root / name).read_bytes()
        if expected not in (hashlib.sha256(content).hexdigest(),
                            hashlib.sha256(content.replace(b"\r\n", b"\n")).hexdigest()):
            args.error(f"rebuild audio plugin after changes to {name}")
    dest = a.guest / a.arch / libc
    dest.mkdir(parents=True, exist_ok=True)
    shutil.copyfile(source, dest / plugin)
