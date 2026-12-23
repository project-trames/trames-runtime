# SPDX-License-Identifier: GPL-3.0-or-later
"""Replay the four-CPU AArch64 Session fixtures outside the Guest monitor."""
import argparse
import hashlib
import os
from pathlib import Path
import subprocess
import sys
import tempfile

from session_pairs import CASES, workload


def build(directory, cases):
    directory.mkdir(parents=True, exist_ok=False)
    with tempfile.TemporaryDirectory() as tmp:
        for name, status in cases.items():
            program, expected = workload(name, Path(tmp), None)
            if expected != (status, b''):
                raise ValueError((name, expected))
            path = directory / name
            path.write_bytes(program)
            path.chmod(0o755)
            print(name, hashlib.sha256(program).hexdigest())
    (directory / 'cases.txt').write_text(''.join(f'{k} {v}\n' for k, v in cases.items()))


def prepare_mac(runner, rootfs, directory, env):
    # Follow the existing gVisor setup in a disposable registry.
    def control(*command):
        result = subprocess.run([runner, *command], env=env, capture_output=True,
                                stdin=subprocess.DEVNULL, timeout=90)
        if result.returncode:
            raise RuntimeError((result.returncode, result.stdout[:400], result.stderr[:800]))
    control('env', 'create', 'matrix', '--rootfs', rootfs, '--cpus', '4',
            '--memory', '4GiB', '--vulkan', 'false', '--network', 'none')
    control('-e', 'matrix', 'config', 'set', 'display.windows', 'false',
            'components.audio', 'false', 'components.audio_input', 'false',
            'components.vaapi', 'false', 'components.thunking', 'false')
    control('-e', 'matrix', 'files', 'cp', '-r', directory, 'guest:/opt/matrix')
    control('-e', 'matrix', 'permissions', 'deny', '--all')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('mode', choices=('build', 'native', 'interpreter', 'hvf'))
    parser.add_argument('directory', type=Path, help='trusted output of the build command')
    parser.add_argument('--runner', type=Path)
    parser.add_argument('--rootfs', type=Path)
    args = parser.parse_args()
    directory = args.directory.resolve()
    cases = {name: spec[3] for name, spec in CASES.items()}
    cases['rights'] = 0
    if args.mode == 'build':
        build(directory, cases)
        return
    if args.mode == 'native':
        if sys.platform != 'linux' or os.uname().machine != 'aarch64':
            parser.error('native requires Linux/aarch64')
        import resource
        resource.setrlimit(resource.RLIMIT_CORE, (0, 0))
    elif not args.runner:
        parser.error('specify --runner for this backend')
    if args.mode == 'hvf' and (not args.rootfs or sys.platform != 'darwin'):
        parser.error('hvf requires macOS and --rootfs')

    failures = []
    with tempfile.TemporaryDirectory() as tmp:
        env = dict(os.environ, TRAMES_HOME=str(Path(tmp) / 'registry'))
        if args.mode == 'hvf':
            prepare_mac(args.runner, args.rootfs.resolve(), directory, env)
        for name, status in cases.items():
            binary = directory / name
            if args.mode == 'native':
                command = [binary]
            elif args.mode == 'interpreter':
                command = [args.runner, '--memory', '--network', 'off', '--cpus', '4',
                           '--max-instructions', '200000000000', '--', binary]
            else:
                command = [args.runner, 'debug', 'env-run', 'matrix', '--no-windows',
                           '--no-pty', '--', '/opt/matrix/' + name]
            try:
                result = subprocess.run(command, env=env, stdin=subprocess.DEVNULL,
                                        capture_output=True, timeout=50)
            except subprocess.TimeoutExpired:
                print(name, 'TIMEOUT', flush=True)
                failures.append(name)
                continue
            code = result.returncode
            if args.mode == 'native' and code < 0:
                code = 128 - code
            print(args.mode, name, 'returncode', result.returncode, 'expected', status, flush=True)
            if status != code or result.stdout:
                print(name, result.stdout[:80], result.stderr[:300], flush=True)
                failures.append(name)
    if failures:
        sys.exit(f'failed {failures}')


if __name__ == '__main__':
    main()
