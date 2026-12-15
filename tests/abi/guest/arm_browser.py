#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Use a fresh host Firefox profile against the ARM Guest workbench."""
import argparse
from contextlib import contextmanager
import json
import os
from pathlib import Path
import re
import runpy
import secrets
import signal
import socket
import subprocess
import tempfile
import time

from arm_alpine import run
from arm_code_acceptance import verify
from arm_code_server import ENV, PREFIX, volume
from arm_code_service import arguments, bundle
from arm_debian import LIB
from arm_forward import ENVIRONMENT, launch

Marionette = runpy.run_path(str(Path(__file__).resolve().parents[2] / 'acceptance/release/guest.py'))['Marionette']


def archive(args):
    support = {'usr/bin/init': args.init.read_bytes()}
    for name in ('usr/bin/dash', LIB + '/libutil.so.1'):
        support[name] = (args.debian / name).read_bytes()
    # Include the dynamically loaded editor, watcher and terminal dependencies
    # beyond the initial HTTP trace, within the 192 MiB boot archive grant.
    modules = """
        node-pty vscode-oniguruma vscode-textmate @xterm @parcel detect-libc is-glob
        is-extglob picomatch minimist @vscode/spdlog @vscode/proxy-agent vscode-regexpp
        undici https-proxy-agent http-proxy-agent agent-base debug ms @tootallnate/once
        socks-proxy-agent socks ip-address smart-buffer @github/copilot-sdk @vscode/copilot-api
        @vscode/fs-copyfile vscode-jsonrpc tar @isaacs/fs-minipass chownr minipass minizlib
        yazl buffer-crc32 bindings mkdirp file-uri-to-path zod ws semver
    """.split()
    directories = ('src/browser/', 'node_modules/iconv-lite/encodings/',
                   'lib/vscode/out/', 'lib/vscode/resources/', 'lib/vscode/extensions/theme-', 'lib/vscode/extensions/json/',
                   *('lib/vscode/node_modules/' + name + '/' for name in modules))
    return volume(args.package, args.manifest, args.root, directories=directories,
                  support=support, suffixes=('.code-snippets',))


@contextmanager
def firefox(executable, folder):
    profile = folder / 'profile'
    profile.mkdir()
    with socket.socket() as probe:
        probe.bind(('127.0.0.1', 0))
        port = probe.getsockname()[1]
    prefs = {'marionette.port': port, 'browser.shell.checkDefaultBrowser': False,
             'browser.startup.homepage_override.mstone': 'ignore', 'browser.newtabpage.enabled': False,
             'browser.aboutwelcome.enabled': False, 'signon.rememberSignons': False,
             'network.captive-portal-service.enabled': False, 'network.connectivity-service.enabled': False,
             'network.proxy.type': 1, 'network.proxy.http': '127.0.0.1', 'network.proxy.http_port': 1,
             'network.proxy.ssl': '127.0.0.1', 'network.proxy.ssl_port': 1,
             'network.proxy.no_proxies_on': '127.0.0.1,localhost'}
    (profile / 'user.js').write_text(''.join(f'user_pref("{k}", {json.dumps(v)});\n' for k, v in prefs.items()))
    browser = subprocess.Popen([executable, '--headless', '--no-remote', '--profile', profile,
                                '--marionette', 'about:blank'], start_new_session=True,
                               stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    client = None
    try:
        until = time.monotonic() + 15
        while time.monotonic() < until and browser.poll() is None:
            try:
                client = Marionette(port)
                break
            except (EOFError, OSError):
                time.sleep(0.1)
        if client is None:
            raise TimeoutError(('Firefox startup', browser.poll()))
        client.command('WebDriver:NewSession', {})
        yield client
        client.command('Marionette:Quit', {'flags': ['eAttemptQuit']})
        if browser.wait(timeout=10):
            raise ValueError('Firefox exit')
    finally:
        if client is not None:
            client.socket.close()
        if browser.poll() is None:
            os.killpg(browser.pid, signal.SIGKILL)
            browser.wait(timeout=5)


def exercise(client, address, password, disconnect=None):
    start = time.monotonic()

    def js(script, *args):
        reply = client.command('WebDriver:ExecuteScript', dict(script=script, args=args, newSandbox=True))
        return reply.get('value', reply)

    def wait(label, expression, seconds=25):
        until = time.monotonic() + seconds
        while time.monotonic() < until:
            if js('return !!(' + expression + ')'):
                print(label, round(time.monotonic() - start, 3), flush=True)
                return
            time.sleep(.1)
        raise TimeoutError((label, js('return [document.title, location.pathname, document.activeElement.className, document.body.innerText.slice(-500)]')))

    def keys(seq):
        actions = []
        for k in seq:
            actions.extend([dict(type='keyDown', value=k), dict(type='keyUp', value=k)])
        client.command('WebDriver:PerformActions', {'actions': [dict(type='key', id='keys', actions=actions)]})

    def command(name):
        keys('\ue031')
        wait('palette', 'document.activeElement.closest(".quick-input-widget")')
        keys(name)
        rows = 'Array.from(document.querySelectorAll(".quick-input-list .monaco-list-row"),r=>r.innerText.split("\\n")[0])'
        wait(name, rows + '.includes(' + json.dumps(name) + ')')
        index = js('return ' + rows).index(name)
        if index:
            keys('\ue015' * index)
        keys('\ue007')
        wait('dismissed', '!document.activeElement.closest(".quick-input-widget")')

    url = 'http://%s:%d/?folder=/tmp/work' % address
    client.command('WebDriver:Navigate', {'url': url})
    wait('login', 'document.querySelector("input[type=password]")')
    js("""const input = document.querySelector("input[type=password]");
          input.value = arguments[0];
          input.form.requestSubmit();""", password)
    wait('workbench', 'document.querySelector(".monaco-workbench")')
    selector = "[data-resource-name='note.txt'],[aria-label='note.txt']"
    wait('tree', 'document.querySelector(' + json.dumps(selector) + ')')
    elem = client.command('WebDriver:FindElement', dict(using='css selector', value=selector))
    client.command('WebDriver:ElementClick', {'id': next(iter(elem['value'].values()))})
    wait('file', 'document.querySelector(".monaco-editor .view-lines")?.textContent.includes("seed")')
    x, y = js("""const r = document.querySelector(".monaco-editor .view-line").getBoundingClientRect();
                 return [Math.round(r.left + 50), Math.round(r.top + r.height / 2)];""")
    pointer = [dict(type='pointerMove', x=x, y=y, duration=0),
               dict(type='pointerDown', button=0), dict(type='pointerUp', button=0)]
    client.command('WebDriver:PerformActions', {'actions': [dict(type='pointer', id='mouse', actions=pointer)]})
    wait('focus', 'document.activeElement.closest(".monaco-editor")')
    keys('\ue010draft')  # End, then type into the editor.
    wait('edit', 'document.querySelector(".monaco-editor .view-lines")?.textContent.includes("seeddraft")')
    command('File: Save')
    wait('saved', '!document.querySelector(".tab.dirty")')
    command('Terminal: Create New Terminal')
    wait('trust request', 'document.body.innerText.includes("Trust Folder & Continue")')
    js("""const btn = Array.from(document.querySelectorAll('.monaco-button'))
              .find(b => b.innerText === 'Trust Folder & Continue');
          if (location.origin !== arguments[0] || new URL(location).searchParams.get("folder") !== "/tmp/work"
              || !btn) throw Error("unknown workspace");
          btn.click();""", 'http://%s:%d' % address)
    wait('terminal', 'document.activeElement.closest(".xterm") && document.body.innerText.includes("dash")')
    if disconnect:
        keys('value=40; echo $$ > /tmp/work/first.pid\ue007')
        wait('first shell', 'document.querySelector("[aria-label=\\"first.pid\\"],[data-resource-name=\\"first.pid\\"]")')
        disconnect()
        wait('terminal focus', 'document.activeElement.closest(".xterm")')
        keys('echo $$ > /tmp/work/second.pid; echo $((value+2)) > /tmp/work/result.txt\ue007')
    else:
        keys('echo $((40+2)) > /tmp/work/result.txt\ue007')
    wait('watch', 'document.querySelector("[data-resource-name=\\"result.txt\\"],[aria-label=\\"result.txt\\"]")')
    keys('exit\ue007')
    wait('shell exit', '!document.activeElement.closest(".xterm")')
    client.command('WebDriver:Navigate', {'url': 'about:blank'})
    # The unload message is asynchronous. Give the server a grace period
    # to reap its extension host before stopping PID 1. The actual exit
    # status and connection drain below remain mandatory.
    time.sleep(2)


def check_service(fields, reconnect, *, guest_firefox=False):
    log = bytes.fromhex(fields['OUTPUT']).decode(errors='replace')
    events = re.findall(r'\[ExtensionHostConnection\] <([1-9]\d*)> (.*)', log)
    if reconnect:
        if int(fields['DISCONNECTED']) < 2:
            raise ValueError('no active transports to disconnect')
        for channel in ('ManagementConnection', 'ExtensionHostConnection'):
            messages = re.findall(r'\[([a-f0-9]{8})\]\[' + channel + r'\] (.*)', log)
            if len({token for token, _ in messages}) != 1 or not any('has reconnected' in m for _, m in messages):
                raise ValueError((channel, messages))
    queued, observed = map(int, fields['IO'].split()[:2])
    # Native code-server 4.141.0 also reports one forced cleanup on
    # normal exit and two after a reconnect. Check relay drain separately.
    expected_missing = {'165', '425'}
    if guest_firefox:
        expected_missing.update({'60', '167', '213'})
    warnings = log.count('a socket was left hanging')
    print('forced socket cleanup warnings', warnings, flush=True)
    if (int(fields['DRAINED']) != int(fields['FORWARD'].split()[0]) or warnings > 1 + int(reconnect)
            or not queued or queued - observed not in (0, 1)
            or set(fields['ENOSYS'].split()) - expected_missing
            or '[ManagementConnection] New connection established.' not in log
            or '[ManagementConnection] The client has disconnected gracefully' not in log
            or len({pid for pid, _ in events}) != 1
            or not all(any(label in msg for _, msg in events) for label in (
                'Launched Extension Host Process.', '[reconnection-grace-time] Extension host: read ',
                'Extension Host Process exited with code: 0, signal: null.'))
            or re.search(r'SQLITE_|ENOSPC|File not found: .*code-snippets', log)):
        raise ValueError(log)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--reconnect', action='store_true', help='reset the browser streams while the shell is live')
    for name in ('package', 'manifest', 'root', 'debian', 'runner', 'init', 'firefox'):
        parser.add_argument(name, type=Path)
    parser.add_argument('images', type=Path, nargs='+')
    args = parser.parse_args()
    data = archive(args)
    print('archive', len(data), flush=True)
    argv = arguments('/' + PREFIX, '/tmp/editor.sock', '/etc/config.yaml')
    argv[argv.index('--auth') + 1] = 'password'
    argv[2:4] = ['--bind-addr', '127.0.0.1:8080']
    node = argv[0]
    setup = """const fs = require('node:fs');
               fs.mkdirSync('/tmp/work');
               fs.writeFileSync('/tmp/work/note.txt', 'seed');"""
    check = Path(__file__).with_name('arm_code_storage.js').read_text() + """
        const read = name => require('node:fs').readFileSync('/tmp/work/' + name, 'utf8');
        assert.equal(read('note.txt'), 'seeddraft');
        assert.equal(read('result.txt'), '42\\n');
    """
    if args.reconnect:
        check += """
            assert.match(read('first.pid'), /^[1-9][0-9]*\\n$/);
            assert.equal(read('first.pid'), read('second.pid'));
        """
    for image in args.images:
        print(image, flush=True)
        with tempfile.TemporaryDirectory() as tmp:
            folder = Path(tmp)
            ram, disk = folder / 'boot.ram', folder / 'disk'
            password = secrets.token_hex(18)
            env = dict(ENV, HOME='/tmp', TMPDIR='/tmp', SHELL='/bin/dash')
            seed = bundle(image, data, [node, '-e', setup], b'', env)
            run(args.runner, ram, seed, b'', 0x4d350000, (disk, str(8 << 20)), expected_missing=(425,))
            ram.write_bytes(bundle(image, data, ['/usr/bin/init', *argv], b'', dict(env, PASSWORD=password)))

            def visit(address, disconnect=None):
                with firefox(args.firefox, folder) as client:
                    exercise(client, address, password, disconnect)

            _, fields = launch(args.runner, ram, disk, visit,
                               reconnect=args.reconnect, environment=dict(
                                   ENVIRONMENT, TRAMES_GUEST_SERVICE_TEST='reconnect' if args.reconnect else 'browser'))
            check_service(fields, args.reconnect)
            ram.write_bytes(bundle(image, data, [node, '--no-warnings', '-e', check], b'',
                                   dict(env, CHECK_SESSION='1')))
            result = subprocess.run([args.runner, ram, '--store', disk, str(8 << 20)],
                                    capture_output=True, env=ENVIRONMENT, timeout=35, check=True)
            verify(result.stdout.decode(), 'check-persistence')
            if args.reconnect:
                print('verified management, extension host and original shell after reset', flush=True)
            print('verified editor, terminal, watcher and cold boot', flush=True)


if __name__ == '__main__':
    main()
