// SPDX-License-Identifier: GPL-3.0-or-later
// The browser and the fixture share the Guest loopback stack.
'use strict';
const phases = process.argv.includes('--phases');
const origin = phases && process.hrtime.bigint();
const us = () => Number((process.hrtime.bigint() - origin) / 1000n);
const trace = phases && {input: [], output: [], reads: [], attempts: 0};
const fs = require('node:fs');
const http = require('node:http');
const { spawn } = require('node:child_process');
const stdio = process.argv.includes('--stdio');
const report = stdio ? console.error : console.log;
const files = new Map([['/', '/scroll.html'], ['/wheel', '/wheel.html'], ['/input', '/input.html']]);
files.set('/burst', '/burst.html');
for (let i = 0; i < 224; ++i) files.set('/' + i + '.png', '/' + i + '.png');
const requests = [];
const server = http.createServer((req, res) => {
    if (req.method !== 'GET' || !files.has(req.url)) {
        res.writeHead(404).end();
        return;
    }
    const png = req.url.endsWith('.png');
    const begin = phases && us();
    const data = fs.readFileSync(files.get(req.url));
    if (phases) trace.reads.push([begin, us(), data.length]);
    if (png) requests.push(Number(req.url.slice(1, -4)));
    res.writeHead(200, {
        'Content-Type': png ? 'image/png' : 'text/html; charset=utf-8',
        'Content-Length': data.length,
        'Cache-Control': 'max-age=3600'
    });
    res.end(data);
});
server.listen(8080, '127.0.0.1', () => {
    if (phases) trace.listening = us();
    // The resident desktop keeps /tmp across boots. A previous profile can
    // satisfy all 216 image requests from disk, invalidating the HTTP test.
    const profile = stdio ? fs.mkdtempSync('/tmp/scroll-') : null;
    if (phases) trace.spawning = us();
    const child = spawn('/usr/lib/firefox-esr/firefox-esr',
        ['--headless', '--no-remote', '--marionette',
            ...(profile ? ['--profile', profile] : []), 'about:blank'],
        {stdio: stdio ? ['ignore', 2, 2] : 'inherit'});
    if (phases) trace.spawned = us();
    // The desktop exec stream is binary. Keep the automation listener on
    // Guest loopback, with no published port or external network grant.
    let channel, retry;
    function connect() {
        if (phases) ++trace.attempts;
        channel = require('node:net').connect(2828, '127.0.0.1');
        channel.once('connect', () => {
            // Count bytes before each pipe write. A stream chunk need not be a
            // whole Marionette frame. Emit no synchronous logs on this path.
            if (phases) {
                trace.connected = us();
                process.stdin.on('data', b => trace.input.push([us(), b.length]));
                channel.on('data', b => trace.output.push([us(), b.length]));
            }
            process.stdin.pipe(channel).pipe(process.stdout);
        });
        channel.on('error', error => {
            if (error.code === 'ECONNREFUSED' && child.exitCode === null && !child.signalCode) {
                retry = setTimeout(connect, 100);
            } else {
                console.error(error);
                process.exitCode = 1;
            }
        });
    }
    if (stdio) report('FIREFOX_PID', child.pid);
    if (stdio) connect();
    child.on('exit', (code, signal) => {
        if (stdio) {
            clearTimeout(retry);
            channel.destroy();
            process.stdin.destroy();
            fs.rmSync(profile, {recursive: true, force: true});
        }
        if (phases) report('FIREFOX_PHASES', JSON.stringify(trace));
        report('HTTP_IMAGES', JSON.stringify(requests));
        report('FIREFOX_EXIT', code, signal);
        process.exitCode = process.exitCode || (code ?? 1);
        server.close();
        server.closeAllConnections();
    });
});
