// SPDX-License-Identifier: GPL-3.0-or-later
// Run entirely inside the Guest. PID 1 exits only after receiving each response.
const http = require('node:http');
const assert = require('node:assert/strict');
const server = require('node:child_process').spawn(process.execPath, process.argv.slice(1),
                                                   {stdio: 'inherit'});
server.on('exit', (code, signal) => { throw Error('early exit ' + code + ' ' + signal); });

function get(path) {
  return new Promise((resolve, reject) => {
    http.get({socketPath: '/tmp/editor.sock', path, agent: false}, res => {
      assert.equal(res.statusCode, 200);
      const chunks = [];
      res.on('error', reject);
      res.on('data', chunk => chunks.push(chunk));
      res.on('end', () => {
        const data = Buffer.concat(chunks);
        console.log('HTTP', path, res.statusCode, data.length);
        resolve(data);
      });
    }).on('error', reject);
  });
}

async function main() {
  const delay = require('node:timers/promises').setTimeout;
  for (let i = 0; ; ++i) {
    try {
      const health = JSON.parse(await get('/healthz'));
      assert.ok(['alive', 'expired'].includes(health.status) && 'lastHeartbeat' in health);
      break;
    } catch (e) {
      if (i >= 300 || !['ENOENT', 'ECONNREFUSED'].includes(e.code)) throw e;
      await delay(25);
    }
  }
  const html = (await get('/')).toString();
  const src = html.match(/src="([a-zA-Z0-9._/-]+\/workbench\.js)"/)[1];
  const script = await get(new URL(src, 'http://localhost/').pathname);
  assert.ok(script.length > 1024 * 1024 && script[0] !== 60);
  const original = require('node:fs').readFileSync(
    process.argv[1] + '/lib/vscode/out/vs/code/browser/workbench/workbench.js');
  assert.ok(script.equals(original), 'workbench response differs from package');
  assert.equal(JSON.parse(await get('/manifest.json')).name, 'code-server');
  process.exit(0);
}
main();
