#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Exercise dedicated desktop Guest volumes with installed distro packages."""
import argparse
import base64
import inspect
import json
import secrets
import os
from pathlib import Path
import socket
import subprocess

RELEASE = Path(__file__).resolve().parents[2] / "acceptance/release"


class Product:
    def __init__(self, args):
        cli = str(args.runner.resolve())
        self.env = [cli, 'env']
        self.name = args.name
        self.live = (self.env + ['exec', self.name, '-T'] if os.name == 'nt'
                     else [cli, '-e', self.name, 'exec']) + ['--']
        self.options = ['--kernel', 'guest', '--outbound', '--cpus', str(args.cpus),
                        '--memory-mib', str(args.memory)]

    def lifecycle(self, action):
        command = self.env + [action, self.name]
        if action != 'stop':
            command.extend(self.options)
        subprocess.run(command, input=b'', check=True, timeout=150)

    def run(self, argv, stdin=b'', *, check=True, timeout=180):
        p = subprocess.run(self.live + argv, input=stdin, capture_output=True, timeout=timeout)
        if check and p.returncode:
            raise RuntimeError((argv[0], p.returncode, p.stdout[-1000:], p.stderr[-1000:]))
        return p


def systemd(product):
    script = '''test "$(cat /proc/1/comm)" = systemd
systemctl is-system-running --wait
systemctl is-active multi-user.target console-getty.service
systemctl --failed --no-pager
test "$(systemctl show -p NRestarts --value console-getty.service)" = 0
stat -f -c "tmpfs blocks=%b free=%a" /tmp
test "$(stat -f -c %b /tmp)" -gt 0
getent ahostsv4 deb.debian.org'''
    print(product.run(['/bin/sh', '-ec', script]).stdout.decode(), flush=True)


def code_server(product, args):
    from session_code import CONFIG, cases, verify_output

    systemd(product)
    home = product.run(['/usr/bin/mktemp', '-d', '/root/trames-code.XXXXXXXX']).stdout.decode().strip()
    config = home + '/config.yaml'
    product.run(['/bin/sh', '-ec', 'mkdir "$1/workspace"; cat > "$1/config.yaml"', 'setup', home], CONFIG)
    saved = None
    committed = None
    for name, argv, env, stdin, expected in cases(args.amd64, prefix=args.prefix, home=home, config=config):
        if name not in ('version', 'terminal', 'tcp4', 'tcp4-reopen'):
            continue
        if name == 'tcp4-reopen':
            if args.browser:
                saved = browser(product)
            product.lifecycle('restart')
            systemd(product)
            if saved:
                path = f'/root/TramesQA:{saved}/input-{saved}.txt'
                if product.run(['/bin/cat', path]).stdout != saved.encode():
                    raise RuntimeError('editor save did not survive reboot')
                print('Recovered Firefox editor save after reboot', flush=True)
        command = ['/usr/bin/env', *(f'{k}={v}' for k, v in env.items()), *argv]
        result = product.run(command, stdin, check=False)
        committed = verify_output(name, result.returncode, result.stdout, result.stderr, expected, committed)


def release_result(product, payload):
    p = product.run(['/usr/bin/python3', '-'], payload.encode(), timeout=280)
    prefix = b'TRAMES_QA_RESULT:'
    reply, = [json.loads(line[len(prefix):]) for line in p.stdout.splitlines() if line.startswith(prefix)]
    if reply['status'] != 'completed' or reply.get('exit_code') or reply.get('cleanup_error'):
        for name, data in reply.get('diagnostics', {}).items():
            print(name, base64.b64decode(data)[-1200:], flush=True)
        raise RuntimeError((reply['status'], reply.get('reason'), reply.get('exit_code'),
                            base64.b64decode(reply.get('stderr', ''))[-1000:]))
    return reply


def browser(product):
    token = secrets.token_hex(10)
    request = dict(driver='code-server-headless', id='apps.code-server', token=token, timeout=155,
                   page=(RELEASE / 'firefox.html').read_text(), module_source=(RELEASE / 'code_server.py').read_text())
    source = (RELEASE / 'guest.py').read_text().partition("if __name__ == '__main__':")[0]
    reply = release_result(product, source + f'main({request!r})\n')
    print('Firefox headless', reply, flush=True)
    required = ('workbench', 'file_watch', 'editor_saved', 'terminal', 'clean_exit')
    if not all(reply['assertions'][key] for key in required) or reply['server_exit']:
        raise RuntimeError('incomplete Firefox workspace')
    return token


def docker_guest(request, execute=None):
    """Check the published container from Linux or from the desktop host."""
    import http.client
    import http.server
    import threading

    token = request['token']

    class Handler(http.server.BaseHTTPRequestHandler):
        def do_GET(self):
            prefix = '/' + token + '/'
            port = self.path[len(prefix):]
            if not self.path.startswith(prefix) or not port.isdecimal() or not 0 < int(port) < 65536:
                self.send_error(400)
                return
            if execute and int(port) != request['guest_port']:
                self.send_error(400)
                return
            conn = http.client.HTTPConnection('127.0.0.1', request.get('host_port', int(port)), timeout=8)
            try:
                conn.request('GET', '/index.html')
                response = conn.getresponse()
                if response.status != 200 or response.read(256) != (token + chr(10)).encode():
                    self.send_error(502)
                    return
            finally:
                conn.close()
            self.send_response(200)
            self.end_headers()
            self.wfile.write(('host-' + token + chr(10)).encode())

    with http.server.HTTPServer(('127.0.0.1', 0), Handler) as server:
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            return (execute or main)(dict(request, docker_host_port=server.server_port))
        finally:
            server.shutdown()
            thread.join()


def docker(product, args):
    workflows = json.loads((RELEASE / 'workflows.json').read_text())
    case = next(c for c in workflows['cases'] if c['id'] == 'apps.docker')
    request = dict(case=case, driver='cli', id=case['id'], token=secrets.token_hex(10), timeout=230)
    source = (RELEASE / 'guest.py').read_text().partition("if __name__ == '__main__':")[0]
    if args.docker_published:
        # Keep the release workload and its deadlines. Only change the two
        # endpoints so the final HTTP round trip crosses both VM boundaries.
        request.update(host_port=args.host_port, guest_port=args.guest_port)
        for old, new in [('127.0.0.1:0:8080', f'0.0.0.0:{args.guest_port}:8080'),
                         ('127.0.0.1:$QA_DOCKER_HOST_PORT', '192.0.2.2:$QA_DOCKER_HOST_PORT')]:
            if case['script'].count(old) != 1:
                raise RuntimeError('Docker fixture endpoints changed')
            case['script'] = case['script'].replace(old, new)
        reply = docker_guest(request, lambda body: release_result(product, source + f'main({body!r})\n'))
    else:
        payload = source + inspect.getsource(docker_guest) + f'\ndocker_guest({request!r})\n'
        reply = release_result(product, payload)
    if base64.b64decode(reply['stdout']) != case['stdout'].encode():
        raise RuntimeError('unexpected Docker output')
    endpoint = 'desktop gateway' if args.docker_published else 'Guest loopback'
    print('Docker restart, bridge, loopback and host-network client passed via', endpoint, reply['seconds'])


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('runner', type=Path)
    parser.add_argument('name', help='Dedicated stopped environment, restarted during the test')
    suites = parser.add_mutually_exclusive_group()
    suites.add_argument('--browser', action='store_true', help='Save in Firefox before reboot')
    suites.add_argument('--docker', action='store_true', help='Run the Alpine Docker workflow')
    suites.add_argument('--docker-published', action='store_true',
                        help='Run the Docker workflow through the desktop host ports grant')
    parser.add_argument('--cpus', type=int, default=4)
    parser.add_argument('--memory', type=int, default=4096)
    parser.add_argument('--amd64', action='store_true')
    parser.add_argument('--prefix', default='/opt/trames-release-qa')
    args = parser.parse_args()
    product = Product(args)
    if args.docker_published:
        with socket.socket() as probe:
            probe.bind(('127.0.0.1', 0))
            args.host_port = probe.getsockname()[1]
        args.guest_port = 18080
        product.options[2:3] = ['--host', '--publish', f'tcp,127.0.0.1:{args.host_port},{args.guest_port}']
    product.lifecycle('start')
    try:
        if args.docker or args.docker_published:
            docker(product, args)
        else:
            code_server(product, args)
    finally:
        product.lifecycle('stop')


if __name__ == '__main__':
    main()
