# SPDX-License-Identifier: GPL-3.0-or-later
"""Check the optional statistics build on a stopped test environment."""
import argparse
import os
from pathlib import Path
import re
import subprocess


def check(runner, name):
    for pairs, legacy in [(1, False), (3, True), (None, False)]:
        env = os.environ.copy()
        for key in ['TRAMES_TEST_NET_PAIRS', 'TRAMES_TEST_NET_LEGACY_UDP']:
            env.pop(key, None)
        if pairs:
            env['TRAMES_TEST_NET_PAIRS'] = str(pairs)
        if legacy:
            env['TRAMES_TEST_NET_LEGACY_UDP'] = '1'
        expected = pairs or 8
        run = subprocess.run([runner.resolve(), 'env', 'run', name, '--kernel', 'guest',
                              '--cpus', '8', '--memory-mib', '1024', '--host', '--', '/bin/true'],
                             env=env, stdin=subprocess.DEVNULL, capture_output=True, timeout=40)
        text = run.stderr.decode(errors='replace')
        offers = re.findall(r'^Ethernet pair=(\d+) pairs=(\d+) ', text, re.M)
        uso = re.findall(r'^Ethernet uso=([01]) ', text, re.M)
        if (run.returncode or offers != [(str(i), str(expected)) for i in range(expected)]
                or uso != [str(int(not legacy))] * expected):
            raise ValueError(f'offer mismatch {run.returncode}, {text[-800:]}')
        print(f'pairs={expected} uso={int(not legacy)} ok', flush=True)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('runner', type=Path)
    parser.add_argument('--environment', default='bench')
    args = parser.parse_args()
    check(args.runner, args.environment)
