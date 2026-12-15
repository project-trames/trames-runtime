#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Freeze a complete existing batch and compare each outcome across deployments."""
import argparse
from collections import Counter
import hashlib
import json
from pathlib import Path
import struct
import tarfile


def digest(data):
    return hashlib.sha256(data).hexdigest()


def inventory(plan, results):
    selection = {}
    for suite in plan['suites']:
        name = suite['name']
        if not name or Path(name).name != name:
            raise ValueError('invalid suite name')
        if name in selection or not suite['cases'] or len(set(suite['cases'])) != len(suite['cases']):
            raise ValueError(f'empty or duplicate selection in {name}')
        selection[name] = dict.fromkeys(suite['cases'])
    if not selection:
        raise ValueError('empty plan')
    for row in results:
        name, case = row['suite'], row['case']
        if case not in selection.get(name, {}) or selection[name][case] is not None:
            raise ValueError(f'unexpected or repeated case {name}/{case}')
        if not isinstance(row['status'], str) or not row['status']:
            raise ValueError(f'invalid status {name}/{case}')
        selection[name][case] = row['status']
    for name, cases in selection.items():
        if None in cases.values():
            raise ValueError(f'incomplete results for {name}')
    return selection


def verify_inputs(binaries, suites, arch):
    expected = {s['name'] + '_test': s['sha256'] for s in suites}
    seen = set()

    def check(name, data):
        if name in seen or digest(data) != expected[name]:
            raise ValueError(f'duplicate or changed binary {name}')
        if len(data) < 20 or data[:6] != b'\x7fELF\x02\x01' or struct.unpack_from('<H', data, 18)[0] != arch:
            raise ValueError(f'wrong ELF architecture {name}')
        seen.add(name)

    if binaries.is_dir():
        for name in expected:
            check(name, (binaries / name).read_bytes())
    else:
        with tarfile.open(binaries, 'r|*') as archive:
            for item in archive:
                path = Path(item.name)
                if path.parent == Path('bin') and path.name in expected:
                    if not item.isfile():
                        raise ValueError(f'not a regular file {path}')
                    check(path.name, archive.extractfile(item).read())
    if missing := expected.keys() - seen:
        raise ValueError(f'missing binaries {sorted(missing)}')


def freeze(plan_file, result_file, binaries, arch):
    raw_plan, raw_results = plan_file.read_bytes(), result_file.read_bytes()
    plan = json.loads(raw_plan)
    outcomes = inventory(plan, json.loads(raw_results))
    verify_inputs(binaries, plan['suites'], {'aarch64': 183, 'x86_64': 62}[arch])
    counts = Counter(status for cases in outcomes.values() for status in cases.values())
    return dict(arch=arch, plan_sha256=digest(raw_plan), results_sha256=digest(raw_results),
                suites=len(outcomes), counts=counts, plan=plan, outcomes=outcomes)


def selection_key(run):
    # Bind each status to a specific case, not its position in the batch.
    suites = sorted((s['name'], s['sha256'], sorted(s['cases'])) for s in run['plan']['suites'])
    return digest(json.dumps(suites, separators=(',', ':')).encode())


def compact(run):
    keys = ('arch', 'plan_sha256', 'results_sha256', 'suites', 'counts')
    summary = {k: run[k] for k in keys}
    summary['configuration'] = {k: v for k, v in run['plan'].items() if k != 'suites'}
    summary['selection_sha256'] = selection_key(run)
    alphabet = {v: str(i) for i, v in enumerate(sorted(run['counts']))}
    if len(alphabet) > 10:
        raise ValueError('too many outcome types')
    summary['codes'] = {code: name for name, code in alphabet.items()}
    summary['statuses'] = {
        name: ''.join(alphabet[cases[case]] for case in sorted(cases))
        for name, cases in run['outcomes'].items()
    }
    return summary


def expand(lock, run):
    if lock['arch'] != run['arch'] or lock['selection_sha256'] != selection_key(run):
        raise ValueError('different ABI, binary or case selection')
    if lock['statuses'].keys() != run['outcomes'].keys():
        raise ValueError('missing or extra suite in baseline')
    outcomes = {}
    for suite, cases in run['outcomes'].items():
        codes = lock['statuses'][suite]
        if len(codes) != len(cases):
            raise ValueError(f'incomplete baseline for {suite}')
        outcomes[suite] = {case: lock['codes'][code] for case, code in zip(sorted(cases), codes)}
    counts = Counter(status for cases in outcomes.values() for status in cases.values())
    if counts != lock['counts']:
        raise ValueError('inconsistent baseline totals')
    return dict(arch=lock['arch'], outcomes=outcomes,
                plan=dict(lock['configuration'], suites=run['plan']['suites']))


def changes(old, new):
    if old['arch'] != new['arch']:
        raise ValueError('cross-ABI comparison')

    def inputs(run):
        return {s['name']: s['sha256'] for s in run['plan']['suites']}

    if inputs(old) != inputs(new):
        raise ValueError('different binary selection')
    for name in sorted(old['outcomes']):
        left, right = old['outcomes'][name], new['outcomes'][name]
        for case in sorted(left.keys() | right.keys()):
            if left.get(case) != right.get(case):
                yield dict(suite=name, case=case, previous=left.get(case), current=right.get(case))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--arch', choices=('aarch64', 'x86_64'), required=True)
    for name in ('plan', 'results', 'binaries', 'output'):
        parser.add_argument('--' + name, type=Path, required=True)
    parser.add_argument('--baseline', type=Path)
    parser.add_argument('--compact', action='store_true', help='store a portable baseline')
    args = parser.parse_args()
    if args.compact and args.baseline:
        parser.error('a comparison needs a full output')
    run = freeze(args.plan, args.results, args.binaries, args.arch)
    summary = {k: v for k, v in run.items() if k not in ('plan', 'outcomes')}
    if args.baseline:
        old = json.loads(args.baseline.read_bytes())
        if 'selection_sha256' in old:
            old = expand(old, run)
        summary['changed_configuration'] = sorted(
            key for key in old['plan'].keys() | run['plan'].keys()
            if key != 'suites' and old['plan'].get(key) != run['plan'].get(key))
        run['changed_configuration'] = summary['changed_configuration']
        run['changes'] = list(changes(old, run))
        summary['lost_passes'] = sum(c['previous'] == 'passed' for c in run['changes'])
        summary['changed_selection'] = sum(None in (c['previous'], c['current']) for c in run['changes'])
    with args.output.open('x') as out:
        json.dump(compact(run) if args.compact else run, out, sort_keys=True, indent=2)
        out.write('\n')
    print(json.dumps(summary, sort_keys=True))
    if summary.get('lost_passes') or summary.get('changed_selection'):
        raise SystemExit(1)


if __name__ == '__main__':
    main()
