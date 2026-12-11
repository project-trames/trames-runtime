# SPDX-License-Identifier: GPL-3.0-or-later
"""Original distro services: concurrent HTTP, signal wakeups, groups and reaping."""
from concurrent.futures import ThreadPoolExecutor
import errno
import http.client
import json
import os
import platform
import selectors
import signal
import socket
import subprocess
import sys
import time

PYTHON_SERVER = r'''
import http.server, json, os, signal, subprocess, sys, threading
helper = subprocess.Popen(['/bin/sleep', '600'])
count = 0
class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        body = json.dumps({'path': self.path, 'signals': count}).encode()
        self.send_response(200)
        self.send_header('Content-Type', 'application/json')
        self.send_header('Content-Length', str(len(body)))
        self.end_headers()
        self.wfile.write(body)
    def log_message(self, *args):
        pass
server = http.server.ThreadingHTTPServer(('127.0.0.1', int(sys.argv[1])), Handler)
def notify(signum, frame):
    global count
    count += 1
    print(json.dumps({'signal': count}), flush=True)
def stop(signum, frame):
    threading.Thread(target=server.shutdown).start()
signal.signal(signal.SIGUSR1, notify)
signal.signal(signal.SIGTERM, stop)
print(json.dumps({'port': server.server_port, 'pid': os.getpid(), 'helper': helper.pid}), flush=True)
server.serve_forever(poll_interval=0.05)
server.server_close()
assert helper.wait(timeout=10) == -signal.SIGTERM
print(json.dumps({'stopped': True}), flush=True)
'''


def line(process, timeout=45):
    # unbuffered pipe: readiness and readline observe the same bytes.
    with selectors.DefaultSelector() as selector:
        selector.register(process.stdout, selectors.EVENT_READ)
        assert selector.select(timeout), 'service readiness/signal acknowledgment timed out'
    data = process.stdout.readline()
    assert data, ('service closed output', process.poll(), process.stderr.read().decode())
    return json.loads(data)


def request(port, path, signals):
    connection = http.client.HTTPConnection('127.0.0.1', port, timeout=15)
    try:
        connection.request('GET', path)
        response = connection.getresponse()
        assert response.status == 200
        assert json.loads(response.read()) == {'path': path, 'signals': signals}
    finally:
        connection.close()


def service(name, command):
    port = 0
    for cycle in range(2):
        process = subprocess.Popen([*command, str(port)], stdout=subprocess.PIPE,
                                   stderr=subprocess.PIPE, bufsize=0, start_new_session=True)
        try:
            ready = line(process)
            assert ready['pid'] == process.pid and ready['helper'] != process.pid
            assert port == 0 or port == ready['port']
            port = ready['port']
            request(port, '/ready', 0)
            os.kill(process.pid, signal.SIGUSR1)
            assert line(process, 15) == {'signal': 1}
            began = time.monotonic()
            requests = 0
            with ThreadPoolExecutor(max_workers=4) as workers:
                # Pace batches to bound traffic even on a fast host, while
                # keeping the service active for at least eight seconds.
                while time.monotonic() - began < 8 or requests < 16:
                    batch_started = time.monotonic()
                    paths = [f'/{name}/{cycle}/{requests + i}' for i in range(8)]
                    list(workers.map(lambda path: request(port, path, 1), paths))
                    requests += len(paths)
                    time.sleep(max(0, 0.25 - (time.monotonic() - batch_started)))
            # Exercise a signal after the service returns to its blocking wait.
            time.sleep(0.1)
            os.kill(process.pid, signal.SIGUSR1)
            assert line(process, 15) == {'signal': 2}
            request(port, '/after-signal', 2)
            os.killpg(process.pid, signal.SIGTERM)
            assert process.wait(timeout=25) == 0
            assert json.loads(process.stdout.read()) == {'stopped': True}
            assert process.stderr.read() == b''
            try:
                os.kill(ready['helper'], 0)
            except ProcessLookupError:
                pass
            else:
                raise AssertionError('service did not reap its helper')
            with socket.socket() as probe:
                probe.settimeout(5)
                assert probe.connect_ex(('127.0.0.1', port)) == errno.ECONNREFUSED
            print(json.dumps({'service': name, 'cycle': cycle, 'requests': requests,
                              'elapsed': time.monotonic() - began}), file=sys.stderr, flush=True)
        finally:
            if process.poll() is None:
                os.killpg(process.pid, signal.SIGKILL)
                process.wait(timeout=10)
            process.stdout.close()
            process.stderr.close()


assert platform.machine() == 'x86_64'
assert len(sys.argv) == 2
service('python', [sys.executable, '-c', PYTHON_SERVER])
service('node', ['/usr/bin/node', '-e', sys.argv[1]])
print('services-amd64 ok', flush=True)
