# Virtual networking Phase 1 · 2026-12-11

Stage 1A/1B shared-library acceptance is recorded here. Windows product CLI,
WinUI, guest end-to-end acceptance and the three-host performance matrix remain
separate gates; library tests do not establish those results.

## Shared transport and bounds

- Gateway admits up to 4,096 TCP/UDP/ICMP flows and routed conntrack entries;
  published UDP ports admit 1,024 peers; DNS has 16 TCP listeners per address.
  Fabric's namespace ceiling is 256; named IPv4/IPv6 members retain IDs 2–254.
- TCP and UDP tuples use hash indexes over stable, reclaimed flow slots. Removing
  a flow never renumbers a surviving handle. Published TCP avoids reusing an
  active tuple when its ephemeral-port counter wraps.
- Gateway native namespaces have their own 4,096-socket quota. Increasing the
  flow cap alone would still fail at the previous native quota of 64. Ordinary
  host-network namespace quotas are unchanged. The bounded native wait set now
  deduplicates by identity in O(1), rather than repeatedly searching a vector.
- Gateway TCP defaults to 256 KiB receive/send buffers, independently of the
  existing guest defaults and live resize/clamp contracts. A real emitted SYN
  advertises nonzero scaling; the post-handshake advertised window exceeds
  65,535 bytes. Existing ACK policy is unchanged: two full segments ACK
  immediately; an odd tail ACK fires at the existing 10 ms deadline. These
  assertions use the protocol clock, not a high-frequency sampler.
- Native TCP/UDP readiness is sampled once in a batch per Fabric transaction.
  Packet rounds reuse readiness until WouldBlock. Idle flows inspect their
  existing smoltcp state without per-flow native send/recv/poll calls. This
  retains the original Fabric transaction and executor/HostEvents ownership;
  no background network, proxy, timer or coordination thread was introduced.
- `ExternalLink` owns nonblocking L2 send/receive, a stable waiter and teardown.
  NAT policy belongs to its attachment. Wire keeps filesystem discovery behind
  that interface; Fabric's FDB, broadcast, VLAN and packet policy paths remain
  shared. Frames keep their existing Arc storage and receive fills the caller's
  batch directly. A memory-only uplink tests raw receive, unknown/broadcast
  flooding, learned unicast, rejected attachment cleanup and final teardown.
- `NetworkStats.gateway_rejected` reports bounded flow/route/peer admission
  rejections; existing packet drop statistics remain independent.

## Windows-specific audit

Windows endpoint recognition checks the directory entry's
`IO_REPARSE_TAG_AF_UNIX` with `FindFirstFileW`, without opening that socket as a
regular file. Directories and other reparse tags return false; ordinary paths
retain the existing platform identity fallback. Real AF_UNIX bind → stop → stale
endpoint cleanup → same-ID rebind passes; ordinary files and directories are
preserved and rejected as transport endpoints.

The plan's claim that the current `local_record::socket_key` reads record bytes
does not match this checkout: it already queries a reparse tag through a handle.
The new regression coverage establishes the required endpoint behavior; it is
not evidence that the old implementation invariably failed on every machine.

Winsock's sole SocketEvents observer resets through WSAEnumNetworkEvents before
Wire's original-socket WSAPoll level check. Data arriving across that boundary
is covered by the level check or the next event; no second observer or pump was
added. Existing writable backpressure tests, the new bulk Wire test and a
separate-process handle census pass on physical Windows. The census performs
32 real Wire reconnect cycles with 60,000-byte UDP and observes 77 handles both
before and after. Crash/forced-process termination recovery remains a product
acceptance gate below.

Strict Windows Clippy also exposed one pre-existing manual C-string literal in
DXG dynamic symbol lookup. It now uses the equivalent native C-string literal;
platform tests were rerun after that change.

## Acceptance results

| Host | trames-net unit | Virtual integration | distro unit | platform unit | Strict Clippy |
| --- | ---: | ---: | ---: | ---: | --- |
| Apple arm64 | 227 pass | 15 pass | 65 pass | 4 pass | pass |
| Linux amd64 physical host | 228 pass | 15 pass | 65 pass | 4 pass | pass |
| Windows amd64 physical host | 231 pass | 14 pass | 63 pass | 35 pass, 5 pre-existing ignored | pass |

All executed cases have zero failures. Platform/feature-dependent case counts
are reported separately. The Windows handle census is an additional integration
test and passes. Strict checks use `--no-deps -- -D warnings`; existing warnings
in vendored smoltcp and unrelated dependencies are not silently relabeled as
new product warnings.

New tests hold 256 outbound TCP and 128 UDP flows simultaneously, exchange and
validate every response, and assert 384 live flows with no admission rejection.
Test-only native-I/O counters establish that further idle ticks issue no
per-flow native I/O. Another test transfers and compares 8 MiB TCP in both
directions, then 64 complete 60,000-byte UDP round trips across two independent
Fabrics connected by real AF_UNIX Wire endpoints.

The first bulk test timed out on its final UDP response because its standalone
server stopped driving the original Fabric before the remaining fragments
drained. The test now drives that same Fabric until client completion, as the
Runtime executor does. No production retry loop, timing change or extra worker
was added to make the test pass. An initial sandbox-only Apple test attempt
could not bind native sockets; physical-host results use the permitted native
socket path. Failed attempts are retained as diagnostics, not counted as passes.

Reproduction: `cargo test -p trames-net -p trames-distro -p trames-platform --locked`
and `cargo clippy -p trames-net -p trames-distro -p trames-platform --lib --tests
--locked --no-deps -- -D warnings`. Linux binaries are cross-built from the same
source and executed on the authorized amd64 Linux host. Final changes reuse
unchanged passing results and rerun affected network cases.

[Raw logs and source hashes](virtual-network-phase1-20261211/stage1ab-evidence.zip)
/ [SHA-256](virtual-network-phase1-20261211/stage1ab-evidence.sha256).

## Following product gates

The internal bridge must permit bridge-local traffic while its attachment's
`nat=false` blocks external forwarding. The plan's proposed Loopback mode also
rejects peer traffic in this Runtime; Windows assembly therefore needs the
existing outbound virtual mode together with the independent no-NAT attachment.
Bridge DNS, cross-environment traffic and host/public egress denial require
separate end-to-end verification.

No Stage 1C/1D completion, application networking, throughput improvement, Windows
Dev installation or Stable update is claimed by this shared-library record.


## Stage 1C shared DNS follow-up

Short member names now resolve within the same live discovery network, alongside
`.trames` / `.env.trames` aliases. Unknown short names retain host DNS fallback
on NAT-enabled attachments. Internal attachments pass their existing NAT policy
into DNS service and refuse external questions (DNS RCODE 5), rather than silently
forwarding them to the host resolver. Local names and gateway DNS remain usable.
There is no second permission store, worker, proxy or timer.

A real two-Fabric internal network verifies both members' short and qualified
names for IPv4 and IPv6 and verifies public questions are refused. All network
unit tests pass: Apple 228, Linux amd64 229, Windows amd64 232. Apple 15 and Windows
14 virtual integration cases also pass; Windows' separate 32-reconnect handle
census passes. Linux's unchanged 15-case virtual integration result is reused.
Strict Clippy passes on all three targets. The earlier distro/platform results
remain applicable because those sources and interfaces did not change.

[DNS raw logs and exact source hashes](virtual-network-phase1-20261211/dns-evidence.zip)
/ [SHA-256](virtual-network-phase1-20261211/dns-evidence.sha256).

## Windows product / real Linux ABI follow-up (2026-12-12)

Installed Dev, production Runtime `5b9b199d`, reusing the existing Alpine and CTS
images (shell boot for this acceptance; both configured for all host cores):

- Bridge IPv4/IPv6 addresses and default route, external DNS and native ICMP pass.
- HTTPS downloaded the pinned Debian artifact, 29,842,182 bytes; SHA-256
  `40748add9f4f6f944f334cbfc286590d6e93f60fb06f6ee7ffa1b894080ad861`.
- Two independent guest/backend processes: short / `.trames` / `.env.trames`
  DNS in both directions returns exact A/AAAA addresses; 8 MiB TCP with every
  byte checked and 64 × 60,000-byte UDP exact round trips pass on NAT and internal
  bridges. Internal public/host TCP and external DNS are refused.
- 256 simultaneously live NAT TCP connections, 65,536 bytes each echoed and fully
  verified; host oracle independently observed peak active = 256, no failures.
  The guest's 3.219165 s includes connection setup and is a functional result,
  not the final steady-state throughput baseline.
- Host publication fails closed without the independent ports grant. With request
  and grant enabled, actual host HTTP (65,536 bytes) and UDP (60,000 bytes) match;
  both listeners can immediately be rebound after the guest stops.
- A held native process handle verifies the owned Dev backend's executable and
  creation time before deliberate termination. The actual NTFS `p2` AF_UNIX
  reparse point remains; restart removes it, retains member ID 2, and resumes
  full TCP/UDP communication with the second running guest.
- Host/none regressions and installed-Dev CLI binary/EOF/backpressure tests pass.
  The static Linux fixture is `tests/fixtures/network-phase1.rs`.

Original environment/config/grant TOML bytes were restored, task network profiles
removed, and all Dev guests stopped. Stable configuration bytes also match the
initial snapshot. Stable program files changed during an independent installation
at `2026-12-11T15:29:12Z`, sourced from `trames-win-stable-stage`, still pinned to
Runtime `aa993e62`; therefore **whole-run Stable hash invariance is not claimed**.
This acceptance only installed Dev and did not revert that independent install.

Windows product source, native zero-warning WinUI build, cold protocol cases,
real guest logs and wizard screenshots are recorded in the paired Windows
repository's `docs/validation/windows-virtual-network-phase1-20261212.md`.
Three-platform golden throughput/RTT baselines remain a separate outstanding gate.

## Golden baselines completed (2026-12-12)

All three physical hosts ran the same release benchmark executable sources:
Apple M6 / 12 logical CPUs, Linux J4105 / 4 logical CPUs, Windows i7-12700K /
20 logical CPUs. No affinity or core limit was applied. Three samples per case,
0.5 s bulk sending, 64 warm-up echoes + 1,000 timed echoes for RTT. There are
135 records per host, **405/405 status `ok`**, and every TCP record drains to the
exact sent byte count. Every received payload byte is checked inside the timed
workload, including TCP and fragmented UDP; these integrity-enabled figures
should only be compared with the same harness revision.

The existing `internal_unix_link` remains two Fabrics in one process and is
labelled accurately. New `cross_process_wire` forks an independent executable
with its own Fabric/namespace, real private Wire socket, and data workers. Native
TCP control only coordinates setup/start/end and never carries benchmark data.
Child teardown retains/drives its Fabric until the parent consumes the final TCP
ACK. Existing burst cases retain their original four paths. The fifth path adds
TCP/UDP RTT, 1/4-flow TCP and 1,400-byte UDP, 64-byte UDP and 60,000-byte UDP bulk.

The additional `gateway_nat` case opens **all 256 TCP flows before timing**,
asserts the shared gateway actually contains 256 native flows, then transfers
and checks all bytes against an independent native receiver process. Its figures
include draining accepted data; they are not connection-establishment timings.
The oracle/benchmark workers belong to the test executable, not the Runtime.

| Host | 256-flow NAT median Gbps | 64 KiB / 50 ms median Mbps | 256 KiB / 50 ms median Mbps | Ratio |
| --- | ---: | ---: | ---: | ---: |
| Mac | 0.508 | 4.867 | 14.987 | 3.08× |
| Linux | 0.079 | 5.487 | 9.796 | 1.79× |
| Windows | 0.207 | 6.035 | 13.974 | 2.32× |

WAN comparison delays real TCP/IP data **and ACK packets** by 25 ms on each
smoltcp ingress leg of the existing Gateway NAT path. Historical 64 KiB and current
256 KiB gateway sockets are created before SYN negotiation; guest buffers remain
256 KiB for both controls. Each case warms 512 KiB, transfers 4 MiB with full
native receiver verification, and waits for the receiver's completion record.
Measured handshakes are 51.1–53.6 ms except one Windows sample at 62.7 ms. The
one-millisecond test driver sleep is unchanged on Windows; no global timer
resolution, firewall or host traffic shaping is changed. Sample variability is
retained in raw data; medians are not theoretical window/RTT limits.

Propagation queues, the historical buffer selector, and the WAN benchmark are
all `cfg(test)`: there is no production timer, thread, profiling hook, or delay
branch. Strict Clippy for owned network code and the benchmark passes on all
three targets. Post-facility unit regressions: Apple 228, Linux 229, Windows 232
passed; the explicitly invoked WAN performance test is normally ignored. The
unmodified integration/distro/platform results above are reused. Timing and
full-byte integrity checks are test-only; no high-frequency collection is added
to production network paths.

Reproduce from the Runtime root:

```sh
python3 scripts/benchmark-ethernet.py 3 0.5 1000 > matrix.csv
cargo test --locked --release -p trames-net phase1_gateway_wan_benchmark -- \
  --ignored --nocapture --test-threads=1
```

Cross-build with `--build-only --target x86_64-unknown-linux-gnu`, copy the printed
executable to matching hardware and pass `3 0.5 1000`. On Windows initialize the
product's `scripts/native-build-env.ps1` first; archive native stderr directly
rather than PowerShell's terminating native-error redirection.

`golden-evidence.zip` contains all raw CSVs, WAN raw logs, per-case median/loss/
RTT JSON, CPU/OS/toolchain metadata, strict-check/regression logs, and source
hashes. Launcher hashes distinguish the added build-only/cross-target options;
benchmark/data-path sources are identical across hosts. SHA-256 is recorded in
`golden-evidence.sha256`. This is a library/loopback baseline, not physical-NIC
or guest-CPU throughput. It supplies the Phase 2 A/B reference; no Phase 2
repository/protocol engine was created.

Additional Windows isolation gate: the same **listening** host TCP and UDP
oracles succeed from NAT, then receive zero packets/connections from the internal
bridge. The new `udp-probe` fixture mode supplies this positive/negative control.
Real WinUI network create/select, port edit, TOML preview, validated save and
network deletion also pass. Exact TOML restoration and stopped Dev state are
verified again afterward; the independent Stable installation exception above
is preserved explicitly.

UDP interpretation: `status=ok` means the measurement completed; it does **not**
mean zero UDP loss. These are unpaced saturation tests against bounded receive
queues. For 60,000-byte UDP, median loss is Mac host 63.98% / shared Fabric 56.10%
/ cross-process Wire 0.037%; Linux 79.06% / 19.26% / 0.307%; Windows 44.22% /
41.05% / 0.088%, respectively. Other flood cases also retain their nonzero loss
(up to 89.61% median for Windows four-flow shared-Fabric 1,400-byte UDP). Native
host loopback loses datagrams too; these figures are offered-load/queue baselines,
not evidence of reliable UDP delivery. All actually received bytes are verified;
TCP equality is exact. The paced real-guest 64-record 60,000-byte round-trip
acceptance completes every record on NAT and internal bridges.
