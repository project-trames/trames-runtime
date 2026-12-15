// SPDX-License-Identifier: GPL-3.0-or-later
// The browser and the fixture share the Guest loopback stack.
'use strict';
const fs = require('node:fs');
const http = require('node:http');
const { spawn } = require('node:child_process');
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
    const data = fs.readFileSync(files.get(req.url));
    if (png) requests.push(Number(req.url.slice(1, -4)));
    res.writeHead(200, {
        'Content-Type': png ? 'image/png' : 'text/html; charset=utf-8',
        'Content-Length': data.length,
        'Cache-Control': 'max-age=3600'
    });
    res.end(data);
});
server.listen(8080, '127.0.0.1', () => {
    const child = spawn('/usr/lib/firefox-esr/firefox-esr',
        ['--headless', '--no-remote', '--marionette', 'about:blank'], {stdio: 'inherit'});
    child.on('exit', (code, signal) => {
        console.log('HTTP_IMAGES', JSON.stringify(requests));
        console.log('FIREFOX_EXIT', code, signal);
        process.exitCode = code ?? 1;
        server.close();
        server.closeAllConnections();
    });
});
