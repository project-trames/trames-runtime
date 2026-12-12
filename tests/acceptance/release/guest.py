#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Identical offline workload on all five products; JSON line protocol on the test channel."""
import base64
import hashlib
import http.server
import json
import os
from pathlib import Path
import select
import signal
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time


def emit(kind, value):
    print('TRAMES_QA_' + kind + ':' + json.dumps(value, separators=(',', ':')), flush=True)


def encoded(data):
    return base64.b64encode(data).decode()


def stop(process):
    if process is not None:
        try:
            os.killpg(process.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        process.wait()


def cli(request, directory):
    case = request['case']
    search = '/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin'
    resolved = {p: shutil.which(Path(p).name, path=search) for p in case['requires']}
    missing = [p for p, location in resolved.items() if location is None]
    if missing:
        return dict(status='blocked', reason='missing fixture programs', missing=missing)
    environment = dict(os.environ, PATH='/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin',
                       LANG='C', LC_ALL='C', TZ='UTC', HOME=str(directory), TMPDIR=str(directory), PYTHONHASHSEED='0')
    # /work is a manifest-relative fixture root, never a global guest symlink.
    script = case['script'].replace('/work', str(directory))
    process = subprocess.Popen(['/bin/sh', '-ec', script], cwd=directory, env=environment,
                               stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                               start_new_session=True)
    try:
        try:
            stdout, stderr = process.communicate(timeout=request['timeout'])
            status = 'completed'
        except subprocess.TimeoutExpired:
            stop(process)
            stdout, stderr = process.communicate()
            status = 'timed_out'
        artifacts = {}
        for name in case.get('artifacts', []):
            relative = Path(name).relative_to('/work')
            path = directory / relative
            if path.is_file() and not path.is_symlink() and directory in path.resolve().parents:
                if path.stat().st_size > 1024 * 1024:
                    raise ValueError('artifact exceeds the 1 MiB protocol bound')
                artifacts[name] = encoded(path.read_bytes())
        return dict(status=status, exit_code=process.returncode, stdout=encoded(stdout), stderr=encoded(stderr), artifacts=artifacts, resolved_programs=resolved)
    finally:
        stop(process)


class Marionette:
    """Sequential Mozilla length-prefixed protocol; no browser driver package."""
    def __init__(self, port):
        self.socket = socket.create_connection(('127.0.0.1', port), timeout=30)
        self.counter = 0
        self.read()

    def exact(self, n):
        result = b''
        while len(result) < n:
            part = self.socket.recv(n - len(result))
            if not part:
                raise EOFError('Marionette closed')
            result += part
        return result

    def read(self):
        length = b''
        while not length.endswith(b':'):
            length += self.exact(1)
            if len(length) > 12:
                raise ValueError('invalid Marionette frame length')
        size = int(length[:-1])
        if not 0 < size <= 1024 * 1024:
            raise ValueError('oversized Marionette frame')
        return json.loads(self.exact(size))

    def command(self, name, parameters):
        self.counter += 1
        data = json.dumps([0, self.counter, name, parameters]).encode()
        self.socket.sendall(str(len(data)).encode() + b':' + data)
        try:
            message = self.read()
        except (OSError, EOFError) as error:
            raise RuntimeError(name + ': ' + repr(error)) from error
        if message[:2] != [1, self.counter] or message[2] is not None:
            raise ValueError('Marionette command failed: ' + repr(message))
        return message[3]


def firefox(request, directory):
    executable = next((p for p in ['/usr/bin/firefox', '/usr/bin/firefox-esr'] if Path(p).is_file()), None)
    if not executable:
        return dict(status='blocked', reason='offline Firefox fixture is not installed')
    # The page is served inside the guest; browser measurement makes no external requests.
    ready = threading.Event()
    report = {}
    page = request['page'].replace('__TOKEN__', request['token']).encode()

    class Handler(http.server.BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def do_GET(self):
            if self.path != '/':
                self.send_error(404)
                return
            self.send_response(200)
            self.send_header('Content-Type', 'text/html; charset=utf-8')
            self.send_header('Content-Length', str(len(page)))
            self.end_headers()
            self.wfile.write(page)

        def do_POST(self):
            length = int(self.headers.get('Content-Length', '0'))
            if self.path != '/ready' or not 0 < length <= 8192:
                self.send_error(400)
                return
            value = json.loads(self.rfile.read(length))
            if value.get('token') != request['token'] or value.get('title') != 'TramesQA:' + request['token'] or value.get('canvas') != [22, 163, 74, 255] or value.get('dom') != 'ready' or value.get('readyState') != 'complete':
                self.send_error(400)
                return
            report.update(value)
            self.send_response(204)
            self.end_headers()
            ready.set()

    server = http.server.ThreadingHTTPServer(('127.0.0.1', 0), Handler)
    server.daemon_threads = True
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    with socket.socket() as probe:
        probe.bind(('127.0.0.1', 0))
        marionette_port = probe.getsockname()[1]
    profile = directory / 'profile'
    profile.mkdir()
    (profile / 'user.js').write_text('user_pref("marionette.port", %d);\n' % marionette_port)
    environment = dict(os.environ, MOZ_ENABLE_WAYLAND='1', GDK_BACKEND='wayland', MOZ_LOG='timestamp,nsDocShell:3', MOZ_LOG_FILE=str(directory / 'moz.log'))
    # Do not inherit diagnostic sandbox/graphics bypasses from a developer shell.
    for name in ['MOZ_DISABLE_CONTENT_SANDBOX', 'MOZ_DISABLE_RDD_SANDBOX', 'MOZ_DISABLE_GPU_SANDBOX', 'MOZ_DISABLE_WAYLAND_PROXY', 'MOZ_DISABLE_GMP_SANDBOX', 'MOZ_DISABLE_SOCKET_PROCESS_SANDBOX', 'MOZ_AVOID_OPENGL_ALTOGETHER', 'LIBGL_ALWAYS_SOFTWARE', 'MOZ_HEADLESS']:
        environment.pop(name, None)
    process = None
    try:
        with (directory / 'firefox.stdout').open('wb') as stdout, (directory / 'firefox.stderr').open('wb') as stderr:
            process = subprocess.Popen([executable, '--no-remote', '--profile', str(profile), '--marionette', 'http://127.0.0.1:%d/' % server.server_port], env=environment, stdout=stdout, stderr=stderr, start_new_session=True)
            deadline = time.monotonic() + request['timeout']
            while not ready.wait(.2):
                if process.poll() is not None:
                    return dict(status='failed', reason='Firefox exited before local DOM/JS readiness', exit_code=process.returncode)
                if time.monotonic() >= deadline:
                    return dict(status='timed_out', reason='Firefox local DOM/JS did not become ready')
            emit('READY', dict(token=request['token'], title=report['title'], dom_loaded=True, pid=process.pid))
            # The platform actor captures actual presented pixels, then acknowledges.
            available, _, _ = select.select([sys.stdin], [], [], request.get('capture_timeout', 30))
            if not available or sys.stdin.readline().strip() != 'CAPTURED:' + request['token']:
                return dict(status='failed', reason='missing native pixel capture acknowledgment')
            client = Marionette(marionette_port)
            client.command('WebDriver:NewSession', {})
            client.command('Marionette:Quit', {'flags': ['eAttemptQuit']})
            client.socket.close()
            try:
                code = process.wait(timeout=request.get('close_timeout', 30))
            except subprocess.TimeoutExpired:
                return dict(status='timed_out', reason='Firefox did not exit after graceful quit')
            return dict(status='completed' if code == 0 else 'failed', exit_code=code,
                        assertions=dict(dom_loaded=True, title=True, clean_exit=code == 0), page=report)
    finally:
        stop(process)
        server.shutdown()
        thread.join(timeout=2)


def main(request):
    started = time.monotonic()
    result = None
    with tempfile.TemporaryDirectory(prefix='trames-release-' + request['token'] + '-') as scratch:
        directory = Path(scratch).resolve()
        try:
            result = firefox(request, directory) if request['driver'] == 'firefox' else cli(request, directory)
        except BaseException as error:
            result = dict(status='infrastructure_error', reason=repr(error))
        if result['status'] not in ['completed']:
            diagnostics = {}
            for path in directory.glob('*.log*'):
                if path.is_file():
                    diagnostics[path.name] = encoded(path.read_bytes()[-262144:])
            for name in ['firefox.stdout', 'firefox.stderr']:
                path = directory / name
                if path.is_file():
                    diagnostics[name] = encoded(path.read_bytes()[-262144:])
            try:
                p = subprocess.run(['/bin/dmesg'], capture_output=True, timeout=3)
                diagnostics['dmesg'] = encoded(p.stdout[-262144:])
            except (OSError, subprocess.SubprocessError):
                pass
            result['diagnostics'] = diagnostics
    result.update(id=request['id'], token=request['token'], seconds=time.monotonic() - started, guest_machine=os.uname().machine)
    emit('RESULT', result)


if __name__ == '__main__':
    main(json.loads(Path(sys.argv[1]).read_text()))
