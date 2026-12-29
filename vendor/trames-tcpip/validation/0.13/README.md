# Multi-interface routing validation

On 2026-12-29 the all-feature workspace runs each passed 283 tests on
Apple silicon macOS and arm64 Linux, including doctests. The default
macOS run passed 170. Each ordinary run skipped 11 longer TCP tests.
All 11 also passed separately on macOS in release mode. The width check
ran the two bottleneck tests on native and WASI targets. The other nine
ran with `TRAMES_TCP_SWEEP=16384`.

```sh
cargo test --workspace --locked
cargo test --workspace --locked --all-features
cargo test --locked -p trames-tcpip-core --features routing --test routing
cargo test --locked -p trames-tcpip-core --all-features --test routing --test autoconf
cargo test --locked -p trames-tcpip-wire --test packets
TRAMES_TCP_SWEEP=16384 cargo test --release --locked --all-features --test streams -- --ignored
```

The 25 [routing tests](../../crates/trames-tcpip-core/tests/routing.rs)
exercise bound and unbound lookups, metrics and ties, mark and prefix
rules, route replacement and expiry, detaching and reusing an index,
overlapping subnets, per-link retries, membership isolation and the
forwarding path. An indexed table of more than 2,048 routes agrees with
a linear reference during link failure, replacement and expiry. Other
tests check IPv6 router advertisement lifetimes across two interfaces,
the selected advertiser's source address, the compiled outbound example
and the wire hop update including IPv4 options.

## Native Linux interoperability

Use Linux, Python 3.12 or newer, iproute2, TUN/TAP and network namespaces.
From the workspace root run the following in a disposable Linux environment.

```sh
cargo build --locked --features routing,ethernet --example routing
sudo unshare -n python3 -I tests/linux-routing.py target/debug/examples/routing
```

The [fixture](../../tests/linux-routing.py) refuses the initial network
namespace and any namespace with a non-loopback interface. It opens TAP
and native sockets on the first network, then creates a second namespace
and opens a second set. With sudo it drops privileges before running
the [Rust example](../../crates/trames-tcpip-core/examples/routing.rs).
Frames cross only through the router. No external network is needed.

| Check | Observed result |
| --- | --- |
| Per-link sockets | Both networks reached the same UDP port. Replies identified the correct ingress, including the repeated `fe80::1` address. |
| Direct and gateway UDP | Linux received the same payload and sender address on each family. The observed TTL or Hop Limit changed from 37 to 36. The off-subnet aliases used the configured next hop. |
| TCP | Each family established a connection in each direction. Each connection delivered 32 KiB each way and both FINs. |
| Fragmentation | Linux reassembled a 1,440-byte IPv4 UDP payload after the router split the datagram for the 1,280-byte egress. |
| Error reporting | Each native UDP error queue received time exceeded, no route and the appropriate size error. Both stacks learned a path MTU of 1,280 bytes. |

## Portability

Formatting, release metadata, Clippy with warnings denied, rustdoc with
warnings denied and Rust 1.88 all-target checks passed. The build matrix
included `routing` alone and paired with `ethernet`, `autoconf` and
`multicast`. Freestanding checks covered AArch64, x86-64, ARMv6-M,
ARMv7E-M, big-endian ARMv7-R, RISC-V 32 and `wasm32v1-none`.
[The width check](../check-width.sh) ran 273 tests on single-threaded
WASI and matched all 28 native and 32-bit bottleneck measurements.

See the [routing guide](../../docs/routing.md) for the supported header
set, queue ownership and forwarding boundaries.
