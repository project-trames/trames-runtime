# SPDX-License-Identifier: GPL-3.0-or-later
"""Measurement invariants independent of the VM backend."""
import struct
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import Mock, patch

from session_execution import decode
from session_returns import verify as verify_returns
from session_firefox_compare import observed
from session_firefox_report import metrics, paired, profile, summarize
from session_product_firefox import ExecChannel
from session_mappings import cow_rows, verify_cow
from arm_session_smp import verify_cpus


class Measurements(unittest.TestCase):
    def test_return_series_requires_complete_traps_and_consistent_root_counts(self):
        times = struct.pack('<6Q', 4096, 8192, 4096, 4096, 1024, 3072)
        raw = b'CPU 0 entries=10540 faults=5 preempt=10 idle=0\nCAPTURE 0 48 0\n' + times
        roots = b'ROOTS installs=40 returns=10500\n'
        self.assertEqual(verify_returns(raw)['ns_per_op']['eventfd_pair'], 3)
        self.assertEqual(verify_returns(roots + raw, require_reuse=True)['returns'], 10500)
        for sample in (raw, roots + roots + raw, roots + raw[:-1],
                       roots + raw.replace(b'10540', b'10541'),
                       b'ROOTS installs=10540 returns=0\n' + raw,
                       roots + raw[:-8] + bytes(8)):
            with self.assertRaises(ValueError):
                verify_returns(sample, require_reuse=True)

    def test_rotation_allows_warm_roots_but_requires_preemption_and_exact_totals(self):
        header = (b'CPU 0 entries=10 faults=3 preempt=5 idle=1\n'
                  b'CPU 1 entries=7 faults=0 preempt=6 idle=2\n'
                  b'Session exit=37 faults=3 preempt=11 idle=3 bytes=0 ns=1\n')
        self.assertEqual(len(verify_cpus(header, 2, True)), 2)
        for before, after in [(b'preempt=6', b'preempt=0'), (b'preempt=11', b'preempt=9'),
                              (b'faults=3', b'faults=0'), (b'CPU 1', b'CPU 2')]:
            with self.assertRaises(ValueError):
                verify_cpus(header.replace(before, after), 2, True)

    def test_shutdown_timeout_preserves_numeric_exit_and_blockers(self):
        trial = dict(mode='guest', pair=1, directory='.', complete=False)
        with tempfile.TemporaryDirectory() as tmp:
            folder = Path(tmp)
            for details in ('[{"name":"XPIProvider shutdown"}] trailing text', '[{"name":'):
                (folder / 'browser.log').write_text(
                    'FATAL ERROR: AsyncShutdown timeout in quit-application Conditions: '
                    + details + '\nFIREFOX_EXIT 11 null\n')
                row, = summarize(folder, dict(trials=[trial]), False)
                self.assertEqual(row['shutdown_timeout'], 'quit-application')
                self.assertEqual(row['firefox_exit'], 11)
                self.assertNotIn('firefox_signal', row)
                self.assertEqual(row.get('shutdown_blockers'), ['XPIProvider shutdown']
                                 if 'trailing' in details else None)

    def test_child_exit_does_not_imply_parent_exit_or_oom(self):
        trial = dict(mode='guest', pair=1, directory='.', complete=False)
        with tempfile.TemporaryDirectory() as tmp:
            folder = Path(tmp)
            (folder / 'browser.log').write_text(
                '[Parent 10, IPC] WARNING: process 172 exited on signal 9: file watcher.cc\n')
            row, = summarize(folder, dict(trials=[trial]), False)
            self.assertEqual(row['child_signals'], [dict(pid=172, signal=9)])
            for field in ('firefox_signal', 'firefox_exit', 'oom_kill'):
                self.assertNotIn(field, row)

    def test_failed_browser_retains_signal_and_only_original_session_deltas(self):
        trial = dict(mode='guest', pair=1, directory='.', complete=False,
                     application=False, survived=True, observer_exit=0)
        with tempfile.TemporaryDirectory() as tmp:
            folder = Path(tmp)
            (folder / 'browser.log').write_text('FIREFOX_PID 10\nFIREFOX_EXIT null SIGKILL\n')
            for name, n in [('before', 3), ('after', 16)]:
                (folder / (name + '.txt')).write_text(
                    f'/proc/vmstat\npgscan_direct {n}\npgsteal_direct 2\n'
                    f'/proc/pressure/memory\nsome avg10=0.00 total={2*n}\nfull total={n}\n')
            row, = summarize(folder, dict(trials=[trial]), False)
            self.assertEqual((row['firefox_pid'], row['firefox_signal']), (10, 'SIGKILL'))
            self.assertNotIn('oom_kill', row)
            self.assertEqual((row['pgscan_direct'], row['pgsteal_direct']), (13, 0))
            self.assertEqual((row['psi_memory_some_us'], row['psi_memory_full_us']), (26, 13))
            self.assertIsNone(paired([row], 1, ['guest']))
            (folder / 'after.txt').write_text('pgscan_direct 0\n')
            with self.assertRaises(ValueError):
                summarize(folder, dict(trials=[trial]), False)
            trial['survived'] = False
            (folder / 'browser.log').write_text('FIREFOX_EXIT 1 null\n')
            row, = summarize(folder, dict(trials=[trial]), False)
            self.assertEqual(row['firefox_exit'], 1)
            self.assertNotIn('pgscan_direct', row)
            self.assertNotIn('firefox_signal', row)

    def test_no_secondary_flush_error_hides_browser_failure(self):
        proc = Mock()
        proc.stdin.close.side_effect = BrokenPipeError
        with self.assertRaises(EOFError), ExecChannel(proc):
            raise EOFError('Marionette disconnected')
        with self.assertRaises(BrokenPipeError), ExecChannel(proc):
            pass

    def test_cow_measurements_require_all_cases_and_a_clean_exit(self):
        for tasks, cases in (
            (False, [(n, n // stride, 11, 12, 13, 14)
                     for n in (64, 512, 2048) for stride in (64, 1)]),
            (True, [(peer, last, 13, 14) for peer in (0, 1) for last in (0, 1)]),
        ):
            record = struct.Struct(f'<{len(cases[0])}Q')
            data = b''.join(record.pack(*case) for case in cases)
            header = f'Session exit=0\nCAPTURE 0 {len(data)} 0\n'.encode()
            plain = verify_cow(header + data, tasks=tasks)
            self.assertNotIn('local_splits', plain)
            rows = plain['cases']
            counter = b'COW local_splits=1030\n'
            measured = verify_cow(counter + header + data, tasks=tasks)
            self.assertEqual(measured['local_splits'], 1030)
            self.assertEqual(measured['cases'], rows)
            with self.assertRaises(ValueError):
                verify_cow(counter * 2 + header + data, tasks=tasks)
            self.assertEqual(rows, cow_rows(data, tasks=tasks))
            self.assertEqual(len(rows), len(cases))
            self.assertEqual(rows[-1]['write_ns'], 13)
            self.assertEqual(rows[-1]['reread_ns'], 14)
            for bad in (data[:-1], data + b'!', data[record.size:] + data[:record.size],
                        data[:record.size] + data[:-record.size]):
                with self.assertRaises(ValueError):
                    cow_rows(bad, tasks=tasks)
            with self.assertRaises(ValueError):
                cow_rows(data, tasks=not tasks)
            with self.assertRaises(ValueError):
                verify_cow(header.replace(b'CAPTURE 0', b'CAPTURE 1') + data, tasks=tasks)

    def test_observer_distinguishes_application_failure_from_disconnection(self):
        class Failed(Exception):
            pass

        def fail():
            raise Failed()

        stub = ('import sys; print("begin", sys.argv[-1], 3); '
                'print("ready", sys.argv[-1], 3, flush=True); ')
        with tempfile.TemporaryDirectory() as tmp:
            state = {}
            with self.assertRaises(Failed):
                observed([sys.executable, '-c', stub + 'print("end", input(), 3)'],
                         Path(tmp), fail, state)
            self.assertTrue(state['survived'])
            self.assertFalse(state['application'])
            with self.assertRaises(RuntimeError):
                observed([sys.executable, '-c', stub], Path(tmp), lambda: None, state)
            self.assertFalse(state['survived'])
            self.assertTrue(state['application'])

    def test_no_aggregate_after_partial_or_duplicate_pair(self):
        rows = [dict(mode=m, pair=i, complete=True, ms=t)
                for i, m, t in [(1, 'guest', 4), (1, 'hosted', 2),
                                (2, 'hosted', 7), (2, 'guest', 8)]]
        order = ['guest', 'hosted']
        self.assertEqual(paired(rows, 2, order)['ms']['guest_minus_hosted'], [2, 1])
        self.assertIsNone(paired(rows[:-1], 2, order))
        self.assertIsNone(paired(rows[:2] * 2, 2, order))
        rows[-1]['complete'] = False
        self.assertIsNone(paired(rows, 2, order))

    def test_pair_image_ids_and_exclude_first_delay_from_max_gap(self):
        result = dict(burst=dict(start=3, finish=1610,
                                requests=[[f'{i}.png', i+3] for i in range(112)],
                                decoded=[[i, 1499+i] for i in reversed(range(112))]),
                      milestones_s={'ready': 1}, keys_ms=1, wheel_command_ms=[2],
                      scroll=dict(passes=[dict(frames=[0, 5], hz=1)]*2))
        sample = metrics(result)
        self.assertEqual(sample['gap_ms'], 1)
        self.assertEqual(sample['response_to_callback_p95_ms'], 1496)
        self.assertEqual(sample['decoded_at_1s'], 0)
        result['burst']['decoded'][0][1] = 100
        with self.assertRaises(ValueError):
            metrics(result)

    def test_no_silent_missing_probe_rows(self):
        with self.assertRaises(ValueError):
            decode('scalar 0 64000000 1100')
        with self.assertRaises(ValueError):
            decode('scalar 0 64000000 1100\nscalar 0 64000000 1200')

    def test_sample_clock_and_symbol_boundaries(self):
        result = dict(burst=dict(host_clock_us=[[20000, 10, 20020], [1, 10, 40000]],
                                start=2, finish=8, requests=[['1.png', 5]]))
        records = '11000,0,0,0,1\n13000,0,0,0,2\n16000,0,ff02,0,3\n17000,0,ff04,0,4\n'
        with tempfile.TemporaryDirectory() as tmp, patch(
                'subprocess.check_output', return_value='ff00 04 t test_fn'):
            path = Path(tmp) / 'trace.csv'
            path.write_text(records)
            data = profile('kernel', path, result, 'nm', 1)
            self.assertEqual(data['samples_by_cpu'], {0: 3})
            self.assertEqual(data['activity']['after_last_response'], {0: 2})
            self.assertEqual(data['phases']['after_last_response'], {'test_fn': 1, '[unknown]': 1})
            with self.assertRaises(ValueError):
                profile('kernel', path, result, 'nm', 2)
            path.write_text(records + '17001,0,0,0,4\n')
            with self.assertRaises(ValueError):
                profile('kernel', path, result, 'nm', 1)


if __name__ == '__main__':
    unittest.main()
