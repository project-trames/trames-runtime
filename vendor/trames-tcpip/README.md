# trames-tcpip

A caller-driven Rust TCP/IP stack for virtual networks and freestanding kernels.
Both crates use `no_std` and `alloc`, forbid unsafe code, and have no external
dependencies. An application supplies packets and time. The library opens no
host sockets and starts no threads.

- `trames-tcpip-wire` provides borrowed Ethernet, IPv4, IPv6, ICMP, UDP and TCP
  packet views, emitters, checksums and reusable packet storage. The caller
  chooses checksum policy. Truncated ICMP quotations have a separate parser.
- `trames-tcpip-core` provides IP interfaces, TCP streams, UDP datagrams, ICMP
  and raw sockets. The interface keeps ordered indexes for bindings, active
  tuples and deadlines. Application changes mark only the borrowed sockets
  for reconciliation.

## Driving an interface

1. Implement `Device` for a layer-three link. Transfer a complete IP packet
   with its ingress interface and mark. Return the original buffer if a
   transmit must wait. The interface retains it across retries.
2. Construct `Interface` with monotonic time and a fresh `Config::random_seed`
   per interface. The default seed is for reproducible tests. Configure local
   addresses and optionally a separate nanosecond receive clock. Give each
   endpoint its own buffer budget and register it with a `SocketSet`.
3. Call `poll` on packet arrival, application IO or a deadline. Use `poll_at`
   to arm the next timer. An idle interface has no periodic timer. If
   `Progress::blocked` is set, wait for device writability before retrying
   the pending transmission. Schedule another turn if the batch is exhausted.
4. Drain subscribed readiness events. Keep the complete `SocketHandle`.
   A storage slot can be reused with a different generation. Use
   `SocketSet::contains` to discard a late event after removal.

TCP handles active and passive opens, half-close, resets, timeouts, receive
reordering, window scaling, timestamps, SACK, retransmission and Reno or CUBIC
congestion control. A fresh SYN can reuse a TIME_WAIT tuple after listener
or forwarder admission. A stale SYN or filtered handshake preserves the old
timer. Receive credit already granted survives buffer shrink.
Datagrams have independent byte and record budgets. Linux socket adapters
can opt into `set_allow_oversized_receive(true)` to admit one complete UDP
datagram or raw IP packet to an otherwise empty queue. Its full size counts
against the budget, including while a reader peeks.
The IP layer fragments transmissions and bounds retained reassembly data.
A software router can opt into `Device::fragments_at_egress` to apply its
actual link MTU after routing.

## Private TCP links

Ordinary IP devices, including TUN, use the link MTU by default. There are
two opt-in paths for a link owner that controls both endpoints.

* `iface::VirtualTcp` drives an established, accepted socket pair directly.
  Keep one context per half and exclusive access to both original sockets.
  Check `eligible`, alternate `transmit` calls with a bounded work budget,
  drain readiness and arm the next `deadline`. A typed transfer borrows the
  retransmission queue and needs no serialized IP packet or checksum. The
  caller must rule out traffic in flight, filters, observers, loss, route
  changes and third-party receivers. Recheck on each turn. Before resuming
  ordinary polling, `flush` each context to its owning interface and restore
  the same sockets, including pending bytes and their original handles.
* `Device::tcp_gso_max_size` advertises the maximum **complete IP length**
  for a negotiated route. `PacketMeta::tcp_segment_size` carries the logical
  TCP payload limit, in bytes. A nonzero value requires the device to retain
  the tag on retries and use `device::segment_tcp` before delivery to a wire
  or packet observer. The aggregate and each generated segment carry complete
  checksums. Incoming bytes always undergo checksum validation.

Both paths keep the negotiated MSS, congestion and receive windows, normal
control packets and retransmission logic. Only new data can be coalesced, to
at most 64 logical segments and 65,535 IP bytes. Never infer eligibility from
length alone. See the [stream tests](crates/trames-tcpip-core/tests/streams.rs)
for handoff, backpressure, checksums and IPv4/IPv6 examples.

## Flow admission and TUN

`poll_with_forwarder` offers an unmatched unicast TCP SYN or UDP datagram to
a `Forwarder`. Specific bindings and full listener groups take precedence.
`Decision::Accept` supplies a fresh endpoint. The application gets the original
source, destination, ingress metadata and a handle. TCP begins in SYN-RECEIVED.
UDP queues the first datagram and restricts subsequent delivery to that peer.
`Reject` uses closed-port behavior and `Drop` sends no reply.

Use `set_any_ip(true)` only when the caller owns nonlocal destination policy.
Keep callbacks nonblocking and enforce application limits on pending flows.
A borrowed storage slice bounds the number of endpoints. The caller owns
routing, host socket policy, descriptor lifetimes and scheduling. The
[echo fixture](crates/trames-tcpip-core/examples/ip_echo.rs) demonstrates
the interface with a bounded table and a Unix datagram link.

## Validation

```sh
cargo test --locked --workspace
cargo clippy --locked --workspace --all-targets -- -D warnings
```

The optional Linux interop fixture needs Python 3.9+, iproute2, a TUN device
and a fresh network namespace. Run from the upstream checkout on a host that
allows unprivileged user namespaces.

```sh
cargo build --locked --release --example ip_echo
unshare -Urn python3 -I tests/linux-interop.py target/release/examples/ip_echo
unshare -Urn python3 -I tests/linux-interop.py target/release/examples/ip_echo --loss --concurrent
```

Linux and the library each initiate TCP connections. The fixture checks
half-closes, data integrity, UDP fragmentation, port errors and recovery
after two consecutive lost segments per IP family. With `--concurrent`, eight
waves of 24 simultaneous TCP clients reuse the same 32-slot table. Each
connection checks a distinct payload and waits for EOF. The adapter is a
test fixture. TUN provisioning and a general-purpose proxy remain application
work.

## Scope

The first consumer is Trames Runtime. Ethernet switching, neighbor discovery,
routing, firewall policy and the Linux ABI live in the embedding system.
Standalone IPv6 reassembly currently supports fragment headers immediately
after the base IPv6 header. The release is early and has no claim of full
Linux or gVisor protocol parity.

Dual licensed under Apache-2.0 or MIT.
