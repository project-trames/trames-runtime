# DNS and service discovery validation

On 2026-12-29 the all-feature workspace runs on Apple silicon macOS and
arm64 Linux each passed 255 tests, including doctests. The default macOS
run passed 169. Each left the 11 optional long-running transport tests
ignored. The DNS additions comprise 5 codec tests, 11 resolver and
connection tests, 11 multicast DNS tests, a DHCPv6 integration test and
3 compiled documentation examples.

```sh
cargo test --workspace --locked
cargo test --workspace --all-features --locked
cargo test -p trames-tcpip-wire --locked --test dns
cargo test -p trames-tcpip-core --locked --features dns --test dns
cargo test -p trames-tcpip-core --locked --features mdns --test mdns
cargo test -p trames-tcpip-core --locked --features dns,autoconf --test autoconf
```

The deterministic clock tests cover retry order, ID collisions, cancellation,
blocked sends, alias loops, cache and negative lifetimes, search order, a
link reset during a TCP race, connection slot limits, the third address
after two silent peers, and a DHCPv6 resolver lease expiring. Two Rust
interfaces exercise TCP fallback with a split prefix, the transfer of an
established socket and UDP multicast on IPv4-only, IPv6-only and dual
listeners. The mDNS tests cover probing, conflict deferral, QU and legacy
answers, known-answer suppression, split announcements, refresh, cache
flushes, negative NSEC records and goodbye rescue.

## Linux interoperability

Use a disposable Linux environment with Python 3, iproute2, TUN/TAP and
network namespace support. Run from the workspace root.

```sh
cargo build --locked --example dns --features ethernet,mdns
sudo unshare -n python3 -I tests/linux-dns.py target/debug/examples/dns
```

The [fixture](../../tests/linux-dns.py) refuses the initial namespace and
checks for a fresh namespace before configuring a single TAP. It drops
sudo privileges before starting the [Rust peer](../../crates/trames-tcpip-core/examples/dns.rs).
Linux uses native TCP and UDP sockets and independent Python encoders and
decoders. The run needs no external network or DNS daemon.

| Scenario | Observed result |
| --- | --- |
| Recursive-server fixture | Alias and NXDOMAIN cache hits sent no repeat question. PTR resolved. An unanswered IPv6 request retried on IPv4. |
| UDP TC | TCP returned 80 TXT strings of 250 bytes each with separate writes for the two length octets. |
| Happy Eyeballs | Both native echo listeners received the expected data. One connection used IPv6. An unresolved IPv6 neighbor caused the other to use IPv4. |
| Service discovery | Linux received three probes per unique name and two announcements per family, verified TTL or hop limit 255 and received unicast answers. Rust assembled a service from five records split between IPv4 and IPv6. |
| Shutdown | Both families delivered goodbye records. Rust expired the Linux service after the grace period. |

## Portability

The local run passed format, release metadata, default and all-feature
Clippy with warnings denied, rustdoc with warnings denied and Rust 1.88
all-target checks. Separate feature checks covered `dns`, `dns,autoconf`
and `mdns`. Freestanding checks covered AArch64, x86-64, ARMv6-M,
ARMv7E-M, big-endian ARMv7-R, RISC-V 32 and `wasm32v1-none`.
[The width check](../check-width.sh) ran the single-threaded WASI suite
and matched all 28 native and 32-bit bottleneck measurements.

See [the guide](../../docs/dns.md) for the API boundaries and configuration limits.
