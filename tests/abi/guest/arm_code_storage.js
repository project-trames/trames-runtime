// SPDX-License-Identifier: GPL-3.0-or-later
// Reboot on the service volume and inspect its actual persistent databases.
// Open read-only so a missing database cannot be silently recreated.
const {DatabaseSync} = require('node:sqlite');
const assert = require('node:assert/strict');
for (const dir of ['.local/share/code-server/User/globalStorage',
                   '.vscode-oss-shared/sharedStorage']) {
  const db = new DatabaseSync('/tmp/' + dir + '/state.vscdb', {readOnly: true});
  assert.deepEqual(db.prepare('PRAGMA integrity_check').all().map(row => row.integrity_check), ['ok']);
  const count = db.prepare('SELECT count(*) AS n FROM ItemTable').get().n;
  console.log('integrity ok', dir, count);
  db.close();
}
