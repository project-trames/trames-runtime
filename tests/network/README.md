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
packet and checksum matchers are unchanged. Both platforms use the same tool
and scripts. `--mode upstream` retains the original vnet/offload request and
currently fails Runtime setup; that is an unsupported-feature result, not a
protocol pass. There is no `--non_fatal` matching.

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

## Results

Each result includes the exact command, exit code, script/tool/runner hashes,
stdout/stderr, observed/injected raw-IP hex and PCAP (link type 101). Successful
cases require real packet evidence. A negative control expects UDP length 5
after sending 4, requires the observed four-byte packet and a packet-matcher
failure, and is counted separately. Setup errors or the outer watchdog cannot
satisfy it. The runner exits nonzero on any unexpected outcome.

The initial scripts cover IPv4/IPv6 UDP send/receive, zero-length datagrams and
peek/consume, TCP active/passive setup, payload receive, orderly close, refused
connect and established reset. Timing tolerance is 50 ms; TCP option layout,
advertised window and exact performance are not asserted. This is a foundation,
not the entire upstream packetdrill suite or complete Linux network conformance.

Next packet suites should cover loss/retransmission, reordering, malformed
headers/checksums, ICMP errors/PMTU, fragmentation and IPv6 extension headers.
Topology tests must separately cover veth/bridge/VLAN, routes/NAT, multicast
and ARP/NDP; sustained traffic and teardown tests need their own stress budget.
