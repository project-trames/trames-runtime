#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""P0 implicit VM exit microbenchmark and workload ledger runner."""
import argparse
from pathlib import Path
import struct
import subprocess
import tempfile

from arm_session import build, launch, pack, sized
from arm_session_check import capture
from session_probes import build_probes


def run_image(monitor, ram_path, timeout=25):
    run = subprocess.run([monitor, ram_path, '--capture', str(timeout)],
                         capture_output=True, timeout=timeout + 5)
    if run.returncode != 0:
        raise RuntimeError(f"monitor rc={run.returncode}\nstdout={run.stdout[:500]}\nstderr={run.stderr[:500]}")
    header, code, out, err = capture(run.stdout.replace(b'\r\n', b'\n'))
    if code != 0 or err:
        raise RuntimeError(f"guest code={code} err={err[:300]}\nheader={header[:500]}")
    return header.decode(errors='replace'), out.decode(errors='replace')


def pack_with_argv(kernel, binary, argv):
    root = sized(b'load') + struct.pack('<QQQqQ', 0o755, 0, 0, 0, 1) + sized(binary.read_bytes())
    return pack(kernel, launch(root, ['/load', *argv], [], b''))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--monitor', type=Path, required=True)
    parser.add_argument('--amd64', action='store_true')
    parser.add_argument('--cpus', type=int, default=4)
    parser.add_argument('--only', choices=['bench', 'loads', 'all'], default='all')
    args = parser.parse_args()
    monitor = args.monitor.resolve()

    with tempfile.TemporaryDirectory() as tmp:
        d = Path(tmp)
        if args.only in ('bench', 'all'):
            print(f"=== P0a Microbenchmark (cpus={args.cpus}) ===", flush=True)
            bdir = d / 'bench'
            bdir.mkdir()
            bench_k = build(bdir, args.amd64, args.cpus, exit_bench=True)
            ram = d / 'bench.ram'
            ram.write_bytes(pack(bench_k, b''))
            hdr, out = run_image(monitor, ram, timeout=30)
            print(out.strip(), flush=True)
            for line in hdr.splitlines():
                if line.startswith(('Session ', 'HVF_EXEC ', 'KVM_STATS ', 'KVM_VM_STATS ', 'WHPX_')):
                    print(line, flush=True)

        if args.only in ('loads', 'all'):
            print(f"\n=== P0b/P0c Workloads (cpus={args.cpus}) ===", flush=True)
            kdir = d / 'kernel'
            kdir.mkdir()
            kernel = build(kdir, args.amd64, args.cpus, write_probe=True, exit_probe=True)
            load_bin, mm_bin = build_probes(d, args.amd64, ('session_exit_load', 'session_mm'))
            modes = ['idle', 'alone']
            if args.cpus >= 2:
                modes += ['pingpong', 'contended', 'arrive']
            for mode in modes:
                ram = d / f'{mode}.ram'
                ram.write_bytes(pack_with_argv(kernel, load_bin, [mode]))
                hdr, out = run_image(monitor, ram, timeout=25)
                print(f"\n--- workload: {mode} (cpus={args.cpus}) ---", flush=True)
                if out.strip():
                    print(out.strip(), flush=True)
                for line in hdr.splitlines():
                    if line.startswith(('EXITS ', 'SCHEDULE ', 'Session ', 'CPU ', 'HVF_EXEC ', 'KVM_STATS ', 'KVM_VM_STATS ', 'WHPX_', 'MAPPINGS ', 'MM ')):
                        print(line, flush=True)
            # Also run session_mm for mapping revocation IPIs
            ram = d / 'mm.ram'
            ram.write_bytes(pack(kernel, mm_bin))
            hdr, out = run_image(monitor, ram, timeout=25)
            print(f"\n--- workload: session_mm (cpus={args.cpus}) ---", flush=True)
            for line in hdr.splitlines():
                if line.startswith(('EXITS ', 'SCHEDULE ', 'Session ', 'CPU ', 'HVF_EXEC ', 'KVM_STATS ', 'WHPX_', 'MAPPINGS ', 'MM ')):
                    print(line, flush=True)


if __name__ == '__main__':
    main()
