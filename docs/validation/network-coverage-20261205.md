# Network coverage inventory and packetdrill foundation — 2026-12-05

The virtual network implementation has real protocol/API gaps. This checkpoint
makes those gaps explicit, reviews every skipped network test, and adds a
repeatable packet-level Linux/Runtime comparison. It does not claim complete
Linux network conformance from syscall entry counts or successful application
traffic.

## Implementation and saved gVisor coverage

The [source-backed matrix](network-coverage-20261205/inventory.md) covers 24
features. Its [JSON](network-coverage-20261205/inventory.json) records resolved
source anchors/hashes, exact cases and evidence receipts. Both ARM64 and AMD64
have all 18 named core socket syscall entries. That proves dispatch presence;
argument, option and protocol semantics remain separate work.

Known unsupported virtual-stack features include:

- SCTP, DCCP and MPTCP endpoints; VSOCK, CAN and ALG socket families.
- NETLINK_GENERIC and NETLINK_SOCK_DIAG. Route, netfilter and uevent Netlink
  support only their implemented message/attribute subsets.
- IPv6 RA/SLAAC and the complete Linux NUD state machine.
- VLAN endpoint netdevices, overlay/tunnel link kinds, STP and multicast snooping.
- General XDP/TC/eBPF networking and qdiscs.
- TUN owner/group delegation, multiqueue, virtio headers and checksum/TSO offload.

TCP/UDP/ICMP, raw IP, packet rings, route/rule/NAT/conntrack and socket options
are implemented in varying subsets, not marked complete. TUN persistence and
AF_PACKET V1/V2/V3 RX rings already exist; older descriptions must not be used
to count them as missing. This change corrects the stale TUN architecture text.
TLS/HTTP/QUIC are guest application/library protocols; QUIC uses UDP. Optional
host Unix-socket interoperability is separate from guest networking support.

The reviewed group-name selection includes Unix IPC: 76 groups / 10,609 cases,
with **10,257 passed, 348 skipped, two failed and two timed out**. These are the
original full run plus exact saved reruns, not one new run of the final binary.
Generic I/O groups are listed separately rather than counted wholesale as
network coverage. The four original nonpassing network cases remain visible:
packet-ring MmapCopy, TUNNoPacketInfo, CreateWithExclFlag and
LargeWritesFailWithEMSGSIZE. The first two have passing separately corrected
native/KVM fixture diagnostics in the [previous report](amd64-gvisor-fixtures-20261205.md);
diagnostic passes do not replace original outcomes.

Every one of the 348 skips has a reviewed source condition/hash and decision in
[skip-review.md](network-coverage-20261205/skip-review.md):

| Reviewed reason | Cases |
| --- | ---: |
| Parameter does not apply | 101 |
| gVisor-specific semantics | 168 |
| Mixed platform/capability condition | 32 |
| Upstream native fixture/semantics | 13 |
| Legacy Linux behavior | 12 |
| Link/route candidates needing explicit Linux calibration | 8 |
| Upstream unconditional skip | 6 |
| Tests expecting gVisor's unsupported feature | 4 |
| Initial-state fixture | 2 |
| New-kernel behavior guard | 1 |
| Optional host backend not selected | 1 |

For example, 48 recvmmsg cases intentionally exercise a Linux timeout bug,
48 OOBINLINE cases expect gVisor's different default, and 72 Unix queue-ioctl
cases assert behavior deliberately distinguished from Linux. Enabling
TEST_ON_GVISOR globally would mix these with real implementation checks.
The eight link/route candidates are reviewed candidates, not claimed passes
or diagnosed missing functionality. The audit fails if their source conditions
drift without review.

## Packetdrill hardware acceptance

The pinned [official packetdrill source](https://github.com/google/packetdrill/tree/165814187bf73e6ae8450f9adad1b5b50b2d9483)
was cross-compiled to a static amd64 ELF on the Mac. No compilation ran on the
test VM. The same tool and identical script hashes ran on native Linux and
amd64 guest/host KVM in the dedicated Hyper-V Ubuntu test VM.

The native side uses mapped-user, network, mount, PID, IPC and UTS isolation
and pivot_root. KVM uses a fresh disposable store/rootfs and guest network
namespace, selecting Runtime's virtual packet stack. No host NIC, route,
firewall or optional native socket backend was configured for protocol testing.

| Protocol coverage | Native Linux | Runtime KVM |
| --- | ---: | ---: |
| UDP send and reply receive, IPv4/IPv6 | 4 passed | 4 passed |
| TCP active/passive handshake, receive data and orderly close, IPv4/IPv6 | 4 passed | 4 passed |
| Zero-length UDP peek/consume, IPv4/IPv6 | 2 passed | 2 passed |
| TCP refused connect and established reset, IPv4/IPv6 | 4 passed | 4 passed |
| Deliberately wrong UDP length, IPv4 | 1 expected failure | 1 expected failure |

Each side has **14 protocol passes and one separate negative control**. The
control observes a four-byte UDP packet while expecting five bytes; the packet
matcher must reject it. Setup errors, filename substrings or the outer watchdog
cannot satisfy the control. Success requires captured packet evidence. Original
hex, PCAP, commands, stdout/stderr and the exact executed driver are in the
[evidence archive](network-coverage-20261205/packetdrill-evidence.tgz).
[Native](network-coverage-20261205/native-results.json) and
[KVM](network-coverage-20261205/kvm-results.json) results and plans are also
available directly. Paired case identities, script/tool hashes and packet-count
floors were independently checked after retrieval.

Packetdrill normally requests vnet/checksum/TSO features that Runtime does not
implement. Its unadapted setup failed at TUNSETIFF. The explicit software-only
[test-tool adapter](network-coverage-20261205/software-tun.patch) uses ordinary
TUN packets and requests zero offloads on both platforms; GSO injection is
rejected. Packet/syscall/checksum matching is unchanged, with no nonfatal
matching. These results do not establish offload support. The fixed timing
tolerance is 50 ms; TCP option layout, advertised window and throughput are
outside these scripts' assertions.

Native calibration also caught test prerequisites: packetdrill requires a
64 MiB memlock limit for mlockall/worker stacks, its UDP tuple must first be
learned from outbound traffic, and blocking-syscall timestamps describe a finish
time rather than an allowed range. Those fixture corrections apply identically
to both platforms. The archive preserves the earlier eight-case pilot too.

The final service used MemoryMax=6G, no swap, CPUQuota=400%, TasksMax=1024,
LimitNOFILE=1048576, LimitMEMLOCK=64M, LimitRTPRIO=0 and RuntimeMaxSec=1800.
The journal reported successful service completion and 6.354 seconds CPU use;
no retained memory-peak value was available. No performance claim is made.

## Actual repair and checks

Packetdrill exposed AF_PACKET SIOCGSTAMP returning ENOTTY. The existing shared
socket/ioctl ABI already supports timestamp requests, but packet sockets did not
provide their last receive timestamp. Captured datagrams now retain a realtime
timestamp in the existing queue, and successful receive/peek publishes that
packet's timestamp. Capture alone does not publish it; repeated peeks retain
the same timestamp. No new thread, global lock or runtime ISA dispatch is added.

The tested Runtime is `43212c6cae6b3fcc6f297e5fc2024981bd4772e8`, paired Linux
pin `f0d2feeba8a3a45329c01c591c9c885ebae071b3`. The release CLI SHA-256 is
`76f0607f0911fb10ea7a8d631a352c190f9c0cf4a706cbe6262f4343347eb2b3`;
[CLI](network-coverage-20261205/cli-build.json) and
[packetdrill](network-coverage-20261205/packetdrill-build.json) build records
retain exact commands and hashes. Subsequent production edits only format the
new Rust lines. The current driver additionally rejects cross-ISA execution;
the archive retains the exact driver used for hardware acceptance.

- 222 trames-net unit tests passed, including packet timestamp/peek ownership.
- Apple ARM64 Session and Linux ARM64 syscall crate checks passed.
- Four harness checks passed: packet evidence/PCAP, negative-control failure
  discrimination, missing capture rejection and cross-ISA rejection.
- Changed Rust files pass rustfmt; diff whitespace checks pass. Workspace-wide
  fmt still reports pre-existing differences outside these files.

No unchanged full gVisor, CPU or graphics suite was rerun for this harness and
inventory work. [Checksums](network-coverage-20261205/sha256.json) cover the
saved evidence. Reproduction instructions are in
[tests/network/README.md](../../tests/network/README.md).

## Follow-up order

First expand common transport correctness: loss/retransmission, reordering,
malformed checksums/headers, ICMP error propagation/PMTU, fragmentation and IPv6
extension headers. Then add topology/fault runs for ARP/NDP, routes/NAT,
veth/bridge/VLAN and multicast, followed by connection churn, queue pressure and
teardown under sustained traffic. Keep packet behavior, syscall semantics and
stress/performance results distinct.

For missing APIs, prioritize common tooling needs such as SOCK_DIAG and actual
application-used socket options, then IPv6 configuration/control behavior.
Offloads and specialized transports need explicit workload demand and their
own conformance scope. This checkpoint supplies the regression harness and
reviewed inventory needed to make that prioritization concrete.
