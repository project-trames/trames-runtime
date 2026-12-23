#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Reject interpreter or platform dependencies in the common Linux runtime."""
import json
import subprocess
import sys
from pathlib import Path

subprocess.run([sys.executable, str(Path(__file__).with_name("check-session-completion.py"))], check=True)
subprocess.run([sys.executable, str(Path(__file__).with_name("check-host-execution.py"))], check=True)

metadata = json.loads(subprocess.check_output(
    ['cargo', 'metadata', '--format-version', '1', '--locked'], text=True))
names = {p['id']: p['name'] for p in metadata['packages']}
nodes = {n['id']: n for n in metadata['resolve']['nodes']}
ids = {p['name']: p['id'] for p in metadata['packages'] if p['name'].startswith('trames-')}

def closure(name):
    pending, found = [ids[name]], set()
    while pending:
        identity = pending.pop()
        if identity in found:
            continue
        found.add(identity)
        pending.extend(d['pkg'] for d in nodes[identity]['deps']
                       if any(k['kind'] is None for k in d['dep_kinds']))
    return {names[i] for i in found}

for name in ['trames-kvm', 'trames-platform', 'trames-kernel', 'trames-linux', 'trames-memory', 'trames-elf', 'trames-distro', 'trames-host', 'trames-engine', 'trames-session', 'trames-hvf', 'trames-mac', 'trames-whpx', 'trames-windows', 'trames-win-gpu', 'trames-linux-app']:
    if name not in ids:
        continue
    forbidden = closure(name) & {'trames-cpu', 'trames-compute', 'trames-interpreter', 'trames-host-compute', 'trames-jit', 'trames-jit-v2', 'trames-core', 'trames-ffi'}
    assert not forbidden, (name, 'depends on the interpreter/product:', sorted(forbidden))
if 'trames-host' in ids:
    assert not closure('trames-host') & {'trames-cli-common', 'trames-hvf', 'trames-mac'}, 'host transports must remain independent of CLI/product/CPU backends'
assert closure('trames-execution') == {'trames-execution'}
for architecture_crate in ['trames-x86_64', 'trames-aarch64']:
    if architecture_crate in ids:
        # Architecture tables retain only canonical Memory owners, never
        # Linux policy or a hardware/product transport.
        architecture = {name for name in closure(architecture_crate) if name.startswith('trames-')}
        assert architecture == {architecture_crate, 'trames-execution', 'trames-memory', 'trames-platform', 'trames-shared'}, architecture
for name in ['trames-kernel', 'trames-linux', 'trames-memory', 'trames-elf', 'trames-distro', 'trames-host', 'trames-engine', 'trames-session']:
    if name not in ids:
        continue
    assert not closure(name) & {'trames-hvf', 'trames-mac'}, (name, 'depends on a hardware/product transport')
if 'trames-kvm' in ids:
    forbidden = {'trames-interpreter', 'trames-jit-v2', 'trames-hvf', 'trames-whpx', 'trames-session', 'trames-core', 'trames-cli-common'}
    assert not closure('trames-kvm') & forbidden, ('KVM transport depends on an interpreter/product/dispatcher', closure('trames-kvm') & forbidden)
for name in ['trames-kernel', 'trames-linux', 'trames-memory', 'trames-session', 'trames-host', 'trames-core']:
    if name in ids:
        assert 'trames-kvm' not in closure(name), (name, 'depends on KVM transport')
for name in ['trames-vfs', 'trames-kernel']:
    if name in ids:
        assert 'trames-kernel-files' in closure(name), (name, 'missing common FD table')
if 'trames-kernel-files' in ids:
    assert closure('trames-kernel-files') == {'trames-kernel-files'}
for name in ['trames-net', 'trames-kernel']:
    if name in ids:
        assert 'trames-kernel-net' in closure(name), (name, 'missing common socket ABI')
if 'trames-kernel-net' in ids:
    assert closure('trames-kernel-net') == {'trames-kernel-net'}
members = {names[i] for i in metadata['workspace_members']}
# Resolve one package and one target at a time. The workspace has mixed
# binaries and dev-dependencies intentionally enable the software executor.
def check_memory_features(package, target, *, amd64=False, software=False):
    if package not in members:
        return
    args = ['cargo', 'tree', '--locked', '-p', package, '--target', target,
            '-e', 'features,no-dev', '--prefix', 'none', '--format', '{p} {f}']
    if amd64:
        args.extend(['--features', 'guest-amd64'])
    rows = subprocess.check_output(args, text=True).splitlines()
    selected = [row for row in rows if row.startswith('trames-memory v')]
    assert selected, (package, target, 'missing common memory dependency')
    active = any('software-execution' in row for row in selected)
    assert active == software, (package, target, selected)

check_memory_features('trames-session', 'aarch64-unknown-none-softfloat')
check_memory_features('trames-session', 'x86_64-unknown-none', amd64=True)
for target in ['aarch64-unknown-linux-gnu', 'x86_64-unknown-linux-gnu']:
    check_memory_features('trames-kvm', target, amd64=target.startswith('x86_64-'))
check_memory_features('trames-hvf', 'aarch64-apple-darwin')
check_memory_features('trames-whpx', 'x86_64-pc-windows-msvc')
for package in ['trames-interpreter', 'trames-jit-v2']:
    check_memory_features(package, 'aarch64-unknown-linux-gnu', software=True)

common = {'trames-platform', 'trames-engine', 'trames-session', 'trames-native', 'trames-accel', 'trames-vulkan', 'trames-video', 'trames-audio', 'trames-graphics', 'trames-execution', 'trames-kernel', 'trames-kernel-files', 'trames-kernel-net', 'trames-memory', 'trames-elf', 'trames-linux', 'trames-vfs', 'trames-net', 'trames-distro', 'trames-bridge', 'trames-shared', 'trames-wayland', 'trames-control', 'trames-host'}
if 'trames-core' in members:
    assert not members & common
    assert {'trames-cpu', 'trames-linux', 'trames-execution', 'trames-kernel'} <= closure('trames-core')
    assert 'trames-session' in closure('trames-core')
    assert not closure('trames-core') & {'trames-hvf', 'trames-mac'}
elif 'trames-mac' in members:
    assert members == {'trames-hvf', 'trames-mac'}
    assert {'trames-hvf', 'trames-linux', 'trames-kernel'} <= closure('trames-mac')
elif 'trames-linux-app' in members:
    assert members == {'trames-linux-app'}
    assert {'trames-kvm', 'trames-linux', 'trames-kernel', 'trames-session'} <= closure('trames-linux-app')
    assert not closure('trames-linux-app') & {'trames-hvf', 'trames-mac', 'trames-whpx', 'trames-windows'}
elif 'trames-windows' in members:
    assert members == {'trames-whpx', 'trames-windows', 'trames-win-gpu'}
    assert {'trames-whpx', 'trames-x86_64', 'trames-linux', 'trames-kernel'} <= closure('trames-windows')
    assert not closure('trames-windows') & {'trames-hvf', 'trames-mac'}
else:
    assert members == common | {'trames-interpreter', 'trames-host-compute', 'trames-jit-v2', 'trames-x86_64', 'trames-aarch64', 'trames-kvm'}, members
    # The full workspace unifies features. Resolve the kernel alone so hosted
    # dependencies cannot enter the freestanding build via either ABI.
    for target, features in [
        ('aarch64-unknown-none-softfloat', []),
        ('x86_64-unknown-none', ['--features', 'guest-amd64']),
    ]:
        options = ['--locked', '-p', 'trames-kernel', '--no-default-features',
                   '--target', target, *features]
        tree = subprocess.check_output(
            ['cargo', 'tree', *options, '--prefix', 'none', '-e', 'normal,build'],
            text=True)
        packages = {line.split()[0] for line in tree.splitlines() if line.strip()}
        assert packages == {'hashbrown', 'smallvec', 'trames-execution', 'trames-kernel', 'trames-kernel-files', 'trames-kernel-net', 'trames-memory', 'trames-shared'}, (target, tree)
    # Check cfg branches and test code as well as the active host target.
    subprocess.run(['cargo', 'run', '--quiet', '--locked',
                    '--manifest-path', 'tests/abi/kernel-std/Cargo.toml',
                    '--target-dir', 'target/std-audit', '--', '--check'], check=True)
    if '--freestanding' in sys.argv:
        extra = [flag for flag in ('--instructions', '--run-native') if flag in sys.argv]
        subprocess.run([sys.executable, 'tests/abi/kernel-link/check.py', *extra], check=True)
if 'trames-hvf' in members or 'trames-whpx' in members:
    # Run the paired Runtime's scanner from the product source root.
    manifest = Path(__file__).resolve().parents[1] / 'tests/abi/kernel-std/Cargo.toml'
    subprocess.run(['cargo', 'run', '--quiet', '--locked', '--manifest-path', str(manifest),
                    '--target-dir', 'target/std-audit', '--', '--check-native-mm'], check=True)
print('Project boundaries verified: common runtime, interpreter and native product compositions')

assert 'trames-jit' not in ids, 'retired JIT must not return to the dependency graph'
assert not (Path(__file__).resolve().parents[1] / 'crates/trames-jit').exists()
