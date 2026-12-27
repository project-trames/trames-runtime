# SPDX-License-Identifier: GPL-3.0-or-later
"""Evidence failures must not turn a broken packet harness into a passing stack."""
import importlib.util
from pathlib import Path
import struct
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import patch

HERE=Path(__file__).resolve().parent
spec=importlib.util.spec_from_file_location('packetdrill_runner',HERE/'run-packetdrill.py')
runner=importlib.util.module_from_spec(spec);spec.loader.exec_module(runner)

class CapabilityEvidence(unittest.TestCase):
    def test_inventory_can_resolve_all_capability_sources(self):
        spec = importlib.util.spec_from_file_location('network_inventory', HERE/'inventory.py')
        inventory = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(inventory)
        features = inventory.read(HERE/'capabilities.json')['features']
        self.assertTrue(features)
        for feature in features:
            with self.subTest(feature=feature['feature']):
                location = inventory.anchor(feature['source'])
                self.assertGreater(location['line'], 0)

class CrossPlatformEvidence(unittest.TestCase):
    def test_consistent_counts_and_pcap_cannot_hide_reordered_packets(self):
        spec = importlib.util.spec_from_file_location('compare', HERE/'compare-packetdrill.py')
        compare = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(compare)
        case = dict(name='round-trip', kind='protocol', ip_version='ipv4',
                    min_inject=1, min_observed=1)
        result = dict(case=case['name'], kind='protocol', log_stem='case-000',
                      packets=dict(inject=1, observed=1), code=0, status='passed', error='')
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root/'logs').mkdir()
            stem = root/'logs'/result['log_stem']
            stem.with_suffix('.stderr').write_text('')
            reference = {}
            def check(directions):
                wire = stem.with_suffix('.hex')
                wire.write_text(''.join(
                    f'1.{i:06d} {direction} 20 4500001400000000000000000000000000000000\n'
                    for i, direction in enumerate(directions)))
                runner.packets(wire, stem.with_suffix('.pcap'))
                return compare.check_case(root, case, result, root/'check.pcap', reference)
            self.assertEqual(check(('inject', 'observed')), ('passed', 1, 1))
            with self.assertRaisesRegex(ValueError, 'packet order differs'):
                check(('observed', 'inject'))

class Scenarios(unittest.TestCase):
    def test_extended_preserves_the_smoke_plan_and_is_reproducible(self):
        smoke = runner.load_scenarios(False, None)
        self.assertEqual(len(smoke), 15)
        rows = runner.load_scenarios(True, None)
        self.assertEqual(rows[:len(smoke)], smoke)
        self.assertEqual(rows, runner.load_scenarios(True, []))
        self.assertEqual(len(rows), len({case['name'] for case, _ in rows}))
        controls = [case['name'] for case, _ in rows if case['kind'] == 'negative_control']
        self.assertEqual(controls, ['control-udp-length-ipv4'])
        self.assertEqual(len(rows) - len(smoke), 300)
        for case, body in rows[len(smoke):]:
            with self.subTest(name=case['name']):
                self.assertEqual(case['kind'], 'protocol')
                self.assertEqual(case['script'], case['name'] + '.pkt')
                self.assertTrue(case['name'].endswith('-' + case['ip_version']))
                self.assertTrue(body.startswith(b'0 socket('))
                self.assertTrue(body.endswith(b'close(3) = 0\n'))
                self.assertNotIn(b'{', body)
                self.assertEqual(case['quote_last'], b' < icmp ' in body)
                for direction, label in ((b' < ', 'min_inject'), (b' > ', 'min_observed')):
                    packets = sum(direction in line for line in body.splitlines())
                    self.assertGreater(packets, 0)
                    self.assertEqual(case[label], packets)

    def test_selected_scripts_are_exact_and_in_manifest_order(self):
        first = 'control-udp-length-ipv4'
        last = 'tcp-passive-sack-hole-ipv6'
        rows = runner.load_scenarios(False, [last, first, last])
        self.assertEqual([case['name'] for case, _ in rows], [first, last])
        self.assertEqual(rows, runner.load_scenarios(True, [first, last]))
        with self.assertRaisesRegex(ValueError, 'Unknown case selection'):
            runner.load_scenarios(True, [first, 'missing'])

    def test_ambiguous_or_invalid_scripts_fail_before_filtering(self):
        row, body = next(runner.matrix())
        for duplicate, script, reason in (
            (row, body, 'Duplicate scenario'),
            (dict(row, name='different'), body + b'\n', 'Script name collision'),
            (dict(row, name='different', script='../unsafe.pkt'), body, 'Invalid script'),
            (dict(row, name='different', script='empty.pkt'), b'', 'Invalid script'),
        ):
            with patch.object(runner, 'matrix', return_value=[(row, body), (duplicate, script)]):
                with self.assertRaisesRegex(ValueError, reason):
                    runner.load_scenarios(False, ['udp-send-ipv4'])


class PacketEvidence(unittest.TestCase):
    def test_quotes_must_match_bytes_from_the_last_observed_ip_packet(self):
        case = dict(kind='protocol', min_inject=1, min_observed=1, quote_last=True)
        counts = dict(inject=1, observed=1)
        sent = bytes.fromhex('4500001c0000400040110000c0000202c63364021f901f900008abcd')
        outer = bytes.fromhex('450000380000000040010000c6336402c00002020303000000000000')
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / 'wire'
            for quote, expected in ((sent, 'passed'), (sent[:-1] + b'\0', 'missing_quote_evidence')):
                path.write_text(f'1.000000 observed 28 {sent.hex()}\n'
                                f'1.010000 inject 56 {(outer + quote).hex()}\n')
                rows = runner.packets(path, path.with_suffix('.pcap'))
                self.assertEqual(runner.outcome(case, 0, False, counts, '', rows), expected)
        self.assertEqual(runner.outcome(case, 0, False, counts, '', []), 'missing_quote_evidence')

    def test_mac_backends_use_disposable_registries_and_require_new_network_namespace(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            for mode in ('mac-hosted', 'mac-guest'):
                with self.subTest(mode=mode), patch.object(runner.MacEnvironment, 'control') as control:
                    args = SimpleNamespace(platform=mode, runner=root/'cli', rootfs=root/'root.tgz',
                                           cpus=2, memory_mib=1024)
                    fixture = runner.MacEnvironment(args, root, root/'bin')
                    self.assertEqual(fixture.env['TRAMES_HOME'], str(root/'registry'))
                    command = fixture.command(['packetdrill'])
                    self.assertIn('unshare -n', ' '.join(command))
                    self.assertIn('ip link show dev eth0', ' '.join(command))
                    self.assertEqual(command[-1], 'packetdrill')
                    if mode == 'mac-hosted':
                        control.assert_any_call('network', 'create', 'loop', '--internal')
                        self.assertNotIn('--outbound', command)
                    else:
                        self.assertEqual(command[1:6], ['env', 'run', 'wire', '--kernel', 'guest'])
                        self.assertIn('--outbound', command)

    def test_mac_backends_reject_an_amd64_artifact_before_launch(self):
        with tempfile.TemporaryDirectory() as d:
            root = Path(d)
            (root/'build.json').write_text('{"target":"amd64"}')
            args = ['run-packetdrill.py', 'mac-guest', '--build', d, '--rootfs', d,
                    '--runner', str(root/'unused'), '--out', str(root/'out')]
            with patch('sys.argv', args), patch.object(runner.platform, 'system', return_value='Darwin'), \
                    patch.object(runner.platform, 'machine', return_value='arm64'), \
                    patch.object(runner.subprocess, 'run') as execute, patch('sys.stderr'):
                with self.assertRaises(SystemExit) as error:
                    runner.main()
                self.assertEqual(error.exception.code, 2)
                execute.assert_not_called()


    def test_cross_isa_execution_is_rejected_before_starting_a_guest(self):
        with tempfile.TemporaryDirectory() as d:
            p=Path(d);(p/'build.json').write_text('{"target":"amd64"}')
            args=['run-packetdrill.py','kvm','--build',d,'--rootfs',d,'--runner',str(p/'unused'),'--out',str(p/'out')]
            with patch('sys.argv',args),patch.object(runner.platform,'system',return_value='Linux'),patch.object(runner.platform,'machine',return_value='aarch64'),patch.object(runner.subprocess,'run') as execute,patch('sys.stderr'):
                with self.assertRaises(SystemExit) as error:runner.main()
                self.assertEqual(error.exception.code,2)
                execute.assert_not_called()
    def test_success_needs_observed_wire_packets_and_negative_controls_are_separate(self):
        case=dict(kind='protocol',min_inject=1,min_observed=1)
        self.assertEqual(runner.outcome(case,0,False,{},''),'missing_packet_evidence')
        self.assertEqual(runner.outcome(case,0,False,dict(inject=1,observed=1),''),'passed')
        case.update(kind='negative_control',expected_error='error handling packet: length',observed_udp_payload_bytes=4,rejected_udp_payload_bytes=5)
        trace=[dict(direction='observed',udp_payload_bytes=4)]
        self.assertEqual(runner.outcome(case,1,False,{},'length'),'failed_control')
        self.assertEqual(runner.outcome(case,1,False,dict(inject=1,observed=1),'TUNSETIFF failed'),'failed_control')
        self.assertEqual(runner.outcome(case,0,False,dict(inject=1,observed=1),'length'),'failed_control')
        self.assertEqual(runner.outcome(case,1,False,dict(inject=1,observed=1),'error handling packet: length',trace),'expected_failure')
        self.assertEqual(runner.outcome(case,1,False,dict(inject=1,observed=1),'control-udp-length.pkt: TUNSETIFF',trace),'failed_control')
        self.assertEqual(runner.outcome(case,1,True,dict(inject=1,observed=1),'length'),'timeout')
    def test_packet_archive_preserves_clock_length_and_raw_ip_link_type(self):
        with tempfile.TemporaryDirectory() as d:
            p=Path(d);wire=p/'wire';wire.write_text('123.000456 observed 20 4500001400000000000000000000000000000000\n')
            rows=runner.packets(wire,p/'wire.pcap')
            self.assertEqual(rows,[dict(timestamp='123.000456',direction='observed',bytes=20,ip_version=4,udp_payload_bytes=None)])
            raw=(p/'wire.pcap').read_bytes()
            self.assertEqual(struct.unpack('<IHHIIII',raw[:24])[-1],101)
            self.assertEqual(struct.unpack('<IIII',raw[24:40]),(123,456,20,20))
            self.assertEqual(len(raw[40:]),20)
            wire.write_text('123.000456 observed 8 45000000\n')
            with self.assertRaises(ValueError):runner.packets(wire,p/'invalid.pcap')
    def test_missing_trace_cannot_be_synthesized_from_console_success(self):
        with tempfile.TemporaryDirectory() as d:
            p=Path(d)
            self.assertEqual(runner.packets(p/'missing',p/'out.pcap'),[])
            self.assertFalse((p/'out.pcap').exists())

if __name__=='__main__':unittest.main()
