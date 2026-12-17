# SPDX-License-Identifier: GPL-3.0-or-later
import tempfile
import unittest
from pathlib import Path
from types import SimpleNamespace

from resident import (TRACEE_WAIT, add_executables, capture, command, digest, group_timeout,
                      groups, select, split_xml)


class ResidentTests(unittest.TestCase):
    def test_userspace_abi_is_explicit_and_keeps_the_same_selection(self):
        normal = command('pidfd', ['T.A', 'T.B'], 1024)
        diagnostic = command('pidfd', ['T.A', 'T.B'], 1024, test_on_gvisor=True)
        self.assertIn('unset TEST_ON_GVISOR', normal[2])
        self.assertNotIn('export TEST_ON_GVISOR=', normal[2])
        self.assertIn('export TEST_ON_GVISOR=trames', diagnostic[2])
        self.assertEqual(normal[3:], diagnostic[3:])

    def test_native_deadlines_are_preserved_across_groups(self):
        args = SimpleNamespace(timeout=30, suite_timeouts={})
        self.assertEqual(group_timeout(args, 'mmap_eternal', ['MmapEternalTest.PageTableLeak']), 1800)
        cases = ['AlarmTest.Restart', 'ordinary']
        self.assertEqual(group_timeout(args, 'alarm', cases), 45 + 30)
        args.suite_timeouts['alarm'] = 70
        self.assertEqual(group_timeout(args, 'alarm', cases), 140)

    def test_executable_fixture_is_recorded_once_under_its_guest_path(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / 'interpreter'
            path.write_bytes(b'fixture')
            entry = '/bin/bash=' + str(path)
            files, hashes = add_executables(b'', [entry])
            self.assertEqual(hashes, {'/bin/bash': digest(path)})
            self.assertEqual(files[8:16], b'bin/bash')
            self.assertTrue(files.endswith(path.read_bytes()))
            for bad in ['bin/bash', '/bin/../bash', '/opt/gvisor/foo', '/bin/bash', '//lib']:
                with self.assertRaises(ValueError):
                    add_executables(b'', [entry, bad + '=' + str(path)])

    def test_binary_stdio_and_xml_boundaries(self):
        out = b'\0CAPTURE 0 0 0\n\xff\nTRAMES-XML 0\n'
        xml = b'<testsuites/>\n'
        framed = out + xml + b'\nTRAMES-XML   14\n'
        err = b'\x80\0'
        data = b'info\nCAPTURE 1 %d 2\n' % len(framed) + framed + err
        header, code, stdout, stderr = capture(data)
        self.assertEqual((header, code, stderr), (b'info\n', 1, err))
        self.assertEqual(split_xml(stdout), (out, xml))
        for malformed in [data[:-1], data + b'x', b'CAPTURE 256 0 0\n', b'']:
            with self.assertRaises(ValueError):
                capture(malformed)
        with self.assertRaises(ValueError):
            split_xml(b'\nTRAMES-XML 9999\n')
        self.assertEqual(split_xml(b'[  PASSED  ]'), (b'[  PASSED  ]', None))

    def test_isolation_and_exhaustive_partition(self):
        cases = ['a', 'b', 'c', TRACEE_WAIT, 'd']
        self.assertEqual(list(groups('wait', cases, 2)), [['a', 'b'], ['c'], [TRACEE_WAIT], ['d']])
        self.assertEqual(list(groups('affinity', cases, 50)), [[c] for c in cases])

    def test_selection_checks_hash_arch_and_duplicate_rows(self):
        with tempfile.TemporaryDirectory() as tmp:
            binary = Path(tmp) / 'uname_test'
            binary.write_bytes(bytes(18) + b'\xb7\0')
            suite = dict(name='uname', cases=['UnameTest.Sanity'], sha256=digest(binary))
            plan = dict(suites=[suite])
            self.assertEqual(select(plan, None, binary.parent, b'\xb7\0'), [suite])
            with self.assertRaises(ValueError):
                select(plan, None, binary.parent, b'\x3e\0')
            with self.assertRaises(ValueError):
                select(plan, ['unknown'], binary.parent, b'\xb7\0')
            with self.assertRaises(ValueError):
                select(dict(suites=[suite, suite]), None, binary.parent, b'\xb7\0')
            binary.write_bytes(binary.read_bytes() + b'different')
            with self.assertRaises(ValueError):
                select(plan, None, binary.parent, b'\xb7\0')


if __name__ == '__main__':
    unittest.main()
