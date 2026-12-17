# SPDX-License-Identifier: GPL-3.0-or-later
import tempfile
import unittest
from pathlib import Path

from resident import TRACEE_WAIT, capture, digest, groups, select, split_xml


class ResidentTests(unittest.TestCase):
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
