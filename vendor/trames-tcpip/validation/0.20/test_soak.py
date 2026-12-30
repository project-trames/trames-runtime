"""Log formats emitted by Linux interop with both address families."""
from pathlib import Path
import runpy
import unittest

intervals = runpy.run_path(str(Path(__file__).parents[1] / "summarize-soak.py"))["intervals"]
SAMPLE = ("soak elapsed=30.01s rounds=65 TCP_bytes_each_direction_per_family=8520785 "
          "short_connections=4 Rust_KiB={'VmHWM': 4000, 'VmRSS': 3100}\n")
END = "TUN interop complete, dropped 4 TCP segments\n"


class CompletedSoak(unittest.TestCase):
    def test_links(self):
        for link in ("TUN", "TAP with ARP and NDP", "TAP with ['ARP', 'NDP']",
                     "TAP with ['ARP', 'DHCP', 'NDP', 'RA']",
                     "TAP with ['ARP', 'DHCP', 'DHCPv6', 'NDP', 'RA']"):
            with self.subTest(link=link):
                end = END.replace("TUN", link)
                self.assertEqual(intervals(SAMPLE + end, 30),
                                 [(30.01, 65, 8520785, 4, 3100, 4000)])
                # Shutdown can repeat the last observed round and timestamp.
                self.assertEqual(len(intervals(SAMPLE * 2 + end.replace("4 TCP", "0 TCP"), 30)), 2)

    def test_incomplete(self):
        for log in (SAMPLE, END + SAMPLE, SAMPLE + END * 2, SAMPLE + END + SAMPLE,
                    SAMPLE + END + "Traceback\n", SAMPLE + END.replace("4 TCP", "2 TCP"),
                    SAMPLE.replace("8520785", "8520786") + END,
                    SAMPLE.replace("short_connections=4", "short_connections=2") + END,
                    SAMPLE.replace("30.01", "29.99") + END):
            with self.subTest(log=log), self.assertRaises(ValueError):
                intervals(log, 30)

    def test_bad_resolution(self):
        for seen in ("['NDP']", "['ARP']", "['ARP', 'ARP', 'NDP']", "['ARP', 'X', 'NDP']",
                     "['ARP', 'NDP'", "['ARP', 'DHCP', 'NDP']"):
            with self.subTest(seen=seen), self.assertRaises(ValueError):
                intervals(SAMPLE + END.replace("TUN", "TAP with " + seen), 30)


if __name__ == "__main__":
    unittest.main()
