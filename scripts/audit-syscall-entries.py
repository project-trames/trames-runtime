#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Inventory explicit syscall entry paths, NOT full Linux ABI conformance.

Read-only source audit. Accept only known dispatcher forms; a changed source
anchor fails instead of silently certifying a partial inventory. Dynamic
predicates and the retained restart path are included separately. No syscalls
are probed with invented arguments. Use --source for an architecture worktree.
"""
import argparse
import hashlib
import json
from pathlib import Path
import re
import subprocess


def numbers(pattern):
    pattern = pattern.removeprefix('number @ ').strip().strip('()')
    result = set()
    for branch in pattern.split('|'):
        if not re.fullmatch(r'\s*\d+(?:\.\.=\d+)?\s*', branch):
            raise ValueError('Unrecognized syscall pattern: ' + pattern)
        ends = [int(n) for n in branch.strip().split('..=')]
        result.update(range(ends[0], ends[-1]+1))
    return result


def audit(root, amd64_header=None):
    sources, evidence = {}, {}
    def read(path):
        text = (root/path).read_text()
        sources[path] = hashlib.sha256(text.encode()).hexdigest()
        return text
    def span(path, starts, end):
        text = read(path)
        found = [s for s in starts if s in text]
        if len(found) != 1 or text.count(found[0]) != 1:
            raise ValueError('Dispatcher anchor changed: ' + path)
        offset = text.index(found[0]) + len(found[0])
        stop = text.index(end, offset)
        return text[offset:stop], text[:offset].count('\n')+1
    def arms(path, starts, end, indent):
        text, line_number = span(path, starts, end)
        found = {}
        for i, line in enumerate(text.splitlines()):
            if re.match(r'^ {'+str(indent)+r'}(?:\d|number @)', line):
                pattern = line.strip().split('=>')[0].split(' if ')[0].strip()
                for n in numbers(pattern):
                    found.setdefault(n, []).append(f'{path}:{line_number+i}')
        if not found:
            raise ValueError('No numeric syscall arms: ' + path)
        return found
    def merge(entries):
        for n, refs in entries.items():
            evidence.setdefault(n, []).extend(refs)
    merge(arms('crates/trames-linux/src/state.rs', ['pub fn has_syscall;'], '@fallback', 12))
    merge(arms('crates/trames-session/src/process.rs', ['pub(super) fn has_session_syscall;'], '@fallback', 12))
    merge(arms('crates/trames-session/src/worker_syscalls.rs',
               ['let result = match crate::profile::number(cpu) {',
                'let result = match cpu.x(8) as u32 {'], '_ if self.unknown_entry', 12))
    for path, start in [
        ('crates/trames-linux/src/credentials.rs', 'pub fn credential_entry('),
        ('crates/trames-kernel/src/scheduling.rs', 'pub fn call(number:'),
        ('crates/trames-linux/src/direct/aio.rs', 'pub fn aio_call('),
    ]:
        text, line = span(path, [start], '\n}') if 'aio' not in path else span(path, [start], '\n    }')
        predicate = re.search(r'matches!\(number, ([0-9. =|]+)\)', text)
        if predicate is None:
            raise ValueError('Dynamic syscall predicate changed: ' + path)
        selected = numbers(predicate.group(1))
        selected.update(int(n) for n in re.findall(r'number == (\d+)', text))
        merge({n: [f'{path}:{line}'] for n in selected})
    # restart_syscall is accepted through a retained Job, not a numeric arm.
    path = 'crates/trames-session/src/syscall_dispatch.rs'
    text = read(path)
    marker = 'if let Some(wait) = restart_wait {'
    if marker not in text or 'job.restart_wait.take()' not in text:
        raise ValueError('Retained restart path changed')
    merge({128: [f'{path}:{text[:text.index(marker)].count(chr(10))+1}']})
    names_path = 'crates/trames-vfs/src/syscall_names.rs'
    names = {int(n): name for n, name in re.findall(r'(\d+) => "([^"]+)"', read(names_path))}
    def rows(names, found):
        return [dict(number=n, name=name, entry_found=n in found, evidence=found.get(n, []))
                for n, name in sorted(names.items())]
    arm = rows(names, evidence)
    report = dict(schema_version=1, scope='source_entry_presence_not_semantic_completeness',
                  source_revision=subprocess.check_output(['git', '-C', str(root), 'rev-parse', 'HEAD'], text=True).strip(),
                  source_sha256=sources,
                  aarch64=dict(inventory='pinned Linux v6.12 AArch64 names', total=len(arm),
                               entries=sum(r['entry_found'] for r in arm), syscalls=arm),
                  limitations=[
                      'An entry includes partial implementations, argument restrictions and conditional paths.',
                      'This is a reviewed textual source audit, not compiler reachability or runtime conformance proof.',
                      'Known numeric dispatchers, dynamic predicates and retained restart are covered; new dispatcher forms require audit review.',
                      'No complete/partial/fixed-return semantic split is inferred from an entry or a successful test.',
                  ])
    abi = root/'crates/trames-linux/src/abi.rs'
    if abi.is_file():
        x = arms('crates/trames-linux/src/abi.rs', ['fn decode(entry:'], 'Decoded::Shared(SharedCall', 8)
        y = arms('crates/trames-linux/src/abi/session.rs', ['let number = match entry.dispatch_number()'], 'SessionCall {', 12)
        for n, refs in y.items():
            x.setdefault(n, []).extend(refs)
        amd = dict(entries=len(x), numbers=sorted(x))
        if amd64_header:
            header = amd64_header.read_text()
            names = {int(n): name for name, n in re.findall(r'^#define __NR_(\w+) (\d+)$', header, re.M)}
            if not names or x.keys()-names.keys():
                raise ValueError('AMD64 header does not contain all adapted numbers')
            amd.update(inventory=str(amd64_header), inventory_sha256=hashlib.sha256(header.encode()).hexdigest(),
                       total=len(names), syscalls=rows(names, x))
        report['amd64'] = amd
    return report


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--source', type=Path, default=Path(__file__).resolve().parents[1])
    parser.add_argument('--amd64-header', type=Path)
    parser.add_argument('--output', type=Path, required=True)
    args = parser.parse_args()
    report = audit(args.source.resolve(), args.amd64_header)
    args.output.write_text(json.dumps(report, indent=2)+'\n')
    for arch in ('aarch64', 'amd64'):
        if arch in report:
            print(arch, report[arch]['entries'], 'entries;', report[arch].get('total', 'unprovided'), 'inventory numbers')


if __name__ == '__main__':
    main()
