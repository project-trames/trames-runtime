# 0.11 multicast host validation

The local run on 2026-12-29 used macOS and an arm64 Linux 7.0 guest.
Both all-feature workspace runs passed 224 tests with 11 opt-in tests
ignored. The macOS default run passed 163 with the same 11 ignored.
The new coverage comprises 18 core tests with all features and 3 wire tests.
The Rust 1.88 all-target check, Clippy with warnings denied, rustdoc,
freestanding checks and the repository's WASI width check passed.

```sh
cargo test --workspace --locked
cargo test --workspace --all-features --locked
cargo test -p trames-tcpip-core --locked --features multicast --test multicast
cargo test -p trames-tcpip-wire --locked --test multicast
```

The deterministic tests cover old-querier timers, duplicate suppression,
query source unions, retransmission, loss of a report, a partially sent
source list, MTU limits and blocked writes. UDP checks include queue
exhaustion, truncation, shared ownership, device and peer binding, GRO,
reassembly, loopback, address changes and link restart during DAD.

## Linux Ethernet peer

Run in a fresh network namespace with Linux TUN/TAP support. The harness
configures only the private TAP, drops sudo privileges before starting
the peer and uses normal Linux UDP multicast sockets. No service discovery
daemon or external network is needed.

```sh
cargo build --locked --features ethernet,multicast --example multicast --example ip_echo
sudo unshare -n python3 -I tests/linux-multicast.py target/debug/examples/multicast
sudo unshare -n python3 -I tests/linux-interop.py target/debug/examples/ip_echo --tap
```

Three separate multicast runs each produced the following results.

| Check | Observed |
| --- | --- |
| Drop first membership report per group | All six recovered on retransmission |
| Linux-originated reports | Both IP families decoded by the Rust peer |
| Fixture general queries | IGMPv3 and MLDv2 current states including SSM source lists |
| Two Linux sources, two ASM listeners, one SSM listener per family | 14 expected UDP replies, zero duplicates, destination, index and hops checked |
| IPv4 and IPv6 mDNS and SSDP groups | Port 5353 and 1900 transport, including fragmented SSDP-port payloads |
| Last listener leaves, then rejoins | TO_IN for ASM and BLOCK for SSM, followed by new joins |
| Older fixture queries | IGMPv2, IGMPv1 and MLDv1 reports |
| Existing TAP interoperability | Active and passive TCP, half-close, resets, UDP, ICMP, ARP and NDP passed |

The fixture supplies queries and examines emitted frame headers and
checksums. The Linux kernel supplies native socket joins, UDP traffic and
its own reports. This setup does not measure multicast routing, hardware
snooping, application protocol parsing or cross-subnet propagation.
