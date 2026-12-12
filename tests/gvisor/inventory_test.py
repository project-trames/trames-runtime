# SPDX-License-Identifier: GPL-3.0-or-later
"""Zero-case original architecture groups stay in the inventory denominator."""
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch
import inventory


class EmptyGroupsTests(unittest.TestCase):
    def check(self, architecture, name, revision='89cacadae21eca4270a8f7c79281d0426d33ac5f'):
        with tempfile.TemporaryDirectory() as d:
            root=Path(d);(root/'bin').mkdir()
            (root/'build-record.json').write_text(json.dumps(dict(architecture=architecture,binaries=[dict(suite=name,sha256='hash')],inputs={'gvisor':{'revision':revision}})))
            def discover(path,allow_empty=False):
                if not allow_empty:raise RuntimeError('No gtest cases listed')
                return [],[]
            with patch.object(inventory,'digest',return_value='hash'),patch.object(inventory,'discover_cases',side_effect=discover),patch.object(inventory,'audit',return_value={'selection_complete':True,'errors':[]}):
                return inventory.inventory(root/'bin')

    def test_original_arm64_empty_groups_are_retained(self):
        for name in ['32bit','time','vsyscall','socketopt']:
            with self.subTest(name=name):
                result=self.check('arm64',name)
                self.assertEqual(result['discovery_errors'],[])
                self.assertEqual([g['suite'] for g in result['groups']],[name])
                self.assertEqual(result['groups'][0]['enabled'],[])

    def test_other_architecture_revision_and_unexpected_groups_stay_errors(self):
        for args in [('amd64','32bit'),('arm64','surprise'),('arm64','time','different-source')]:
            with self.subTest(args=args):self.assertEqual(len(self.check(*args)['discovery_errors']),1)


if __name__=='__main__':unittest.main()
