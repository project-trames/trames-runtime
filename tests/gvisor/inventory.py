#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Record enabled/disabled original cases without changing upstream selection."""
import argparse
import json
from pathlib import Path
import subprocess

from run import digest, discover_cases, save
from integrity import audit


def inventory(binaries):
    record = json.loads((binaries.parent / 'build-record.json').read_text())
    groups, errors = [], []
    for entry in record['binaries']:
        name = entry['suite']
        binary = binaries / (name + '_test')
        try:
            if digest(binary) != entry['sha256']:
                raise ValueError('ELF hash differs from build record')
            # This exact public source explicitly contains no cases; retain
            # its built group without weakening discovery for other binaries.
            empty_groups = {'socketopt'}
            if record.get('architecture') == 'arm64':
                empty_groups.update({'32bit','time','vsyscall'})
            empty_public = (name in empty_groups and record.get('inputs', {}).get('gvisor', {}).get('revision')
                            == '89cacadae21eca4270a8f7c79281d0426d33ac5f')
            enabled, disabled = discover_cases(binary, allow_empty=empty_public)
        except (OSError, ValueError, RuntimeError, subprocess.SubprocessError) as error:
            errors.append(dict(suite=name, error=str(error)))
            continue
        groups.append(dict(suite=name, sha256=entry['sha256'], enabled=enabled,
                           disabled=disabled, list_exit_code=0))
    report = dict(groups=groups, enabled=sum(len(r['enabled']) for r in groups),
                  disabled=sum(len(r['disabled']) for r in groups), discovery_errors=errors)
    report['artifact_integrity'] = audit(binaries, report)
    return report


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument('--binaries', type=Path, required=True)
    p.add_argument('--output', type=Path, required=True)
    args = p.parse_args()
    report = inventory(args.binaries)
    save(args.output, report)
    print('Enabled:', report['enabled'], 'Upstream disabled:', report['disabled'],
          'Discovery failures:', len(report['discovery_errors']),
          'Integrity errors:', len(report['artifact_integrity']['errors']))
    return int(bool(report['discovery_errors']) or not report['artifact_integrity']['selection_complete'])


if __name__ == '__main__':
    raise SystemExit(main())
