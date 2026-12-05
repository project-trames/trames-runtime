# SPDX-License-Identifier: GPL-3.0-or-later
"""Evidence failures must not turn a broken packet harness into a passing stack."""
import importlib.util
from pathlib import Path
import struct
import tempfile
import unittest
from unittest.mock import patch

HERE=Path(__file__).resolve().parent
spec=importlib.util.spec_from_file_location('packetdrill_runner',HERE/'run-packetdrill.py')
runner=importlib.util.module_from_spec(spec);spec.loader.exec_module(runner)

class PacketEvidence(unittest.TestCase):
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
