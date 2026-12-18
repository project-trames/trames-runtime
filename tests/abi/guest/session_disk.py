#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Boot an Alpine store once, then reboot without supplying any rootfs."""
import argparse
import hashlib
from pathlib import Path
import struct
import subprocess
import tempfile

from arm_session import filesystem, launch, pack, sized
from session_probes import build_probes
from arm_session_check import capture


SEED = r'''
set -ex
mkdir /persist
cd /persist
/session_store
mkdir -p work/sub
umask 077
printf 'hidden\n' >private
printf 'payload\n' >work/sub/file
ln work/sub/file copy
ln -s sub/file work/relative
mv work tree
printf 'via\n' >>tree/relative
printf 'x\n' >note
truncate -s 8 note
sync -d note
sync .
sync -f .
printf '%s\n' original >one
ln one alias
ln -s alias via
mv one moved
test "$(cat via)" = original
exec 8<alias
rm alias
test "$(cat <&8)" = original
exec 8<&-
ln moved alias
printf 'changed\n' >alias
chmod 640 moved
printf 'orphan\n' >old
exec 9<old
rm old
printf 'replacement\n' >old
test "$(cat <&9)" = orphan
exec 9<&-
dd if=/dev/zero of=data bs=131072 count=3
printf z | dd of=data bs=1 seek=2097152 conv=notrunc
sha256sum data
dd if=/dev/zero of=large bs=4096 count=1 seek=4456448
test "$(stat -c '%s' large)" = 18253615104
sync
echo seeded
'''
REOPEN = r'''
set -ex
cd /persist
/session_store reopen
test "$(stat -c '%a:%s' private)" = 600:7
test "$(cat private private)" = "$(printf 'hidden\nhidden')"
test "$(readlink tree/relative)" = sub/file
test "$(cat copy)" = "$(printf 'payload\nvia')"
test "$(stat -c '%h' copy)" = 2
rm -r tree
printf 'x\n\0\0\0\0\0\0' | cmp - note
truncate -s 2 note
exec 3>>note
echo linux >&3
echo arm >&3
exec 3>&-
mv note renamed
echo second >other
mv -f other private
dd if=data of=span bs=65536 count=4
dd if=span of=big bs=32768
sync -d big
test "$(stat -c '%s' large)" = 18253615104
rm large
test "$(cat via)" = changed
test "$(cat old)" = replacement
test "$(stat -c '%a:%h' moved)" = 640:2
test "$(stat -c '%i' alias)" = "$(stat -c '%i' moved)"
sha256sum data
rm moved
mv old moved
printf 'next\n' >>alias
sync
echo reopened
'''
VERIFY = r'''
set -ex
cd /persist
test "$(cat via)" = "$(printf 'changed\nnext')"
test "$(cat moved)" = replacement
/session_store verify
test ! -e tree
test ! -e other
test ! -e note
test "$(cat renamed)" = "$(printf 'x\nlinux\narm')"
test "$(cat private)" = second
test "$(stat -c '%h:%s' copy)" = 1:12
test "$(stat -c '%s' big)" = 262144
cmp span big
dd if=big bs=16 skip=16383 of=tail
dd if=/dev/zero bs=16 count=1 | cmp - tail
test "$(dd if=big bs=16 skip=16384 | wc -c)" -eq 0
test ! -e old
test ! -e large
test "$(stat -c '%h' alias)" = 1
sha256sum data
echo verified
'''
CASES = [('seeded', SEED), ('reopened', REOPEN), ('verified', VERIFY)]
DIGEST = hashlib.sha256(bytes(2097152) + b'z').hexdigest().encode()


def prepare(kernel, rootfs, directory):
    with kernel.open('rb') as f:
        f.seek(18)
        machine, = struct.unpack('<H', f.read(2))
    probe, = build_probes(directory, machine == 62, ('session_store',))
    executable = sized(b'session_store') + struct.pack('<QQQqQ', 0o755, 0, 0, 0, 1) + sized(probe.read_bytes())
    for name, script in CASES:
        seed = name == 'seeded'
        root = filesystem(rootfs) + executable if seed else b''
        image = launch(root, ['/bin/sh', '-c', script], ['PATH=/bin:/usr/bin:/sbin:/usr/sbin'],
                       b'', reopen=not seed)
        (directory / (name + '.ram')).write_bytes(pack(kernel, image, 512 << 20))


def check(name, data):
    head, code, out, err = capture(data)
    print((head + out).decode(errors='replace'), flush=True)
    if code or not out.endswith(name.encode() + b'\n') or DIGEST + b'  data\n' not in out:
        raise RuntimeError((name, code, err[-1200:]))


def run(monitor, directory, disk):
    for name, _ in CASES:
        ram = directory / (name + '.ram')
        action = '--init-disk' if name == 'seeded' else '--disk'
        result = subprocess.run([monitor, ram, '--capture', '90', action, disk],
                                stdout=subprocess.PIPE, timeout=98)
        if result.returncode:
            raise RuntimeError((name, result.returncode, result.stdout[:700]))
        check(name, result.stdout)
        if name == 'seeded':
            # Simulate a torn final header after a successful sync and
            # ensure the next opener retains all committed names.
            with (disk / 'manifest.wal').open('ab') as wal:
                wal.write(b'TRMWAL02')
            refused = subprocess.run([monitor, ram, '--capture', '5', '--init-disk', disk],
                                     capture_output=True, timeout=8)
            if refused.returncode != 2 or b'disk grant failed' not in refused.stderr:
                raise RuntimeError('existing volume accepted a new-store grant', refused)


def controls(args, directory):
    """A launch image cannot authorize a device or select a host directory."""
    probe = directory / 'probe.ram'
    disk = directory / 'absent'

    def boot(*options):
        return subprocess.run([args.monitor, probe, '--capture', '15', *options],
                              capture_output=True, timeout=20)

    command = ['/bin/sh', '-c', 'echo memory-root']
    env = ['PATH=/bin:/usr/bin:/sbin:/usr/sbin']
    image = launch(b'', command, env, b'', reopen=True)
    probe.write_bytes(pack(args.kernel, image, 512 << 20))
    if not boot().returncode:
        raise RuntimeError('disk launch accepted without grant')
    if boot('--disk', disk).returncode != 2 or disk.exists():
        raise RuntimeError('reopen created a missing disk')
    for word in (19, 23, 24, 25, 26, 31):
        with probe.open('r+b') as f:
            f.seek(0x100000 + word * 8)
            f.write(struct.pack('<Q', 1))
        if boot('--init-disk', disk).returncode != 2 or disk.exists():
            raise RuntimeError('invalid grant accepted', word)
        with probe.open('r+b') as f:
            f.seek(0x100000 + word * 8)
            f.write(bytes(8))
    probe.write_bytes(pack(args.kernel, launch(filesystem(args.rootfs), command, env, b''), 512 << 20))
    result = boot()
    _, code, out, err = capture(result.stdout)
    if (result.returncode, code, out, err) != (0, 0, b'memory-root\n', b''):
        raise RuntimeError((code, out, err))
    print('grant controls and memory-only launch passed')


def exchange(args, directory):
    # A fresh store receives both device grants. The next boot receives
    # the disk alone. No archive, network or file descriptor survives it.
    import session_wan
    disk = directory / 'exchange'
    ram = directory / 'exchange.ram'
    script = session_wan.SCRIPT.replace('cd /tmp', 'mkdir /persist && cd /persist')
    env = ['PATH=/bin:/usr/bin:/sbin:/usr/sbin']
    image = launch(filesystem(args.rootfs), ['/bin/sh', '-c', script], env, b'')
    ram.write_bytes(pack(args.kernel, image, 512 << 20))
    session_wan.stream(args, ram, '--init-disk', disk)
    subprocess.run([args.hosted, disk, args.reference], check=True, timeout=60)
    command = 'set -e; cd /persist; sha256sum index.gz hosted.gz; echo exchanged'
    image = launch(b'', ['/bin/sh', '-c', command], env, b'', reopen=True)
    ram.write_bytes(pack(args.kernel, image, 512 << 20))
    result = subprocess.run([args.monitor, ram, '--capture', '60', '--disk', disk],
                            stdout=subprocess.PIPE, check=True, timeout=65)
    header, code, out, err = capture(result.stdout)
    digest = hashlib.sha256(args.reference.read_bytes()).hexdigest().encode()
    if code or err or out != digest + b'  index.gz\n' + digest + b'  hosted.gz\nexchanged\n':
        raise RuntimeError((code, out, err))
    print((header + out).decode())


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    for field in ('kernel', 'rootfs', 'monitor', 'images', 'gateway', 'hosted', 'reference'):
        parser.add_argument('--' + field, type=Path)
    parser.add_argument('--controls', action='store_true')
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as tmp:
        if args.controls:
            if not all([args.kernel, args.rootfs, args.monitor]):
                parser.error('controls require kernel, rootfs and monitor')
            controls(args, Path(tmp))
            raise SystemExit(0)
        if args.gateway or args.hosted or args.reference:
            if not all([args.gateway, args.hosted, args.reference, args.kernel, args.rootfs, args.monitor]):
                parser.error('exchange requires a gateway, Hosted reader, reference and boot inputs')
            exchange(args, Path(tmp))
            raise SystemExit(0)
        images = args.images or Path(tmp)
        if args.kernel and args.rootfs:
            prepare(args.kernel, args.rootfs, images)
        elif not args.images:
            parser.error('supply --kernel and --rootfs or --images')
        if args.monitor:
            run(args.monitor, images, Path(tmp) / 'disk')
        elif not args.images:
            parser.error('supply --monitor to execute or --images to save images')
