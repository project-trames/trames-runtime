#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Audit exported gVisor selection and artifacts without executing guest code.

Selection integrity is distinct from upstream coverage and syscall conformance.
Old records can be checked, but cannot retroactively prove a build's exit status
or the original hashes of helpers which were never recorded.
"""
import argparse
from collections import Counter
import hashlib
import json
from pathlib import Path


def digest(path):
    h = hashlib.sha256()
    with path.open('rb') as source:
        for chunk in iter(lambda: source.read(1024 * 1024), b''):
            h.update(chunk)
    return h.hexdigest()


def audit(binaries, inventory=None):
    root = binaries.parent
    record = json.loads((root/'build-record.json').read_text())
    errors, limitations = [], []
    if record.get('schema_version', 1) >= 2:
        for key in ('selected_suites', 'build_exit_code', 'unavailable', 'runfiles',
                    'missing_runfiles', 'selection_complete'):
            if key not in record:
                errors.append('Build record lacks required field: ' + key)
    graph = None
    if record.get('expanded'):
        if (root/'expanded.json').is_file():
            graph = json.loads((root/'expanded.json').read_text())
        else:
            errors.append('Expanded build has no expanded.json')
    def names(rows, key, label):
        counts = Counter(row[key] for row in rows)
        errors.extend(label + ' duplicate: ' + name for name, count in counts.items() if count > 1)
        return set(counts)
    built = names(record['binaries'], 'suite', 'Build record')
    selected = names(graph['suites'], 'name', 'Graph') if graph else set(record.get('selected_suites', built))
    if not selected:
        errors.append('Empty test selection')
    if built != selected:
        errors.append('Selected/built mismatch: missing=' + str(sorted(selected-built)) + ', extra=' + str(sorted(built-selected)))
    if 'selected_suites' in record and set(record['selected_suites']) != selected:
        errors.append('Build selection differs from graph')
    if record.get('unavailable'):
        errors.append('Build reports unavailable tests: ' + str(record['unavailable']))
    if 'build_exit_code' not in record:
        limitations.append('Legacy record has no build exit status')
    elif record['build_exit_code'] != 0:
        errors.append('Build exited with status ' + str(record['build_exit_code']))
    if record.get('selection_complete') is False:
        errors.append('Build records incomplete selection')
    artifacts = []
    def check(path, identity, expected=None):
        try:
            actual = digest(path)
            artifacts.append(dict(identity=identity, sha256=actual, bytes=path.stat().st_size))
            if expected is not None and actual != expected:
                errors.append('Hash mismatch: ' + identity)
        except OSError as error:
            errors.append('Missing/unreadable artifact: ' + identity + ': ' + str(error))
    for entry in record['binaries']:
        check(binaries/(entry['suite']+'_test'), entry['suite'], entry['sha256'])
    if 'peer_fixture' in record:
        check(binaries/'peer-fixture','peer-fixture',record['peer_fixture']['sha256'])
    helpers = {row['path']: row for row in record.get('runfiles', [])}
    names(record.get('runfiles', []), 'path', 'Runfile record')
    required = names(graph['runfiles'], 'path', 'Graph runfiles') if graph else set(helpers)
    if graph and 'runfiles' in record and set(helpers) != required:
        errors.append('Recorded helpers differ from required graph runfiles')
    if record.get('missing_runfiles'):
        errors.append('Build reports missing runfiles: ' + str(record['missing_runfiles']))
    if required and 'runfiles' not in record:
        limitations.append('Legacy helpers have no original hashes; presence and current hashes only')
    for name in sorted(required):
        check(binaries/'runfiles/_main'/name, name, helpers.get(name, {}).get('sha256'))
    case_counts = None
    if inventory is not None:
        groups = names(inventory['groups'], 'suite', 'Inventory')
        if groups != selected:
            errors.append('Inventory/selection mismatch: missing=' + str(sorted(selected-groups)) + ', extra=' + str(sorted(groups-selected)))
        if inventory.get('discovery_errors'):
            errors.append('Inventory contains discovery failures')
        hashes = {row['suite']: row['sha256'] for row in record['binaries']}
        case_counts = dict(enabled=0, disabled=0, groups_with_enabled_cases=0)
        for group in inventory['groups']:
            if group['sha256'] != hashes.get(group['suite']):
                errors.append('Inventory hash differs: ' + group['suite'])
            if group.get('list_exit_code', 0) != 0:
                errors.append('Inventory listing failed: ' + group['suite'])
            cases = group['enabled'] + group['disabled']
            if len(cases) != len(set(cases)):
                errors.append('Duplicate/overlapping case: ' + group['suite'])
            for key in ('enabled', 'disabled'):
                case_counts[key] += len(group[key])
            case_counts['groups_with_enabled_cases'] += bool(group['enabled'])
        for key in ('enabled', 'disabled'):
            if inventory[key] != case_counts[key]:
                errors.append('Inventory total differs: ' + key)
    else:
        limitations.append('No case inventory supplied')
    blocked = graph['blocked'] if graph else []
    return dict(schema_version=1, scope='artifact_and_selection_integrity_only',
                upstream=record.get('inputs', {}).get('gvisor'),
                selected_groups=len(selected), built_groups=len(built),
                required_runfiles=len(required), cases=case_counts,
                selection_complete=not errors,
                all_graph_targets_available=(not errors and not blocked) if graph else None,
                blocked_targets=blocked, errors=errors, limitations=limitations, artifacts=artifacts)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--binaries', type=Path, required=True)
    parser.add_argument('--inventory', type=Path)
    parser.add_argument('--output', type=Path, required=True)
    parser.add_argument('--require-all-targets', action='store_true')
    args = parser.parse_args()
    inventory = json.loads(args.inventory.read_text()) if args.inventory else None
    report = audit(args.binaries, inventory)
    args.output.write_text(json.dumps(report, indent=2)+'\n')
    print(json.dumps({key: value for key, value in report.items() if key != 'artifacts'}, indent=2))
    return int(not report['selection_complete'] or
               (args.require_all_targets and report['all_graph_targets_available'] is not True))


if __name__ == '__main__':
    raise SystemExit(main())
