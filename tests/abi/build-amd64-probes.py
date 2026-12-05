#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Cross-build bounded amd64 probes locally; never connects to a test host."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument('--out', type=Path, required=True)
parser.add_argument('--uapi', type=Path, help='NDK kernel UAPI root; needed for the C oracle on macOS')
parser.add_argument('--abi-tests', action='store_true', help='also package scoped Runtime test binaries')
parser.add_argument('--runtime', action='store_true', help='also build the canonical Memory/Linux/ELF hardware integration')
parser.add_argument('--llvm-ar', type=Path, help='GNU-compatible archiver for cross-built C dependencies')
args = parser.parse_args()
root = Path(__file__).resolve().parents[2]
out = args.out.resolve()
out.mkdir(parents=True, exist_ok=True)
bundle = out / 'bundle'
bundle.mkdir(exist_ok=True)
env = os.environ.copy()
sysroot = Path(subprocess.check_output(['rustc', '--print', 'sysroot'], text=True).strip())
host = next(line[6:] for line in subprocess.check_output(['rustc', '-vV'], text=True).splitlines()
            if line.startswith('host: '))
lld = sysroot / f'lib/rustlib/{host}/bin/rust-lld'
env.setdefault('CARGO_TARGET_DIR', str(out / 'build'))
env.setdefault('CARGO_PROFILE_DEV_DEBUG', '0')
env.setdefault('CARGO_PROFILE_TEST_DEBUG', '0')
env['CARGO_INCREMENTAL'] = '0'
env['CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER'] = str(lld)
env['CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_RUSTFLAGS'] = '-Zunstable-options -Clinker-flavor=gnu-lld'
env.setdefault('CC_x86_64_unknown_linux_musl', 'clang')
env.setdefault('CFLAGS_x86_64_unknown_linux_musl', '--target=x86_64-unknown-linux-musl')
if args.llvm_ar:
    env['AR_x86_64_unknown_linux_musl'] = str(args.llvm_ar.resolve())
elif (args.abi_tests or args.runtime) and sys.platform == 'darwin' and 'AR_x86_64_unknown_linux_musl' not in env:
    parser.error('--abi-tests/--runtime on macOS needs --llvm-ar (BSD ar does not index ELF objects)')


def run(command):
    subprocess.run([str(x) for x in command], cwd=root, env=env, check=True)


def cargo(arguments):
    result = subprocess.run(['cargo', *arguments, '--locked', '--offline',
                             '--target', 'x86_64-unknown-linux-musl',
                             '--message-format=json-render-diagnostics'],
                            cwd=root, env=env, check=True, stdout=subprocess.PIPE, text=True)
    artifacts = {}
    for line in result.stdout.splitlines():
        message = json.loads(line)
        if message.get('reason') == 'compiler-artifact' and message.get('executable'):
            artifacts[message['target']['name']] = Path(message['executable'])
    return artifacts


includes = []
if args.uapi:
    includes = ['-isystem', args.uapi / 'x86_64-linux-android', '-isystem', args.uapi]
run(['clang', '--target=x86_64-linux-gnu', '-ffreestanding', *includes, '-std=c11', '-Werror',
     '-c', root / 'tests/abi/x86_64-kvm.c', '-o', out / 'kvm-uapi.o'])
run(['clang', '--target=x86_64-linux-gnu', '-c', root / 'tests/abi/amd64-kvm-smoke.S',
     '-o', out / 'smoke.o'])
run([lld, '-flavor', 'gnu', '-m', 'elf_x86_64', '--image-base=0', '-Ttext=0x10000',
     '--oformat=binary', '-e', '_start', '-o', bundle / 'smoke.bin', out / 'smoke.o'])
run(['clang', '--target=x86_64-linux-gnu', '-c', root / 'tests/abi/amd64-kvm-context.S',
     '-o', out / 'context.o'])
run([lld, '-flavor', 'gnu', '-m', 'elf_x86_64', '--image-base=0', '-Ttext=0x10000',
     '--oformat=binary', '-e', '_start', '-o', bundle / 'context.bin', out / 'context.o'])
artifacts = cargo(['build', '-p', 'trames-execution', '--example', 'amd64-kvm-smoke',
                   '--example', 'amd64-kvm-context'])
shutil.copy2(artifacts['amd64-kvm-smoke'], bundle / 'amd64-kvm-smoke')
shutil.copy2(artifacts['amd64-kvm-context'], bundle / 'amd64-kvm-context')
commands = []
if args.abi_tests:
    artifacts = cargo(['test', '--no-run', '--lib', '-p', 'trames-execution', '-p', 'trames-kernel',
                       '-p', 'trames-elf', '-p', 'trames-linux'])
    for name in ['execution', 'kernel', 'elf', 'linux']:
        shutil.copy2(artifacts['trames_' + name], bundle / (name + '-tests'))
    commands += ['run_case ./execution-tests', 'run_case ./elf-tests',
                 'run_case ./kernel-tests', 'run_case ./linux-tests abi::',
                 'run_case ./linux-tests image::resource_tests::amd64_stack',
                 'run_case ./linux-tests vdso::']
commands += ['./amd64-kvm-smoke smoke.bin', './amd64-kvm-context context.bin']
run(['clang', '--target=x86_64-linux-gnu', '-c', root / 'tests/abi/amd64-kvm-interrupt.S',
     '-o', out / 'interrupt.o'])
run([lld, '-flavor', 'gnu', '-m', 'elf_x86_64', '--image-base=0', '-Ttext=0x10000',
     '--oformat=binary', '-e', '_start', '-o', bundle / 'interrupt.bin', out / 'interrupt.o'])
artifacts = cargo(['build', '-p', 'trames-execution', '--example', 'amd64-kvm-interrupt'])
shutil.copy2(artifacts['amd64-kvm-interrupt'], bundle / 'amd64-kvm-interrupt')
commands += ['./amd64-kvm-interrupt interrupt.bin']
run(['clang', '--target=x86_64-linux-gnu', '-c', root / 'tests/abi/amd64-kvm-exceptions.S',
     '-o', out / 'exceptions.o'])
run([lld, '-flavor', 'gnu', '-m', 'elf_x86_64', '--image-base=0', '-Ttext=0x10000',
     '--oformat=binary', '-e', '_start', '-o', bundle / 'exceptions.bin', out / 'exceptions.o'])
run(['clang', '--target=x86_64-linux-gnu', '-ffreestanding', *includes, '-std=c11', '-Werror',
     '-c', root / 'tests/abi/x86_64-signal.c', '-o', out / 'signal-uapi.o'])
artifacts = cargo(['build', '-p', 'trames-kernel', '--example', 'amd64-kvm-exceptions'])
shutil.copy2(artifacts['amd64-kvm-exceptions'], bundle / 'amd64-kvm-exceptions')
commands += ['./amd64-kvm-exceptions exceptions.bin']
if args.runtime:
    run(['clang', '--target=x86_64-linux-gnu', '-c', root / 'tests/abi/amd64-runtime-entry.S',
         '-o', out / 'runtime-user.o'])
    run([lld, '-flavor', 'gnu', '-m', 'elf_x86_64', '-T', root / 'tests/abi/amd64-runtime-entry.ld',
         '-o', bundle / 'runtime-user.elf', out / 'runtime-user.o'])
    artifacts = cargo(['build', '-p', 'trames-linux', '--example', 'amd64-kvm-runtime'])
    shutil.copy2(artifacts['amd64-kvm-runtime'], bundle / 'amd64-kvm-runtime')
    commands += ['./amd64-kvm-runtime smoke.bin runtime-user.elf']
(bundle / 'run-tests.sh').write_text('#!/bin/sh\nset -eu\ncd "$(dirname "$0")"\n'
                                    'sha256sum -c SHA256SUMS\n'
                                    'run_case() {\n'
                                    '  "$@" --list | awk \'/: test$/{found=1} END{exit !found}\'\n'
                                    '  "$@" --test-threads=1\n'
                                    '}\n' + '\n'.join(commands) + '\n')
(bundle / 'run-tests.sh').chmod(0o700)
names = ['amd64-kvm-smoke', 'smoke.bin', 'amd64-kvm-context', 'context.bin', 'run-tests.sh']
names += ['amd64-kvm-exceptions', 'exceptions.bin']
names += ['amd64-kvm-interrupt', 'interrupt.bin']
if args.abi_tests:
    names += [name + '-tests' for name in ['execution', 'kernel', 'elf', 'linux']]
if args.runtime:
    names += ['amd64-kvm-runtime', 'runtime-user.elf']
checksums = {name: hashlib.sha256((bundle / name).read_bytes()).hexdigest() for name in sorted(names)}
(bundle / 'SHA256SUMS').write_text(''.join(digest + '  ' + name + '\n' for name, digest in checksums.items()))
(out / 'build.json').write_text(json.dumps({'target': 'x86_64-unknown-linux-musl',
    'built_on': host, 'uapi_oracle': 'passed', 'sha256': checksums}, indent=2) + '\n')
print(f'Locally built bundle: {bundle}. Run run-tests.sh only within a bounded test service.')
