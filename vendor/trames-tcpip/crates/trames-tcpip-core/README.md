# trames-tcpip-core

[![Crates.io](https://img.shields.io/crates/v/trames-tcpip-core?style=flat-square&color=f06b45)](https://crates.io/crates/trames-tcpip-core)
[![docs.rs](https://img.shields.io/docsrs/trames-tcpip-core?style=flat-square&color=4c9aff)](https://docs.rs/trames-tcpip-core)
[![Rust 1.88+ no_std](https://img.shields.io/badge/Rust-1.88%2B%20%7C%20no__std-b65437?style=flat-square&logo=rust&logoColor=white)](https://github.com/project-trames/trames-tcpip)
[![unsafe forbidden](https://img.shields.io/badge/unsafe-forbidden-2e7d32?style=flat-square)](https://github.com/project-trames/trames-tcpip/blob/main/crates/trames-tcpip-core/src/lib.rs)
[![License: Apache-2.0 OR MIT](https://img.shields.io/badge/license-Apache--2.0%20OR%20MIT-7c5269?style=flat-square)](https://github.com/project-trames/trames-tcpip/blob/main/LICENSE-MIT)

**A caller-driven, zero-dependency `#![no_std]` TCP/IP stack in pure safe Rust for virtual networks, TUN gateways, and freestanding kernels.**

`trames-tcpip-core` provides IPv4/IPv6 interfaces and TCP, UDP, ICMP, and raw IP sockets with `#![no_std]` + `alloc`, `#![forbid(unsafe_code)]`, and zero external dependencies. The caller supplies packets and monotonic time; the crate opens no host sockets and spawns no threads.

Use `socket::Shared::new` for portable receive filters and error observers.
On targets with pointer-width atomics this is `alloc::sync::Arc`. On targets
such as `thumbv6m-none-eabi` it is `alloc::rc::Rc`. Keep those sockets and
callbacks in one execution context, including when using interrupts. Both
configurations require an allocator supplied by the embedding program.

## TCP sequence keys and resource limits

For live networks use `Interface::new_with_isn_key(config, now, key)` with
16 fresh bytes from a cryptographic random source, independent of
`Config::random_seed`. This enables IPv4 and IPv6 SYN cookies when passive
handshakes fill the listener. `Interface::new` keeps deterministic sequence
selection and oldest half-open recycling without cookies. See the
[embedding guide](https://github.com/project-trames/trames-tcpip/blob/main/docs/transport-protection.md)
for passive handshakes, reassembly limits and automatic reply rates.
`Interface::protection_stats()` returns pressure and suppression counters.

## TCP Fast Open

Use `Socket::connect_fast_open` for replay-safe requests. Reusing the
interface lets later connections use a cached cookie. Servers opt in with
`Socket::set_fast_open_listener`. Share a `FastOpenListener` across slots
to bound early opens and optionally answer in the SYN-ACK. Normal accept
readiness still waits for the final ACK. See the [usage and fallback
guide](https://github.com/project-trames/trames-tcpip/blob/main/docs/fast-open.md).

## Stream buffer ownership

`peek_slices` and `recv_with` let an application read directly from both
parts of a wrapped receive ring. Use `recv_owned` to take a complete
allocation when possible, or `send_owned` to queue a vector with an
all-or-nothing result. On backpressure the caller gets the vector back.
Use `trim_buffers` on individual streams or `SocketSet::trim_idle_tcp_buffers`
for an explicit pass over empty queues. Configured limits stay in effect.
See the [connection scale example and results](https://github.com/project-trames/trames-tcpip/blob/main/validation/0.19/README.md).

## Connection lifecycle

`SocketSet::try_add` gives the original socket back when the table or
its configured socket limit is full. Use `try_remove` for late events and keep each handle with its issuing
set. A loan to `TcpQueue` keeps the slot reserved until restoration or
explicit discard. Use `resources()` on each owner to inspect TCP payload
allocation, current budgets and autotuning ceilings. `Socket::transport_metrics` on TCP streams reports typed durations,
window and segment sizes, and separate unsent and unacknowledged byte counts.
The [lifecycle guide](https://github.com/project-trames/trames-tcpip/blob/main/docs/connections.md)
explains how to interpret these values and drive the next poll. See also
the [100,000-connection tests](https://github.com/project-trames/trames-tcpip/blob/main/validation/0.20/README.md).

## Highlights

- **Event-Driven & Indexed**: `Interface` maintains ordered listener, active-tuple, dirty-socket, and deadline indexes. Idle interfaces arm no periodic timer (`poll_at` returns `None`), avoiding full-table scans on application I/O.
- **Core Transport Fidelity**: TCP active/passive open, half-close, reset, reordering, window scaling, timestamps, SACK, RACK-TLP, proportional rate reduction, Reno/CUBIC with HyStart++, and validated `TIME_WAIT` tuple reuse; IPv4/IPv6 fragmentation and bounded reassembly; UDP and raw IP byte + record budgets with optional oversized single-packet admission for Linux compatibility.
- **Flow Admission (`Forwarder`)**: `poll_with_forwarder` lets embedding TUN adapters and virtual NAT gateways inspect unmatched unicast TCP SYNs and UDP datagrams and return `Accept`, `Reject`, or `Drop`.
- **Opt-In Private TCP Offloads**: Control-plane owners managing both endpoints can enable [`iface::VirtualTcp`](https://docs.rs/trames-tcpip-core/latest/trames_tcpip_core/iface/index.html) (per-connection typed transfer without wire serialization) or [`Device::tcp_gso_max_size`](https://docs.rs/trames-tcpip-core/latest/trames_tcpip_core/device/trait.Device.html) (bounded 64 KiB GSO batches with `device::segment_tcp` fallback for wire/BPF observers), preserving MSS, congestion/receive windows, and timers.
- **Generational Handles**: `SocketSet` operates over caller-bounded storage slices; reused slots bump their generation so stale events are discarded safely.

## Optional FQ-CoDel scheduling

Keep a `device::FqCodel` for each congested output. Pass the transient
`egress` view to `Interface::poll` and `drain` the queue when the device
has credit. A blocked drain reserves the refused packet until the next
writable event. The scheduler shares bytes across flows, marks ECN-capable
packets when possible and counts congestion and overflow drops separately.
See the [configuration and measurements](https://github.com/project-trames/trames-tcpip/blob/main/validation/0.17/README.md).

## Multiple interfaces and routing

Enable `routing` for `routing::Router`. Attach a device, interface and
socket set for each nonzero interface index. `Router::outbound` selects
the source, next hop and MTU before a new connection. Keep its socket handle
with that link. Applications can opt into IPv4 and IPv6 unicast forwarding
separately. The [guide](https://github.com/project-trames/trames-tcpip/blob/main/docs/routing.md)
and [two-port example](https://github.com/project-trames/trames-tcpip/blob/main/crates/trames-tcpip-core/examples/routing.rs)
cover static and learned routes, policy rules, failover and backpressure.

## DNS and service discovery

`dns` enables a per-network stub resolver and a Happy Eyeballs TCP connector.
Use `dns::Sockets` to drive UDP and TCP in the existing `SocketSet`, or
provide a transport callback. `dns::Config::from_client` imports learned
servers and suffixes when `autoconf` is enabled. `mdns` enables `dns` and
`multicast` and adds link-scoped service browsing, probing and publication.
Use one `mdns::Endpoint` per link. The
[DNS guide](https://github.com/project-trames/trames-tcpip/blob/main/docs/dns.md)
and [example](https://github.com/project-trames/trames-tcpip/blob/main/crates/trames-tcpip-core/examples/dns.rs)
show how to combine timers, packet input and cancellation.

## Optional multicast

Enable `multicast` to join IPv4 and IPv6 groups on UDP sockets. `Interface`
aggregates per-socket source filters and drives IGMPv1/v2/v3 and MLDv1/v2
reports on its existing clock. `recv_shared` shares a payload across
receivers with independent queue limits. Multi-interface embedders can
use one `multicast::Host` per link. See the
[guide and example](https://github.com/project-trames/trames-tcpip/blob/main/docs/multicast.md).

## Optional Ethernet

With `features = ["ethernet"]`, use `ethernet::Port` as a device for Ethernet II frames. It owns ARP, IPv6 neighbor discovery, default next hops, retry deadlines and bounded queues. The caller owns driver I/O, VLAN selection and the clock. See the module docs for the event loop order.

The `autoconf` feature includes Ethernet. Wrap the port in `ethernet::autoconf::Client` for DHCPv4, IPv6 router discovery, duplicate detection, /64 SLAAC, router preferences, more-specific routes, and DNS server and search list lifetimes. Use `advance` to publish changes and `poll_at` to schedule the next turn. The caller supplies a seed and interface identifier. `Client::with_ipv6` optionally enables stateful or information-only DHCPv6 and temporary address rotation. See the [IPv6 guide](https://github.com/project-trames/trames-tcpip/blob/main/docs/ipv6.md) and the [Linux TAP example](https://github.com/project-trames/trames-tcpip/blob/main/crates/trames-tcpip-core/examples/ip_echo.rs).

Without optional features, `iface::select_ipv6_source` ranks usable sources on the selected device. `Device::ipv6_mtu` defaults to `Device::mtu`. Forward it through device wrappers that support a lower IPv6 link MTU.

## Optional async support

For one endpoint at a time, use [`asynchronous::Stack`](https://github.com/project-trames/trames-tcpip/blob/main/docs/async.md) in 0.21.
The builder owns the device and creates the interface and socket table.
Use `connect`, `listen` and `bind_udp` directly. Add `dns` for `connect_host`.
The guide includes client and echo server examples.

The `async` feature exposes `asynchronous::Driver` and `AsyncDevice` without adding an executor dependency. Each owner combines device readiness with protocol and application deadlines. Cancelling a pending operation removes the wait registration and preserves queued data. `SocketSet::try_get` and `try_get_mut` check both the socket generation and transport.

## Batch I/O

`device::Batch` takes and returns owned packet queues and supports partial writes. `Interface::coalesce` accepts TCP data and UDP datagrams with matching headers, valid checksums and a compatible destination socket. Set `udp::Socket::set_gro(true)` to receive UDP aggregates. Use `send_segmented_at` for outgoing datagrams and `device::segment_udp` on private links that need a wire representation. `tcp::Socket::send_with` fills a send queue directly.

For short, consecutive bursts on a negotiated UDP link, `device::UdpBurst::from_pair` checks the first two packets and the aggregate byte limit. Keep link metadata and routing identical across the run. A failed `try_push` leaves the run intact. Finish and submit it before handling the next datagram. The resulting IP bytes require the returned UDP segment size, even below the MTU. `device::UdpSegments::parse` verifies the complete record. Use `payloads` for borrowed datagrams or `packets` to restore per-packet IPv4 IDs, lengths and checksums.

`iface::QueueMap` assigns both directions and ICMP reports to the same owner. Independent owners can process their own socket sets concurrently. Use `iface::FragmentQueue` to reassemble fragmented IP traffic before transport dispatch.

With a sequential ephemeral port allocator you can opt into
`QueueMap::with_port_striping`. Within each 256-port block, adjacent
ports for the same peer advance to the next queue. Keep the same count,
seed and policy for both directions for the lifetime of each flow.

For private multiqueue devices, `TcpQueue::set_tcp_offload` enables a
negotiated maximum IP record size on one queue. Each transmit credit then
covers one descriptor. `TcpQueue::receive_direct` delivers checked
`TcpIngress` records from stable slots into the assigned sockets. Queued
input takes precedence. Keep a rejected record and the remaining suffix
in order, and poll for output and timers after each batch.

For one shared listener, use `iface::TcpQueue` after accepting a connection. Each queue owns the original sockets, protocol deadlines and packet rings for its assigned flows. Keep routing and port allocation on the parent. Poll on I/O and timer events, pass on readiness with the original handles, and drain output in order. Use `poll_with_credit` to bound output to available device slots while continuing to process input. Before control changes or closing, restore the queue to its original interface and table. The application supplies workers and packet steering.

`TcpQueue::receive_slice` accepts a borrowed IP packet from a reusable
buffer. It verifies the IP and TCP checksums, copies into queue-owned
storage, and can append consecutive data to the same allocation. On
rejection, retain the packet for ordered handoff. Each accepted packet
uses a slot until the next poll.

`iface::TcpIngress::parse` checks framing, checksums and segmentation
metadata on a borrowed IP record. Use its endpoints to select a queue
and pass it to `TcpQueue::receive_checked`. An interface owner can call
`Interface::receive_tcp` directly after routing and packet observation,
including for a private link with a negotiated TCP segment size. Finish
earlier input first. On rejection, keep the record and the rest of the
batch in order for ordinary polling. Always bound the batch and poll for
ACKs and timers after delivery. See the
[IPv4 and IPv6 examples](https://github.com/project-trames/trames-tcpip/blob/main/crates/trames-tcpip-core/tests/streams/ingress.rs).

## TCP timers and options

`tcp::Socket::bbr_ack_allowance` exposes the experimental controller's
extra window target for ACK aggregation in ProbeBW. It is capped by
recent delivery and clears on congestion or idle restart. The
[measurements](https://github.com/project-trames/trames-tcpip/blob/main/validation/0.14/README.md)
cover ACK timing, sharing and packet drops.

Use `time::Instant::from_duration` or `from_micros` with a common monotonic
origin. Service `poll_at` deadlines at microsecond precision where possible.
On a millisecond timer, use `at.total_micros().div_ceil(1000)` for the next
deadline. `total_millis()` truncates. The pacer carries fractional transmission
time between packets and limits catch-up after a late wake to one millisecond.
TCP timestamp options keep their millisecond clock.

Use `set_ecn` before opening to enable classic ECN. `set_pacing` and `set_max_pacing_rate` control timed data transmission. `set_buffer_autotune` allows each direction to grow within a caller-specified maximum. Repeated timeouts can trigger packetization-layer MTU discovery without ICMP. All deadlines use the interface clock.

Select `tcp::CongestionControl::Bbr` for an experimental [BBRv1-style controller](https://datatracker.ietf.org/doc/html/draft-cardwell-iccrg-bbr-congestion-control-00). It estimates [delivery rate](https://datatracker.ietf.org/doc/html/draft-cheng-iccrg-delivery-rate-estimation-02) from cumulative and selective ACKs. Only BBR sockets allocate sample history. `bbr_info()` returns the current phase, rate estimate, minimum RTT and round count. Pacing is always active in BBR and respects the application rate cap. CUBIC remains the default.

`BbrInfo::minimum_rtt_us` reports the minimum RTT in microseconds and
`minimum_rtt_ms` rounds up. ECN or loss with sustained queueing after a
bandwidth plateau can limit bytes in flight.

Starting with 0.9, `tcp::PacingMode::Auto` is the default. CUBIC and Reno
can pace a backlog of at least four maximum segments on paths with an RTT
of at least 4 ms. An RTT sample at or below 1 ms switches automatic pacing
off. An arrival that makes at least one MSS readable or a read that
consumes at least one MSS defers activation for four smoothed RTTs from
the last accepted packet. An already paced transfer keeps its deadline.
Use `set_pacing(false)` to retain the 0.8 default, `set_pacing(true)`
to enable window/RTT pacing, or `set_pacing_mode(tcp::PacingMode::Auto)`
to restore automatic selection. `pacing_mode()` reports the policy and
`pacing_rate()` the effective payload rate in bytes per second.

A positive fixed rate in automatic or disabled mode takes precedence.
On BBR or with explicit window/RTT pacing it caps the computed rate.
`pacing_window()` reports the additional delay-based limit on outstanding
payload in bytes or `None` when inactive. A fixed rate alone leaves this
control off. Senders running different versions can still divide a FIFO
unevenly. See the [measurements and limitations](https://github.com/project-trames/trames-tcpip/blob/main/validation/0.9/README.md).

## Quick Start

The dependency below selects the published 0.20 series. For 0.21 APIs,
use a checkout of this branch. See the [API policy](https://github.com/project-trames/trames-tcpip/blob/main/docs/api.md).

Add `trames-tcpip-core` to your `Cargo.toml` (`trames-tcpip-wire` is re-exported as `trames_tcpip_core::wire`):

```toml
[dependencies]
trames-tcpip-core = "0.20.1"
```

Implement `Device` for your layer-3 packet link, then drive `Interface` on packet arrival, socket I/O, or timer expiry:

```rust
use trames_tcpip_core::{
    device::Device,
    iface::{Interface, SocketSet},
    time::Instant,
};

fn drive_once<D: Device>(
    link: &mut D,
    iface: &mut Interface,
    sockets: &mut SocketSet<'_>,
    now: Instant,
) {
    let progress = iface.poll(now, link, sockets);
    if progress.blocked {
        // Watch device writability. A retained output makes poll_at due now.
        return;
    }
    if progress.budget_exhausted {
        // Schedule another turn after other runnable work.
        return;
    }
    if let Some(deadline) = iface.poll_at(now, sockets) {
        // Arm a one-shot timer for `deadline`; None means zero idle wakeups.
        let _ = deadline;
    }
}
```

For a runnable dual-stack IPv4/IPv6 TUN echo adapter with a 32-slot bounded socket table, see [`examples/ip_echo.rs`](https://github.com/project-trames/trames-tcpip/blob/main/crates/trames-tcpip-core/examples/ip_echo.rs).

## Performance Snapshot

Measured in the Trames virtual-network embedding harness (release build):

- **Host library vs. `smoltcp` (Apple M6, OS system allocator)**:
  - **256-stream Gateway NAT TCP**: `61.38 → 293.64 MB/s` (**+378.4%**)
  - **Cross-process wire TCP (1 stream)**: `744.37 → 1,375.36 MB/s` (**+84.8%**, ~11.0 Gbit/s)
  - **Internal Ethernet TCP (`VirtualTcp`, 1 / 4 / 8 streams)**: **4,931 / 15,582 / 22,242 MB/s** (~178 Gbit/s at 8 streams)
  - **64 B RTT (P50 / P99)**: **2.23 / 3.88 µs** internal TCP; **8.00 / 13.58 µs** Unix link TCP
  - **50 ms WAN BDP efficiency**: **95.8%** (64 KiB buffer) and **93.8%** (256 KiB buffer) of theoretical line rate
- **Paired OS system allocator vs. [`bomalloc`](https://github.com/project-trames/bomalloc)** (same `trames-tcpip` build): `bomalloc` won **23/24** paired rounds on cross-process single-stream TCP — **+13.8%** on Windows (`605 → 691 MB/s`), **+5.6%** on Linux (`1,092 → 1,136 MB/s`), and **+2.8%** on macOS (`1,206 → 1,231 MB/s`) — plus **+5.9%–+7.9%** (11/12) on quiet macOS internal TCP (up to **23,424 MB/s**, ~187 Gbit/s) and **−19.6%** (8/8) Windows internal TCP P99. Linux multi-stream internal TCP was neutral/slightly slower (`−4.4%` / `−2.5%`).
- **End-to-end 2-vCPU Alpine Guest (`iperf3`, 64 KiB GSO, `bomalloc` on host & guest)**: up to **19.85 Gbit/s** loopback / **7.93 Gbit/s** Guest → Host on HVF (M6), and **16.44 / 4.63 Gbit/s** on WHPX (i7-12700K).

See the [main repository README](https://github.com/project-trames/trames-tcpip#benchmarks) for full tables and known weaknesses (including flat multi-flow scaling on standard shared-fabric wire links and inbound Host → Guest 4-stream saturation).

## Related Crates

- [`trames-tcpip-wire`](https://crates.io/crates/trames-tcpip-wire): Borrowed packet parsers, emitters, checksums, and reusable packet buffers.

## Documentation & Scope

- [Main Repository, Architecture & Validation](https://github.com/project-trames/trames-tcpip#readme)
- [Release Guide (`RELEASING.md`)](https://github.com/project-trames/trames-tcpip/blob/main/RELEASING.md)
- [AI Agent Consent (`AGENT-CONSENT.md`)](https://github.com/project-trames/trames-tcpip/blob/main/AGENT-CONSENT.md)

`trames-tcpip-core` has workspace version `0.21.0`. The optional Ethernet port handles ARP, NDP and local next hops. Enable `routing` for multi-interface unicast forwarding. Ethernet switching, firewall policy and host socket lifecycles belong to the embedding application.

## License

Dual-licensed under either the [Apache License, Version 2.0](https://github.com/project-trames/trames-tcpip/blob/main/LICENSE-APACHE) or the [MIT License](https://github.com/project-trames/trames-tcpip/blob/main/LICENSE-MIT), at your option.
