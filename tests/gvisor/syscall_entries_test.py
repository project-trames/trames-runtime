# SPDX-License-Identifier: GPL-3.0-or-later
import importlib.util
from pathlib import Path
import unittest

spec = importlib.util.spec_from_file_location(
    'syscall_entries', Path(__file__).resolve().parents[2]/'scripts/audit-syscall-entries.py')
module = importlib.util.module_from_spec(spec)
spec.loader.exec_module(module)


class EntryPatternTests(unittest.TestCase):
    def test_bound_patterns_and_ranges_preserve_all_entry_numbers(self):
        self.assertEqual(module.numbers('number @ (90 | 143..=145 | 159)'), {90, 143, 144, 145, 159})

    def test_new_expression_is_not_silently_counted_as_empty_coverage(self):
        with self.assertRaises(ValueError):
            module.numbers('FIRST_SYSCALL | 64')


if __name__ == '__main__':
    unittest.main()
