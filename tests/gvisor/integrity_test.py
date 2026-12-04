# SPDX-License-Identifier: GPL-3.0-or-later
"""Missing selection and stale successful files must never certify a build."""
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

from integrity import audit, digest
from prepare import build_complete, collect_runfiles
from inventory import main as inventory_main


class IntegrityTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.binaries = self.root/'bin'
        self.binaries.mkdir()
        binary = self.binaries/'one_test'
        binary.write_bytes(b'test executable')
        helper = self.binaries/'runfiles/_main/test/helper'
        helper.parent.mkdir(parents=True)
        helper.write_bytes(b'original helper')
        self.record = dict(expanded=True, build_exit_code=0, selected_suites=['one'],
                           unavailable=[], missing_runfiles=[],
                           binaries=[dict(suite='one', sha256=digest(binary))],
                           runfiles=[dict(path='test/helper', sha256=digest(helper))])
        self.graph = dict(suites=[dict(name='one')], blocked=[],
                          runfiles=[dict(path='test/helper')])
        self.inventory = dict(enabled=1, disabled=1, discovery_errors=[], groups=[
            dict(suite='one', sha256=digest(binary), enabled=['T.Enabled'], disabled=['T.DISABLED_Other'])])

    def run_audit(self):
        (self.root/'build-record.json').write_text(json.dumps(self.record))
        (self.root/'expanded.json').write_text(json.dumps(self.graph))
        return audit(self.binaries, self.inventory)

    def test_selected_success_does_not_hide_blocked_upstream_targets(self):
        self.graph['blocked'] = [dict(name='unbuilt', reason='Unavailable runfile')]
        report = self.run_audit()
        self.assertTrue(report['selection_complete'])
        self.assertFalse(report['all_graph_targets_available'])
        self.assertEqual(report['cases']['enabled'], 1)

    def test_failed_rebuild_with_all_old_files_is_rejected(self):
        self.record['build_exit_code'] = 1
        self.assertFalse(build_complete(self.record))
        self.assertFalse(self.run_audit()['selection_complete'])

    def test_selected_but_unbuilt_suite_cannot_disappear_from_inventory(self):
        self.graph['suites'].append(dict(name='missing'))
        report = self.run_audit()
        self.assertFalse(report['selection_complete'])
        self.assertTrue(any('Selected/built mismatch' in e for e in report['errors']))
        self.assertTrue(any('Inventory/selection mismatch' in e for e in report['errors']))

    def test_missing_graph_missing_helper_and_changed_helper_are_rejected(self):
        self.run_audit()
        (self.root/'expanded.json').unlink()
        self.assertFalse(audit(self.binaries)['selection_complete'])
        helper = self.binaries/'runfiles/_main/test/helper'
        helper.write_bytes(b'changed helper')
        self.assertFalse(self.run_audit()['selection_complete'])
        helper.unlink()
        self.assertFalse(self.run_audit()['selection_complete'])

    def test_legacy_evidence_reports_limits_instead_of_inventing_provenance(self):
        del self.record['build_exit_code'], self.record['runfiles']
        report = self.run_audit()
        self.assertTrue(report['selection_complete'])
        self.assertEqual(len(report['limitations']), 2)

    def test_new_record_cannot_downgrade_missing_evidence_to_legacy_warning(self):
        self.record['schema_version'] = 2
        del self.record['build_exit_code']
        self.assertFalse(self.run_audit()['selection_complete'])

    def test_duplicate_or_overlapping_case_and_wrong_totals_are_rejected(self):
        self.inventory['groups'][0]['disabled'] = ['T.Enabled']
        self.inventory['enabled'] = 2
        errors = self.run_audit()['errors']
        self.assertTrue(any('Duplicate/overlapping' in e for e in errors))
        self.assertTrue(any('total differs' in e for e in errors))

    def test_zero_enabled_group_is_still_part_of_inventory(self):
        self.inventory['groups'][0]['enabled'] = []
        self.inventory['enabled'] = 0
        self.assertTrue(self.run_audit()['selection_complete'])
        self.inventory['groups'] = []
        self.assertFalse(self.run_audit()['selection_complete'])

    def test_inventory_cli_fails_if_all_discovered_cases_pass_but_graph_is_incomplete(self):
        self.graph['suites'].append(dict(name='missing'))
        self.run_audit()
        with patch('sys.argv', ['inventory.py', '--binaries', str(self.binaries),
                                '--output', str(self.root/'inventory.json')]), \
             patch('inventory.discover_cases', return_value=(['T.Enabled'], [])):
            self.assertEqual(inventory_main(), 1)

    def test_runfile_collection_records_missing_helpers_without_silently_skipping(self):
        (self.root/'build').mkdir()
        (self.root/'build/helper').write_bytes(b'original helper')
        manifest = dict(runfiles=[dict(target='helper', path='test/helper'),
                                 dict(target='missing', path='test/missing')])
        records, missing = collect_runfiles(self.root, manifest, self.binaries)
        self.assertEqual(missing, ['test/missing'])
        self.assertEqual(records[0]['sha256'], digest(self.root/'build/helper'))
        self.record['missing_runfiles'] = missing
        self.assertFalse(build_complete(self.record))


class EmptyDiscoveryTests(unittest.TestCase):
    def test_empty_listing_requires_explicit_reviewed_exception(self):
        from run import discover_cases
        from subprocess import CompletedProcess
        with patch('run.subprocess.run', return_value=CompletedProcess([], 0, stdout='', stderr='')):
            with self.assertRaises(RuntimeError):
                discover_cases(Path('unexpected_test'))
            self.assertEqual(discover_cases(Path('socketopt_test'), allow_empty=True), ([], []))


if __name__ == '__main__':
    unittest.main()
