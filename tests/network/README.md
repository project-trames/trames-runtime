# Network coverage and packet conformance

`capabilities.json` records source-backed scope, including known unsupported
features. `inventory.py` reconstructs saved gVisor results and checks each skip
against its reviewed source hash/line/condition in `skip-policy.json`:

```sh
python3 tests/network/inventory.py \
  --gvisor-workspace ../gvisor-amd64 \
  --amd64-header ../alsa-sysroot/usr/include/x86_64-linux-gnu/asm/unistd_64.h \
  --out ../network-inventory
python3 tests/network/test_harness.py
```

Entrypoint presence, unsupported protocols, skipped assertions and packet
behavior are separate evidence. The inventory is an overlay of saved runs,
not a fresh full-suite run. A changed upstream skip requires review; it does
not silently become a pass or an implementation gap.

## Dual-stack multicast listeners

Use a Linux host with KVM, a matching `trames-run`, an unpacked Alpine
root filesystem and static C libraries. The two native fixtures use fresh
network namespaces. One sets up a dummy interface for local socket behavior.
The other creates a private bridge with three veth peers. The OCI tests use
`--network virtual` and run the same binary without Linux capabilities.

```sh
work=$(mktemp -d)
testdir=tests/network/multicast
cc -Wall -Wextra -Werror -O2 -static -fno-strict-aliasing \
  "$testdir/listeners.c" -o "$work/listeners"
sudo unshare -n sh "$testdir/links.sh" "$work/listeners" linux > "$work/native.tsv"
sudo unshare -n python3 -I "$testdir/segment-linux.py" "$work/listeners"
python3 -I "$testdir/compare.py" --binary "$TRAMES_RUN" --rootfs "$ALPINE" \
  --probe "$work/listeners" --reference "$work/native.tsv"
cargo test --locked -p trames-net --all-features --lib multicast_tests
```

The local program checks 24 combinations of membership state and operation,
whole-filter replacement, source order and truncation, shared-port delivery,
loopback and leave. Two senders then target six sockets on a third node.
The receiver checks eight one-hop deliveries, sender addresses, source
exclusion, duplicates and the received hop limit. It separately counts
zero-hop packets with the sender unjoined and joined, each with loopback
off and on. Trames requires all four counts to be zero for each address
family. See the [observations](../../docs/validation/trames-tcpip-multicast-20261229.md).

On arm64 macOS copy the arm64 Linux executable and `native.tsv` from the
same run. Use the signed Mac runner with the two-CPU 1024 MiB Session image
and an Alpine archive. This runs the 31 local checks on a private bridge in
each backend. The three-node tests use the Linux OCI frontend.

```sh
python3 -I tests/network/multicast/compare.py --mac \
  --binary "$MAC_RUN" --rootfs "$ALPINE_ARCHIVE" \
  --probe "$work/listeners" --reference "$work/native.tsv"
```

## IPv6 source selection in Hosted and Guest

On Linux with KVM, provide a matching `trames-run` binary and an unpacked
Alpine root filesystem with BusyBox `ip` and `sh`. The same static program
connects UDP sockets and reads `getsockname` on native Linux and both backends.
No datagrams are sent. The native reference uses iproute2 in a disposable
network namespace. In each temporary OCI bundle the test configures only
the virtual network. The guest process needs `CAP_NET_ADMIN` for two dummy
devices, address changes and routes.

```sh
work=$(mktemp -d)
testdir=tests/network/ipv6-source
cc -Wall -Wextra -Werror -O2 -static "$testdir/select.c" -o "$work/select"
sudo unshare -n sh "$testdir/links.sh" "$work/select" linux > "$work/native.tsv"
python3 -I "$testdir/compare.py" --binary "$TRAMES_RUN" --rootfs "$ALPINE" \
  --probe "$work/select" --reference "$work/native.tsv"
```

The ten checks exercise global, unique-local and link-local scope, prefix
matching, device binding, removing the selected address, and taking down
the preferred link. The comparison fails on missing or differing rows.

## Build on the development machine

Clone the official repository/revision in `packetdrill-source.json`. Use a
matching GNU Linux sysroot with static libc, pthread and libm, clang and a GNU
ELF linker. On macOS, bison and flex are also needed. For example:

```sh
python3 tests/network/build-packetdrill.py \
  --source ../packetdrill-source --target amd64 \
  --sysroot ../alsa-sysroot --linker ../alsa-ld \
  --out ../packetdrill-build-new
```

The builder checks the revision, tracked cleanliness, static ELF and target
ISA. It saves the exact compiler/build commands, adapter patch and hashes.
Upload the built directory and these test scripts; no remote build is needed.

The explicit `PD_SOFTWARE_TUN=1` adapter uses ordinary TUN IP packets without
virtio headers or offloads. It rejects GSO injection. Packetdrill's syscall,
packet and checksum matchers are unchanged. All four platforms use the same tool
and scripts. `--mode upstream` retains the original vnet/offload request and
currently fails Runtime setup; that is an unsupported-feature result, not a
protocol pass. There is no `--non_fatal` matching.

The ICMP scenarios opt into `PD_QUOTE_LAST=1`. Upstream generates a synthetic
quotation with zero IPv4 checksum and UDP length, without the original DF bit.
For these cases, the software TUN adapter checks the requested address pair,
protocol, IP length, ports and TCP sequence against the last observed datagram.
It copies the exact fixed IP header and first eight transport bytes into the
ICMP error before recomputing the outer checksums. An unsupported header or
mismatch aborts the case. The driver also verifies the quote against the saved
wire record. This option is for responses to the most recent datagram only.
See [RFC 792](https://www.rfc-editor.org/rfc/rfc792) and
[RFC 4443](https://www.rfc-editor.org/rfc/rfc4443) for ICMP quotation rules.

## Execute on matching Linux hardware

The native fixture runs in fresh user, network, mount, PID, IPC and UTS
namespaces using the gVisor sandbox and pivot_root. The default command
maps inner root to host uid 1000000 and needs newuidmap and newgidmap.
Prepare a **disposable** minimal rootfs readable by that mapped uid, with
`/native-init`, busybox, iproute2, libc and the existing fixture prerequisites.
The KVM rootfs needs `/usr/bin/unshare`, `/usr/bin/env`, shell, iproute2 and
`/dev/net/tun`. The native process needs privileges to create its namespace
mapping and bind device nodes, plus a 64 MiB memlock limit. Run inside the
dedicated test VM under a bounded systemd service, for example with
`MemoryMax=6G`, `MemorySwapMax=0`, `CPUQuota=400%`, `TasksMax=1024`,
`LimitNOFILE=1048576`, `LimitMEMLOCK=64M`, `LimitRTPRIO=0` and
`RuntimeMaxSec=1800`. No host NIC, route or firewall setup is required.

```sh
python3 runtime/tests/network/run-packetdrill.py native \
  --build ./build --rootfs ./rootfs-native --out ./native
python3 runtime/tests/network/run-packetdrill.py kvm \
  --build ./build --rootfs ./rootfs --runner ./trames --out ./kvm
```

Use a new output directory for each run. KVM creates a disposable store/rootfs
per case and runs in a fresh guest network namespace, selecting Runtime's
virtual packet stack. Host and guest must have matching ISAs.

## Execute on an Apple Silicon Mac

The desktop modes take an Alpine rootfs **archive** and the matching Mac
CLI. The Guest also needs the product kernel template and signed monitor
beside the runner. Both modes use the same ARM64 packetdrill build, packet
matcher and evidence checks as native Linux.

```sh
for mode in mac-hosted mac-guest; do
  python3 tests/network/run-packetdrill.py "$mode" --build "$BUILD" \
    --rootfs "$ALPINE_ARCHIVE" --runner "$MAC_RUN" --cpus 2 --memory-mib 1024 \
    --out "$OUT/$mode" || exit 1
done
```

The driver imports a private environment under a temporary `TRAMES_HOME`.
Hosted uses an internal bridge. Guest requires the host networking configuration
and `--outbound` grant because the script addresses are outside loopback.
Each case runs after `unshare -n` and checks for a loopback interface and
the absence of eth0 before invoking packetdrill. TUN and routes belong to
that temporary namespace. The CLI exports the resulting packet log from
the stopped environment. Use a trusted rootfs archive and test build.

## Extended scenarios

Add `--extended` to any of the four commands to run the smoke suite plus 300
generated cases. Use repeatable `--case` arguments for an exact subset, for
example `--case tcp-active-pmtu-resegment-ipv6 --case control-udp-length-ipv4`.
Unknown names fail before launch. Each invocation saves the materialized
scripts in `scripts/`, their hashes and the generator hash in `plan.json`.
Use a fresh output directory for each invocation. Temporary KVM rootfs copies
are removed after each case, including failures, once the evidence is exported.

- 68 dual-stack UDP cases exercise datagram boundaries, checksum lengths,
  peeking, truncation, zero-length writes, `MSG_MORE`, `UDP_CORK`, connected
  writes and consuming port errors through either receive or `SO_ERROR`.
- 232 TCP cases exercise both active and passive opens on both families.
  They cover reads, reordering, duplicates, half-closes, SYN and SYN-ACK
  retries, Nagle, corking, opening a zero window before and after a probe,
  exact SACK blocks, ICMP-driven resegmentation and four peer MSS values.
- For the long-tail sizes the program writes two full segments, then the
  tail before any ACK. A single longer write can place PSH on different
  segments depending on the sender's GSO policy. That separate behavior
  is not asserted by the two-write cases.

## Results

Each result includes the exact command, exit code, script/tool/runner hashes,
stdout/stderr, observed/injected raw-IP hex and PCAP (link type 101). Successful
cases require real packet evidence. A negative control expects UDP length 5
after sending 4, requires the observed four-byte packet and a packet-matcher
failure, and is counted separately. Setup errors or the outer watchdog cannot
satisfy it. The runner exits nonzero on any unexpected outcome.

The initial scripts cover IPv4/IPv6 UDP send/receive, zero-length datagrams and
peek/consume, TCP active/passive setup, payload receive, orderly close, refused
connect and established reset. Default timing tolerance is 50 ms. The scripts
check only the explicit options and windows in each scenario. Exact throughput,
general Linux protocol conformance and the complete upstream suite are outside
this matrix. Count the negative control separately from the 314 positive cases.

Additional coverage is needed for fragmented traffic and IPv6 extension
headers in the syscall fixture. Test topology (veth, bridge, VLAN, routes, NAT,
multicast, ARP and NDP), offloads and sustained traffic independently.

After the runs, compare matching complete matrices with the same executable.
Pass the four existing output directories and a new destination below.
Omit `--extended` when comparing the smoke suite.

```sh
python3 -I tests/network/compare-packetdrill.py --extended \
  --native "$OUT/native" --kvm "$OUT/kvm" \
  --mac-hosted "$OUT/mac-hosted" --mac-guest "$OUT/mac-guest" \
  --out "$OUT/comparison"
```

The comparison checks script bytes and hashes, the 50 ms tolerance, exit
status, stderr, per-case log index and IP family. Each case must have the same
sequence of injected and observed packets as the native Linux run, including
any cleanup packets. It reconstructs each PCAP from its own hex log and
checks it byte for byte. The report records the SHA-256
of the concatenated raw PCAP digests in manifest order. The captures contain
live addresses, ISNs and times, so different runs need not have equal digests.
