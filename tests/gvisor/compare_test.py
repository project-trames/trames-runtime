# SPDX-License-Identifier: GPL-3.0-or-later
"""A complete comparison must not hide missing cases or mismatched retries."""
import json
from pathlib import Path
import tempfile
import unittest

from compare import apply_retries, checked_results


class ComparisonTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.plan = dict(runner_sha256='runtime', suites=[
            dict(name='one', sha256='elf-one', cases=['T.A', 'T.B']),
            dict(name='two', sha256='elf-two', cases=['T.C'])])
        self.rows = [dict(suite=s['name'], case=c, status='failed')
                     for s in self.plan['suites'] for c in s['cases']]

    def record(self, plan, rows):
        (self.root/'plan.json').write_text(json.dumps(plan))
        (self.root/'results.json').write_text(json.dumps(rows))
        return self.root

    def test_retry_driver_selects_only_matching_failures(self):
        from linux import retry_selection
        inventory = dict(groups=[dict(suite=s['name'], sha256=s['sha256'])
                                 for s in self.plan['suites']])
        plan = dict(self.plan, platform='kvm')
        rows = [dict(self.rows[0], status='passed'), self.rows[1],
                dict(self.rows[2], status='skipped')]
        selected = retry_selection(plan['suites'], inventory, plan, rows, 'kvm', 'runtime')
        self.assertEqual(selected, [dict(name='one', sha256='elf-one', cases=['T.B'])])
        self.assertEqual(len(plan['suites'][0]['cases']), 2, 'selection must not mutate the original plan')
        for platform, runtime in [('native', 'runtime'), ('kvm', 'other')]:
            with self.assertRaises(ValueError):
                retry_selection(plan['suites'], inventory, plan, rows, platform, runtime)
        with self.assertRaisesRegex(ValueError, 'No failing'):
            retry_selection(plan['suites'], inventory, plan,
                            [dict(r, status='passed') for r in rows], 'kvm', 'runtime')

    def test_diagnostic_abi_results_never_replace_standard_results(self):
        from linux import retry_selection
        for field in ('test_on_gvisor', 'upstream_userspace_abi'):
            other = dict(self.plan, **{field: True})
            for a, b in [(self.plan, other), (other, self.plan)]:
                with self.assertRaisesRegex(RuntimeError, 'ABI mode'):
                    apply_retries(a, self.rows, Path('original'), [self.record(b, self.rows)])
            with self.assertRaisesRegex(ValueError, 'ABI mode'):
                retry_selection(self.plan['suites'], {}, other, self.rows, 'kvm', 'runtime')

    def test_missing_and_duplicate_results_are_rejected(self):
        for rows in (self.rows[:-1], self.rows + self.rows[:1]):
            with self.assertRaisesRegex(RuntimeError, 'Incomplete or duplicate'):
                checked_results(self.record(self.plan, rows))
        self.assertEqual(checked_results(self.record(self.plan, self.rows))[1], self.rows)

    def test_focused_retry_keeps_original_status_and_untouched_rows(self):
        retry_plan = dict(runner_sha256='runtime', suites=[
            dict(name='one', sha256='elf-one', cases=['T.A'])])
        retry = [dict(suite='one', case='T.A', status='passed')]
        rows = apply_retries(self.plan, self.rows, Path('original'),
                             [self.record(retry_plan, retry)])
        self.assertEqual(len(rows), 3)
        self.assertEqual(rows['one', 'T.A']['status'], 'passed')
        self.assertEqual(rows['one', 'T.A']['previous_status'], 'failed')
        self.assertEqual(rows['one', 'T.B']['source'], 'original')

    def test_mac_runtime_hash_is_checked_too(self):
        plan = dict(self.plan, runtime_sha256='mac-runtime')
        with self.assertRaisesRegex(RuntimeError, 'different runtime'):
            apply_retries(plan, self.rows, Path('original'),
                          [self.record(dict(plan, runtime_sha256='different'), self.rows)])

    def test_different_binary_runtime_or_unselected_case_is_rejected(self):
        for digest, runtime, case in [('other', 'runtime', 'T.A'),
                                      ('elf-one', 'other', 'T.A'),
                                      ('elf-one', 'runtime', 'T.Other')]:
            plan = dict(runner_sha256=runtime, suites=[
                dict(name='one', sha256=digest, cases=[case])])
            with self.assertRaises(RuntimeError):
                apply_retries(self.plan, self.rows, Path('original'),
                              [self.record(plan, [dict(suite='one', case=case, status='passed')])])


if __name__ == '__main__':
    unittest.main()
