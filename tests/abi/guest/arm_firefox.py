#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Boot Debian's unmodified arm64 Firefox ESR with its shared libraries."""
import argparse
import configparser
import io
from pathlib import Path
import re
import tarfile
import tempfile

from arm_alpine import ENV, bundle, run
from arm_debian import LIB, userspace

APP = 'usr/lib/firefox-esr'


def volume(root):
    data = io.BytesIO(userspace(root, (), (), {}, directories=('usr/share',)))
    with tarfile.open(fileobj=data, mode='a', format=tarfile.USTAR_FORMAT) as archive:
        for name in (APP, 'usr/share/firefox-esr', 'usr/share/fonts'):
            if (root / name).is_dir():
                archive.add(root / name, './' + name)
        for path in sorted((root / LIB).glob('*.so*')):
            if path.is_symlink() or path.is_file():
                archive.add(path, './' + str(path.relative_to(root)), recursive=False)
    return data.getvalue()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('runner', type=Path)
    parser.add_argument('root', type=Path)
    parser.add_argument('images', type=Path, nargs='+')
    args = parser.parse_args()
    env = {**ENV, 'HOME': '/tmp', 'MOZ_HEADLESS': '1'}
    archive = volume(args.root)
    print('archive', len(archive), flush=True)
    binary = '/' + APP + '/firefox-esr'
    config = configparser.ConfigParser(interpolation=None)
    config.read(args.root / APP / 'application.ini')
    expected = f"Mozilla Firefox {config['App']['Version']}esr\n".encode()
    # This path needs pthread_getattr_np on the main thread, and hence
    # actual proc maps. Verify the end of the usage text and a clean exit.
    usage = re.compile(rb'\*\*\* You are running in headless mode\.\nUsage: '
                       + re.escape(binary.encode()) + rb' \[ options .*--headless.*'
                       rb'--dbus-service .*launcher .*for it\.\n.*'
                       rb'--remote-allow-system-access .*parent process\n', re.S)
    with tempfile.TemporaryDirectory() as temp:
        for image in args.images:
            ram = bundle(image, archive, [binary, '--version'], b'', env)
            # ESR probes prctl and readahead. Keep both visible in the
            # report and fail if a different unsupported call appears.
            report = run(args.runner, Path(temp) / 'firefox.ram', ram, expected,
                         0x4d350000, expected_missing=(167, 213))
            print(image, expected.decode().strip(), *report, flush=True)
            del ram
            with tempfile.TemporaryDirectory(dir=temp) as store:
                ram = bundle(image, archive, [binary, '--help'], b'', env)
                report = run(args.runner, Path(temp) / 'firefox.ram', ram, usage,
                             0x4d350000, (Path(store) / 'disk', str(128 << 20)),
                             expected_missing=(165, 167, 213))
                print(image, 'help', *report, flush=True)
                del ram


if __name__ == '__main__':
    main()
