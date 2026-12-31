#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Run sixteen TCP echoes through one private dual-stack Guest session."""
import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack
import csv
import json
import os
from pathlib import Path
import random
import select
import socket
import struct
import subprocess
import time

PER_FAMILY = 8
COUNT = PER_FAMILY * 2
BLOCK = (1 << 18) + 17
LIMIT = 64 << 20
TARGETS = [(socket.AF_INET, '127.0.0.1', '192.0.2.2'),
           (socket.AF_INET6, '::1', '2001:db8::2')]
FIELDS = ('elapsed_ms', 'rounds', 'holds', 'held_bytes', 'bytes_each_way')
STALLS = ('round', 'index', 'bytes')


def target_index(hold):
    # Alternate families and visit every position before the next cycle.
    return hold % 2 * PER_FAMILY + hold // 2 % PER_FAMILY


def windows_tcp_info(sock):
    """Read this test connection's TCP_INFO_v0 counters on a stalled drain."""
    import ctypes
    version = ctypes.c_uint(0)
    size = ctypes.c_uint()
    data = ctypes.create_string_buffer(128)
    # mstcpip.h, SIO_TCP_INFO = _WSAIORW(IOC_VENDOR, 39).
    winsock = ctypes.WinDLL('ws2_32')
    if winsock.WSAIoctl(ctypes.c_size_t(sock.fileno()), ctypes.c_uint(0xd8000027),
                       ctypes.byref(version), 4, data, len(data), ctypes.byref(size), None, None):
        return {'wsa_error': winsock.WSAGetLastError()}
    layout = struct.Struct('<IIQB3x7IQQ5IB')
    if size.value < layout.size:
        return {'short_reply': size.value}
    fields = ('state mss age_ms timestamps rtt_us min_rtt_us in_flight cwnd snd_wnd rcv_wnd '
              'rcv_buf bytes_out bytes_in bytes_reordered bytes_retrans fast_retrans '
              'dup_acks_in timeout_episodes syn_retrans')
    return dict(zip(fields.split(), layout.unpack_from(data)))


def record_timeout(work, record):
    # Concurrent drains can time out together. Keep the first failure
    # under a stable name and retain each additional stream separately.
    try:
        out = (work / 'drain-timeout.json').open('x')
    except FileExistsError:
        out = (work / f"drain-timeout-{record['index']}.json").open('x')
    with out:
        out.write(json.dumps(record, indent=2) + '\n')


def receive(sock, expected, work, step, index):
    started = time.monotonic()
    view = memoryview(expected)
    while view:
        try:
            chunk = sock.recv(min(len(view), 65521))
        except socket.timeout as error:
            # Capture the failing stream before unwinding closes the Guest.
            # Do not write a successful hold or wake other flows with a probe.
            record = dict(round=step + 1, index=index, family=4 if index < PER_FAMILY else 6,
                          queued=len(expected), received=len(expected) - len(view), remaining=len(view),
                          drain_ms=int((time.monotonic() - started) * 1000),
                          recv_timeout_s=sock.gettimeout())
            if os.name == 'nt':
                try:
                    record['host_tcp'] = windows_tcp_info(sock)
                except (ImportError, OSError, AttributeError) as exc:
                    record['host_tcp_error'] = type(exc).__name__
            try:
                record_timeout(work, record)
            except OSError as exc:
                record['log_error'] = exc.errno
            raise TimeoutError(f'held echo stalled {record}') from error
        if not chunk or chunk != view[:len(chunk)]:
            raise ValueError(f'wrong echo with {len(view)} bytes left')
        view = view[len(chunk):]


def payload(index, step, part):
    tag = struct.pack('!QII', step, index, part)
    rng = random.Random(tag)
    return tag + rng.randbytes(BLOCK - len(tag) * 2) + tag[::-1]


def normal(sock, index, step):
    # A short echo buffer can stop the peer reading before we finish
    # writing. Only the deliberately stalled stream should defer reads.
    data = memoryview(payload(index, step, 0))
    sent = received = 0
    end = time.monotonic() + 20
    sock.setblocking(False)
    try:
        while received < len(data):
            timeout = end - time.monotonic()
            if timeout <= 0:
                raise TimeoutError(f'stream {index} stalled at {sent}/{received}')
            reads, writes, _ = select.select([sock], [sock] if sent < len(data) else [], [], timeout)
            if reads:
                try:
                    chunk = sock.recv(65521)
                except BlockingIOError:
                    continue
                if not chunk or chunk != data[received:received + len(chunk)]:
                    raise ValueError(f'wrong payload at {step}/{index}/{received}')
                received += len(chunk)
                if received > sent:
                    raise ValueError('unsolicited data')
            if writes:
                try:
                    n = sock.send(data[sent:])
                except BlockingIOError:
                    continue
                if n <= 0:
                    raise RuntimeError('no send progress')
                sent += n
    finally:
        sock.settimeout(20)


def stall(sock, index, step):
    data = bytearray()
    sock.settimeout(.5)
    try:
        part = 0
        while len(data) < LIMIT:
            part += 1
            block = payload(index, step, part)[:LIMIT - len(data)]
            try:
                n = sock.send(block)
            except socket.timeout:
                if not data:
                    raise
                return data
            if n <= 0:
                raise RuntimeError('no send progress')
            data.extend(block[:n])
    finally:
        sock.settimeout(20)
    raise RuntimeError('did not reach backpressure within 64 MiB')


def listen(resources):
    endpoints = []
    commands = ['pids=""']
    for family, local, guest in TARGETS:
        listener = resources.enter_context(socket.socket(family, socket.SOCK_STREAM))
        if family == socket.AF_INET6:
            listener.setsockopt(socket.IPPROTO_IPV6, socket.IPV6_V6ONLY, 1)
        listener.bind((local, 0))
        listener.listen(PER_FAMILY)
        listener.settimeout(25)
        endpoints.append(listener)
        port = listener.getsockname()[1]
        commands += [
            f'for i in {" ".join(map(str, range(PER_FAMILY)))}; do',
            f'  busybox nc -n {guest} {port} -e /bin/cat &',
            '  pids="$pids $!"',
            'done',
        ]
    commands += ['rc=0', 'for pid in $pids; do wait "$pid" || rc=1; done', 'exit "$rc"']
    return endpoints, '\n'.join(commands)


def exchange(pool, streams, work, step, indices):
    # Fill the selected streams together. Leave the first unread until
    # all fifteen other requests finish, including any parallel drains.
    def exchange_one(i):
        if i in queued:
            receive(streams[i], queued[i], work, step, i)
        normal(streams[i], i, step)

    if len(indices) == 1:
        i = indices[0]
        queued = {i: stall(streams[i], i, step)}
    else:
        fills = {i: pool.submit(stall, streams[i], i, step) for i in indices}
        queued = {i: job.result() for i, job in fills.items()}
    last = indices[0] if indices else None
    pending = [pool.submit(exchange_one, i) for i in range(COUNT) if i != last]
    for job in pending:
        job.result()
    if last is not None:
        exchange_one(last)
    return [(i, len(data)) for i, data in queued.items()]


def exercise(args, streams):
    with (ThreadPoolExecutor(max_workers=COUNT) as pool,
          (args.work / 'progress.csv').open('x') as progress,
          (args.work / 'holds.csv').open('x') as stalls):
        events, holds = csv.writer(progress, lineterminator='\n'), csv.writer(stalls, lineterminator='\n')
        events.writerow(FIELDS)
        holds.writerow(STALLS)
        start = time.monotonic()
        deadline = start + args.seconds
        report = start
        rounds, pauses, extra = 0, 0, 0
        while True:
            tick = time.monotonic()
            indices = []
            if rounds % args.stall_every == 0:
                indices = [target_index(rounds // args.stall_every + i) for i in range(args.stall_width)]
            for held, size in exchange(pool, streams, args.work, rounds, indices):
                extra += size
                pauses += 1
                holds.writerow([rounds + 1, held, size])
            if indices:
                stalls.flush()
            rounds += 1
            now = time.monotonic()
            if now >= report and now < deadline:
                events.writerow([int((now - start) * 1000), rounds, pauses, extra, COUNT * BLOCK * rounds + extra])
                progress.flush()
                report = now + 60
            time.sleep(max(0, min(deadline, tick + args.period_ms / 1000) - now))
            if time.monotonic() >= deadline:
                break
        events.writerow([int((time.monotonic() - start) * 1000), rounds, pauses, extra, COUNT * BLOCK * rounds + extra])
        for sock in streams:
            sock.shutdown(socket.SHUT_WR)
        for i, sock in enumerate(streams):
            if sock.recv(1):
                raise ValueError(f'extra data on stream {i}')


def run(args):
    args.work.mkdir()
    env = os.environ.copy()
    env.pop('TRAMES_TEST_NET_PAIRS', None)
    with ExitStack() as stack:
        listeners, script = listen(stack)
        cmd = [args.runner.resolve(), 'env', 'run', args.environment, '--kernel', 'guest',
               '--cpus', '8', '--memory-mib', '1024', '--host', '--', '/bin/sh', '-ec', script]
        log = stack.enter_context((args.work / 'monitor.log').open('x'))
        guest = subprocess.Popen(cmd, env=env, stdin=subprocess.DEVNULL, stdout=log, stderr=log)
        print('runner', guest.pid, flush=True)
        try:
            with ExitStack() as connections:
                streams = []
                for listener in listeners:
                    for _ in range(PER_FAMILY):
                        stream = connections.enter_context(listener.accept()[0])
                        stream.settimeout(20)
                        stream.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 65536)
                        streams.append(stream)
                exercise(args, streams)
            if guest.wait(timeout=30) != 0:
                raise RuntimeError(f'Guest failed, see {log.name}')
        finally:
            if guest.poll() is None:
                guest.terminate()
                try:
                    guest.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    guest.kill()
                    guest.wait()

    queues = []
    for line in (args.work / 'monitor.log').read_text().splitlines():
        if line.startswith('Ethernet pair=') or line.startswith('Ethernet gso='):
            record = {k:int(v) for k,v in (item.split('=') for item in line.split()[1:])}
            if 'pair' in record:
                queues.append(record)
            else:
                queues[-1].update(record)
    final = dict(queues=queues, seconds=args.seconds, stall_every=args.stall_every, stall_width=args.stall_width,
                 period_ms=args.period_ms, guest_exit=guest.returncode, eof=COUNT)
    (args.work / 'complete.json').write_text(json.dumps(final, indent=2) + '\n')


def table(path, fields):
    with path.open() as f:
        rows = csv.reader(f)
        if tuple(next(rows)) != fields:
            raise ValueError(f'unexpected columns in {path}')
        for row in rows:
            yield tuple(map(int, row))


def verify(work):
    info = json.loads((work / 'complete.json').read_text())
    width = info.get('stall_width', 1)
    queues = sorted(info['queues'], key=lambda q: q['pair'])
    if (info['guest_exit'] != 0 or info['eof'] != COUNT or info['seconds'] < 1
            or info['stall_every'] < 1 or info['period_ms'] < 1 or not 1 <= width <= PER_FAMILY
            or [q['pair'] for q in queues] != list(range(8))
            or any(q['pairs'] != 8 or not q['gso'] or not q['refill'] for q in queues)):
        raise ValueError('missing Guest completion or queue negotiations')
    extra = [0] * COUNT
    held = [0]
    for step, index, size in table(work / 'holds.csv', STALLS):
        group, offset = divmod(len(held) - 1, width)
        if (step != 1 + group * info['stall_every'] or index != target_index(group + offset)
                or not 0 < size < LIMIT):
            raise ValueError(f'inconsistent held stream {step} {index} {size}')
        held.append(held[-1] + size)
        extra[index] += size
    previous, count = -1, 0
    for at, rounds, pauses, size, total in table(work / 'progress.csv', FIELDS):
        if (at < 0 or at < previous or rounds < count or not rounds
                or (not count and rounds != 1 and at < info['seconds'] * 1000)
                or (count and at - previous > 120000 + info['period_ms'])
                or pauses != width * (1 + (rounds - 1) // info['stall_every'])
                or pauses >= len(held) or size != held[pauses]
                or total != rounds * BLOCK * COUNT + size):
            raise ValueError(f'inconsistent checkpoint at {at} ms')
        previous, count = at, rounds
    if (previous < info['seconds'] * 1000 or not count
            or width * (1 + (count - 1) // info['stall_every']) != len(held) - 1):
        raise ValueError('missing final checkpoint')
    totals = [count * BLOCK + n for n in extra]
    active = sum(min(q['rx_bytes'], q['tx_bytes']) > (1 << 20) for q in queues)
    print(f'{previous} ms, {count} rounds, {len(held) - 1} holds, {sum(totals)} bytes each way, '
          f'{min(totals)} to {max(totals)} bytes per stream, {active} bulk queue pairs')
    print(f'IPv4 {sum(totals[:PER_FAMILY])}, IPv6 {sum(totals[PER_FAMILY:])}, '
          f'minimum complete sequence spaces per stream {min(totals) // (1 << 32)}')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('work', type=Path, help='fresh output directory or existing data to check')
    parser.add_argument('--runner', type=Path, help='omit to check a completed run')
    parser.add_argument('--environment', default='bench', help='stopped Alpine test environment')
    parser.add_argument('--seconds', type=int, default=120)
    parser.add_argument('--period-ms', type=int, default=1000)
    parser.add_argument('--stall-every', type=int, default=300)
    parser.add_argument('--stall-width', type=int, choices=range(1, PER_FAMILY + 1), default=1,
                        help='number of simultaneous unread streams per stall (default 1)')
    options = parser.parse_args()
    if options.runner:
        if (not 1 <= options.seconds <= 86400 or not 1 <= options.period_ms <= 60000
                or options.stall_every < 1):
            parser.error('invalid duration or interval')
        run(options)
    verify(options.work)
