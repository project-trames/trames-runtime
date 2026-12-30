#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Measure the product guest kernel with real Alpine iperf3 and curl.

Pass a native product CLI with a sibling kernel/ directory and the architecture's
official Alpine 3.22 rootfs for a disposable Trames home. Alternatively, pass
--environment for a stopped benchmark guest with iperf3 and curl installed.
That mode preserves the configured home and skips setup and package changes.
Only loopback listeners are opened on the host. The published route goes out of
the guest and back into the same VM, so it counts two gateway traversals.
CSV goes to stdout. Boot, package setup and file verification are outside timing.
For host tests, --probe adds a concurrent one-byte TCP echo through BusyBox
and records its RTT samples in the JSON report. Unix child CPU time includes
the entire CLI invocation and its monitor, including boot and shutdown.
Monitors built with SESSION_NET_STATS include per-queue descriptor counts
in each raw report. Only the instrumented build accepts TRAMES_TEST_NET_PAIRS.
Select host6 and host6-reverse to use the IPv6 host alias and ::1.
"""
import argparse
import contextlib
import csv
import errno
import hashlib
import http.server
import json
import math
import os
from pathlib import Path
import socket
import subprocess
import sys
import tempfile
import threading
import time

HOST = '192.0.2.2'
HOST6 = '2001:db8::2'
CASES = ('loopback', 'local-ip', 'published', 'host', 'host-reverse', 'download', 'file', 'https')
ALPINE = {
    'aarch64': '821565fa8f3953eefd12497b166b4b50add2f7c57fb312e75862f5867e06fefe',
    'x86_64': '27694aaa55fd7a9e3ef596e0ad4eb66802308bb20172b17030cd5f4d8ae9bac2',
}


def log(*values):
    print(*values, file=sys.stderr, flush=True)


def free_port(ipv6=False):
    with socket.socket(socket.AF_INET6 if ipv6 else socket.AF_INET) as sock:
        sock.bind(('::1' if ipv6 else '127.0.0.1', 0))
        return sock.getsockname()[1]


@contextlib.contextmanager
def download_server(path, mib):
    # Serve a real, reproducible file. The null sink separates the cost of
    # transporting bytes from the filesystem and page-cache costs of the file case.
    digest = hashlib.sha256()
    with path.open('wb') as f:
        for i in range(mib):
            block = hashlib.shake_128(str(i).encode()).digest(1 << 20)
            f.write(block)
            digest.update(block)

    class Handler(http.server.BaseHTTPRequestHandler):
        def do_GET(self):
            if self.path != '/payload':
                self.send_error(404)
                return
            self.send_response(200)
            self.send_header('Content-Length', str(mib << 20))
            self.end_headers()
            with path.open('rb') as f:
                while chunk := f.read(1 << 20):
                    self.wfile.write(chunk)

        def log_message(self, *args):
            pass

    with http.server.ThreadingHTTPServer(('127.0.0.1', 0), Handler) as server:
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            yield f'http://{HOST}:{server.server_port}/payload', digest.hexdigest()
        finally:
            server.shutdown()
            thread.join()


@contextlib.contextmanager
def peer(case, native):
    ipv6 = case.startswith('host6')
    port = free_port(ipv6)
    if case.startswith('host'):
        bind = '::1' if ipv6 else '127.0.0.1'
        with subprocess.Popen([native.resolve(), '-s', '-1', '-B', bind, '-p', str(port)],
                              stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL) as server:
            try:
                time.sleep(0.2)
                if server.poll() is not None:
                    raise RuntimeError(f'host iperf3 exited with {server.returncode} before port {port} was used')
                yield HOST6 if ipv6 else HOST, port, ['--host'], ''
                if server.wait(timeout=10):
                    raise RuntimeError(f'host iperf3 exited with {server.returncode}')
            finally:
                if server.poll() is None:
                    server.kill()
    else:
        bind = '127.0.0.1' if case == 'loopback' else '10.0.0.2'
        target, options = bind, ['--outbound']
        if case == 'published':
            target = HOST
            options = ['--host', '--publish', f'tcp,127.0.0.1:{port},5201']
        else:
            port = 5201
        yield target, port, options, f'''iperf3 -s -1 -B {bind} >/dev/null 2>&1 &
pid=$!
trap 'kill "$pid" 2>/dev/null || true' EXIT
sleep 1
'''


@contextlib.contextmanager
def echo_probe(seconds, ipv6, peer_port=None, offset=None):
    # Keep the timing clock and the only listener on host loopback. A
    # single outstanding byte measures application latency under load.
    samples = []
    errors = []
    done = threading.Event()
    with socket.socket(socket.AF_INET6 if ipv6 else socket.AF_INET) as listener:
        loopback = '::1' if ipv6 else '127.0.0.1'
        if offset is None:
            listener.bind((loopback, 0))
        else:
            # With eight striped queue pairs the low three port bits select
            # the offset within a 256-port block. Keep both listeners in it.
            for step in range(32):
                port = (peer_port & ~255) | ((peer_port + offset + 8 * step) & 255)
                try:
                    listener.bind((loopback, port))
                    break
                except OSError as exc:
                    if exc.errno != errno.EADDRINUSE or step == 31:
                        raise
        listener.listen(1)
        listener.settimeout(0.25)
        port = listener.getsockname()[1]

        def measure():
            try:
                while not done.is_set():
                    try:
                        conn, _ = listener.accept()
                        break
                    except socket.timeout:
                        continue
                else:
                    return
                with conn:
                    conn.settimeout(5)
                    conn.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
                    start = time.monotonic()
                    while not done.wait(0.002):
                        sent = time.monotonic_ns()
                        conn.sendall(b'x')
                        reply = conn.recv(1)
                        rtt = (time.monotonic_ns() - sent) / 1000
                        if not reply:
                            break
                        if reply != b'x':
                            raise ValueError('incorrect echo')
                        elapsed = time.monotonic() - start
                        if 0.25 <= elapsed <= seconds:
                            samples.append(rtt)
            except (ConnectionResetError, BrokenPipeError):
                pass  # The guest closes the probe when iperf exits.
            except (OSError, ValueError) as e:
                errors.append(e)

        thread = threading.Thread(target=measure)
        thread.start()
        try:
            yield (f'busybox nc -n {HOST6 if ipv6 else HOST} {port} -e /bin/cat >/dev/null &\n'
                   'echo_pid=$!\ntrap \'kill "$echo_pid" 2>/dev/null || true\' EXIT\n'), samples, port
        finally:
            done.set()
            thread.join()
    if errors or len(samples) < 10:
        raise RuntimeError(f'echo probe failed ({len(samples)} samples, {errors})')


def iperf(run, args, case, streams):
    with peer(case, args.host_iperf) as (address, port, options, start):
        reverse = '-R' if case.endswith('-reverse') else ''
        script = (start + f'timeout {args.seconds + 20} iperf3 -J -c {address} -p {port} '
                  f'-t {args.seconds} -P {streams} {reverse}\n')
        if start:
            script += 'wait "$pid"\ntrap - EXIT\n'
        probe = args.probe and case.startswith('host')
        echo = (echo_probe(args.seconds, address == HOST6, port, args.probe_port_offset)
                if probe else contextlib.nullcontext(('', [], None)))
        with echo as (prefix, samples, probe_port):
            if probe and args.probe_port_offset is not None:
                # Give the echo connection a head start before iperf opens
                # its control and data connections. Check the actual queues.
                prefix += 'busybox sleep 0.05\n'
            output = run(prefix + script, options)
        report = json.loads(output)
        if probe:
            report['echo_us'] = samples
            report['echo_port'] = probe_port
        if 'error' in report:
            raise RuntimeError(report['error'])
        connected = report['start']['connected']
        if len(connected) != streams or any(c['remote_host'] != address for c in connected):
            raise RuntimeError(f'unexpected peer or stream count {connected}')
        received = report['end']['sum_received']
        return received['bytes'], received['seconds'], report


def download(run, case, local, arch, mib):
    if case == 'https':
        url = (f'https://dl-cdn.alpinelinux.org/alpine/v3.22/releases/{arch}/'
               f'alpine-minirootfs-3.22.6-{arch}.tar.gz')
        digest = ALPINE[arch]
    else:
        url, digest = local
    save = case != 'download'
    directory = '/dev/shm' if case == 'shm' else '/tmp'
    setup = f"""file=$(mktemp {directory}/bench.XXXXXXXX)
trap 'rm -f "$file"' EXIT
""" if save else 'file=/dev/null\n'
    script = (setup + 'curl --fail --silent --show-error --max-time 120 -o "$file" '
              f"-w '%{{size_download}} %{{time_total}}\\n' {url}\n")
    if save:
        script += 'sha256sum "$file"\n'
    output = run(script, ['--outbound' if case == 'https' else '--host']).splitlines()
    if not output:
        raise RuntimeError('missing curl measurement')
    size, seconds = output[0].split()
    if case != 'https' and int(size) != mib << 20:
        raise RuntimeError(f'short download, received {size} bytes')
    if save and (len(output) != 2 or output[1].split()[:1] != [digest]):
        raise RuntimeError('download checksum mismatch')
    return int(size), float(seconds), dict(url=url, sink=directory if save else '/dev/null',
                                          sha256=digest if save else None)


def benchmark(args, home):
    env = dict(os.environ)
    cpu = None
    ethernet = []
    if not args.environment:
        env['TRAMES_HOME'] = str(home / 'store')

    def cli(*params):
        nonlocal cpu
        ethernet.clear()
        if os.name == 'posix':
            import resource
            before = resource.getrusage(resource.RUSAGE_CHILDREN)
        p = subprocess.run([args.runner.resolve(), *params], stdin=subprocess.DEVNULL,
                           env=env, capture_output=True, timeout=max(180, args.seconds + 90))
        if os.name == 'posix':
            after = resource.getrusage(resource.RUSAGE_CHILDREN)
            cpu = after.ru_utime - before.ru_utime + after.ru_stime - before.ru_stime
        if p.returncode:
            raise RuntimeError((params, p.returncode, p.stdout[-1400:], p.stderr[-1400:]))
        # Instrumented monitors can report the negotiated device and actual
        # descriptor counts. Preserve those separately from application JSON.
        for line in p.stderr.decode(errors='replace').splitlines():
            if line.startswith(('Ethernet gso=', 'Ethernet rx=', 'Ethernet pair=')):
                log(line)
            if line.startswith('Ethernet pair='):
                ethernet.append({})
            if ethernet and line.startswith(('Ethernet pair=', 'Ethernet gso=')):
                for item in line.split()[1:]:
                    name, value = item.split('=')
                    ethernet[-1][name] = int(value)
        return p.stdout.decode().strip()

    def run(script, options):
        return cli('env', 'run', args.environment or 'bench', '--kernel', 'guest', '--cpus', str(args.cpus),
                   '--memory-mib', str(args.memory_mib), *options, '--', '/bin/sh', '-ec', script)

    if not args.environment:
        options = ('--distro', 'alpine', '--cpus', str(args.cpus)) if os.name == 'nt' else ()
        if os.name != 'nt':
            cli('config', '--global', 'set', 'defaults.resources.cpus', str(args.cpus),
                'defaults.display.windows', 'false', 'defaults.components.vulkan', 'false',
                'defaults.components.thunking', 'false')
        log(cli('env', 'create', 'bench', '--archive', args.archive.resolve(), *options))
        if os.name == 'nt':
            cli('env', 'config', 'set', 'bench', 'display.windows', 'false',
                'components.vulkan', 'false')
        log(run('apk add --no-cache iperf3 curl', ['--outbound']))
    log(run('uname -a; iperf3 -v; curl --version', ['--outbound']))
    arch = run('uname -m', ['--outbound'])
    if arch not in ALPINE:
        raise RuntimeError(f'unsupported guest architecture {arch}')
    writer = csv.writer(sys.stdout, lineterminator='\n')
    writer.writerow(['arch', 'cpus', 'memory_mib', 'case', 'streams', 'sample', 'bytes',
                     'seconds', 'gbps', 'status'])
    failed = False
    with contextlib.ExitStack() as stack:
        local = None
        if {'download', 'file', 'shm'}.intersection(args.cases):
            local = stack.enter_context(download_server(home / 'payload.bin', args.mib))
        for sample in range(args.samples):
            for case in args.cases:
                tcp = case not in ('download', 'file', 'https', 'shm')
                for streams in (args.streams if tcp else [1]):
                    key = [arch, args.cpus, args.memory_mib, case, streams, sample]
                    log('running', *key)
                    try:
                        if tcp:
                            size, seconds, raw = iperf(run, args, case, streams)
                        else:
                            size, seconds, raw = download(run, case, local, arch, args.mib)
                        if not (size > 0 and seconds > 0 and math.isfinite(seconds)):
                            raise RuntimeError('invalid measurement')
                        if args.raw:
                            path = args.raw / f'{case}-{streams}-{sample}.json'
                            if cpu is not None:
                                raw['cli_cpu_seconds'] = cpu
                            if ethernet:
                                raw['ethernet_queues'] = ethernet
                            path.write_text(json.dumps(raw, indent=2) + '\n')
                        writer.writerow(key + [size, seconds, f'{8 * size / seconds / 1e9:.6f}', 'ok'])
                    except (ValueError, KeyError, TypeError, RuntimeError, OSError, subprocess.TimeoutExpired) as e:
                        log('failed', e)
                        writer.writerow(key + ['', '', '', 'failed'])
                        failed = True
                    sys.stdout.flush()
    return int(failed)


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument('runner', type=Path)
    p.add_argument('archive', type=Path, nargs='?', help='official Alpine 3.22 archive for a new temporary home')
    p.add_argument('--environment', help='reuse a stopped, prepared guest in the current home')
    p.add_argument('--cpus', type=int, default=2)
    p.add_argument('--memory-mib', type=int, default=1024)
    p.add_argument('--seconds', type=int, default=5)
    p.add_argument('--samples', type=int, default=3)
    p.add_argument('--streams', type=int, nargs='+', default=[1, 4])
    p.add_argument('--mib', type=int, default=128, help='size of the host file')
    p.add_argument('--cases', choices=(*CASES, 'shm', 'host6', 'host6-reverse'), nargs='+',
                   help='shm is opt-in and requires a writable /dev/shm with enough space')
    p.add_argument('--host-iperf', type=Path, help='native iperf3 peer for host and host-reverse')
    p.add_argument('--raw', type=Path, help='directory for individual JSON reports')
    p.add_argument('--probe', action='store_true', help='sample TCP echo RTT during host iperf3')
    p.add_argument('--probe-port-offset', type=int, choices=range(8),
                   help='set the echo listener port offset modulo eight relative to the host iperf3 port')
    args = p.parse_args()
    if bool(args.archive) == bool(args.environment):
        p.error('specify either the Alpine archive or --environment')
    if min(args.cpus, args.memory_mib, args.samples, args.seconds, args.mib, *args.streams) < 1:
        p.error('sizes, counts and durations must be positive')
    if not args.cases:
        args.cases = [c for c in CASES if args.host_iperf or not c.startswith('host')]
    if not args.host_iperf and any(c.startswith('host') for c in args.cases):
        p.error('--host-iperf is required for a host peer')
    if args.probe and not args.raw:
        p.error('--probe requires --raw for the individual RTT samples')
    if args.probe_port_offset is not None and not args.probe:
        p.error('--probe-port-offset requires --probe')
    if args.raw:
        args.raw.mkdir(exist_ok=True, parents=True)
    with tempfile.TemporaryDirectory(prefix='trames-guest-net-') as tmp:
        return benchmark(args, Path(tmp))


if __name__ == '__main__':
    sys.exit(main())
