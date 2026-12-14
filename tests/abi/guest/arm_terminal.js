// SPDX-License-Identifier: GPL-3.0-or-later
// Use the terminal addon and Node from the same standalone release.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const pty = require(path.resolve(process.argv[1], 'lib/vscode/node_modules/node-pty'));
const dir = process.argv[2];
const watcher = fs.watch(dir);
let observed = false;
watcher.on('change', (event, name) => {
  if (name === 'editor.txt') {
    observed = true;
    finish();
  }
});
const terminal = pty.spawn('/bin/dash', ['-c',
  'test -t 0 && test -t 1 || exit 2; echo READY; read value || exit 3; ' +
  'echo "$value" > editor.txt || exit 4; echo "answer=$((value+1))"'],
  {cwd: dir, cols: 80, rows: 25, env: process.env});
let output = '', sent = false, exited = false;
terminal.onData(chunk => {
  output += chunk;
  if (!sent && output.includes('READY')) {
    sent = true;
    terminal.resize(96, 32);
    terminal.write('41\r');
  }
  finish();
});
terminal.onExit(({exitCode, signal}) => {
  assert.equal(exitCode, 0);
  assert.ok(!signal);
  exited = true;
  finish();
});
function finish() {
  if (!observed || !exited || !output.includes('answer=42')) return;
  assert.equal(fs.readFileSync(path.join(dir, 'editor.txt'), 'utf8'), '41\n');
  watcher.close();
  console.log('terminal and watch ok');
  process.exit(0);
}
setTimeout(() => { throw Error(JSON.stringify({observed, output, sent, exited})); }, 3000);
