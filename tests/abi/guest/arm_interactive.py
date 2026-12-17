#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Drive an unmodified Firefox against a Node server on the same Linux loopback."""
import argparse
import base64
import hashlib
import io
import json
from pathlib import Path
import runpy
import tarfile
import tempfile
import time

from arm_debian import ENV, bundle, machine
from arm_firefox import volume
from arm_render import scanlines

SCROLL = runpy.run_path(str(Path(__file__).resolve().parents[2] / 'perf/firefox-scroll.py'))
INPUT = b"""<!doctype html><meta charset=utf-8><title>Input</title>
<input id=text><button id=submit>Submit</button><output></output>
<script>
let keys = [];
document.querySelector('input').oninput = e => { if (e.isTrusted) keys.push(e.target.value); };
document.querySelector('button').onclick = e => {
 if (e.isTrusted) document.querySelector('output').textContent = JSON.stringify(keys);
};
</script>"""


def add_workload(tar, package_path, arch):
    def add(path, payload, mode=0o644):
        entry = tarfile.TarInfo('./' + path)
        entry.mode, entry.size = mode, len(payload)
        tar.addfile(entry, io.BytesIO(payload))
    tar.add(Path(__file__).with_suffix('.js'), './server.js')
    with tarfile.open(package_path) as package:
        node, = [item for item in package if item.isfile() and item.name.endswith('/lib/node')]
        with package.extractfile(node) as binary:
            if machine(binary) != arch:
                raise ValueError(f'Node does not match {arch} Firefox')
        add('usr/bin/node', package.extractfile(node).read(), 0o755)
    add('scroll.html', SCROLL['PAGE'])
    add('wheel.html', SCROLL['WHEEL_PAGE'])
    add('input.html', INPUT)
    tar.add(Path(__file__).with_suffix('.html'), './burst.html')
    for i in range(224):
        add(f'{i}.png', SCROLL['image'](i))


def archive(args):
    data = io.BytesIO(volume(args.root))
    with tarfile.open(fileobj=data, mode='a', format=tarfile.USTAR_FORMAT) as tar:
        tar.add(args.fonts / 'etc/fonts', './etc/fonts')
        tar.add(args.root / 'usr/share/fontconfig', './usr/share/fontconfig')
        add_workload(tar, args.package, 'arm64')
    return data.getvalue()


def exercise(address, start, output, *, client=None, timeout=78, correlate=False):
    milestones = {}
    snapshots = {}

    def capture(name, selector=None):
        params = dict(full=False)
        if selector:
            params['id'] = element(selector)
        png = base64.b64decode(command('WebDriver:TakeScreenshot', params)['value'], validate=True)
        (output / (name + '.png')).write_bytes(png)
        snapshots[name] = hashlib.sha256(png).hexdigest()

    def mark(label):
        milestones[label] = round(time.monotonic() - start, 3)
        print(label, milestones[label], flush=True)

    def js(script):
        return command('WebDriver:ExecuteScript', dict(script='return ' + script,
                                                       args=[], newSandbox=True))['value']

    def element(selector):
        elem = command('WebDriver:FindElement', dict(using='css selector', value=selector))
        return next(iter(elem['value'].values()))

    def click(selector):
        command('WebDriver:ElementClick', dict(id=element(selector)))

    def navigate(path):
        command('WebDriver:Navigate', {'url': 'http://127.0.0.1:8080/' + path})
        mark('loaded ' + (path or 'scroll'))

    def collect(label):
        while time.monotonic() < start + timeout - 4:
            raw = js('document.body.dataset.result || null')
            if raw:
                result = json.loads(raw)
                if 'error' in result:
                    raise ValueError((label, result))
                return result
            time.sleep(.25)
        raise TimeoutError(label)

    if client is None:
        from arm_browser import Marionette
        client = Marionette(address[1], start + timeout)
    mark('connected')
    command = client.command
    with client.socket:
        caps = command('WebDriver:NewSession', {})['capabilities']
        if (caps['browserName'], caps['platformName']) != ('firefox', 'linux'):
            raise ValueError('expected Firefox on Guest Linux')
        print('Firefox', caps['browserVersion'], flush=True)
        mark('ready')
        width, height = js('[outerWidth-innerWidth,outerHeight-innerHeight]')
        command('WebDriver:SetWindowRect', dict(width=1280 + width, height=888 + height))
        navigate('input')
        click('#text')
        keys = 'guest42'
        actions = [dict(type=action, value=k) for k in keys for action in ('keyDown', 'keyUp')]
        before = time.monotonic()
        command('WebDriver:PerformActions', dict(actions=[dict(type='key', id='keys', actions=actions)]))
        elapsed = time.monotonic() - before
        click('#submit')
        values = json.loads(js('document.querySelector("output").textContent'))
        if values != [keys[:i+1] for i in range(len(keys))]:
            raise ValueError(values)
        mark('input ok')
        navigate('wheel')
        timings = []
        for i in range(10):
            wheel = dict(type='scroll', origin='viewport', x=300, y=300, duration=0, deltaX=0, deltaY=120)
            before = time.monotonic()
            command('WebDriver:PerformActions', dict(actions=[dict(type='wheel', id='wheel', actions=[wheel])]))
            timings.append((time.monotonic() - before) * 1000)
            time.sleep(.75)
            if i == 0 or i == 9:
                capture('wheel-' + str(i + 1))
        wheel = json.loads(js('document.body.dataset.result'))
        print('wheel', wheel, flush=True)
        if wheel['hidden'] or len(wheel['wheels']) != 10 or any(len(w) != 2 for w in wheel['wheels']):
            raise ValueError('missing trusted wheel events or callbacks')
        navigate('')
        time.sleep(24)
        scroll = collect('scroll')
        mark('scroll')
        capture('card', 'img[src="/80.png"]')
        for p in scroll['passes']:
            print({k: v for k, v in p.items() if k != 'frames'}, flush=True)
        print('images', scroll['requested'], len(scroll['decoded']), len(scroll['requests']), scroll['failed'], flush=True)
        navigate('burst')
        burst = collect('burst')
        mark('burst')
        if correlate:
            # Calibrate only after the timed region. The browser timestamp
            # occurred somewhere between the two host observations. Preserve
            # the whole bracket rather than assuming symmetric RPC latency.
            brackets = []
            for _ in range(5):
                before = time.time_ns() // 1000
                page_ms = js('performance.now()')
                after = time.time_ns() // 1000
                brackets.append([before, page_ms, after])
            burst['host_clock_us'] = brackets
        print('burst decoded', len(burst['decoded']), 'in', burst['finish'] - burst['start'], 'ms', flush=True)
        if 'failed' in burst:
            print('failure', burst['failed'][:4], 'count', len(burst['failed']), flush=True)
            print('responses', len(burst['requests']), burst['requests'][:12], flush=True)
            (output / 'failed.json').write_text(json.dumps(burst))
            print(command('Marionette:Quit', {'flags': ['eAttemptQuit']}))
            raise ValueError('failed images')
        quit_info = command('Marionette:Quit', {'flags': ['eAttemptQuit']})
        if quit_info['forced'] or not quit_info['in_app']:
            raise ValueError(quit_info)
        return dict(scroll=scroll, burst=burst, wheel=wheel, wheel_command_ms=timings, keys_ms=elapsed*1000,
                    milestones_s=milestones, snapshots=snapshots, version=caps['browserVersion'])


def verify(result, output):
    fields = result['fields']
    console = bytes.fromhex(fields['OUTPUT']).decode(errors='replace').splitlines()
    if fields['FORWARD'].split()[:2] != ['1', '1'] or not all(map(int, fields['STORE'].split())) or 'CHILD_FAULT' in fields:
        raise ValueError('unclean connection or store lifecycle')
    verify_browser(result, output, console)


def verify_browser(result, output, console):
    ids, = [json.loads(line.split(' ', 1)[1]) for line in console if line.startswith('HTTP_IMAGES ')]
    if console.count('FIREFOX_EXIT 0 null') != 1:
        raise ValueError('unclean Firefox exit')
    # The scroll page asks for one extra row beyond the visible bottom.
    expected = list(range(104))
    batch = list(range(112, 224))
    if sorted(ids) != expected + batch:
        raise ValueError(('unexpected HTTP requests', ids))
    scroll, burst = result['scroll'], result['burst']
    for name, digest in result['snapshots'].items():
        if hashlib.sha256((output / (name + '.png')).read_bytes()).hexdigest() != digest:
            raise ValueError('screenshot changed')
    for data, numbers in ((scroll, expected), (burst, batch)):
        if (data['hidden'] or sorted(i for i, t in data['decoded']) != numbers
                or sorted(name for name, *_ in data['requests']) != sorted(f'{i}.png' for i in numbers)):
            raise ValueError('inconsistent image requests or decodes')
    if any(status != 200 or size != len(SCROLL['image'](int(name[:-4])))
           for name, _, status, size in burst['requests']):
        raise ValueError('incomplete HTTP responses')
    if burst['finish'] <= burst['start']:
        raise ValueError('invalid decode time')
    last_response = max(entry[1] for entry in burst['requests'])
    if not burst['start'] <= last_response <= burst['finish']:
        raise ValueError('inconsistent HTTP and decode timestamps')
    if (scroll['failed'] or scroll['requested'] != len(expected)
            or scroll['viewport'] != [1280, 888, 1, 'visible'] or len(scroll['passes']) != 2):
        raise ValueError('unexpected scroll fixture')
    for i, sample in enumerate(scroll['passes']):
        frames = sample['frames']
        if (sample['view'] != scroll['viewport'] or sample['from'] != 0 or sample['y'] != 3840
                or sample['before'] != i * len(expected) or sample['after'] != len(expected)
                or not frames or frames[-1] < 12000 or frames != sorted(frames)):
            raise ValueError('incomplete scroll')
    for name, color in [('wheel-1', 'ed3219'), ('wheel-10', '1932ec')]:
        png = (output / (name + '.png')).read_bytes()
        for y, row, c in scanlines(png, 1280, 888):
            if row[300*c:300*c+3].hex() != color:
                raise ValueError(('incorrect wheel color', name, y))
    # First column at the final scroll position must contain actual
    # image texture instead of a flat placeholder or the page background.
    for y, row, c in scanlines((output / 'card.png').read_bytes(), 308, 180):
        if len(set(row[::c])) < 32:
            raise ValueError(('missing grid texture', y))
    print('burst last HTTP response after', last_response - burst['start'],
          'ms, remaining time until all decodes completed', burst['finish'] - last_response, 'ms')


def main():
    from arm_forward import ENVIRONMENT, launch
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ('runner', 'root', 'fonts', 'package', 'output'):
        parser.add_argument(name, type=Path)
    parser.add_argument('images', type=Path, nargs='+')
    args = parser.parse_args()
    data = archive(args)
    args.output.mkdir(parents=True, exist_ok=True)
    env = {**ENV, 'HOME': '/tmp', 'TMPDIR': '/tmp', 'MOZ_HEADLESS': '1'}
    for i, image in enumerate(args.images):
        print(image, flush=True)
        with tempfile.TemporaryDirectory() as tmp:
            ram = Path(tmp) / 'boot.ram'
            ram.write_bytes(bundle(image, data, ['/usr/bin/node', '/server.js'], b'', env))
            output = args.output / str(i)
            output.mkdir(parents=True, exist_ok=True)
            start = time.monotonic()
            result, fields = launch(args.runner, ram, Path(tmp) / 'disk', lambda addr: exercise(addr, start, output),
                                    service=False, port=2828, capacity=128 << 20,
                                    environment=dict(ENVIRONMENT, TRAMES_GUEST_SERVICE_TEST='browser'))
            result['image'] = str(image)
            result['fields'] = fields
            (output / 'result.json').write_text(json.dumps(result))
            verify(result, output)
            print('verified keyboard, wheel, scroll, burst and clean exit', flush=True)


if __name__ == '__main__':
    main()
