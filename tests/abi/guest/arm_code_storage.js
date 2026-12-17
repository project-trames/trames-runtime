// SPDX-License-Identifier: GPL-3.0-or-later
// Reboot on the service volume and inspect its actual persistent databases.
// Open read-only so a missing database cannot be silently recreated.
const {DatabaseSync} = require('node:sqlite');
const assert = require('node:assert/strict');
for (const dir of ['.local/share/code-server/User/globalStorage',
                   '.vscode-oss-shared/sharedStorage']) {
  const db = new DatabaseSync(process.env.HOME + '/' + dir + '/state.vscdb', {readOnly: true});
  assert.deepEqual(db.prepare('PRAGMA integrity_check').all().map(row => row.integrity_check), ['ok']);
  const count = db.prepare('SELECT count(*) AS n FROM ItemTable').get().n;
  console.log('integrity ok', dir, count);
  if (process.env.CHECK_SESSION) {
    const key = dir.endsWith('/globalStorage') ? 'telemetry.currentSessionDate' : '__$__isNewStorageMarker';
    assert.ok(db.prepare('SELECT value FROM ItemTable WHERE key=?').get(key)?.value.length);
  }
  db.close();
}
if (process.env.CHECK_SESSION) {
  const cache = process.env.HOME + '/.local/share/code-server/CachedProfilesData/__default__profile__/extensions.builtin.cache';
  const contents = JSON.parse(require('node:fs').readFileSync(cache, 'utf8'));
  assert.ok(contents.result.length > 0);
  console.log('session recovered', contents.result.length);
}
