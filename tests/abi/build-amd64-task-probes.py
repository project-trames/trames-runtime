#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Build native amd64 task-state tests locally; never contacts a test host."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument('--out', type=Path, required=True)
parser.add_argument('--llvm-ar', type=Path, required=True)
args = parser.parse_args()
root = Path(__file__).resolve().parents[2]
out = args.out.resolve()
bundle = out / 'bundle'
bundle.mkdir(parents=True, exist_ok=True)
env = os.environ.copy()
host = next(line[6:] for line in subprocess.check_output(['rustc', '-vV'], text=True).splitlines()
            if line.startswith('host: '))
sysroot = Path(subprocess.check_output(['rustc', '--print', 'sysroot'], text=True).strip())
env.setdefault('CARGO_TARGET_DIR', str(out / 'build'))
env.setdefault('CARGO_PROFILE_DEV_DEBUG', '0')
env.setdefault('CARGO_PROFILE_TEST_DEBUG', '0')
env['CARGO_INCREMENTAL'] = '0'
env['CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER'] = str(sysroot / f'lib/rustlib/{host}/bin/rust-lld')
env['CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_RUSTFLAGS'] = '-Zunstable-options -Clinker-flavor=gnu-lld'
env.setdefault('CC_x86_64_unknown_linux_musl', 'clang')
env.setdefault('CFLAGS_x86_64_unknown_linux_musl', '--target=x86_64-unknown-linux-musl')
env['AR_x86_64_unknown_linux_musl'] = str(args.llvm_ar.resolve())
result = subprocess.run(['cargo', 'test', '-p', 'trames-kernel', '--lib', '--no-run',
                         '--features', 'guest-amd64', '--locked', '--offline',
                         '--target', 'x86_64-unknown-linux-musl', '--message-format=json-render-diagnostics'],
                        cwd=root, env=env, check=True, stdout=subprocess.PIPE, text=True)
artifacts = [Path(item['executable']) for line in result.stdout.splitlines()
             if (item := json.loads(line)).get('reason') == 'compiler-artifact'
             and item.get('executable') and item['target']['name'] == 'trames_kernel']
assert len(artifacts) == 1, artifacts
shutil.copy2(artifacts[0], bundle / 'kernel-tests')
(bundle / 'run-tests.sh').write_text('''#!/bin/sh
set -eu
cd "$(dirname "$0")"
sha256sum -c SHA256SUMS
if [ "${1-}" = "--boundary-only" ]; then
  ./kernel-tests frame_entry:: --list | awk '/: test$/{found=1} END{exit !found}'
  ./kernel-tests frame_entry:: --test-threads=1
  ./kernel-tests amd64_registration --list | awk '/: test$/{found=1} END{exit !found}'
  ./kernel-tests amd64_registration --test-threads=1
else
  ./kernel-tests --list | awk '/: test$/{found=1} END{exit !found}'
  ./kernel-tests --test-threads=1
fi
./kernel-tests native_linux_ --ignored --list | awk '/: test$/{found=1} END{exit !found}'
./kernel-tests native_linux_ --ignored --test-threads=1 --nocapture
''')
(bundle / 'run-tests.sh').chmod(0o700)
checksums = {name: hashlib.sha256((bundle / name).read_bytes()).hexdigest()
             for name in ['kernel-tests', 'run-tests.sh']}
(bundle / 'SHA256SUMS').write_text(''.join(digest + '  ' + name + '\n' for name, digest in checksums.items()))
(out / 'build.json').write_text(json.dumps({'target': 'x86_64-unknown-linux-musl', 'built_on': host,
    'guest_profile': 'amd64', 'native_oracle_traces': 'owned stopped child only', 'sha256': checksums}, indent=2) + '\n')
print(f'Built {bundle}; run only inside a bounded test service.')
