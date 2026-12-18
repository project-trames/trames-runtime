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
    if request.get('docker_host_port') and case['id'] == 'apps.docker':
        environment.update(QA_DOCKER_HOST_PORT=str(request['docker_host_port']), QA_TOKEN=request['token'])
    # /work is a manifest-relative fixture root, never a global guest symlink.
    script = case['script'].replace('/work', str(directory))
    argv = ['/bin/sh', '-ec', script]
    if case.get('isolate_mounts'):
        argv = ['unshare', '--mount', '--pid', '--fork', '--mount-proc', '/bin/sh', '-ec', 'mount --make-rprivate /; '+script]
    process = subprocess.Popen(argv, cwd=directory, env=environment,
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
    def __init__(self, port, deadline=None, *, connection=None):
        self.deadline = deadline
        self.socket = (socket.create_connection(('127.0.0.1', port), timeout=30)
                       if connection is None else connection)
        self.counter = 0
        self.read()

    def exact(self, n):
        result = b''
        while len(result) < n:
            if self.deadline is not None:
                remaining = self.deadline - time.monotonic()
                if remaining <= 0:
                    raise TimeoutError('workload deadline while reading Marionette')
                self.socket.settimeout(remaining)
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
        except socket.timeout as error:
            raise TimeoutError(name + ': browser response deadline') from error
        except (OSError, EOFError) as error:
            raise RuntimeError(name + ': ' + repr(error)) from error
        if message[:2] != [1, self.counter] or message[2] is not None:
            raise ValueError('Marionette command failed: ' + repr(message))
        return message[3]


def browser_environment(directory):
    environment = dict(os.environ, MOZ_ENABLE_WAYLAND='1', GDK_BACKEND='wayland', MOZ_LOG='timestamp,nsDocShell:3', MOZ_LOG_FILE=str(directory / 'moz.log'))
    # Do not inherit diagnostic sandbox/graphics bypasses from a developer shell.
    for name in ['MOZ_DISABLE_CONTENT_SANDBOX', 'MOZ_DISABLE_RDD_SANDBOX', 'MOZ_DISABLE_GPU_SANDBOX', 'MOZ_DISABLE_WAYLAND_PROXY', 'MOZ_DISABLE_GMP_SANDBOX', 'MOZ_DISABLE_SOCKET_PROCESS_SANDBOX', 'MOZ_AVOID_OPENGL_ALTOGETHER', 'LIBGL_ALWAYS_SOFTWARE', 'MOZ_HEADLESS']:
        environment.pop(name, None)
    return environment


def firefox(request, directory, workspace=None, *, timings=None):
    executable = next((p for p in ['/usr/bin/firefox', '/usr/bin/firefox-esr'] if Path(p).is_file()), None)
    if not executable:
        return dict(status='blocked', reason='offline Firefox fixture is not installed')
    # The page is served inside the guest; browser measurement makes no external requests.
    # Record one timestamp per milestone, without logging inside the wait loop.
    # The HTTP server can see retries. Keep the first valid request/receipt.
    if timings is None:
        timings = {}
    def mark(name):
        if launched is not None:
            timings.setdefault(name, round(time.monotonic() - launched, 3))

    ready = threading.Event()
    report = {}
    captured = threading.Event()
    destination = None
    page = request['page'].replace('__TOKEN__', request['token']).encode()

    class Handler(http.server.BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def do_GET(self):
            if self.path != '/':
                self.send_error(404)
                return
            mark("first_get")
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
            mark("page_ready")
            ready.set()
            # Only the validated page can receive the owned loopback URL.
            # Keep it on screen until the host has taken its first capture.
            self.send_response(204)
            if workspace is not None and captured.wait(max(0, deadline - time.monotonic())):
                if destination:
                    self.send_header('X-Trames-Workspace', destination)
            self.end_headers()

    launched = None
    server = http.server.ThreadingHTTPServer(('127.0.0.1', 0), Handler)
    server.daemon_threads = True
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    with socket.socket() as probe:
        probe.bind(('127.0.0.1', 0))
        marionette_port = probe.getsockname()[1]
    profile = directory / 'profile'
    profile.mkdir()
    prefs = {'marionette.port': marionette_port}
    if workspace is not None:
        # Avoid unrelated connectivity probes in the disposable profile.
        # Preserve the product sandbox, process model and graphics defaults.
        prefs.update({
            'browser.startup.homepage_override.mstone': 'ignore',
            'browser.shell.checkDefaultBrowser': False,
            'network.captive-portal-service.enabled': False,
            'network.connectivity-service.enabled': False,
            'datareporting.policy.dataSubmissionEnabled': False,
        })
    (profile / 'user.js').write_text(''.join(
        'user_pref(%s, %s);\n' % (json.dumps(k), json.dumps(v)) for k, v in prefs.items()))
    environment = browser_environment(directory)
    headless = request['driver'] == 'code-server-headless'
    if headless:
        environment.update(MOZ_HEADLESS='1', MOZ_HEADLESS_WIDTH='1440', MOZ_HEADLESS_HEIGHT='900')
    process = None
    try:
        with (directory / 'firefox.stdout').open('wb') as stdout, (directory / 'firefox.stderr').open('wb') as stderr:
            launched = time.monotonic()
            deadline = launched + request['timeout']
            process = subprocess.Popen([executable, '--no-remote', '--profile', str(profile), '--marionette', 'http://127.0.0.1:%d/' % server.server_port], env=environment, stdout=stdout, stderr=stderr, start_new_session=True)
            def session(url=None, check=None):
                nonlocal destination
                while not ready.wait(.2):
                    if process.poll() is not None:
                        return dict(status='failed', reason='Firefox exited before local DOM/JS readiness', exit_code=process.returncode)
                    if time.monotonic() >= deadline:
                        return dict(status='timed_out', reason='Firefox local DOM/JS did not become ready')
                if not headless:
                    emit('READY', dict(token=request['token'], title=report['title'], dom_loaded=True, pid=process.pid))
                    # The platform actor captures actual presented pixels, then acknowledges.
                    available, _, _ = select.select([sys.stdin], [], [], request.get('capture_timeout', 30))
                    if not available or sys.stdin.readline().strip() != 'CAPTURED:' + request['token']:
                        return dict(status='failed', reason='missing native pixel capture acknowledgment')
                    # For the integrated workspace, a single monotonic budget covers
                    # browser startup, navigation, file watching, terminal and exit.
                    mark("capture_ack")
                session_start = time.monotonic()
                destination = url
                captured.set()
                client = Marionette(marionette_port, deadline if workspace is not None else None)
                try:
                    # A workspace is a long-running web app. Its own editor,
                    # watcher and terminal checks determine when it is usable.
                    options = {'capabilities': {'alwaysMatch': {'pageLoadStrategy': 'none'}}} if workspace is not None else {}
                    mark("marionette_connected")
                    client.command('WebDriver:NewSession', options)
                    mark("session_ready")
                    session_seconds = time.monotonic() - session_start
                    if workspace is not None:
                        result = check(client)
                        result['session_seconds'] = session_seconds
                    mark("quit_requested")
                    client.command('Marionette:Quit', {'flags': ['eAttemptQuit']})
                finally:
                    client.socket.close()
                try:
                    close_timeout = request.get('close_timeout', 30)
                    if workspace is not None:
                        close_timeout = min(close_timeout, max(0, deadline - time.monotonic()))
                    code = process.wait(timeout=close_timeout)
                    mark("browser_exit")
                except subprocess.TimeoutExpired:
                    return dict(status='timed_out', reason='Firefox did not exit after graceful quit')
                if workspace is not None:
                    result['browser_exit'] = code
                    result['assertions']['clean_exit'] = code == 0
                    if code != 0:
                        result.update(status='failed', reason='Firefox did not exit cleanly')
                    return result
                return dict(status='completed' if code == 0 else 'failed', exit_code=code,
                            assertions=dict(dom_loaded=True, title=True, clean_exit=code == 0), page=report)

            if workspace is None:
                return session()
            return workspace(request, directory, session, emit, stop, deadline)
    finally:
        captured.set()
        stop(process)
        server.shutdown()
        thread.join(timeout=2)


def probe_web(port, token):
    import urllib.request
    import struct
    import hashlib
    import secrets
    with urllib.request.urlopen('http://127.0.0.1:%d/qa' % port, timeout=10) as response:
        assert response.read().decode() == token
    key = encoded(secrets.token_bytes(16))
    with socket.create_connection(('127.0.0.1', port), timeout=10) as peer:
        peer.sendall(('GET /ws HTTP/1.1\r\nHost: localhost\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: '+key+'\r\n\r\n').encode())
        header = b''
        while not header.endswith(b'\r\n\r\n'):
            header += peer.recv(1)
            assert len(header) < 8192
        expected = encoded(hashlib.sha1((key+'258EAFA5-E914-47DA-95CA-C5AB0DC85B11').encode()).digest())
        assert header.startswith(b'HTTP/1.1 101 ') and expected.encode() in header
        payload=token.encode();mask=secrets.token_bytes(4)
        peer.sendall(bytes([0x81,0x80|len(payload)])+mask+bytes(b^mask[i%4] for i,b in enumerate(payload)))
        def exact(n):
            data=b''
            while len(data)<n:
                part=peer.recv(n-len(data));assert part;data+=part
            return data
        frame=exact(2);assert frame==bytes([0x81,len(payload)]);assert exact(len(payload))==payload
    return dict(http=True, websocket=True)


def web(request, directory):
    executable=shutil.which('node')
    if not executable:return dict(status='blocked',reason='missing Node fixture')
    source=r"""const http=require('http'),crypto=require('crypto');
const token=process.argv[2];
const s=http.createServer((req,res)=>{if(req.url!='/qa'){res.writeHead(404);res.end();return}res.end(token)});
s.on('upgrade',(req,socket)=>{
 const accept=crypto.createHash('sha1').update(req.headers['sec-websocket-key']+'258EAFA5-E914-47DA-95CA-C5AB0DC85B11').digest('base64');
 socket.write('HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: '+accept+'\r\n\r\n');
 let buffer=Buffer.alloc(0);
 socket.on('data',chunk=>{buffer=Buffer.concat([buffer,chunk]);if(buffer.length<6)return;const n=buffer[1]&127;if(n>125||!(buffer[1]&128)){socket.destroy();return}if(buffer.length<6+n)return;let p=Buffer.alloc(n);for(let i=0;i<n;i++)p[i]=buffer[6+i]^buffer[2+i%4];socket.end(Buffer.concat([Buffer.from([129,n]),p]));});
});
s.listen(0,'127.0.0.1',()=>console.log(s.address().port));
process.on('SIGTERM',()=>s.close(()=>process.exit(0)));
"""
    script=directory/'server.js';script.write_text(source)
    process=subprocess.Popen([executable,str(script),request['token']],stdout=subprocess.PIPE,stderr=subprocess.PIPE,start_new_session=True)
    try:
        assert select.select([process.stdout],[],[],20)[0], 'Node did not listen'
        port=int(process.stdout.readline())
        guest=probe_web(port,request['token'])
        emit('READY',dict(kind='web',token=request['token'],port=port))
        assert select.select([sys.stdin],[],[],90 if request.get('host_browser') else 30)[0], 'host HTTP/WebSocket receipt timed out'
        assert sys.stdin.readline().strip()=='CAPTURED:'+request['token']
        process.terminate();assert process.wait(timeout=10)==0
        return dict(status='completed',assertions=dict(guest_http=guest['http'],guest_websocket=guest['websocket'],clean_exit=True))
    finally:
        stop(process)
        process.stdout.close();process.stderr.close()


def terminal_foot(request, directory):
    executable=shutil.which('foot')
    if not executable:return dict(status='blocked',reason='missing original foot fixture')
    # Truecolor cells provide the same strict pixel oracle as the local web page.
    paint="trap 'exit 0' HUP TERM; printf '\\033[48;2;22;163;74m%80s\\n\\033[48;2;213;57;169m%80s\\n\\033[48;2;38;139;210m%80s\\n\\033[0m' ' ' ' ' ' '; printf 'Trames terminal input/output ready\\n'; while :; do sleep 300; done"
    keyboard=request.get('native_input')
    input_file=directory/'keyboard.txt'
    if keyboard:
        paint=paint.replace("while :; do sleep 300; done",'IFS= read -r value; printf \'%s\' "$value" >'+str(input_file)+'; while :; do sleep 300; done')
    process=subprocess.Popen([executable,'--title=TramesQA:'+request['token'],'/bin/sh','-c',paint],stdout=subprocess.PIPE,stderr=subprocess.PIPE,start_new_session=True)
    try:
        time.sleep(2)
        assert process.poll() is None,'foot exited before native presentation'
        emit('READY',dict(token=request['token'],kind='graphics'))
        assert select.select([sys.stdin],[],[],30)[0],'missing native capture/close receipt'
        assert sys.stdin.readline().strip()=='CAPTURED:'+request['token']
        if keyboard:
            deadline=time.monotonic()+10
            while not input_file.exists() and time.monotonic()<deadline:time.sleep(.05)
            actual=input_file.read_text() if input_file.exists() else None
            (directory/'keyboard.log').write_text(json.dumps(dict(expected=keyboard,actual=actual)))
            assert actual==keyboard,'native keyboard bytes differ'
            emit('READY',dict(token=request['token'],kind='close'))
            assert select.select([sys.stdin],[],[],30)[0]
            assert sys.stdin.readline().strip()=='CAPTURED:'+request['token']
        code=process.wait(timeout=30)
        assertions=dict(clean_exit=code==0)
        if keyboard:assertions['native_keyboard']=True
        return dict(status='completed' if code==0 else 'failed',exit_code=code,assertions=assertions)
    finally:
        stop(process)
        stdout,stderr=process.communicate();(directory/'foot.stdout.log').write_bytes(stdout);(directory/'foot.stderr.log').write_bytes(stderr)



def original_graphics(request,directory):
    if request['id'] in ['gui.terminal-foot','ux.keyboard-layout']:return terminal_foot(request,directory)
    name={'gui.wayland-shm':'weston-simple-shm','gui.gtk3-demo':'gtk3-demo'}[request['id']]
    binary=shutil.which(name)
    if not binary:return dict(status='blocked',reason='missing original '+name+' fixture')
    env=dict(os.environ,GDK_BACKEND='wayland')
    with (directory/'client.stdout.log').open('wb') as stdout,(directory/'client.stderr.log').open('wb') as stderr:
        process=subprocess.Popen([binary],env=env,stdout=stdout,stderr=stderr,start_new_session=True)
        try:
            time.sleep(1)
            assert process.poll() is None,'original client exited before native frame'
            emit('READY',dict(token=request['token'],kind='graphics'))
            assert select.select([sys.stdin],[],[],60)[0],'missing native capture/close receipt'
            assert sys.stdin.readline().strip()=='CAPTURED:'+request['token']
            code=process.wait(timeout=30)
            return dict(status='completed' if code==0 else 'failed',exit_code=code,assertions=dict(clean_exit=code==0))
        finally:stop(process)

def main(request):
    started = time.monotonic()
    result = None
    browser_times = {}
    scratch = tempfile.mkdtemp(prefix='tqa-' + request['token'][:8] + '-')
    directory = Path(scratch).resolve()
    try:
        try:
            if request['driver'] in ['code-server','code-server-headless','micro']:
                namespace={'__name__':'qa_code_server'}
                exec(compile(request['module_source'],'qa_code_server.py','exec'),namespace)
                if request['driver'] in ('code-server', 'code-server-headless'):
                    result=firefox(request,directory,namespace['run'],timings=browser_times)
                else:
                    result=namespace['run'](request,directory,Marionette,emit,stop,browser_environment)
            elif request['driver'] == 'firefox':
                result = firefox(request, directory, timings=browser_times)
            else:
                result = {'web':web,'graphics':original_graphics}.get(request['driver'],cli)(request,directory)
        except (TimeoutError, subprocess.TimeoutExpired) as error:
            result = dict(status='timed_out', reason=repr(error))
        except BaseException as error:
            result = dict(status='infrastructure_error', reason=repr(error))
        if result['status'] not in ['completed'] or request.get('case',{}).get('retain_logs'):
            diagnostics = {}
            for path in directory.glob('*.log*'):
                if path.is_file():
                    diagnostics[path.name] = encoded(path.read_bytes()[-262144:])
            for name in ['firefox.stdout', 'firefox.stderr']:
                path = directory / name
                if path.is_file():
                    diagnostics[name] = encoded(path.read_bytes()[-262144:])
            postgres=directory/'pg/server.log'
            if postgres.is_file():diagnostics['pg-server.log']=encoded(postgres.read_bytes()[-262144:])
            try:
                p = subprocess.run(['/bin/dmesg'], capture_output=True, timeout=3)
                diagnostics['dmesg'] = encoded(p.stdout[-262144:])
            except (OSError, subprocess.SubprocessError):
                pass
            result['diagnostics'] = diagnostics
    finally:
        try:
            shutil.rmtree(directory)
        except OSError as error:
            if result is None:result = {}
            result.update(status='infrastructure_error', cleanup_error=repr(error))
    if browser_times:
        result["browser_elapsed_seconds"] = browser_times
    result.update(id=request['id'], token=request['token'], seconds=time.monotonic() - started, guest_machine=os.uname().machine)
    emit('RESULT', result)


if __name__ == '__main__':
    main(json.loads(Path(sys.argv[1]).read_text()))
