#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Join kernel-std --scope rows with a single cargo check build's dep-info."""
import json
from pathlib import Path
import sys


def inputs(messages):
    libraries, tests = set(), set()
    complete = False
    for message in map(json.loads, messages):
        if message["reason"] == "build-finished":
            complete = message["success"]
        if message["reason"] != "compiler-artifact":
            continue
        target = message["target"]
        if target["kind"] != ["lib"] or not target["name"].startswith("trames_"):
            continue
        dest = tests if message["profile"]["test"] else libraries
        for name in message["filenames"]:
            artifact = Path(name)
            if artifact.suffix != ".rmeta":
                continue
            dep = artifact.with_name(artifact.stem.removeprefix("lib") + ".d")
            # Each input file has its own empty Make rule. Ignore generated
            # artifacts outside the Runtime source tree.
            for line in dep.read_text().splitlines():
                if line.endswith(".rs:"):
                    path = Path(line[:-1].replace("\\ ", " ")).resolve()
                    if (path.is_relative_to(Path.cwd() / "crates")
                            or path.is_relative_to(Path.cwd() / "vendor/trames-tcpip/crates")):
                        dest.add(path.relative_to(Path.cwd()).as_posix())
    if not complete or not libraries or not tests:
        sys.exit("Need a successful cargo check --lib --tests with local dep-info")
    return libraries, tests


def main():
    with Path(sys.argv[1]).open() as messages:
        libraries, tests = inputs(messages)
    for line in sys.stdin:
        scope, category, location, name = line.rstrip("\n").split("\t")
        file = location.rsplit(":", 1)[0]
        if scope == "test":
            group = "inline-test"
        elif file in libraries:
            group = "library-file"
        elif file in tests:
            group = "test-file"
        else:
            group = "outside-build"
        print(group, category, location, name, sep="\t")


if __name__ == "__main__":
    main()
