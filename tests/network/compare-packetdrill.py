#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Recheck the four strict packetdrill runs and write a compact evidence table."""
import argparse
import collections
import csv
import hashlib
import json
from pathlib import Path
import runpy
import tempfile

HERE = Path(__file__).resolve().parent
RUNNER = runpy.run_path(str(HERE / 'run-packetdrill.py'))
PLATFORMS = ('native', 'kvm', 'mac-hosted', 'mac-guest')


def require(value, reason):
    if not value:
        raise ValueError(reason)


def read(path):
    return json.loads(path.read_text())


def check_case(root, case, result, scratch, reference):
    label = str(root) + '/' + case['name']
    require(result['case'] == case['name'] and result['kind'] == case['kind'], label)
    stem = root / 'logs' / result['log_stem']
    stderr = stem.with_suffix('.stderr').read_text(errors='replace')
    require(stderr == result['error'], label + ' stderr differs')
    trace = RUNNER['packets'](stem.with_suffix('.hex'), scratch)
    require(trace and scratch.read_bytes() == stem.with_suffix('.pcap').read_bytes(),
            label + ' PCAP differs from wire log')
    family = int(case['ip_version'][-1])
    require(all(row['ip_version'] == family for row in trace), label + ' IP family')
    counts = collections.Counter(row['direction'] for row in trace)
    require(dict(counts) == result['packets'], label + ' packet counts')
    # Live ISNs, timing and addresses vary. The order of injected and observed
    # packets (including packetdrill's final cleanup packet) must agree.
    directions = tuple(row['direction'] for row in trace)
    require(reference.setdefault(case['name'], directions) == directions,
            label + ' packet order differs from native Linux')
    expected = 'expected_failure' if case['kind'] == 'negative_control' else 'passed'
    status = RUNNER['outcome'](case, result['code'], result['status'] == 'timeout',
                               counts, stderr, trace)
    require(status == result['status'] == expected, f'{label} {status}')
    return status, counts['inject'], counts['observed']


def collect(roots, extended):
    require(len(roots) == len(PLATFORMS), 'one directory per platform required')
    sha = RUNNER['sha']
    scripts = RUNNER['load_scenarios'](extended, None)
    cases = [dict(c, sha256=hashlib.sha256(body).hexdigest()) for c, body in scripts]
    rows = [[case['name'], case['sha256']] for case in cases]
    header = ['case', 'script_sha256']
    reports = {}
    binary = None
    reference = {}
    with tempfile.TemporaryDirectory() as temp:
        scratch = Path(temp) / 'check.pcap'
        for platform, root in zip(PLATFORMS, roots):
            plan = read(root / 'plan.json')
            require(plan['platform'] == platform, f'expected {platform} in {root}')
            require(plan['mode'] == 'software' and plan['strict_packet_matching']
                    and not plan['offload_coverage'] and plan['tolerance_usecs'] == 50000,
                    'unexpected matching mode or tolerance')
            require(plan['cases'] == cases and plan['generator_sha256'] == sha(HERE / 'packet_cases.py'),
                    platform + ' scripts differ from the current matrix')
            build = plan['build']
            require(build['upstream'] == read(HERE / 'packetdrill-source.json'), 'source pin')
            binary = binary or build['binary_sha256']
            require(build['binary_sha256'] == binary, 'packetdrill executable differs')
            results = read(root / 'results.json')
            summary = read(root / 'summary.json')
            require(summary['complete'] and len(results) == len(cases)
                    and summary['completed'] == summary['selected'] == len(cases)
                    and summary['counts'] == dict(collections.Counter(r['status'] for r in results)),
                    platform + ' incomplete or inconsistent summary')
            evidence = hashlib.sha256()
            for index, (case, result, row) in enumerate(zip(cases, results, rows)):
                require(result['log_stem'] == f'case-{index:03d}',
                        platform + ' log index does not match ' + case['name'])
                require(sha(root / 'scripts' / case['script']) == case['sha256'], case['name'])
                row.extend(check_case(root, case, result, scratch, reference))
                evidence.update(hashlib.sha256(scratch.read_bytes()).digest())
            header.extend(platform + '_' + field for field in ('status', 'inject', 'observed'))
            reports[platform] = dict(counts=summary['counts'], runner_sha256=plan['runner_sha256'],
                                     driver_sha256=plan['driver_sha256'], plan_sha256=sha(root / 'plan.json'),
                                     ordered_pcap_hashes_sha256=evidence.hexdigest())
    return [header, *rows], dict(packetdrill_sha256=binary, runs=reports)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for platform in PLATFORMS:
        parser.add_argument('--' + platform, type=Path, required=True)
    parser.add_argument('--extended', action='store_true')
    parser.add_argument('--out', type=Path, required=True)
    args = parser.parse_args()
    roots = [getattr(args, p.replace('-', '_')) for p in PLATFORMS]
    table, report = collect(roots, args.extended)
    args.out.mkdir(parents=True, exist_ok=False)
    with (args.out / 'packetdrill.csv').open('w', newline='') as stream:
        csv.writer(stream, lineterminator='\n').writerows(table)
    (args.out / 'packetdrill.json').write_text(json.dumps(report, indent=2) + '\n')
    print(f'Checked {len(table) - 1} scenarios on {len(roots)} platforms')


if __name__ == '__main__':
    main()
