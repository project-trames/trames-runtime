#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Link the freestanding kernel with a one-shot transaction and inspect the final ELF."""
import argparse
import json
import os
import tempfile
from pathlib import Path
import platform
import re
import struct
import subprocess
import sys


def kernel_inputs(target, features, *, rebuild_core=False, opt_level=3, full=False):
    # Use Cargo's exact artifacts. A second manifest would resolve a different
    # lockfile, and building this as an example would add hosted dev dependencies.
    extra = ['-Zbuild-std=core,alloc', '-Zbuild-std-features=compiler-builtins-mem',
             '-Zjson-target-spec'] if rebuild_core else []
    products = ['-p', 'trames-elf', '-p', 'trames-net', '-p', 'trames-linux',
                '-p', 'trames-audio', '-p', 'trames-video', '-p', 'trames-accel', '-p', 'trames-vulkan', '-p', 'trames-session', '-p', 'trames-host'] if full else []
    stream = subprocess.check_output([
        'cargo', 'build', '--locked', '--release', '--lib', '-p', 'trames-kernel', *products,
        '--no-default-features', '--target', target, *features, *extra,
        '--message-format=json-render-diagnostics',
    ], text=True)
    args = [
        'rustc', '--edition=2021', '--target', target, '-Cpanic=abort',
        f'-Copt-level={opt_level}', '-Clto=thin', '-Crelocation-model=static', '-Dwarnings',
    ]
    if rebuild_core:
        args.append('-Zunstable-options')
    libs = set()
    image = None
    for message in map(json.loads, stream.splitlines()):
        if message['reason'] != 'compiler-artifact':
            continue
        name = message['target']['name']
        # Build-script executables are host tools on either target.
        if message['target']['kind'] == ['custom-build']:
            continue
        if name == 'trames_memory' and 'software-execution' in message['features']:
            raise RuntimeError(f"software memory projection linked into {target}: {message['features']}")
        if name in ('trames_kernel', 'trames_shared', 'trames_memory', 'trames_elf', 'trames_net', 'trames_linux', 'trames_vfs', 'smoltcp',
                    'trames_graphics', 'trames_audio', 'trames_video', 'trames_native', 'trames_accel', 'trames_vulkan', 'trames_engine', 'trames_session', 'trames_host') and set(message['features']) & {
            'default', 'hosted', 'std-locks', 'std',
        }:
            raise RuntimeError(f"host feature in {name} for {target}: {message['features']}")
        if full and name in ('trames_accel','trames_session') and (('guest-amd64' in message['features']) != target.startswith('x86_64')):
            raise RuntimeError(f"wrong {name} ABI for {target}: {message['features']}")
        if full and name == 'trames_kernel' and 'tasks' not in message['features']:
            raise RuntimeError(f"incomplete task resources for {target}: {message['features']}")
        if name == 'smoltcp' and not {'alloc', 'socket-tcp', 'socket-udp', 'socket-raw',
                                      'socket-icmp', 'proto-ipv4', 'proto-ipv6'} <= set(message['features']):
            raise RuntimeError(f"incomplete packet stack for {target}: {message['features']}")
        if name == 'hashbrown' and message['features']:
            raise RuntimeError(f"unexpected table features for {target}: {message['features']}")
        paths = list(map(Path, message['filenames']))
        # trames-net's build script uses cc on the build machine. Never add
        # its host libraries to the target dependency search path or allowlist.
        if full and name in ('cc', 'find_msvc_tools', 'shlex', 'serde_derive', 'proc_macro2',
                              'quote', 'syn', 'unicode_ident'):
            if not paths or any(target in p.parts for p in paths):
                raise RuntimeError(f'host build dependency in {target}: {paths}')
            if name == 'serde_derive':
                # rustc needs the host proc macro metadata when loading
                # serde's re-export. Never link a native object into the ELF.
                if message['target']['kind'] != ['proc-macro']:
                    raise RuntimeError('unexpected serde derive artifact')
                args.extend(['-L', f'dependency={paths[0].parent}'])
            continue
        if full and name in ('serde', 'serde_json', 'serde_core') and 'std' in message['features']:
            raise RuntimeError(f'host serialization dependency in {target}: {name}')
        libs.add(name)
        if name in ('trames_kernel', 'trames_memory', 'trames_elf', 'trames_net', 'trames_linux', 'trames_vfs', 'smoltcp',
                    'trames_graphics', 'trames_audio', 'trames_video', 'trames_native', 'trames_accel', 'trames_vulkan', 'trames_engine', 'trames_session', 'trames_host'):
            # Cargo republishes release/libtrames_kernel.rlib on every
            # feature switch. rustc runs after Cargo releases its build lock.
            # Use the exact sibling of this build's hashed metadata so a
            # simultaneous guest-entropy build cannot replace the archive.
            if name == 'trames_kernel':
                image = next(p for p in paths if p.suffix == '.rlib')
            archives = [p.with_suffix('.rlib') for p in paths
                        if p.suffix == '.rmeta' and p.stem.startswith(f'lib{name}-')]
            if len(archives) != 1 or not archives[0].is_file():
                raise RuntimeError(f'missing configuration-specific {name} archive: {paths}')
            paths = [p for p in paths if p.suffix != '.rlib'] + archives
        for path in paths:
            if path.suffix not in ('.rmeta', '.rlib'):
                continue
            # Some Cargo layouts keep full metadata in a separate .rmeta.
            args.extend(['-L', f'dependency={path.parent}'])
            if rebuild_core and name in ('core', 'alloc', 'compiler_builtins'):
                args.extend(['--extern', f'noprelude:{name}={path}'])
            if name in ('trames_kernel', 'trames_execution', 'trames_kernel_files', 'trames_shared', 'trames_memory', 'trames_elf', 'trames_net', 'trames_linux', 'trames_vfs', 'smoltcp',
                    'trames_graphics', 'trames_audio', 'trames_video', 'trames_native', 'trames_accel', 'trames_vulkan', 'trames_engine', 'trames_session', 'trames_host'):
                args.extend(['--extern', f'{name}={path}'])
    expected = {'hashbrown', 'smallvec', 'trames_kernel', 'trames_execution', 'trames_kernel_files', 'trames_kernel_net', 'trames_memory', 'trames_shared'}
    if full:
        expected.update(('bomalloc_core', 'trames_elf', 'trames_net', 'smoltcp', 'bitflags', 'byteorder',
                         'cfg_if', 'heapless', 'hash32', 'stable_deref_trait', 'managed',
                         'trames_linux', 'trames_vfs', 'trames_platform', 'trames_bridge',
                         'trames_graphics', 'trames_audio', 'trames_video', 'trames_native', 'trames_accel', 'trames_vulkan', 'trames_engine', 'trames_session', 'trames_host'))
        expected.update(('serde', 'serde_core', 'serde_json', 'itoa', 'memchr', 'zmij'))
    if full or 'guest-entropy' in features:
        # SHA-256 for VFS and the optional guest entropy provider.
        expected.update(('sha2', 'cfg_if', 'cpufeatures', 'digest', 'block_buffer',
                         'crypto_common', 'generic_array', 'typenum', 'version_check'))
    if any('guest-crng' in group.split(',') for group in features):
        expected.update(('rand_chacha', 'rand_core', 'ppv_lite86', 'zerocopy'))
    if rebuild_core:
        expected.update(('core', 'alloc', 'compiler_builtins'))
    if libs != expected or not image:
        raise RuntimeError(f'unexpected kernel link inputs for {target}: {libs}')
    return args, image.parent


def check_native_mm(args, folder):
    # Reuse the exact rlibs linked below, including Cargo's resolved features.
    # A missing dependency must fail the positive control, not pass the probe.
    command = [*args, '--crate-name', 'native_mm', '--crate-type', 'lib',
               '--emit', 'metadata', '-o', folder / 'native_mm.rmeta', '-']
    current = ('#![no_std]\nuse trames_memory::{Memory, TaskMemory};\n'
               'pub fn task(mm: &mut Memory) -> Option<TaskMemory> { mm.task_memory() }\n')
    subprocess.run(command, input=current, text=True, check=True)
    for name in ('View', 'Registry', 'Snapshot', 'parallel_view', 'commit_parallel'):
        if name[0].isupper():
            probe = f'pub type Old = trames_memory::parallel::{name};'
            missing = ('E0425', 'E0412', 'E0433')
        else:
            probe = f'pub fn old() {{ let _ = Memory::{name}; }}'
            missing = ('E0599',)
        result = subprocess.run(command, input=current + probe, text=True, capture_output=True)
        if not result.returncode or not any(f'error[{code}]' in result.stderr for code in missing):
            raise RuntimeError(f'expected missing hardware memory API {name}: {result.stderr}')


def build(target, features):
    args, directory = kernel_inputs(
        target, [*features, '-p', 'trames-vfs', '--features', 'trames-vfs/kernel-link'], full=True)
    image = directory / 'trames-kernel-link'
    source = Path(__file__).parent / 'src' / 'main.rs'
    # This one-shot test has no runtime provider or host syscall. Inject an
    # independent page per build, only into the standalone transaction.
    with tempfile.TemporaryDirectory() as tmp:
        check_native_mm(args, Path(tmp))
        entropy = Path(tmp).resolve() / 'entropy'
        entropy.write_bytes(os.urandom(4096))
        subprocess.run([*args, '-Clink-arg=-Ttests/abi/kernel-link/locals.ld', source, '-o', image],
                       env={**os.environ, 'TRAMES_LINK_ENTROPY': str(entropy)}, check=True)
    return image


def inspect_elf(image, arch):
    data = image.read_bytes()
    kind, machine, _, entry, phoff = struct.unpack_from('<HHIQQ', data, 16)
    if data[:6] != b'\x7fELF\x02\x01' or kind != 2 or machine != {'aarch64': 183, 'x86_64': 62}[arch]:
        raise RuntimeError(f'expected static {arch} ELF64 executable: {image}')
    stride, count = struct.unpack_from('<HH', data, 54)
    executable_entry = False
    for i in range(count):
        segment, flags, _, va, _, size = struct.unpack_from('<IIQQQQ', data, phoff + stride * i)
        if segment in (2, 3):  # PT_DYNAMIC / PT_INTERP
            raise RuntimeError(f'dynamic segment in {image}')
        if flags & 3 == 3:
            raise RuntimeError(f'writable and executable segment in {image}')
        if segment == 1 and flags & 1 and va <= entry < va + size:
            executable_entry = True
    if not executable_entry:
        raise RuntimeError(f'entry point outside executable code in {image}')


def inspect_locals(image, nm, cpus):
    # Executable keys use linker-resident memory. Verify the exact NOBITS
    # range including every replica, separately from any user ELF image.
    output = subprocess.check_output([nm, str(image)], text=True)
    symbols = {key: int(address, 16) for address, key in re.findall(
        r'^([0-9a-fA-F]+) [Bb] __trames_local_(begin|next|end)$', output, re.M)}
    start, second, end = (symbols[name] for name in ('begin', 'next', 'end'))
    if start % 128 or second % 128 or second <= start or end - start != cpus * (second - start):
        raise RuntimeError(f'invalid CPU-local alignment or stride in {image}')
    data = image.read_bytes()
    phoff = struct.unpack_from('<Q', data, 32)[0]
    step, count = struct.unpack_from('<HH', data, 54)
    for i in range(count):
        kind, flags, _, base, _, file_bytes, size = struct.unpack_from(
            '<IIQQQQQ', data, phoff + i * step)
        if kind == 1 and flags == 6 and base + file_bytes <= start and end <= base + size:
            return
    raise RuntimeError(f'CPU-local storage must be zero-filled, writable and non-executable: {image}')


# Only the Session board has this I/O map. The small bootstrap and
# instruction probes have different, deliberately instrumented contracts.
def check_session_io(symbol, asm):
    op, *operands = asm.split()
    if op in ('vmcall', 'vmmcall', 'cpuid', 'monitor', 'mwait'):
        raise RuntimeError(f'unexpected Session intercept in {symbol}: {asm}')
    if not re.fullmatch(r'(?:in|out)s?[bwl]?', op):
        return
    if op == 'outl' and len(operands) == 2 and operands[0] == '%eax,':
        port = operands[1]
        if port == '%dx' and 'notify_net' in (symbol or ''):
            return
        if port.startswith('$') and int(port[1:], 0) == 0xfb and 'release_ram' in (symbol or ''):
            # A single dedicated physical backing discard endpoint.
            return
        if port.startswith('$') and int(port[1:], 0) in (0xf4, 0xf7, 0xf8, 0xf9, 0xfa):
            # Terminal report, physical reseed, disk, console and graphics.
            return
    raise RuntimeError(f'unrecognized Session port in {symbol}: {asm}')


def inspect_code(image, arch, *, guest=False, simd=False, avx=False, cpus=None):
    libdir = subprocess.check_output(['rustc', '--print', 'target-libdir'], text=True).strip()
    tools = Path(libdir).parent / 'bin'
    suffix = '.exe' if sys.platform == 'win32' else ''
    nm = tools / ('llvm-nm' + suffix)
    dump = tools / ('llvm-objdump' + suffix)
    if not nm.exists() or not dump.exists():
        raise RuntimeError('install rustup component llvm-tools-preview for instruction checks')
    inspect_locals(image, nm, cpus if cpus is not None else (2 if guest else 3))
    if subprocess.check_output([nm, '-u', image], text=True).strip():
        raise RuntimeError(f'unresolved symbols in {image}')
    listing = subprocess.check_output([dump, '-d', '--no-show-raw-insn', image], text=True)
    # Screen the entire linked text, including compiler-provided memory helpers.
    # This is a regression check on disassembly, not an instruction verifier.
    if arch == 'aarch64':
        forbidden = re.compile(r'\b(?:[bhsdqvzp]\d+|fpcr|fpsr|ffr)\b|^f\w+|^sm(start|stop)\b', re.I)
        exit_op = 'svc'
    else:
        forbidden = re.compile(r'%(?:[xyz]?mm\d+|k[0-7]|st\b)|^(?:f\w+|vzero\w+|[vx]?(?:ld|st)mxcsr|x(?:save|rstor)\w*|emms)\b')
        exit_op = 'syscall'
    arm_guest = arch == 'aarch64' and guest
    save, restore = ('xsave64', 'xrstor64') if avx else ('fxsave64', 'fxrstor64')
    exits = []
    extended = []
    switches = []
    sme = []
    upper = []
    initial = []
    instructions = 0
    symbol = None
    for line in listing.splitlines():
        label = re.match(r'^[0-9a-f]+ <(.+)>:', line)
        if label:
            symbol = label[1]
        match = re.match(r'^\s*[0-9a-f]+:\s+(.+)', line)
        if not match:
            continue
        instructions += 1
        asm = match[1].split(' <', 1)[0]
        if arm_guest and symbol in ('restore_sme', 'save_sme') and re.match(
                r'^(?:smstart|smstop|(?:ldr|str)\s+(?:[zpq]\d+|za\[|zt0))', asm):
            sme.append((symbol, asm.split()[0]))
            continue
        if arm_guest and symbol == 'initial_fp' and forbidden.search(asm):
            initial.append(asm)
            continue
        if arm_guest and not simd and symbol in ('snapshot_fp', 'resume_fp') and forbidden.search(asm):
            switches.append((symbol, asm.split()[0]))
            continue
        if guest and symbol == 'initial_fp' and asm.split()[0] == restore:
            initial.append(asm)
            continue
        if guest and not simd and arch == 'x86_64' and cpus is not None and symbol in (
                'snapshot_ymm', 'resume_ymm') and forbidden.search(asm):
            upper.append((symbol, asm.split()[0]))
            continue
        if guest and not simd and symbol == 'snapshot_fp' and asm.split()[0] == save:
            switches.append(save)
            continue
        if guest and not simd and symbol == 'resume_fp' and asm.split()[0] == restore:
            switches.append(asm.split()[0])
            continue
        if simd and forbidden.search(asm):
            extended.append((symbol, asm.split()[0]))
        if '<unknown>' in asm or (not simd and forbidden.search(asm)):
            raise RuntimeError(f'unexpected instruction in {image}: {line}')
        if guest and cpus is not None and arch == 'x86_64' and asm.startswith(
                ('in', 'out', 'vm', 'cpuid', 'monitor', 'mwait')):
            check_session_io(symbol, asm)
        if asm.split()[0] in ('svc', 'hvc', 'smc', 'syscall', 'sysenter', 'int'):
            # The CPL0 deferral probe enters the guest's own IST1 gate.
            if guest and symbol == 'dispatch' and asm.split() == ['int', '$0x40']:
                continue
            exits.append((symbol, asm.split()[0]))
    if arm_guest:
        if cpus is not None:
            expected_sme = ([('restore_sme', op) for op in
                             ['smstart', 'ldr', 'ldr', 'smstart'] + ['ldr'] * 48] +
                            [('save_sme', op) for op in
                             ['str'] * 48 + ['smstop'] + ['ldr'] * 32 + ['str', 'str', 'smstop']])
            if sme != expected_sme:
                raise RuntimeError(f'unexpected SME handoff: {sme}')
        saved = [op for name, op in extended if name == 'sync_entry']
        integer = {'_start', 'unexpected', 'vectors', 'leave_vm', 'peer_entry', 'irq_entry', 'dispatch_irq'}
        if len(initial) != 34 or exits or any(name in integer for name, _ in extended):
            raise RuntimeError(f'unexpected ARM boot or exit instructions: {initial}, {exits}')
        expected = ['stp'] * 16 + ['mrs'] * 2 + ['msr'] * 4 + ['ldp'] * 16 if simd else []
        transfer = [] if simd else (
            [('snapshot_fp', 'stp')] * 16 + [('snapshot_fp', 'mrs')] * 2 +
            [('resume_fp', 'msr')] * 2 + [('resume_fp', 'ldp')] * 16)
        if saved != expected or switches != transfer:
            raise RuntimeError(f'unexpected ARM FP handoff: {saved}, {switches}')
        print(f'{arch}: inspected {instructions} instructions, no hypercalls')
        return
    if guest and cpus is not None and arch == 'x86_64':
        expected = ([('snapshot_ymm', 'vextractf128')] * 16 +
                    [('snapshot_ymm', 'vzeroupper')] + [('resume_ymm', 'vinsertf128')] * 16)
        if upper != expected:
            raise RuntimeError(f'unexpected YMM transfer: {upper}')
    if guest and len(initial) != 1:
        raise RuntimeError(f'unexpected boot FP restore: {initial}')
    if guest and not simd and switches != [save, restore]:
        raise RuntimeError(f'unexpected task FP handoff: {switches}')
    if simd:
        for name in ('syscall_entry', 'page_entry', 'timer_return', 'secondary_idle', 'remote_fault'):
            ops = [op for sym, op in extended if sym == name]
            if not ops or ops[0] != save or ops[-1] != restore:
                raise RuntimeError(f'unprotected vector state in {name}: {ops}')
        if any(sym in ('_start', 'revoke_entry', 'promote_entry', 'acknowledged', 'reschedule_entry', 'timer_entry', 'wake_entry', 'spurious', 'double_fault') for sym, _ in extended):
            raise RuntimeError('unexpected vector instruction during boot or interrupt')
    if exits != ([] if guest else [('_start', exit_op)]):
        raise RuntimeError(f'unexpected host calls in {image}: {exits}')
    status = 'no Linux calls' if guest else 'only the test exit enters Linux'
    print(f'{arch}: inspected {instructions} instructions, {status}')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--instructions', action='store_true')
    parser.add_argument('--run-native', action='store_true', help='execute matching ELF on Linux')
    args = parser.parse_args()
    ran = False
    for target, features in [
        ('aarch64-unknown-none-softfloat', []),
        ('x86_64-unknown-none', ['--features', 'guest-amd64']),
    ]:
        arch = target.split('-')[0]
        image = build(target, features)
        inspect_elf(image, arch)
        print(f'{arch}: linked {image}')
        if args.instructions:
            inspect_code(image, arch)
        if args.run_native and sys.platform == 'linux' and platform.machine() == arch:
            subprocess.run([image], check=True, timeout=10)
            print(f'{arch}: native transaction passed')
            ran = True
    if args.run_native and not ran:
        parser.error('--run-native needs Linux on aarch64 or x86_64')


if __name__ == '__main__':
    main()
