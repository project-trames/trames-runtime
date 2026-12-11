// SPDX-License-Identifier: GPL-3.0-or-later
'use strict';
const assert = require('node:assert/strict');
const http = require('node:http');
const { spawn } = require('node:child_process');
let signals = 0;
const helper = spawn('/bin/sleep', ['600'], { stdio: 'ignore' });
const helperExit = new Promise((resolve, reject) => {
  helper.once('error', reject);
  helper.once('exit', (code, signal) => resolve({ code, signal }));
});
const server = http.createServer((request, response) => {
  const body = JSON.stringify({ path: request.url, signals });
  response.writeHead(200, { 'Content-Type': 'application/json', 'Content-Length': Buffer.byteLength(body) });
  response.end(body);
});
process.on('SIGUSR1', () => console.log(JSON.stringify({ signal: ++signals })));
process.once('SIGTERM', () => {
  Promise.all([new Promise(resolve => server.close(resolve)), helperExit]).then(([, exit]) => {
    assert.equal(exit.code, null);
    assert.equal(exit.signal, 'SIGTERM');
    console.log(JSON.stringify({ stopped: true }));
  }).catch(error => { console.error(error); process.exitCode = 1; });
});
helper.once('spawn', () => {
  server.listen(Number(process.argv[1]), '127.0.0.1', () => {
    console.log(JSON.stringify({ port: server.address().port, pid: process.pid, helper: helper.pid }));
  });
});
server.on('error', error => { console.error(error); process.exitCode = 1; helper.kill(); });
