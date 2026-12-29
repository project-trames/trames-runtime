# Bounded UDP offload in 0.16

The portable tests operate on IP datagrams. Trames Runtime separately
negotiates the private Ethernet format, selects queue owners, checks routes
and runs application workloads in a Guest. None of those platform dependencies
are linked into the two published crates.

## Reproduce

Run these commands at the workspace root.

```sh
cargo test --locked -p trames-tcpip-core --test datagrams offload::
cargo test --locked --workspace --all-features
cargo run --release --locked -p trames-tcpip-core --example udp_queues -- 4 2048
```

## What the checks cover

- [Incremental aggregation](../../crates/trames-tcpip-core/tests/datagrams/offload.rs)
  joins ordinary IPv4 and IPv6 packets only if their wire headers can be
  recreated. The tests check an IPv4 identification wrap, a different
  flow label, an invalid checksum, a short tail, a byte limit and the
  128-datagram limit with one-byte payloads.
- [Borrowed segments](../../crates/trames-tcpip-core/src/device/udp.rs)
  validate the complete IP record and both lengths before exposing slices.
  Forward, reverse and partial iteration reproduce the original packets
  and their IP byte count. A receiver can use individual payload slices
  without allocating a list of IP packets.
- The existing queue tests exercise retry after withdrawal of a device
  grant, mixed marks and interfaces, packet filters, raw sockets, GRO opt-in,
  short device writes and bidirectional flow steering. The queue example
  checks every payload on three in-memory paths. It measures neither native
  UDP relay performance nor Guest system call cost.

## Integration boundary

A device must preserve the segment size separately, including for an
aggregate shorter than the link MTU. Compare link metadata, policy and
next hop before joining packets. Keep control traffic and fragments on
their required paths. Count logical packets when applying a packet budget
and charge the IP and UDP headers of every datagram. A failed append leaves
the previous run intact. Submit it before processing the failed packet.
If a grant is withdrawn, iterate the original packets in order.

The [Runtime validation](https://github.com/project-trames/trames-runtime/blob/main/docs/validation/trames-tcpip-udp-20261230.md)
covers the Guest link, native echo, mixed traffic and HTTP/3.
