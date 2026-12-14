// SPDX-License-Identifier: GPL-3.0-or-later
// Three separate Node launches. The contender shares only the filesystem.
function run(phase, path) {
  const {DatabaseSync} = require('node:sqlite');
  const assert = require('node:assert/strict');
  const db = new DatabaseSync(path, {readOnly: phase === 'verify'});
  const read = () => db.prepare('SELECT value FROM probe').get().value;
  if (phase === 'seed') {
    db.exec("CREATE TABLE probe(value TEXT); INSERT INTO probe VALUES ('old');" +
            "BEGIN IMMEDIATE; UPDATE probe SET value='committed'");
    const child = require('node:child_process').spawnSync(
      process.execPath, ['--no-warnings', '-e', '(' + run.toString() + ")('contend', process.argv[1])", path]);
    if (child.error) throw child.error;
    assert.equal(child.status, 0, child.stderr.toString());
    assert.equal(child.stdout.toString(), 'busy\n');
    db.exec("COMMIT; BEGIN IMMEDIATE; UPDATE probe SET value='discard'; ROLLBACK");
    assert.equal(read(), 'committed');
    console.log('commit and rollback ok');
  } else if (phase === 'contend') {
    assert.equal(read(), 'old');
    assert.throws(() => db.exec('BEGIN IMMEDIATE'), error => error.errcode === 5);
    console.log('busy');
  } else {
    assert.equal(phase, 'verify');
    assert.equal(read(), 'committed');
    assert.equal(db.prepare('PRAGMA integrity_check').get().integrity_check, 'ok');
    console.log('readback ok');
  }
  db.close();
}
run(...process.argv.slice(1));
