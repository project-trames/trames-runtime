// SPDX-License-Identifier: GPL-3.0-or-later
// Original distro Node: worker threads, subprocesses, files and loopback TCP.
'use strict';
const assert = require('node:assert/strict');
const crypto = require('node:crypto');
const fs = require('node:fs/promises');
const os = require('node:os');
const path = require('node:path');
const net = require('node:net');
const { execFileSync } = require('node:child_process');
const { Worker } = require('node:worker_threads');

async function main() {
  assert.equal(process.arch, 'x64');
  assert.equal(execFileSync('/bin/sh', ['-ec', 'printf node-child'], { encoding: 'utf8' }), 'node-child');
  assert.equal(crypto.createHash('sha256').update('abc').digest('hex'),
    'ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad');
  await new Promise((resolve, reject) => {
    const worker = new Worker(`const { parentPort } = require('node:worker_threads');
      parentPort.postMessage(Array.from({length:1000}, (_, i) => i).reduce((a, b) => a + b, 0));`, { eval: true });
    let message;
    worker.once('message', value => { message = value; });
    worker.once('error', reject);
    worker.once('exit', code => {
      try { assert.equal(code, 0); assert.equal(message, 499500); resolve(); } catch (error) { reject(error); }
    });
  });
  const directory = await fs.mkdtemp(path.join(os.tmpdir(), 'native-node-'));
  try {
    const file = path.join(directory, 'original');
    await fs.writeFile(file, 'native-node');
    await fs.rename(file, path.join(directory, 'moved'));
    assert.equal(await fs.readFile(path.join(directory, 'moved'), 'utf8'), 'native-node');
    assert.equal((await fs.stat(path.join(directory, 'moved'))).size, 11);
  } finally { await fs.rm(directory, { recursive: true }); }
  const server = net.createServer(socket => { socket.on('data', data => socket.end(data.toString().toUpperCase())); });
  await new Promise((resolve, reject) => { server.once('error', reject); server.listen(0, '127.0.0.1', resolve); });
  try {
    await new Promise((resolve, reject) => {
      const socket = net.connect(server.address().port, '127.0.0.1', () => socket.write('echo'));
      let data = '';
      socket.setTimeout(10000, () => socket.destroy(new Error('loopback timeout')));
      socket.on('data', bytes => { data += bytes; });
      socket.once('error', reject);
      socket.once('end', () => { try { assert.equal(data, 'ECHO'); resolve(); } catch (error) { reject(error); } });
    });
  } finally { await new Promise(resolve => server.close(resolve)); }
  console.log('node-amd64 ok');
}
main().catch(error => { console.error(error); process.exitCode = 1; });
