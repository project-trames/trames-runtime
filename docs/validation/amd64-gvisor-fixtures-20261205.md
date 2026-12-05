# AMD64 gVisor IPC fixtures and remaining-case diagnostics

Continues the [second repair batch](amd64-gvisor-differences-20261205.md).
All execution uses amd64 Linux guests on the dedicated nested-KVM Hyper-V VM.
Production code and static guest fixtures are compiled on the Mac and uploaded;
no remote Runtime/test compilation or host controller changes are required.
The original 14,606-case baseline and original ELF hashes remain intact.

## Implemented changes

The external IPC suites previously failed before exercising their assertions
because TEST_UDS_TREE, TEST_CONNECTOR_TREE and TEST_FIFO_TREE were absent. A
separate static peer fixture now provides stream/seqpacket echo listeners,
non-listening sockets, a datagram sink, supplementary-group ownership checks,
connector clients, and verified one-MiB FIFO streams. Startup uses a ready pipe;
peer failures propagate and teardown terminates the peers. The UDS attach path
uses a distinct bind mount. The helper is built/exported by prepare.py with the
same cross compiler, static-ELF/architecture checks and source/binary hashes.

These are independent native peer processes for the native oracle and
independent **guest** peer processes for KVM. The original assertions now run
against the shared Unix/FIFO implementation. **Host Unix/FIFO passthrough is not
implemented or established by these guest-peer passes.** Plans retain peer_scope
and peer_fixture_sha256 so this boundary cannot be mistaken for host integration.

Ping exhaustion exposed two real implementation issues:

- The virtual packet stack had an unrelated 1,024-endpoint quota. Guest sockets
  allocate state on demand and do not reserve a host BSD descriptor. Their
  namespace ceiling now matches the default guest FD budget (1,048,576); the
  native BSD quota remains unchanged. Existing quota accounting, atomic ordering
  and release by actual socket leases are preserved. The fixture independently
  provides 131,072 test FDs and enables native ping permission only within its
  fresh network namespace.
- Ping identifiers now use 1..65535 independently of TCP/UDP ip_local_port_range.
  An index under the existing binding/fabric transaction finds conflicting
  identifiers and retires original bindings on close. Automatic identifier
  exhaustion returns EAGAIN. Retained network connect now treats only stream
  handshakes as pending; terminal datagram EAGAIN is no longer converted to
  EINPROGRESS. TCP and Unix handoff/timeout paths retain their prior behavior.

The underlying smoltcp socket container also rescanned its occupied prefix for
every new handle. It now remembers the next possible free slot and retracts the
cursor on removal, preserving lowest-hole reuse for owned and borrowed storage.
There is no additional lock, coordinator, runtime ISA dispatch or preallocated
million-entry table. End-to-end timing is recorded separately from this structural
change; removal of this scan alone is not a general performance claim.

Linux's [ping identifier allocator](https://github.com/torvalds/linux/blob/v6.8/net/ipv4/ping.c#L74)
uses the nonzero 16-bit identifier space. The original WrongType test deliberately
polls for 60 seconds; its watchdog allowance is now 90 seconds, retaining that
negative-readiness assertion instead of truncating it at 20 seconds.

## Original ELF hardware acceptance

The original four IPC/ping groups selected 60 cases. With the new fixture,
native Linux passed all 60. The old KVM runner passed 59, with ping still hitting
its endpoint quota. The first repaired runner reached identifier exhaustion
in 244.703 seconds but exposed EINPROGRESS instead of EAGAIN; that intermediate
failure remains archived. The final runner uses Runtime a7b53575 and Linux
2cd0e44, with the release command and SHA-256 in
[its build record](amd64-gvisor-fixtures-20261205/peers-final-build.json).

Final original-ELF acceptance selected 90 cases across bind_external,
connect_external, pipe_external, ping_socket, socket, socket_capability,
socket_stream_nonblock_local and socket_blocking_ip: **90 passed, zero skips,
failures or timeouts**. Ping exhaustion passed in 247.650 seconds. The cursor
change did not demonstrate an end-to-end speedup against the 244.703-second
intermediate failure; no speedup is claimed. The final service used six guest
CPUs/3 GiB, an 11 GiB service memory cap, no swap, 600% CPU quota, 2,048 tasks
and a 1,048,576 host fd limit. Its journal records a 1.3 GiB memory peak and no
service swap; observed VM memory PSI remained zero.

The six cases hidden by release-version guards were executed without changing
the guest's 6.0.0-trames string. Upstream's existing TEST_ON_GVISOR userspace-kernel
mode bypasses the guards for these ACL/identity/netfilter tests. Exact selection
included nine cases (six from the original native-passing comparison plus three
related HeaderOnly ACL cases already passing in default mode), all passing. This explicit mode is recorded separately
from the default-mode baseline. No original assertion or ELF was edited.
WrongType also passed on native Linux and KVM with the original 60-second poll.

## Supplemental upstream-test corrections

Four separately hashed diagnostic variants preserve the original source and
ELFs. The tool saves every patch, original/variant hash and compiler/link command.
They are **never replacements for original baseline results**.

| Diagnostic correction | Purpose |
| --- | --- |
| exec_binary: use 1UL/0UL in variadic process_vm_readv | Preserve the syscall's full-width flags contract while removing unspecified upper bits from the test call. |
| packet_mmap MmapCopy: enable PACKET_COPY_THRESH | The original expects a conventional recvfrom copy after truncated ring capture without enabling this facility. |
| TUNNoPacketInfo: bring the interface up and select IPv4 traffic | Address assignment alone leaves the link down; native interface startup can also emit IPv6 control packets. The IPv4 ICMP payload/length checks remain. |
| fault InRange: run the original handler checks in a child | Original exit(0) bypasses GTest case completion/XML. Child assertion failures produce a failing exit; the parent emits complete XML. |

The complete corrected exec_binary group passed identically on native and KVM:
45 passed, four skipped. Corrected packet mmap and fault cases passed on both.
The first TUN variant exposed a native 48-byte IPv6 control frame; after selecting
IPv4 traffic, its case passed on both. Raw failed/intermediate variants are kept.
The combined supplemental selection covers 52 unique identities across exact
recorded binaries/revisions: 48 passing, four skipped on each platform. It does
not establish passing results for the different original ELFs.

The original TUN exclusivity and oversized-write assertions also fail on native
Linux. Runtime already omits the creation-only IFF_TUN_EXCL bit from TUNGETIFF,
returns EBUSY on exclusive attachment to an existing interface and accepts the
4,206-byte TAP ingress. This batch retains those Linux behaviors; see
[Linux TUN implementation](https://github.com/torvalds/linux/blob/v6.8/drivers/net/tun.c)
and the earlier [paired TUN investigation](gvisor-tun-move-20261122.md).

## Validation and remaining boundaries

- Network library: 221 passed, including quota concurrency, original ICMP binding
  retirement/range wrapping, and owned/borrowed socket handle reuse.
- AMD64 retained socket regression: 29 passed, covering TCP and Unix waits,
  handoff, descriptor reuse and timeout results.
- gVisor build/harness tools: 38 passed. CMake built a verified static amd64 peer.
- Apple AArch64 Session and Linux AArch64 Linux-layer checks passed for final
  production code. The production GNU amd64 release build linked successfully.
- Every accepted case retains its exact identity, full XML and consistent exit
  status; console output alone never establishes a pass.

The [cumulative comparison](amd64-gvisor-fixtures-20261205/comparison.json)
retains the original full baseline plus focused reruns at explicit revisions,
profiles, budgets and test modes. It is not a new full run of one final binary.
Default-mode original-ELF records now contain 14,069 passes, 526 skips, four
failures, two timeouts, one invalid result and four ABI-inapplicable cases.
Applying the separately recorded compatibility-mode assertions gives 14,075
passes and 520 skips, with the other counts unchanged. The former default-mode
checkpoint had 14,044 passes, 28 failures, three timeouts and one invalid result:
23 IPC fixture failures, the ping failure and the truncated negative-readiness
test account for 25 new default-mode passes.

On the unchanged **13,764 originally native-passing identities**, default-mode
verified passes remain 13,745; with the six explicit compatibility-mode checks,
13,751 have passing evidence (99.9056%). One test-call-width failure, eight
unsupported/unexercised skips and four ABI no-ops remain in that oracle. The
additional IPC/ping/negative-poll passes are outside that original oracle and
are not silently folded into its denominator.

| Remaining original-ELF nonpass | Count | Diagnosis/evidence |
| --- | ---: | --- |
| exec_binary process_vm flags | 1 failure | Explicit-width supplemental full group passes; Runtime retains valid full-width EINVAL rejection. |
| TUN exclusive flags/error and oversized ingress | 2 failures | Native Linux has the same results; preserve Linux semantics. |
| cgroup v1/v2 controller transfer | 1 failure | Explicit unsupported feature described below; native also returns EBUSY. |
| packet ring conventional receive and TUN down-link | 2 timeouts | Supplemental prerequisite-corrected cases pass on both platforms. |
| fault handler exits before GTest completion | 1 invalid result | Supplemental child/parent result production passes on both platforms. |

[Independent XML/tool-hash audit](amd64-gvisor-fixtures-20261205/xml-audit.json)
found zero case/status/exit mismatches in all 13 completed runs. The rejected
native startup used the wrong rootfs permissions, produced no accepted case
results and remains in the archive; rerunning with rootfs-native corrected it.
The raw archive includes original XML, stdout/stderr, intermediate failures and
exact driver source snapshots; its digest is in
[archive.json](amd64-gvisor-fixtures-20261205/archive.json). The
[audit script](amd64-gvisor-fixtures-20261205/audit.py) reconstructs default and
compatibility views and rejects changed original ELF hashes, duplicate/missing
identities, inconsistent XML/exit status, changed fixture hashes and unknown
KVM runners. Supplemental variant results never replace original ELF rows.

The original cgroup transfer assertion remains an explicit feature gap: Runtime
has a v2 controller model and returns EBUSY for v1 requests owned by v2. Supporting
v1/v2 transfer requires v1 hierarchy membership, resource enforcement and mount
lifetimes; changing that return code alone would advertise unsupported semantics.
The native VM also returns EBUSY because the controller belongs to its live v2
hierarchy. No host controller ownership was changed for these tests.

Among the other original native-passing skips, AC alignment-check exposure,
PRIVATE_EXPEDITED_RSEQ, a VVAR mapping and five legacy vsyscall assertions remain
unsupported/unexercised. Four 32-bit cases remain outside the LP64 guest ABI.
These bounds, host socket passthrough and cgroup v1 transfer remain visible;
this is not a claim of full Linux or full upstream gVisor compatibility.
