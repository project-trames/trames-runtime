// SPDX-License-Identifier: GPL-3.0-or-later
// Race independent descriptions on the same cold private-store inode. Each
// round closes every description before any worker opens it again.
const fs = require('node:fs');
const assert = require('node:assert/strict');
const {Worker} = require('node:worker_threads');
const path = '/tmp/session-concurrent-open';
const clock = new Int32Array(new SharedArrayBuffer(8));
const count = 4;
const rounds = 128;
function openFile() {
  const {clock, id, path, count, rounds} = require('node:worker_threads').workerData;
  const fs = require('node:fs');
  const buf = Buffer.alloc(1);
  for (let i = 0; i < rounds; i++) {
    if (Atomics.add(clock, 0, 1) === count - 1) {
      Atomics.store(clock, 0, 0);
      Atomics.add(clock, 1, 1);
      Atomics.notify(clock, 1);
    } else {
      while (Atomics.load(clock, 1) === i) Atomics.wait(clock, 1, i);
    }
    const fd = fs.openSync(path, (i + id) % 2 ? 'r+' : 'r');
    try {
      if (fs.readSync(fd, buf, 0, 1, null) !== 1 || buf[0] !== 42)
        throw Error('independent file position or contents lost');
    } finally {
      fs.closeSync(fd);
    }
  }
}
async function main() {
  fs.writeFileSync(path, Buffer.from([42]));
  await Promise.all(Array.from({length: count}, (_, id) => new Promise((resolve, reject) => {
    const worker = new Worker('(' + openFile.toString() + ')()', {
      eval: true, workerData: {clock, id, path, count, rounds}
    });
    worker.once('error', reject);
    worker.once('exit', code => code ? reject(Error('worker exit ' + code)) : resolve());
  })));
  assert.equal(Atomics.load(clock, 1), rounds);
  fs.unlinkSync(path);
  console.log('independent concurrent opens', count * rounds);
}
main().catch(err => { console.error(err); process.exit(1); });
