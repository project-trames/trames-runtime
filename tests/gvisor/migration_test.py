# SPDX-License-Identifier: GPL-3.0-or-later
"""Migration baselines must retain the identity of each passing test."""
import json
from pathlib import Path
import tempfile
import unittest

from migration import changes, compact, digest, expand, freeze, inventory


class MigrationTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.data = b'\x7fELF\x02\x01' + bytes(12) + bytes([183, 0])
        (self.root / 'one_test').write_bytes(self.data)
        self.suite = dict(name='one', cases=['A.z', 'A.a'], sha256=digest(self.data))
        self.plan = dict(suites=[self.suite], cpus=2)
        self.rows = [dict(suite='one', case='A.z', status='passed'),
                     dict(suite='one', case='A.a', status='skipped')]

    def record(self, arch='aarch64'):
        plan, results = self.root / 'plan', self.root / 'results'
        plan.write_text(json.dumps(self.plan))
        results.write_text(json.dumps(self.rows))
        return freeze(plan, results, self.root, arch)

    def test_equal_totals_cannot_hide_a_lost_pass(self):
        lock = compact(self.record())
        self.suite['cases'].reverse()
        self.rows.reverse()
        current = self.record()
        self.assertEqual(list(changes(expand(lock, current), current)), [])
        self.rows[0]['status'], self.rows[1]['status'] = 'passed', 'skipped'
        current = self.record()
        diff = list(changes(expand(lock, current), current))
        self.assertEqual([row['case'] for row in diff if row['previous'] == 'passed'], ['A.z'])

    def test_reject_missing_duplicate_and_unplanned_cases(self):
        for rows in [self.rows[:1], self.rows * 2, self.rows + [dict(suite='one', case='X')]]:
            with self.assertRaises(ValueError):
                inventory(self.plan, rows)
        self.suite['cases'].append('A.a')
        with self.assertRaises(ValueError):
            self.record()

    def test_changed_architecture_and_bytes(self):
        with self.assertRaises(ValueError):
            self.record('x86_64')
        (self.root / 'one_test').write_bytes(self.data + b'x')
        with self.assertRaises(ValueError):
            self.record()

    def test_compact_baseline_refuses_renames_and_missing_statuses(self):
        current = self.record()
        lock = compact(current)
        lock['statuses']['one'] = '0'
        with self.assertRaises(ValueError):
            expand(lock, current)
        self.suite['cases'][0] = self.rows[0]['case'] = 'A.other'
        with self.assertRaises(ValueError):
            expand(compact(current), self.record())


if __name__ == '__main__':
    unittest.main()
