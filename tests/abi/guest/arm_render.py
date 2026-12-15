#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Render a local page with unmodified Firefox and reopen the PNG in a fresh VM."""
import argparse
import base64
import hashlib
import io
import os
from pathlib import Path
from statistics import median
import struct
import zlib
import subprocess
import tarfile
import tempfile

from arm_debian import ENV, LD, bundle, userspace
from arm_firefox import APP, volume


def report(result, reader=False):
    if result.returncode:
        raise RuntimeError(f'runner exit {result.returncode}, console {result.stderr[68:4160].rstrip(bytes(1))!r}')
    data = result.stderr if reader else result.stdout
    fields = dict(line.split(b' ', 1) for line in data.splitlines() if b' ' in line)
    status = fields[b'RESULT'].split()
    print('readback' if reader else 'render', fields[b'RESULT'].decode(),
          'ENOSYS', fields.get(b'ENOSYS', b'').decode(), flush=True)
    if b'CHILD_FAULT' in fields:
        pid, signal = fields[b'CHILD_FAULT'].split()
        raise ValueError(f'Guest child {int(pid)} exited on signal {int(signal)}')
    if (int(status[0], 0) != 0x4d350000 or not 0 < int(status[3]) < 65536
            or fields[b'FAULT'] != b'0 0 0'):
        message = result.stdout if reader else bytes.fromhex(fields[b'OUTPUT'].decode())
        raise ValueError(f'Guest failure {message[:1024]!r}')
    return int(status[4]), tuple(map(int, fields[b'TASKS'].split()))


def scanlines(png, width, height):
    """Decode noninterlaced 8-bit RGB(A) samples without a host graphics library."""
    if not png.startswith(b'\x89PNG\r\n\x1a\n'):
        raise ValueError('missing PNG signature')
    pos, channels, stream = 8, None, bytearray()
    while True:
        n, tag = struct.unpack_from('>I4s', png, pos)
        end = pos + 8 + n
        if zlib.crc32(png[pos+4:end]) != struct.unpack_from('>I', png, end)[0]:
            raise ValueError(f'invalid {tag!r} checksum')
        block = png[pos+8:end]
        pos = end + 4
        if tag == b'IHDR':
            w, h, depth, kind, comp, filt, interlace = struct.unpack('>IIBBBBB', block)
            if (w, h, depth, comp, filt, interlace) != (width, height, 8, 0, 0, 0):
                raise ValueError('unexpected PNG format or dimensions')
            channels = {2: 3, 6: 4}[kind]
        elif tag == b'IDAT':
            stream.extend(block)
        elif tag == b'IEND':
            break
    if pos != len(png) or not channels:
        raise ValueError('incomplete PNG')
    size = channels * width
    raw = zlib.decompress(stream)
    if len(raw) != height * (size + 1):
        raise ValueError('incomplete scanlines')
    previous = bytearray(size)
    for y in range(height):
        start = y * (size + 1)
        mode = raw[start]
        row = bytearray(raw[start+1:start+1+size])
        for i, value in enumerate(row):
            left = row[i-channels] if i >= channels else 0
            up = previous[i]
            corner = previous[i-channels] if i >= channels else 0
            if mode == 4:
                estimate = left + up - corner
                a, b, c = abs(estimate-left), abs(estimate-up), abs(estimate-corner)
                predictor = left if a <= min(b, c) else up if b <= c else corner
            else:
                predictor = (0, left, up, (left+up)//2)[mode]
            row[i] = (value + predictor) & 255
        yield y, row, channels
        previous = row


def verify(png):
    # CSS background, Canvas sky, sun and water, and a DOM indicator changed by JS.
    samples = {8: (8, '102336'), 150: (600, 'f7bb80'), 207: (786, 'fff2cf'),
               372: (560, '62dacb'), 491: (58, '62dacb')}
    ink = 0
    for y, row, channels in scanlines(png, 960, 540):
        if y in samples:
            x, expected = samples[y]
            if row[x*channels:x*channels+3].hex() != expected:
                raise ValueError(f'pixel mismatch at ({x}, {y})')
        if 200 <= y < 270:
            ink += sum(row[x*channels] > 200 for x in range(50, 440))
    if ink < 1000:
        raise ValueError('missing headline')


def render(args):
    data = io.BytesIO(volume(args.root))
    with tarfile.open(fileobj=data, mode='a', format=tarfile.USTAR_FORMAT) as archive:
        archive.add(args.fonts / 'etc/fonts', './etc/fonts')
        archive.add(args.root / 'usr/share/fontconfig', './usr/share/fontconfig')
        archive.add(Path(__file__).with_name('arm_render.html'), './render.html')
    reader = userspace(args.tools, ('base64',), (LD, 'libc.so.6'), {})
    output = '/tmp/render.png'
    env = {**ENV, 'HOME': '/tmp', 'TMPDIR': '/tmp', 'MOZ_HEADLESS': '1'}
    argv = ['/' + APP + '/firefox-esr', '--headless', '--window-size', '960,540',
            '--screenshot', output, 'file:///render.html']
    args.output.mkdir(parents=True, exist_ok=True)
    # One archive and command line for the entire comparison. Alternate
    # AB and BA. Each boot and each readback still has its own fresh VM.
    order = (list(range(len(args.images))) if not args.pairs else
             [k for n in range(args.pairs) for k in (n % 2, 1 - n % 2)])
    elapsed = [[], []]
    baseline = None
    for i, k in enumerate(order):
        image = args.images[k]
        print(image, flush=True)
        with tempfile.TemporaryDirectory() as tmp:
            ram = Path(tmp) / 'image.ram'
            store = [Path(tmp) / 'disk', str(128 << 20)]
            ram.write_bytes(bundle(image, data.getvalue(), argv, b'', env))
            child = subprocess.run([args.runner, ram, '--store', *store], capture_output=True,
                                   env={**os.environ, 'TRAMES_GUEST_SERVICE_TEST': '1',
                                        'TRAMES_GUEST_TIMEOUT_REPORT': '1'}, timeout=36)
            ns, tasks = report(child)
            ram.write_bytes(bundle(image, reader, ['/bin/base64', '-w0', output], b''))
            read = subprocess.run([args.runner, ram, '--tty-store', *store],
                                  input=b'\x04', capture_output=True, timeout=8)
            report(read, reader=True)
            png = base64.b64decode(read.stdout, validate=True)
            verify(png)
            print('verified PNG', len(png), flush=True)
            (args.output / f'firefox-{i}.png').write_bytes(png)
            if args.pairs:
                digest = hashlib.sha256(png).hexdigest()
                if baseline is None:
                    baseline = digest
                if digest != baseline:
                    raise ValueError(f'inconsistent render at boot {i}: {digest}')
                elapsed[k].append(ns)
                print('sample', i, 'AB'[k], ns, 'tasks', *tasks, digest, flush=True)
    if args.pairs:
        for label, rows in zip('AB', elapsed):
            print(label, 'render ns', rows, 'median', median(rows), 'max', max(rows))


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    for key in ('runner', 'root', 'fonts', 'tools', 'output'):
        parser.add_argument(key, type=Path)
    parser.add_argument('images', type=Path, nargs='+')
    parser.add_argument('--pairs', type=int, default=0,
                        help='compare two images in alternating launch order')
    args = parser.parse_args()
    if args.pairs < 0 or (args.pairs and len(args.images) != 2):
        parser.error('--pairs needs a positive count and exactly two images')
    render(args)
