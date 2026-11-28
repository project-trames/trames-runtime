#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Check interpreter execution references in emitted JIT LLVM IR.

Run both native and interpreter configurations. The positive interpreter control
prevents an empty/no-op symbol scan from being mistaken for native isolation.
The shared CPU storage and non-executing helpers remain legitimate dependencies.
"""
import argparse
import hashlib
import json
from pathlib import Path
import re

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("mode", choices=["native", "interpreter"])
parser.add_argument("ir", type=Path)
parser.add_argument("--output", type=Path, required=True)
args = parser.parse_args()
source = args.ir.read_bytes()
lines = source.decode().splitlines()
entry_points = [
    line for line in lines
    if re.search(r"^define .*trames_jit.*trames_engine3Cpu(?:3run|12run_parallel)\(", line)
]
assert len(entry_points) == 2, "Expected both concrete Memory/View execution entry points"
references = [
    line.strip() for line in lines
    if not line.lstrip().startswith(";")
    and re.search(r"\b(call|invoke|define|declare)\b", line)
    and "trames_interpreter" in line
    and re.search(
        r"run_with_engine|execute_instruction|execute_cached|tail_op|tail_decode|tail_dispatch|[0-9]step",
        line,
    )
]
report = {
    "mode": args.mode,
    "ir_sha256": hashlib.sha256(source).hexdigest(),
    "concrete_execution_entry_points": len(entry_points),
    "interpreter_execution_references": len(references),
    "sample_references": references[:8],
}
args.output.write_text(json.dumps(report, indent=2) + "\n")
print(json.dumps(report, indent=2))
if args.mode == "native":
    assert not references, "Native JIT module retains interpreter execution references"
else:
    assert references, "Interpreter control did not find its expected execution path"
