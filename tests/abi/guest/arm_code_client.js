// SPDX-License-Identifier: GPL-3.0-or-later
// Run entirely inside the Guest. PID 1 exits only after receiving each response.
// Collect monotonic intervals in the client. Emit once after shutdown so
// logging cannot alter the order of the readiness and storage probes.
const stages = {};
let previous = performance.now();
function mark(name) {
  if (!process.env.TEST_STAGES) return;
  const now = performance.now();
  stages[name] = Math.round((now - previous) * 1000);
  previous = now;
}
const http = require('node:http');
const assert = require('node:assert/strict');
const env = {...process.env};
if (env.TEST_TCP) env.PASSWORD = require('node:crypto').randomBytes(18).toString('hex');
const server = require('node:child_process').spawn(process.execPath, process.argv.slice(1),
                                                   {stdio: 'inherit', env});
mark('spawn');
let stopping = false;
server.on('exit', (code, signal) => {
  if (!stopping) throw Error('early exit ' + code + ' ' + signal);
});

const endpoint = process.env.TEST_TCP
  ? {host: process.env.TEST_TCP, port: 8080}
  : {socketPath: '/tmp/editor.sock'};

let cookie;
function request(path, status = 200, body) {
  const headers = cookie ? {Cookie: cookie} : {};
  if (body) {
    headers['Content-Type'] = 'application/x-www-form-urlencoded';
    headers['Content-Length'] = Buffer.byteLength(body);
    headers.Origin = 'http://' + (endpoint.host.includes(':') ? '[::1]' : endpoint.host) + ':8080';
  }
  const method = body ? 'POST' : 'GET';
  return new Promise((resolve, reject) => {
    http.request({...endpoint, path, agent: false, method, headers}, res => {
      if (endpoint.host) {
        assert.equal(res.socket.remoteAddress, endpoint.host);
        assert.equal(res.socket.remotePort, endpoint.port);
        assert.equal(res.socket.localAddress, endpoint.host);
        assert.ok(res.socket.localPort > 0);
      }

      const chunks = [];
      res.on('error', reject);
      res.on('data', chunk => chunks.push(chunk));
      res.on('end', () => {
        const data = Buffer.concat(chunks);
        // listen() can precede Express route installation. Retry only
        // the readiness probe, never a failed authenticated operation.
        if (path === '/healthz' && res.statusCode === 404 && data.includes('Cannot GET /healthz')) {
          reject(Object.assign(Error('health endpoint not ready'), {code: 'NOT_READY'}));
          return;
        }
        if (res.statusCode !== status) {
          console.error('Response', data.toString().replaceAll(env.PASSWORD || '', '').slice(-600));
        }
        assert.equal(res.statusCode, status, method + ' ' + path);
        resolve({data, headers: res.headers});
      });
    }).on('error', reject).end(body);
  });
}

async function get(path) {
  const {data} = await request(path);
  console.log('HTTP', path, 200, data.length);
  return data;
}

async function login() {
  assert.match((await request('/', 302)).headers.location, /login/);
  assert.match((await request('/login')).data.toString(), /type="password"/);
  const response = await request('/login', 302, 'password=' + env.PASSWORD);
  cookie = response.headers['set-cookie'][0].split(';')[0];
  assert.ok(cookie.split('=')[1]);
  console.log('authenticated', endpoint.host);
}

async function main() {
  const delay = require('node:timers/promises').setTimeout;
  const deadline = performance.now() + Number(env.TEST_READY_MS || 7500);
  for (;;) {
    try {
      const health = JSON.parse(await get('/healthz'));
      assert.ok(['alive', 'expired'].includes(health.status) && 'lastHeartbeat' in health);
      break;
    } catch (e) {
      if (performance.now() >= deadline || !['ENOENT', 'ECONNREFUSED', 'NOT_READY'].includes(e.code)) throw e;
      await delay(25);
    }
  }
  mark('ready');
  if (endpoint.host) await login();
  mark('login');
  const html = (await get('/')).toString();
  const src = html.match(/src="([a-zA-Z0-9._/-]+\/workbench\.js)"/)[1];
  mark('home');
  const script = await get(new URL(src, 'http://localhost/').pathname);
  assert.ok(script.length > 1024 * 1024 && script[0] !== 60);
  mark('workbench');
  const original = require('node:fs').readFileSync(
    process.argv[1] + '/lib/vscode/out/vs/code/browser/workbench/workbench.js');
  assert.ok(script.equals(original), 'workbench response differs from package');
  mark('compare');
  assert.equal(JSON.parse(await get('/manifest.json')).name, 'code-server');
  mark('manifest');
  // Normal HTTP completion may precede asynchronous storage initialization.
  // In the persistence probe, observe a committed marker and a complete cache
  // through the Guest filesystem before ending the service's PID namespace.
  if (process.env.CHECK_SESSION) {
    const fs = require('node:fs');
    const {DatabaseSync} = require('node:sqlite');
    const root = process.env.HOME + '/.local/share/code-server/';
    const cache = root + 'CachedProfilesData/__default__profile__/extensions.builtin.cache';
    const saved = (dir, key) => {
      const file = dir + '/state.vscdb';
      if (!fs.existsSync(file)) return false;
      const db = new DatabaseSync(file, {readOnly: true});
      try {
        return db.prepare('SELECT value FROM ItemTable WHERE key=?').get(key)?.value.length;
      } finally {
        db.close();
      }
    };
    for (let i = 0; ; ++i) {
      if (i === 100) throw Error('missing session or extension cache');
      await delay(50);
      try {
        if (!saved(root + 'User/globalStorage', 'telemetry.currentSessionDate') ||
            !saved(process.env.HOME + '/.vscode-oss-shared/sharedStorage', '__$__isNewStorageMarker')) continue;
        const contents = JSON.parse(fs.readFileSync(cache, 'utf8'));
        assert.ok(contents.result.length > 0);
        mark('persist');
        console.log('session committed', contents.result.length);
        break;
      } catch (e) {
        if (e.code !== 'ENOENT' && !(e instanceof SyntaxError) && e.errcode !== 5) throw e;
      }
    }
  }
  if (endpoint.host) {
    const response = await request('/logout', 302);
    assert.ok(response.headers['set-cookie'].some(c => c.startsWith(cookie.split('=')[0] + '=;')));
    cookie = undefined;
    assert.match((await request('/', 302)).headers.location, /login/);
    console.log('logged out', endpoint.host);
  }
  mark('logout');
  if (env.CHECK_SHUTDOWN) {
    stopping = true;
    const exited = require('node:events').once(server, 'exit');
    assert.ok(server.kill('SIGTERM'));
    const [code, signal] = await exited;
    assert.ok(code === 0 || signal === 'SIGTERM', JSON.stringify({code, signal}));
    mark('shutdown');
    console.log('server stopped');
    if (env.TEST_STAGES) console.log('STAGES_US', JSON.stringify(stages));
  }
  process.exit(0);
}
main();
