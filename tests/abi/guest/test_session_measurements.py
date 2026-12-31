# SPDX-License-Identifier: GPL-3.0-or-later
"""Measurement invariants independent of the VM backend."""
import json
import socket
import struct
import sys
import tempfile
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import Mock, patch

import session_net_soak as soak
from session_execution import decode
from session_handoff import handoff_counters, idle_counters, verify as verify_handoff
from session_writes import verify_internal, verify_mm
from session_returns import verify as verify_returns
from session_firefox_compare import observed
from session_disk_trace import disk_phases
from session_firefox_report import metrics, paired, phase_metrics, profile, relay_frames, summarize
from session_product_firefox import ExecChannel
from session_mappings import cow_rows, verify_cow
from arm_session_smp import verify_cpus


class Measurements(unittest.TestCase):
    def test_parallel_stalls_keep_first_unread_until_other_flows_finish(self):
        streams = [Mock() for _ in range(soak.COUNT)]
        held = [soak.target_index(i) for i in range(8)]
        for i in held:
            streams[i].recv.return_value = b'abc'
        completed = []
        with (soak.ThreadPoolExecutor(max_workers=soak.COUNT) as pool,
              patch.object(soak, 'stall', return_value=b'abc'),
              patch.object(soak, 'normal', side_effect=lambda sock, i, step: completed.append(i))):
            result = soak.exchange(pool, streams, None, 0, held)
        self.assertEqual(result, [(i, 3) for i in held])
        self.assertEqual(completed[-1], held[0])
        self.assertCountEqual(completed, range(soak.COUNT))
        for i, sock in enumerate(streams):
            self.assertEqual(sock.recv.call_count, int(i in held))

    def test_parallel_stalls_rotate_and_verify_entire_group(self):
        with tempfile.TemporaryDirectory() as folder:
            path = Path(folder)
            queues = [dict(pair=i, pairs=8, gso=1, refill=1, rx_bytes=1, tx_bytes=1) for i in range(8)]
            info = dict(queues=queues, seconds=1, period_ms=100, stall_every=2, stall_width=2,
                        guest_exit=0, eof=16)
            (path / 'complete.json').write_text(json.dumps(info))
            (path / 'progress.csv').write_text(','.join(soak.FIELDS) + f'\n1000,3,4,10,{48*soak.BLOCK+10}\n')
            rows = ','.join(soak.STALLS) + '\n1,0,1\n1,8,2\n3,8,3\n'
            holds = path / 'holds.csv'
            holds.write_text(rows + '3,1,4\n')
            with patch('builtins.print'):
                soak.verify(path)
            for tail in ('', '3,8,4\n', '3,1,5\n'):
                holds.write_text(rows + tail)
                with self.assertRaises(ValueError):
                    soak.verify(path)

    def test_timeout_does_not_count_a_held_echo_as_recovered(self):
        streams = [Mock() for _ in range(soak.COUNT)]
        streams[0].recv.side_effect = socket.timeout()
        streams[0].gettimeout.return_value = 20
        with tempfile.TemporaryDirectory() as folder:
            path = Path(folder)
            args = SimpleNamespace(work=path, seconds=1, stall_every=1, stall_width=1, period_ms=1)
            with (patch.object(soak, 'stall', return_value=b'pending'),
                  patch.object(soak, 'normal') as normal,
                  patch.object(soak, 'windows_tcp_info', side_effect=OSError()),
                  self.assertRaises(TimeoutError)):
                soak.exercise(args, streams)
            self.assertCountEqual([call.args[1] for call in normal.call_args_list], range(1, soak.COUNT))
            self.assertEqual(list(soak.table(path / 'holds.csv', soak.STALLS)), [])
            self.assertEqual(list(soak.table(path / 'progress.csv', soak.FIELDS)), [])
            self.assertEqual(json.loads((path / 'drain-timeout.json').read_text())['received'], 0)

    def test_held_echo_timeout_preserves_partial_reads(self):
        sock = Mock()
        sock.gettimeout.return_value = 20
        sock.recv.side_effect = [b'ab', b'c', socket.timeout()]
        with tempfile.TemporaryDirectory() as folder:
            path = Path(folder)
            with patch.object(soak, 'windows_tcp_info', return_value={'rcv_wnd': 0}), \
                    self.assertRaisesRegex(TimeoutError, 'held echo stalled'):
                soak.receive(sock, b'abcdef', path, 75000, 5)
            failure = json.loads((path / 'drain-timeout.json').read_text())
            self.assertEqual((failure['round'], failure['index'], failure['family']), (75001, 5, 4))
            self.assertEqual((failure['queued'], failure['received'], failure['remaining']), (6, 3, 3))
            self.assertEqual(failure['recv_timeout_s'], 20)
            self.assertEqual(sock.recv.call_count, 3)

    def test_same_round_drain_failures_keep_both_streams(self):
        with tempfile.TemporaryDirectory() as folder:
            path = Path(folder)
            sock = Mock()
            sock.recv.side_effect = socket.timeout()
            sock.gettimeout.return_value = 20
            with patch.object(soak, 'windows_tcp_info', return_value={}):
                for i in (8, 1):
                    with self.assertRaises(TimeoutError):
                        soak.receive(sock, b'abc', path, 0, i)
            self.assertEqual(json.loads((path / 'drain-timeout.json').read_text())['index'], 8)
            self.assertEqual(json.loads((path / 'drain-timeout-1.json').read_text())['index'], 1)

    def test_held_echo_distinguishes_eof_and_corruption_from_timeout(self):
        sock = Mock()
        with tempfile.TemporaryDirectory() as folder:
            path = Path(folder)
            sock.recv.side_effect = [b'a', b'bc']
            soak.receive(sock, b'abc', path, 0, 8)
            for chunk in (b'', b'bad'):
                sock.recv.side_effect = [chunk]
                with self.assertRaisesRegex(ValueError, 'wrong echo'):
                    soak.receive(sock, b'abc', path, 0, 8)
            self.assertEqual(list(path.iterdir()), [])

    def test_process_clock_requires_the_requested_deadline_and_full_delivery(self):
        def image(kind, before, target, after):
            return b'KVM_RUN=1 exit=OUT\n' * 4 + b'CAPTURE 0 32 0\n' + struct.pack('<4Q', kind, before, target, after)
        for kind, name in enumerate(('cpu-sleep', 'cpu-absolute', 'cpu-virtual',
                                     'cpu-prof', 'cpu-posix', 'cpu-limit')):
            target = 2_000_000_000 if kind == 5 else 1_030_000_001
            report = image(kind, 1_000_000_001, target, target)
            self.assertEqual(verify_handoff(report, name, 4, 1, product=True)['target_ns'], target)
            for bad in (report[:-1], image(kind, 1_000_000_001, target, target - 1),
                        image(kind + 1, 1_000_000_001, target, target)):
                with self.assertRaises(ValueError):
                    verify_handoff(bad, name, 4, 1, product=True)

    def test_product_task_cost_matches_operation_and_work(self):
        def image(op=5, n=256, wall=100, cpu=60):
            return b'KVM_RUN=1 exit=OUT\nCAPTURE 0 32 0\n' + struct.pack('<4Q', op, n, wall, cpu)

        self.assertEqual(verify_handoff(image(), 'pipe-wait', 1, 256, product=True),
                         dict(operations=256, elapsed_ns=100, caller_ns=60))
        empty = verify_handoff(image(0, 0, 0, 0), 'getpid', 1, 0, product=True)
        self.assertEqual(empty['operations'], 0)
        for bad in (image(4), image(n=255), image(wall=0),
                    image().replace(b'CAPTURE 0 32', b'CAPTURE 1 32'),
                    image().replace(b'CAPTURE 0 32', b'CAPTURE 0 24')[:-8],
                    b'WRITES candidates=0 marked=0\n' + image()):
            with self.assertRaises(ValueError):
                verify_handoff(bad, 'pipe-wait', 1, 256, product=True)
        with self.assertRaises(ValueError):
            verify_handoff(image(), 'pipe-wait', 1, 256)

    def test_handoff_never_routes_anonymous_ram_to_file_writeback(self):
        body = struct.pack('<8Q', 512, 1234000, 562000, 510000, 256, 256, 256, 256)
        record = (b'KVM_RUN=1 exit=OUT\n'
                  b'ROOTS installs=516 returns=524\nMAPPINGS edits=0 kicks=0\n'
                  b'COW local_splits=0\nWRITES candidates=0 marked=0\n'
                  b'PUBLICATION explicit=0\nADMISSION indexes=1 drains=0 resumes=514\n'
                  b'TLB first=1 switches=0 revoked=0 hits=515 detach=1 asid=0 '
                  b'aliases=0 retired=0 freed=0 words=0 epochs=0\nCAPTURE 0 64 0\n' + body)
        verify_handoff(record, 'shared', 1, 256)
        for old, new in [(b'indexes=1', b'indexes=2'), (b'indexes=1', b'indexes=0'),
                         (b'drains=0', b'drains=1'), (b'resumes=514', b'resumes=516'),
                         (b'explicit=0', b'explicit=1'), (b'words=0', b'words=9'),
                         (b'candidates=0', b'candidates=1'), (b'marked=0', b'marked=1'),
                         (b'candidates=0 marked=0', b'candidates=1024 marked=512'),
                         (b'revoked=0 hits=515', b'revoked=1 hits=514'),
                         (b'detach=1', b'detach=2'), (b'freed=0', b'freed=1')]:
            with self.assertRaises(ValueError):
                verify_handoff(record.replace(old, new), 'shared', 1, 256)
        with self.assertRaises(ValueError):
            verify_handoff(record, 'shared', 1, 256, product=True)
        records = (b'HVF reason=1\nCPU 0 entries=55 faults=4 preempt=0 idle=0\n'
                   b'CPU 1 entries=0 faults=0 preempt=0 idle=1\nCAPTURE 0 64 0\n' + body)
        self.assertNotIn('ram', verify_handoff(records, 'shared', 2, 256, product=True))
        ram = b'RAM bytes=134217728 heap=108003328 reserved=57344 peak=3513152\n'
        measured = records.replace(b'CAPTURE', ram + b'CAPTURE')
        stats = verify_handoff(measured, 'shared', 2, 256, product=True)
        self.assertEqual(stats['ram']['peak'], 3513152)
        for invalid in [measured.replace(b'peak=', b'missing='), measured.replace(ram, ram * 2)]:
            with self.assertRaises(ValueError):
                verify_handoff(invalid, 'shared', 2, 256, product=True)
        with self.assertRaises(ValueError):
            verify_handoff(records, 'shared', 4, 256, product=True)

    def test_handoff_owners_are_disjoint_and_observation_is_monotonic(self):
        row = (b' mismatch=9 inline=1 running=1 retiring=2 returned=3 locked=2 '
               b'selecting=2 unlocking=1 published=4\n')
        header = b''.join(b'HANDOFF %d' % n + row for n in range(2))
        self.assertEqual(handoff_counters(header, 2, 26)[1]['published'], 4)
        handoff_counters(header, 2, 25)
        for before, after in [(b'HANDOFF 1', b'HANDOFF 0'), (b'running=1', b'running=3'),
                              (b'returned=3', b'returned=1'), (b'mismatch', b'other'),
                              (b'inline=1', b'inline=0'), (b'published=4', b'published=6')]:
            with self.assertRaises(ValueError):
                handoff_counters(header.replace(before, after), 2, 26)

    def test_idle_breakdown_covers_all_sleep_calls_and_all_cpus(self):
        row = (b' hz=1000 executor=1 control=2 resource=0 queue=1 executor_ticks=8 '
               b'control_ticks=4 resource_ticks=0 queue_ticks=1 ready=1 polls=3 '
               b'poll_ticks=3 ipi=2 merged=0\n')
        header = b''.join(b'CPU %d entries=9 faults=2 preempt=0 idle=4\nIDLE %d' % (n, n) + row
                          for n in range(2))
        self.assertEqual(idle_counters(header, 2)[1]['control'], 2)
        for before, after in [(b'IDLE 1', b'IDLE 0'), (b'control=2', b'control=3'),
                              (b'ready=1', b'ready=2'), (b'hz=1000', b'hz=0'),
                              (b'polls=3 ', b''), (b'CPU 1', b'CPU 3')]:
            with self.assertRaises(ValueError):
                idle_counters(header.replace(before, after), 2)

    def test_session_io_rejects_undeclared_ports_and_hypercalls(self):
        from check import check_session_io
        for port in ('0xf4', '0xf7', '0xf8', '0xf9', '0xfa'):
            check_session_io('board', 'outl %eax, $' + port)
        check_session_io('notify_net', 'outl %eax, %dx')
        check_session_io('fault', 'invlpg (%rax)')
        for op in ('vmcall', 'vmmcall', 'cpuid', 'outl %eax, $0xf5',
                   'outl %eax, %dx', 'outb %al, $0xf9', 'inl %dx, %eax'):
            with self.assertRaises(RuntimeError):
                check_session_io('internal', op)

    @patch('builtins.print')
    def test_resident_file_returns_match_calls_and_reject_constant_writeback(self, _print):
        from session_resident import CASES, verify
        record = (b'KVM_RUN=2 exit=OUT\nDISK op=18 calls=1 requested=4096 errors=0\n'
                  b'CAPTURE 0 0 0\n')
        results = dict.fromkeys(CASES, record)
        verify(results, 1)
        with self.assertRaises(ValueError):
            verify(results, 1, streamed=True)
        inline = record.replace(b'op=18', b'op=29')
        verify(dict.fromkeys(CASES, inline), 1, streamed=True)
        for before, after in [(b'RUN=2', b'RUN=3'), (b'errors=0', b'errors=1'),
                              (b'op=18', b'op=5'), (b'4096', b'8192')]:
            with self.assertRaises(ValueError):
                verify(dict(results, w128=record.replace(before, after)), 1)
        with self.assertRaises(ValueError):
            verify(dict.fromkeys(CASES, record.replace(b'op=18', b'op=31')), 1)

    @patch('builtins.print')
    def test_shared_mm_requires_concurrent_root_and_only_terminal_returns(self, _print):
        done = b'CAPTURE 0 0 0\n'
        shared = b'MM concurrent=17\n'
        single = b'MM concurrent=0\n'
        arm = b'MONITOR cpu=0 returns=1\nMONITOR cpu=1 returns=1\n'
        kvm = b'KVM_RUN=1 exit=OUT\n'
        whpx = b'WHvRunVirtualProcessor=1 reason=2\n'
        verify_internal(kvm * 2 + done, 2)
        verify_internal(kvm + kvm.replace(b'=1', b'=2') + done, 2, reseed=True)
        with self.assertRaises(ValueError):
            verify_internal(kvm * 2 + done, 2, reseed=True)
        with self.assertRaises(ValueError):
            verify_internal(kvm.replace(b'=1', b'=17') + done, 1)
        verify_mm(single + kvm + done, 1)
        for report in (arm, kvm * 2, whpx * 2):
            verify_mm(shared + report + done, 2)
        for report in (single + arm, shared + kvm, shared + kvm + whpx, shared,
                       shared + arm.replace(b'cpu=1', b'cpu=0'),
                       shared + arm.replace(b'returns=1', b'returns=2'),
                       shared + kvm + kvm.replace(b'=1', b'=2')):
            with self.assertRaises(ValueError):
                verify_mm(report + done, 2)

    def test_disk_trace_clips_overlaps_and_rejects_drops(self):
        result = dict(phases=dict(start_ns=[1000, 1000], frames=[dict(end=2), dict(end=6)]),
                      milestones_s=dict(burst=.001), exec_exit_s=.002)
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / 'disk.bin'
            stride = 16 + 262144*32
            with path.open('wb') as f:
                f.truncate(2*stride)
                for i, (a, b) in enumerate([(2000, 6000), (4000, 8000)]):
                    f.seek(i*stride)
                    f.write(struct.pack('<6Q', 1, 0, a, b, 18, 4096))
            data = disk_phases(path, 2, result)
            self.assertEqual(data['new_session']['service_ms'], .006)
            self.assertEqual(data['new_session']['service_by_op_ms'][18], .006)
            self.assertEqual(data['new_session']['occupied_ms'], .004)
            self.assertEqual(data['greeting']['requested'][18], 4096)
            self.assertEqual(data['new_session']['calls'][18], 1)
            self.assertEqual(data['new_session']['requests_4096'][18], 1)
            with path.open('r+b') as f:
                f.seek(stride+8)
                f.write(struct.pack('<Q', 1))
            with self.assertRaises(ValueError):
                disk_phases(path, 2, result)

    def test_split_marionette_frames_and_clock_bounds(self):
        frames = [dict(command='greeting', sent=0, received=4, end=110),
                  dict(command='WebDriver:NewSession', sent=5, received=3, begin=120, end=160)]
        server = dict(connected=1, input=[[21, 2], [23, 3]],
                      output=[[6, 1], [7, 3], [58, 3]])
        trace = dict(frames=frames, server=server)
        self.assertEqual(relay_frames(trace), (97, 102, [('WebDriver:NewSession', 35, 102)]))
        for chunks in ([[21, 4]], [[21, 6]], [[21, 5], [22, 1]], [[23, 2], [21, 3]], [[8, 5]]):
            with self.assertRaises(ValueError):
                relay_frames(dict(trace, server=dict(server, input=chunks)))

    def test_phase_report_preserves_keyboard_and_wheel_bounds(self):
        commands = ['WebDriver:NewSession'] + ['WebDriver:PerformActions']*11 + ['Marionette:Quit']
        frames = [dict(command='greeting', sent=0, received=1, end=110)]
        server = dict(listening=1, spawning=2, spawned=3, connected=4, attempts=1,
                      reads=[[100, 105, 1]]*220, input=[], output=[[9, 1]])
        for i, command in enumerate(commands):
            t = 20 + 100*i
            frames.append(dict(command=command, sent=1, received=1, begin=t+100, end=t+130))
            server['input'].append([t+2, 1])
            server['output'].append([t+25, 1])
        trace = dict(frames=frames, server=server)
        data = phase_metrics(trace)
        self.assertEqual(data['wheel_browser_ms'], .023)
        self.assertEqual(data['keys_return_min_ms'], .004)
        self.assertEqual(data['keys_return_max_ms'], .007)
        frames[3]['command'] = 'WebDriver:Navigate'
        with self.assertRaises(ValueError):
            phase_metrics(trace)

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

    def test_completed_trial_keeps_child_signal_out_of_medians(self):
        trial = dict(mode='guest', pair=1, directory='.', complete=True,
                     application=True, survived=True, observer_exit=0)
        with tempfile.TemporaryDirectory() as tmp:
            folder = Path(tmp)
            (folder/'browser.log').write_text('process 10 exited on signal 15\nFIREFOX_EXIT 0 null\n')
            (folder/'result.json').write_text('{"version":"test","burst":{}}')
            for name in ('before.txt', 'after.txt'):
                (folder/name).write_text('pgsteal_direct 0\n')
            with patch('arm_interactive.verify_browser'), patch('session_firefox_report.metrics',
                                                               return_value={'ready_s': 4}):
                row, = summarize(folder, dict(trials=[trial]), False)
            self.assertEqual(row['child_signals'], [dict(pid=10, signal=15)])
            self.assertEqual(row['firefox_exit'], 0)
            self.assertEqual(set(paired([row], 1, ['guest'])), {'ready_s', 'pgsteal_direct'})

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

    def test_scroll_profile_joins_services_per_cpu_and_clips_concurrent_time(self):
        from session_scroll_profile import read_services, service_window
        with tempfile.TemporaryDirectory() as tmp:
            trace = Path(tmp) / 'pc'
            calls = Path(tmp) / 'services'
            trace.write_text("200,0,0,0,2\n100,1,0,0,1\n600,1,0,0,3\n")
            pack = struct.Struct('<QQIIHHI').pack
            cpu0 = pack(1000, 2000, 0, 1, 0xfa, 2, 20) + pack(3000, 4000, 0, 3, 0xfa, 2, 20)
            cpu1 = pack(1800, 3200, 1, 2, 0xf8, 13, 0)
            calls.write_bytes(cpu1 + cpu0)
            events = read_services(calls, 2, trace)
            stats = service_window(events, .15, .35)
            self.assertEqual(stats['started'], {'fa/2/20': 1, 'f8/13/0': 1})
            self.assertEqual(stats['by_op_ticks'], {'fa/2/20': 1000, 'f8/13/0': 1400})
            self.assertEqual(stats['occupied_ticks'], 2400)
            self.assertEqual(stats['union_ticks'], 2000)
            self.assertEqual(stats['longest_ticks'], 1400)
            for broken in (cpu0, cpu1 + cpu1, cpu1[:-1], pack(2000, 1000, 0, 1, 0, 0, 0),
                           pack(0, 1000, 2, 1, 0, 0, 0)):
                calls.write_bytes(broken)
                with self.assertRaises(ValueError):
                    read_services(calls, 2, trace)
            calls.write_bytes(cpu0[:32])
            self.assertEqual(len(read_services(calls, 1)), 1)
            calls.write_bytes(pack(0, 1000, 0, 1, 0xfa, 0x8009, 250))
            stats = service_window(read_services(calls, 1), 0, 1)
            self.assertEqual(stats['started'], {'fa/9+dma/250': 1})

    def test_scroll_profile_excludes_whpx_suspends_even_at_unknown_kernel_pc(self):
        from session_scroll_profile import read_samples, summarize
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / 'trace.csv'
            path.write_text('1000,0,ff00,1,1\n2000,0,ff00,2,2\n3000,0,ff00,4,3\n'
                            '4000,0,ff00,0,4\n5000,0,0,0,5\n6000,0,ff10,0,6\n')
            samples = read_samples(path, lambda pc: 'main::time::sleep' if pc == 0xff10
                                   else '[unknown]', 1)
            self.assertEqual([row[2] for row in samples], list('IIIKUI'))
            self.assertIsNone(summarize(samples[:3], 1)['kernel_active_pct'])
            self.assertEqual(summarize(samples, 1)['kernel_active_pct'], 50)

    def test_scroll_profile_keeps_idle_separate_and_clips_gaps(self):
        from session_scroll_profile import read_samples, report
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / 'trace.csv'
            path.write_text('9000,0,0,0,1\n10000,0,ff00,0,2\n12000,0,0,1,3\n'
                            '15000,0,0,0,4\n20000,0,ff00,0,5\n330000,0,0,0,6\n'
                            '350000,0,ff00,0,7\n360000,0,0,0,8\n')
            samples = read_samples(path, lambda pc: 'fn', 1)
            page = dict(valid=True, hidden=False, origin=10,
                        passes=[dict(start=10, frames=[310, 320]),
                                dict(start=340, frames=[10])])
            phases = report(page, samples, 1, pre_ms=1)
            self.assertEqual(phases['pre_origin']['counts'], dict(U=1))
            with self.assertRaises(ValueError):
                report(page, samples, 1, pre_ms=2)
            self.assertEqual(phases['before_scroll']['counts'], dict(K=1, I=1, U=1))
            self.assertEqual(phases['before_scroll']['kernel_active_pct'], 50)
            self.assertEqual(phases['scroll1']['in_long_gaps']['counts'], dict(K=1))
            self.assertEqual(phases['scroll2']['counts'], dict(K=1))
            with self.assertRaises(ValueError):
                report(page, samples[:-1], 1)
            with self.assertRaises(ValueError):
                read_samples(path, lambda pc: 'fn', 2)

    def test_batch_profile_uses_phase_relative_times_and_rejects_partial_work(self):
        from session_scroll_profile import report
        rows = [(i, 0, 'K', 'work', 'ff00', 0) for i in range(100, 150)]
        page = dict(valid=True, hidden=False, origin=100, images_per_s={})
        for i, name in enumerate(('direct', 'fetch_batch', 'blob_decode')):
            page[name] = dict(start=10*i, completed=[[111-n, 1+n//14] for n in range(112)])
        result = report(page, rows, 1, services=[(1180000, 1210000, 0, 0xfa, 2, 1)])
        self.assertEqual(result['direct']['counts'], {'K': 8})
        self.assertEqual(result['fetch_batch']['services']['union_ticks'], 0)
        self.assertEqual(result['blob_decode']['services']['union_ticks'], 10000)
        self.assertEqual(result['blob_decode']['first_ms'], 1)
        self.assertEqual(result['blob_decode']['remaining_ms'], 7)
        replay = dict(page)
        for name in ('direct', 'fetch_batch', 'blob_decode'):
            replay[name] = dict(page[name], start=page[name]['start'] + 30)
        page['replays'] = [replay]
        more = rows + [(i, 0, 'U', '', '0', 0) for i in range(150, 160)]
        self.assertEqual(report(page, more, 1)['replay1_blob_decode']['counts'], {'U': 8})
        replay['direct']['start'] = 27
        with self.assertRaises(ValueError):
            report(page, more, 1)
        del page['replays']
        page['blob_decode']['completed'].pop()
        with self.assertRaises(ValueError):
            report(page, rows, 1)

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
