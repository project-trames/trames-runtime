<h1 align="center">trames-tcpip</h1>

<p align="center">
  <strong>A caller-driven, zero-dependency <code>#![no_std]</code> TCP/IP stack in pure safe Rust for virtual networks and freestanding kernels.</strong>
</p>

<p align="center">
  <code>#![no_std]</code> + <code>alloc</code> · <code>#![forbid(unsafe_code)]</code> · Zero external dependencies · Zero idle wakeups<br>
  IPv4 &amp; IPv6 · TCP (SACK, RACK-TLP, PRR, ECN, Reno/CUBIC, experimental BBR) · UDP · ICMP · Raw IP · Multi-interface routing · DNS · mDNS &amp; DNS-SD · Flow Admission · Opt-in Private TCP and UDP Offloads
</p>

<p align="center">
  <a href="https://crates.io/crates/trames-tcpip-core"><img src="https://img.shields.io/crates/v/trames-tcpip-core?style=flat-square&amp;color=f06b45" alt="Crates.io"></a>
  <a href="https://docs.rs/trames-tcpip-core"><img src="https://img.shields.io/docsrs/trames-tcpip-core?style=flat-square&amp;color=4c9aff" alt="docs.rs"></a>
  <a href="https://github.com/project-trames/trames-tcpip/actions/workflows/ci.yml"><img src="https://img.shields.io/github/actions/workflow/status/project-trames/trames-tcpip/ci.yml?branch=main&amp;style=flat-square&amp;label=CI" alt="CI"></a>
  <a href="https://github.com/project-trames/trames-tcpip/blob/main/Cargo.toml"><img src="https://img.shields.io/badge/Rust-1.88%2B%20%7C%20no__std-b65437?style=flat-square&amp;logo=rust&amp;logoColor=white" alt="Rust 1.88+ no_std"></a>
  <a href="https://github.com/project-trames/trames-tcpip/blob/main/crates/trames-tcpip-core/src/lib.rs"><img src="https://img.shields.io/badge/unsafe-forbidden-2e7d32?style=flat-square" alt="unsafe forbidden"></a>
  <a href="https://github.com/project-trames/trames-tcpip/blob/main/LICENSE-MIT"><img src="https://img.shields.io/badge/license-Apache--2.0%20OR%20MIT-7c5269?style=flat-square" alt="Apache-2.0 OR MIT"></a>
</p>

<p align="center">
  <a href="#highlights">Highlights</a> ·
  <a href="#architecture">Architecture</a> ·
  <a href="#quick-start">Quick Start</a> ·
  <a href="#private-tcp-links">Private TCP Offloads</a> ·
  <a href="#benchmarks">Benchmarks</a> ·
  <a href="#validation">Validation</a> ·
  <a href="#releases">Releases</a>
</p>

---

## Highlights

- **Pure Safe `#![no_std]` + `alloc`, Zero Dependencies**: Both [`trames-tcpip-wire`](crates/trames-tcpip-wire) and [`trames-tcpip-core`](crates/trames-tcpip-core) enforce `#![no_std]` and `#![forbid(unsafe_code)]`, open no host sockets, spawn no threads, and link cleanly into freestanding `aarch64-unknown-none-softfloat` and `x86_64-unknown-none` kernels.
- **Event-Driven & Indexed**: `Interface` maintains ordered indexes for listeners, active tuples, dirty sockets, and deadlines. Idle interfaces arm no periodic timer (`poll_at` returns `None`), and application writes reconcile only borrowed sockets rather than scanning the entire socket table.
- **Core transport behavior**: IPv4/IPv6 with fragmentation and bounded reassembly; TCP active/passive opens, half-close, resets, receive reordering, window scaling, timestamps, SACK, Reno and CUBIC congestion control, and validated `TIME_WAIT` tuple reuse (stale SYNs or rejected handshakes preserve the existing `TIME_WAIT` entry).
- **Linux-Friendly Datagram Budgets**: UDP and raw IP sockets enforce independent byte and record budgets, retain granted receive credit across buffer shrinks, and optionally allow a single oversized packet into an empty queue (`set_allow_oversized_receive(true)`) with full accounting across `MSG_PEEK`.
- **Transparent Flow Admission (`Forwarder`)**: `poll_with_forwarder` exposes unmatched unicast TCP SYNs and UDP datagrams for explicit `Accept` / `Reject` / `Drop` decisions, enabling bounded TUN gateways and virtual NAT without baking host policy or sockets into the stack.
- **Opt-In Private TCP Offloads**: Link owners controlling both endpoints can opt into [`iface::VirtualTcp`](crates/trames-tcpip-core/src/iface/virtual_tcp.rs) (typed peer transfer with per-connection lock isolation) or [`Device::tcp_gso_max_size`](crates/trames-tcpip-core/src/device.rs) (up to 64 logical segments / 65,535 IP bytes) while preserving MSS, congestion/receive windows, timers, and on-demand packet reconstruction for observers (`device::segment_tcp`).

---

## Multiple interfaces and routing

Enable `routing` to drive multiple IP devices from one `routing::Router`.
Each link keeps its own sockets, deadlines, addresses and queues. Select
an egress and source with `outbound` before opening a socket. Connected
prefixes, static gateways and learned routes participate in longest-prefix
selection. Rules can select another table by address, interface or mark.

Forwarding is off by default. Enable it separately per input link and
address family. The [guide](docs/routing.md) covers route changes, error
handling and packet ownership. The [two-port example](crates/trames-tcpip-core/examples/routing.rs)
connects two [isolated Linux networks](validation/0.13/README.md) with
independent ARP and IPv6 neighbor caches.

## DNS and service discovery

Enable `dns` to resolve names over UDP with TCP fallback, follow aliases,
cache positive and negative replies, and race IPv6 and IPv4 connections.
With `autoconf`, use the DNS servers and search list learned on the link.
Enable `mdns` for link-local DNS-SD browsing and publication over multicast.
The [DNS guide](docs/dns.md) explains ownership, limits, timers and link
changes. The [Rust example](crates/trames-tcpip-core/examples/dns.rs) and
[Linux TAP test](validation/0.12/README.md) exercise both directions.

## Optional multicast

Enable `multicast` for dual-stack UDP fan-out and an IGMPv1/v2/v3 and MLDv1/v2 host per link.
Join on a UDP socket or set an INCLUDE or EXCLUDE source filter. The interface aggregates
subscriptions and schedules reports through `poll` and `poll_at`. The default build
has no membership state. The [multicast guide](docs/multicast.md) covers source selection,
loopback, shared payloads, compatibility and [Linux TAP tests](validation/0.11/README.md).

## Optional Ethernet endpoint

Enable the `ethernet` feature on `trames-tcpip-core` to put a single-host [`ethernet::Port`](crates/trames-tcpip-core/src/ethernet/mod.rs) below an IP interface. Configure the port and interface together, then use `Port::advance`, `ingest`, `Interface::poll` and `Port::front` / `complete`. A short or failed driver write keeps the frame at the front. Honor both deadlines and keep passing in control frames on backpressure. See the [TAP example](crates/trames-tcpip-core/examples/ip_echo.rs).

The port handles [ARP](https://www.rfc-editor.org/rfc/rfc826) and [IPv6 Neighbor Discovery](https://www.rfc-editor.org/rfc/rfc4861), IP multicast mapping, per-family default gateways, pending packets and unicast reachability probes. Unresolved destinations share a bounded pending budget and never hold up a resolved destination. Inspect `stats()` for eviction and expiry drops. Addresses age lazily without an idle wakeup. Use the optional `routing` module to connect ports. VLAN policy, FCS and switching stay with the caller. The default feature set keeps the IP-only endpoint.

### Automatic address configuration

Enable `autoconf` (includes `ethernet`) to wrap a port in `ethernet::autoconf::Client`. Supply a new random seed for each acquisition. IPv6 needs a caller-provided, nonzero 64-bit interface identifier. The client applies its configuration to one interface, preserves initial static addresses, and reports DNS servers to the caller. It never edits the host network. Call `advance` before processing frames and again after input. Combine its `poll_at` with the interface deadline. Use `restart` after a link change.

- [DHCPv4](https://www.rfc-editor.org/rfc/rfc2131) selects an offer, requests the address, checks for [ARP conflicts](https://www.rfc-editor.org/rfc/rfc5227) and announces it before use. It handles renewal, rebinding, expiry and negative replies. Initial leases need a subnet mask, lease time and server identifier. Option overload, persistent lease storage and server operation are outside the client.
- The [IPv6 client](https://www.rfc-editor.org/rfc/rfc4862) checks addresses for duplicates and tracks /64 SLAAC addresses, on-link prefixes, default routers, [route preferences and more-specific routes](https://www.rfc-editor.org/rfc/rfc4191), and [DNS servers and search domains](https://www.rfc-editor.org/rfc/rfc8106) independently. The advertised MTU applies only to IPv6.
- In 0.10, `Client::with_ipv6` can also run a stateful or information-only [DHCPv6 client](https://www.rfc-editor.org/rfc/rfc9915) and rotate [temporary SLAAC addresses](https://www.rfc-editor.org/rfc/rfc8981). Both are opt-in. The [IPv6 guide](docs/ipv6.md) covers caller-supplied identity and randomness, next-hop selection, lifetimes and scope.
- Static interfaces also use the [RFC 6724](https://www.rfc-editor.org/rfc/rfc6724) source rules for one selected link. Use `iface::select_ipv6_source` when the caller owns routing and candidate metadata. With router discovery, `Port::next_hop_from` also selects an upstream for an already bound source.

For real interoperability, install iproute2 and dnsmasq in a disposable Linux environment. Build `cargo build --locked --release --features autoconf --example ip_echo`. Run the following from the workspace root. The fixture uses an isolated network namespace and stops its temporary DHCP/RA server when done.

```sh
sudo unshare -n sh tests/linux-autoconf.sh target/release/examples/ip_echo --loss --offload --concurrent --pmtu --ecn
sudo unshare -n sh tests/linux-autoconf.sh target/release/examples/ip_echo --dhcpv6=stateful --ipv6-only --loss --offload
sudo unshare -n sh tests/linux-autoconf.sh target/release/examples/ip_echo --dhcpv6=stateless --concurrent
sudo unshare -n python3 -I tests/linux-sources.py
```

The Rust peer starts with no addresses. The test checks the acquired addresses, gateways and DNS for the selected families, then runs active and passive streams. See the [0.10 IPv6 validation results](https://github.com/project-trames/trames-tcpip/blob/main/validation/0.10/README.md) for Linux source selection, loss recovery, path MTU changes and renewals during traffic. Use `--tap` with `tests/linux-interop.py` and the `ethernet` feature to test static Ethernet with no DHCP server.

## Async adapters

For one endpoint at a time, use [`asynchronous::Stack`](docs/async.md) in 0.21.
The builder owns the device and creates the interface and socket table.
Use `connect`, `listen` and `bind_udp` directly. Add `dns` for `connect_host`.
The guide includes client and echo server examples.

The optional `async` feature provides [`asynchronous::Driver`](crates/trames-tcpip-core/src/asynchronous.rs). Implement `AsyncDevice` over a device with a monotonic clock, a replaceable readiness registration and cancellation. Register the waker and recheck the condition so that an event arriving during registration is observed. Merge link timers into the requested deadline. A retained transmission waits for writable readiness. No polling task is spawned.

One owner drives all sockets. The driver supports opening, accepting, reading, writing and draining TCP, UDP send and receive, and multiplexed `until` operations. A write accepts a prefix into the socket queue. Keep driving until the data is acknowledged. A cancelled pending read leaves the data available and cancels the wait. For custom operations, defer consuming data until returning `Ready`. The [tests](crates/trames-tcpip-core/tests/async.rs) exercise cancellation, racing readiness, slot reuse, deadlines, backpressure and half-close.

## Batch I/O and flow ownership

Use [`device::Batch`](crates/trames-tcpip-core/src/device/batch.rs) to hand a bounded prefix of an input queue to the interface. A successful poll puts output in the transmit ring. Submit its two slices in order, then call `complete(n)` only for the prefix the backend accepted. Keep the queue across short writes. Use `transmit_batch` for an ownership transfer to another device.

- `udp::Socket::send_segmented_at` charges one queue entry. It checks the segment payload plus headers against the route MTU and requires a checksum. The group contains at most 128 datagrams, with a possibly shorter tail. A zero size is an ordinary send. By default, the interface emits individual wire packets. A private device opting into `udp_gso_max_size` must preserve the segment tag and use `segment_udp` before wire output or observation.
- `Interface::coalesce` merges compatible consecutive TCP data and opted-in UDP datagrams on ingress. All original checksums are verified. Gaps, changed options, packet marks, different interfaces and short final segments end a run. The interface rechecks the actual receiver at delivery. A UDP socket with `set_gro(true)` gets the original segment size in `UdpMetadata::meta.udp_segment_size`. Filters and raw observers see individual packets.
- [`QueueMap`](crates/trames-tcpip-core/src/iface/queues.rs) selects the same queue for both directions and quoted ICMP errors. Keep the queue count and seed fixed while flows are live. For independent interfaces, keep a listener on each owner and choose an active open's queue before connecting. For one shared listener, use `TcpQueue` after acceptance. Steer fragments by ID to a budgeted `FragmentQueue` and drive `expire` at its deadline.
- `tcp::Socket::send_with` hands a writable span of the retransmission queue to a nonblocking reader. The callback commits a prefix. Returning zero rolls back the reservation. This also works with a short read at a ring boundary.

For private UDP links, [`device::UdpBurst`](crates/trames-tcpip-core/src/device/gro.rs) starts with two compatible wire packets. Append consecutive datagrams while the route, link headers and metadata still match. Call `finish` at the end of the turn or on the first failed append. Send the resulting IP packet with the returned segment size. [`device::UdpSegments`](crates/trames-tcpip-core/src/device/udp.rs) checks that tagged record and exposes borrowed payloads or complete packets on demand. The [0.16 validation notes](validation/0.16/README.md) cover the byte and packet limits, partial iteration and fallback.

The runnable [UDP queue example](crates/trames-tcpip-core/examples/udp_queues.rs) compares three in-memory paths and verifies all bytes. Run `cargo run --release --example udp_queues -- 4 2048` to use four owners with 2,048 groups each. Each group carries 32 full 1,200-byte payloads and a 17-byte tail. The software path segments before the driver and reassembles with GRO. The private path preserves the aggregate across transfer. The timer includes worker startup and verification.

### TCP buffers and large listener backlogs

Use `peek_slices` to borrow both parts of a receive ring in order.
`recv_with` lends the same slices to a callback and advances only by
the byte count it returns. `recv_owned` can transfer a whole allocation
to an application that needs a `Vec<u8>`. A partial read copies its
prefix. `send_owned` queues an entire vector or returns it unchanged.
An empty send queue can adopt a vector whose capacity fits its budget.

`buffer_allocation` measures payload storage separately from the logical
byte limit. Under memory pressure, `trim_buffers` keeps all unread and
unacknowledged bytes. For idle populations, call
`SocketSet::trim_idle_tcp_buffers(now, idle_for)` explicitly. This scans
resident sockets and adds no timer. After a burst of closes,
`SocketSet::shrink_to_fit` can drop a free suffix of owned storage.
Active handles and slots loaned to TCP queues keep their positions.

The listener index tracks the best slot per binding and reuse-port rank
on each port. See the [10,000-connection measurements](validation/0.19/README.md)
for the difference between preallocated backlogs and per-flow admission.

Use `SocketSet::set_socket_limit` to bound a growable table or pause new
admissions. `SocketSet::resources` and `TcpQueue::resources` expose TCP
payload allocation, current budgets and autotuning ceilings by owner.
With a fixed slice or an admission limit, `SocketSet::try_add` returns the original socket
on exhaustion, so the caller can retry or apply its admission policy.
`try_get`, `try_get_mut` and `try_remove` return `None` for a retired handle
or a slot currently owned by a TCP queue. Keep each handle with its original
socket set. Independent sets can issue equal handles. The
[connection lifecycle guide](docs/connections.md) covers backpressure,
queue ownership and named [TCP metrics](crates/trames-tcpip-core/src/socket/tcp/mod.rs).

### Optional FQ-CoDel scheduling

For a link that builds up a transmit backlog, keep one [`device::FqCodel`](crates/trames-tcpip-core/src/device/fq_codel.rs) per output. Pass `queue.egress(now, &mut link)` to `Interface::poll`, then call `queue.drain(now, &mut link, budget)` on writable events. A refused head remains charged and is retried first. This adapter requests ordinary MTU packets. Drivers that own their offload grants can schedule tagged records directly.

The scheduler shares byte credit among active flows and uses queue delay to mark ECN-capable traffic or drop packets. It needs a real constraint on downstream service. The [0.17 measurements](validation/0.17/README.md) compare UDP probe delay and bulk TCP goodput against a FIFO at two simulated rates.

### Listener overflow

`Interface::new_with_isn_key` enables IPv4 and IPv6 SYN cookies under
backlog pressure. A new SYN then leaves existing half-open connections
in place until a valid ACK arrives. See [handshake limits and option
negotiation](docs/transport-protection.md#passive-admission).

### TCP Fast Open

For replay-safe requests, `Socket::connect_fast_open` can send the first
bytes with a returning client's SYN. On a cold path it requests a cookie
and queues the bytes for the normal handshake. Enable the server separately
with `FastOpenListener`. A synchronous reply can ride the SYN-ACK. Both
sides default to ordinary TCP. See the [Fast Open guide](docs/fast-open.md)
and [Linux interoperability results](validation/0.18/README.md).

### Parallel TCP with one listener

[`TcpQueue`](crates/trames-tcpip-core/src/iface/tcp_queue.rs) lets an application keep one table for binding, connecting and accepting. Each queue runs on a worker supplied by the application, with its own TCP timers and packet buffers. Queues on the same interface share the IPv4 ID allocator.

1. Create a queue with `TcpQueue::new(&mut iface, &mut sockets, mtu, capacity)`. After the handshake, use `map.flow(6, local, remote)` and call `queue.attach(&mut sockets, handle)` on the selected queue. The original socket moves with its buffers. Its slot stays reserved until restoration or explicit discard.
2. Route application I/O through `queue.socket(handle)`. Submit complete data and ACK packets with `receive`, poll on device and application events, and arm the timer from `poll_at`. Drain `transmit_batch` in wire order, keeping any unwritten suffix. If the device has limited space, pass the number of packets it can accept to `poll_with_credit`. With zero credit, continue to process input and wait for writable readiness before retrying a due send. Forward `drain_ready` events using the original observer handles.
3. Keep the first rejected packet and the rest of its batch in order. Before handling control traffic, changing policy or closing, stop steering to that queue and drain outstanding packet work. Call `queue.restore(&mut iface, &mut sockets)`, then poll the parent with the retained input. A failed restore leaves ownership with the queue. Use `try_restore` for a typed reason. Restore before dropping the queue, or use `discard` for irreversible teardown.

For a reusable device buffer, call `receive_slice(now, bytes, meta)`.
The queue checks IP and TCP checksums before copying data into its own
storage. Consecutive segments can share one allocation. Each accepted
packet still occupies one input slot until poll. On `false`, keep the
current packet and follow the same ordered handoff as for `receive`.

### Borrowed TCP input

With 0.14, a driver can call [`TcpIngress::parse(bytes, meta)`](crates/trames-tcpip-core/src/iface/tcp_ingress.rs)
once on a stable IP record. It checks framing and checksums. Use `source()`
and `destination()` for steering, and `segments()` for work accounting.
Pass the checked view to `TcpQueue::receive_checked` for queued, individual
packets or to `Interface::receive_tcp` for immediate input to an established
socket. The latter also accepts a TCP aggregate with a negotiated MSS.
Neither call retains a reference to the driver buffer.

Finish earlier input and routing, filtering and capture first. Limit the
batch and poll the interface for output and timers afterwards. If parsing
fails or the receiver declines a record, retain the original bytes and
metadata in order for ordinary processing. See the
[dual-stack tests](crates/trames-tcpip-core/tests/streams/ingress.rs)
and [receiver timings](validation/0.14/README.md).

Run `cargo test -p trames-tcpip-core --test streams queues::` for [working examples](crates/trames-tcpip-core/tests/streams/queues.rs) covering concurrent workers, loss, short writes, slot reuse and FIN handoff.

With 0.15, a private device can negotiate TCP segmentation independently
for each queue. Set `queue.set_tcp_offload(max_ip_bytes)` on both ends.
Pass a checked `TcpIngress` to `queue.receive_direct(now, record)` to consume
data or ACKs from a stable slot. This call updates the original socket
immediately. It refuses to pass earlier queued input. Each accepted record
uses one receive slot until poll. Each transmit credit buys one descriptor,
including its segment size. Preserve the tag across a private link and
segment before ordinary wire delivery. A zero maximum keeps offload disabled.

For sequential ephemeral ports, `QueueMap::with_port_striping` spreads
adjacent connections to the same listener across queues. The default map
still hashes the complete tuple. See the [private queue checks](validation/0.15/README.md)
for the ordering, credit and port allocation assumptions.

On ordinary links each transmit credit buys one physical IP packet. A private queue can prepare
up to 64 packets from one contiguous range of TCP sequence space, limited by
the pacing budget, congestion and receive windows, ring capacity and remaining
poll work. It reserves consecutive IPv4 IDs and computes individual checksums.
Ordinary devices still receive MTU-sized packets unless they opt into offload.

## Loss recovery, congestion and scheduling

The sender maintains a transmission history per outstanding byte range. Selective ACKs drive [RACK-TLP](https://www.rfc-editor.org/rfc/rfc8985) and duplicate reports adapt the reordering allowance. One tail probe can send fresh data within the advertised window or retransmit the last segment. The normal retransmission timeout remains armed. [PRR](https://www.rfc-editor.org/rfc/rfc9937) accounts for newly delivered bytes and charges repairs and new data to the same allowance. Reno and CUBIC use [HyStart++](https://www.rfc-editor.org/rfc/rfc9406) during initial slow start.

A duplicate SACK matching the end of a retransmitted tail tells the
sender the receiver saw the same bytes twice. For the next second, the
minimum probe delay for a flight of multiple segments rises from 2 to
8 ms. The first probe, single-segment allowance for delayed ACKs, and
retransmission timeout keep their usual timing.

Select `tcp::CongestionControl::Bbr` for an experimental [BBRv1-style controller](https://datatracker.ietf.org/doc/html/draft-cardwell-iccrg-bbr-congestion-control-00). It estimates [delivery rate](https://datatracker.ietf.org/doc/html/draft-cheng-iccrg-delivery-rate-estimation-02) from cumulative and selective ACKs. Only BBR sockets allocate sample history. `bbr_info()` returns the current phase, rate estimate, minimum RTT and round count. Pacing is always active in BBR and respects the application rate cap. CUBIC remains the default.

The model retains ten delivery rounds of bandwidth samples and a ten-second
minimum RTT. Startup, Drain, ProbeBW and ProbeRTT advance on traffic. This
stack adds a flight limit on ECN or loss with persistent queueing after growth
stalls. The limit reopens on measured delivery rounds. A short ACK interval
at a round boundary no longer costs a full round of bandwidth history.
If a queued link loses over half its estimated bandwidth and the delay
later falls, BBR can spend up to twelve rounds probing for more capacity.
Only measured deliveries can raise the rate estimate. To run the Linux
TUN fixture with BBR, add
`env TRAMES_TCP_BBR=1` after `unshare -n` before Python.

In 0.14, `bbr_ack_allowance()` reports how many extra bytes a recent
ACK burst adds to the ProbeBW window target. This adapts the
[ACK aggregation estimator](https://datatracker.ietf.org/doc/html/draft-ietf-ccwg-bbr-07#section-5.5.9)
to the existing controller. It leaves the pacing rate unchanged and
respects loss, ECN and receiver limits. Paced senders also account for
repeated ACK gaps in their delay bound. In the [paired FIFO simulations](validation/0.14/README.md),
mean utilization for two BBR senders with slotted ACKs rose from 66% to
95%. Some dispersed and asymmetric ACK cases saw more drops.

In 0.18, a flight that exhausts a small advertised window can raise a
bandwidth estimate without triggering an early exit from Startup. Idle
restart now precedes the first pacing decision. The [receiver and shared
link checks](validation/0.18/README.md#bbr-and-receiver-flow-control)
compare both behaviors with 0.17.

### Choosing a pacing policy

Starting with 0.9, a socket defaults to `tcp::PacingMode::Auto`. For CUBIC
and Reno, a handshake RTT of at least 4 ms prepares the sender to pace a
backlog of four or more maximum segments. After the handshake, both a fresh
sample and the smoothed RTT must reach 4 ms for an unpaced socket to switch
up. An RTT sample at or below 1 ms switches it back. Fully acknowledging
the send buffer ends the bulk transfer. A short write or window stall
alone does not reset it.

Before automatic pacing starts, an arrival that makes at least one
MSS readable or a read that consumes at least one MSS defers activation
for four smoothed RTTs from the last accepted packet. This allows a
stream of requests to clock replies even when the receive buffer fills.
Peeking leaves the timer alone. An already paced transfer keeps its
deadline. If the congestion window shrinks below the initial window,
automatic pacing uses the initial window for packet spacing. The actual
congestion window and recovery credit still limit how much data may be sent.

- `set_pacing(true)` selects `Enabled` and starts pacing once RTT is known.
- `set_pacing(false)` selects `Disabled`, restoring the 0.8 default for Reno
  and CUBIC.
- `set_pacing_mode(tcp::PacingMode::Auto)` restores automatic selection.
  Read `pacing_mode()` for the configuration and `pacing_rate()` for the
  effective rate in payload bytes per second.
- A positive `set_max_pacing_rate(Some(rate))` selects fixed-rate pacing
  in automatic or disabled mode. In enabled mode and on BBR it caps
  the controller's rate. Clear it with `set_max_pacing_rate(None)`.
  BBR always paces.

A backlogged sender using window/RTT pacing or BBR can also limit
outstanding payload when RTT rises. `pacing_window()` returns the extra
limit in bytes or `None` when inactive. Bulk data on the return path
releases this limit. A sustained queue after a capacity change can retain
it while ACKs show continuing delivery. If a moderate queue persists after
the budget falls by a third from its recent peak, the sender releases the
limit until the delay subsides. Reno and CUBIC cap stale congestion
windows at twice the larger of that budget and the current flight when
they take over. A fixed rate alone leaves this mechanism off. Congestion
recovery and receiver flow control still apply.

### Driver deadlines

Use `time::Instant::from_duration(elapsed)` or `from_micros` with the same
monotonic origin on every queue. Keep the instant returned by
`Interface::poll_at` until a packet, application operation or deadline wakes
the driver. Millisecond callers can still use `from_millis`. Convert an
absolute deadline with `at.total_micros().div_ceil(1000)` so a fractional
deadline cannot turn into a loop of early wakeups. `total_millis()` truncates.
TCP timestamps retain their millisecond scale. `BbrInfo::minimum_rtt_us`
gives the precise estimate and `minimum_rtt_ms` rounds it up.

After a retransmission timeout the sender starts with one repair segment.
Each advancing ACK can open at most one extra MSS during the restart, including
when the ACK covers previously SACKed bytes. Without SACK, an ACK spanning
more than the repair window triggers a single probe of the next hole.
On small windows without SACK, [Limited Transmit](https://www.rfc-editor.org/rfc/rfc3042)
can use each of the first two duplicate ACKs to send another segment
within the receive window. With SACK, disjoint ranges can indicate
reordering. The sender lets RACK time these holes before entering recovery.
CUBIC applies [fast convergence](https://www.rfc-editor.org/rfc/rfc9438.html#section-4.7)
and starts a new curve after a timeout.

- Call `set_ecn(EcnMode::Active)` before opening to offer classic ECN. `Passive` only accepts offers. The default is `Disabled`. The transport owns the two ECN bits of the IP traffic class.
- The pacer carries nanosecond debt between sends and rounds deadlines up to microseconds. A backlogged sender can catch up by at most one millisecond after a late wake. Idle time earns no credit. ACKs and timeout recovery can run before the next ordinary data send.
- `set_buffer_autotune(receive, Some(max_bytes))` permits demand-driven growth up to an explicit ceiling. Set it before the first SYN for receive window scaling. Application reads drive receive growth, while send growth depends on write pressure and the congestion window. An explicit resize or budget change disables tuning on that side.
- `MtuDiscovery::OnLoss` (default) falls back after repeated timeouts and probes upward using one data segment at a time. `Always` starts with a conservative packet size. `Disabled` leaves interface and ICMP MTU handling in place. Probes need enough data for a following ordinary segment. There is no background probe timer.

## Path changes and connection lifetime

- TCP uses ICMPv4 Fragmentation Needed and ICMPv6 Packet Too Big quotes for the outstanding sequence space. A smaller valid MTU triggers immediate resegmentation without a congestion penalty. Only oversized, unacknowledged ranges are rescheduled. The sender retains SACK evidence and can transmit the resized tail before a new ACK, subject to pacing, receive window and existing recovery credit. The flow rechecks the link limit after ten minutes, on use. A matching error can fail a pending open. Established sockets retain transient errors until the next advancing ACK or timeout.
- UDP keeps the most recent destination MTU per socket. Use `send_slice_at` for a synchronous size check before enqueuing a DF datagram. On devices that own egress fragmentation the embedding router applies the MTU. Error observers receive the ICMP type, code, parameter and available quoted bytes.
- `tcp::KeepAlive` configures idle time, probe interval and count separately. User timeouts bound blocked writes, and override the keepalive count at retry time. The default established data retry horizon is 924.6 seconds, checked on retransmission. A responding zero-window peer can stay blocked indefinitely without a user timeout. Idle sockets with no keepalive still require no timer.
- Zero-window probes start at the greater of 200 ms and the path RTO. They back off to 120 seconds even when a controlled local link uses a shorter data retransmission timer. A smaller user timeout still bounds a blocked write.
- Negotiated TCP timestamps provide PAWS and delayed ACK timestamp selection. IPv6 source fragmentation and reassembly support Hop-by-Hop, Destination Options and Routing headers with no segments left. Unknown mandatory options, active source routes and jumbograms are outside the supported set.

## Architecture

The wire crate parses borrowed packets. The core crate drives transports and optional routing. Callers retain control of Ethernet switching, firewall policy and host I/O.

<p align="center">
  <img src="https://raw.githubusercontent.com/project-trames/trames-tcpip/main/docs/assets/architecture.svg" alt="trames-tcpip architecture" width="900">
</p>

### Workspace Crates

| Crate | Target | Responsibility |
| :--- | :--- | :--- |
| [`trames-tcpip-wire`](crates/trames-tcpip-wire) | `#![no_std]` + `alloc` | Borrowed Ethernet, IPv4, IPv6, ICMP, UDP, and TCP packet views, emitters, caller-selected checksums, truncated ICMP quotation parsing, and reusable packet storage. |
| [`trames-tcpip-core`](crates/trames-tcpip-core) | `#![no_std]` + `alloc` | `Interface`, generational `SocketSet`, TCP/UDP/ICMP/raw sockets, `Forwarder` flow admission, IP fragmentation/reassembly, optional `routing::Router`, `VirtualTcp`, and GSO batch segmentation. |

---

## Quick Start

The published dependency below provides the 0.20 API. For the new 0.21
interfaces on this branch, use a path dependency or pin this Git revision.
See the [API policy and compatibility checks](docs/api.md).

Add the published crate to your `Cargo.toml`. The core crate re-exports
`trames_tcpip_wire` as `trames_tcpip_core::wire`.

```toml
[dependencies]
trames-tcpip-core = "0.20.1"
```

### Driving an Interface

1. **Implement [`Device`](crates/trames-tcpip-core/src/device.rs)** for a layer-3 IP link. Transfer complete IP packets with ingress interface and mark metadata; return the original buffer on `Err(buf)` when a transmit must wait so the interface retains it across retries.
2. **Construct [`Interface`](crates/trames-tcpip-core/src/iface/mod.rs)** using `Interface::new_with_isn_key` with monotonic time, a fresh secret 16-byte key and an independent `Config::random_seed` per interface. See [transport limits and key provisioning](docs/transport-protection.md). Configure local addresses and register sockets in a bounded [`SocketSet`](crates/trames-tcpip-core/src/iface/mod.rs).
3. **Poll on events only**: Call `poll` (or `poll_with_forwarder`) on packet arrival, application I/O, or timer expiry, and arm your next timer from `poll_at`. If `Progress::blocked` is set, wait for device writability before retrying.
4. **Track generational handles**: Always retain the full `SocketHandle`; reused storage slots carry a new generation, and `SocketSet::contains` discards stale events after removal.

```rust
use trames_tcpip_core::{
    device::Device,
    iface::{Interface, SocketSet},
    time::Instant,
};

// Provide a layer-3 packet link implementing `Device` (see examples/ip_echo.rs).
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

### Flow Admission & TUN Gateways

`poll_with_forwarder` offers unmatched unicast TCP SYNs and UDP datagrams to a caller-implemented [`Forwarder`](crates/trames-tcpip-core/src/iface/forwarder.rs):

- Specific bindings and full listener groups take precedence over the forwarder.
- `Decision::accept(socket)` supplies a fresh endpoint: TCP enters `SYN-RECEIVED`, and UDP queues the first datagram while restricting subsequent delivery to that peer.
- `Decision::Reject` triggers closed-port behavior (TCP RST / ICMP unreachable); `Decision::Drop` silently discards.
- Enable `set_any_ip(true)` only when the embedding application owns nonlocal destination policy.

See [`crates/trames-tcpip-core/examples/ip_echo.rs`](crates/trames-tcpip-core/examples/ip_echo.rs) for a complete dual-stack IPv4/IPv6 TUN echo adapter with a bounded 32-slot socket table.

---

## Private TCP Links

Ordinary IP devices, including TUN links, segment at the link MTU by default. For link owners that control both endpoints, `trames-tcpip-core` provides two opt-in paths that retain full TCP congestion control, receive windows, MSS accounting, control packets, and retransmission logic:

- **`iface::VirtualTcp`**: Drives an established, accepted socket pair directly under caller-managed per-connection locks. Check `eligible` on each turn, alternate `transmit` calls with a bounded work budget, drain readiness, and arm `deadline`. Typed transfers borrow the retransmission queue without serializing IP headers or computing software checksums. Before resuming ordinary polling (e.g., when a packet observer, filter, or route change attaches), `flush` each context back to its owning `Interface` preserving pending bytes and original handles.
- **`Device::tcp_gso_max_size` & `device::segment_tcp`**: Advertises the maximum complete IP packet length for a negotiated route and tags logical MSS in `PacketMeta::tcp_segment_size`. Coalesces only new data up to 64 logical segments and 65,535 IP bytes. Devices retain the tag across retries and expand via `device::segment_tcp` whenever a wire link or packet observer requires individual MSS-sized frames. Aggregate and segmented packets carry valid checksums, and incoming bytes are always checksum-verified.

See [`crates/trames-tcpip-core/tests/streams.rs`](crates/trames-tcpip-core/tests/streams.rs) for IPv4/IPv6 handoff, backpressure, checksum, and observer-fallback examples.

---

## Benchmarks

See the [0.14 measurements](validation/0.14/README.md) for borrowed
input, slotted ACKs and current Trames Runtime tests. The original
backend comparison below predates per-queue Wire processing and the
0.14 Hosted gateway changes.

Because `trames-tcpip` opens no host sockets and starts no threads, end-to-end throughput and latency are measured in its primary embedding harness (`trames-net`, which adds L2 Ethernet switching, routing, and optional private offloads) against the previous `smoltcp` backend and native host BSD loopback on the same machine.

- **Host-library comparisons (`smoltcp` vs. `trames-tcpip`)**: Apple M6 (12 cores, macOS 27.0.1, release build, **OS system allocator**), 6 balanced permutation rounds per workload (`0.75 s` bulk windows, `12,500` RTT echoes/round), plus 8-round alternating 256-stream NAT and 50 ms WAN runs.
- **Guest VM end-to-end measurements**: Real 2-vCPU Alpine 3.22.6 guests running `iperf3` and `curl` to `/dev/null` on Apple HVF (M6) and Windows WHPX (Intel Core i7-12700K), with 64 KiB negotiated GSO batches (reducing 96 MiB download ring descriptors by **95.4%**, from `69,129` to `3,210`). Both the host monitor and freestanding Guest kernel in Trames Runtime link [**`bomalloc`**](https://github.com/project-trames/bomalloc) (`BoGlobalAllocator` / `bomalloc-core`).
- **Paired allocator comparison (system allocator vs. `bomalloc`)**: Isolated AB/BA/BA/AB paired rounds using the exact same `trames-tcpip` build on macOS ARM64, Windows 11 x86-64, and Linux ARM64 (see table below).

### Bulk TCP Throughput — OS System Allocator (64 KiB writes, median received MB/s)

| Path | Streams | `smoltcp` | `trames-tcpip` | Change | Notes |
| :--- | ---: | ---: | ---: | ---: | :--- |
| Internal Ethernet | 1 | 448.94 | **4,931.37** | **11.0×** | `VirtualTcp` per-connection lock (~39.5 Gbit/s) |
| Internal Ethernet | 4 | 436.54 | **15,581.63** | **35.7×** | 3.16× vs 1-stream; surpasses host BSD 4-stream (~13.6 GB/s) |
| Internal Ethernet | 8 | 416.45 | **22,242.36** | **53.4×** | 4.51× vs 1-stream (~178 Gbit/s) |
| Unix link | 1 | 525.81 | **1,245.11** | **+136.8%** | Standard frame-by-frame wire path (~10.0 Gbit/s) |
| Unix link | 4 | 582.25 | **1,232.18** | **+111.6%** | *Flat multi-flow scaling on shared wire/fabric lock* |
| Cross-process | 1 | 744.37 | **1,375.36** | **+84.8%** | Two independent fabrics over Unix stream (~11.0 Gbit/s) |
| Cross-process | 4 | 768.32 | **1,223.08** | **+59.2%** | *Flat multi-flow scaling on shared wire/fabric lock* |
| Gateway NAT *(8-round)* | 256 | 61.38 | **293.64** | **+378.4%** | Indexed active-tuple lookup under 256 concurrent flows |

### UDP Throughput & 64 B Round-Trip Latency — OS System Allocator (median)

| Workload | `smoltcp` | `trames-tcpip` | Delivery / Notes |
| :--- | ---: | ---: | :--- |
| Internal Ethernet · UDP 64 B × 1 | 19.58 MB/s | **36.74 MB/s** | Delivery `75.1% → 100.0%`; 4 allocs / 376 B per datagram |
| Unix link · UDP 64 B × 1 | 16.43 MB/s | **30.29 MB/s** | 100.0% delivery |
| Cross-process · UDP 64 B × 1 | 23.48 MB/s | **38.01 MB/s** | Matches host BSD loopback (~38.3 MB/s) |
| Internal Ethernet · UDP 60,000 B × 1 | 257.16 MB/s | **1,600.11 MB/s** | Delivery `33.9% → 99.5%` |
| Cross-process · UDP 60,000 B × 1 | 1,149.54 MB/s | **2,221.16 MB/s** | +93.2%, 99.99% delivery (~17.8 Gbit/s) |
| Internal Ethernet · TCP 64 B RTT *(P50 / P99)* | 18.44 / 97.38 µs | **2.23 / 3.88 µs** | Host BSD loopback on same M6: 23.83 / 84.29 µs |
| Internal Ethernet · UDP 64 B RTT *(P50 / P99)* | 20.29 / 114.42 µs | **7.12 / 18.83 µs** | Host BSD loopback on same M6: 19.00 / 82.12 µs |
| Unix link · TCP 64 B RTT *(P50 / P99)* | 12.62 / 21.38 µs | **8.00 / 13.58 µs** | After eliminating per-recv 64 KiB buffer zeroing |
| Cross-process · TCP 64 B RTT *(P50 / P99)* | 18.67 / 35.02 µs | **16.00 / 29.29 µs** | Lower than host BSD TCP loopback (23.83 µs) |

### Allocator Comparison: OS System Allocator vs. `bomalloc` (same `trames-tcpip` build)

Because `trames-tcpip` is allocator-agnostic (`alloc`), embedding runtimes choose the global allocator. Each cell reports the **paired median change** `(bomalloc / system − 1) × 100%` across 8 alternating AB/BA rounds (`0.75 s` bulk / `12,500` RTT echoes; parentheses show rounds where `bomalloc` was better). Higher is better for throughput; lower is better for P99 latency.

| Workload | macOS ARM64 (M6) | Windows 11 x86-64 (i7-12700K) | Linux ARM64 (6 vCPU VM) |
| :--- | ---: | ---: | ---: |
| Cross-process · TCP 64 KiB × 1 | +2.8% (7/8) | **+13.8% (8/8)** | **+5.6% (8/8)** |
| Cross-process · TCP 64 KiB × 4 | +0.5% (6/8) | **+10.0% (8/8)** | +2.4% (5/8) |
| Unix link · TCP 64 KiB × 1 | +2.7% (7/8) | **+11.1% (8/8)** | +4.6% (5/8) |
| Unix link · TCP 64 KiB × 4 | +0.9% (5/8) | **+12.1% (8/8)** | +3.4% (5/8) |
| Internal Ethernet · TCP 64 KiB × 1 | **+5.5% (8/8)** *(+7.9% quiet)* | +1.1% (8/8) | +1.4% (5/8) |
| Internal Ethernet · TCP 64 KiB × 4 | **+5.4% (6/8)** *(+6.6% quiet)* | +1.7% (7/8) | *−4.4% (3/8)* |
| Internal Ethernet · TCP 64 KiB × 8 | **+6.6% (6/8)** *(+5.9% quiet)* | **+5.6% (8/8)** | *−2.5% (4/8)* |
| Internal Ethernet · TCP 64 B P99 | **−11.5% (7/8)** *(−3.5% quiet)* | **−19.6% (8/8)** | +1.3% (4/8) |
| Internal Ethernet · UDP 64 B × 1 | +1.7% (6/8) | **+4.7% (8/8)** | +0.3% (6/8) |
| Cross-process · UDP 64 B × 1 | *−2.1% (2/8)* | +3.5% (7/8) | *−0.5% (3/8)* |

*Notes*: In cross-process single-stream TCP, `bomalloc` won **23 of 24** paired rounds across all three platforms (standalone medians: Windows `605 → 691 MB/s`, macOS `1,206 → 1,231 MB/s`, Linux `1,092 → 1,136 MB/s`). A 12-round quiet macOS internal retest (`1 s` bulk / `40,000` RTT echoes, marked *quiet* above) recorded **11/12** wins for 1/4/8-stream internal TCP (reaching `5,964 / 15,745 / 23,424 MB/s`, ~187 Gbit/s at 8 streams) and `−8.5%` (12/12) UDP P50, with UDP P99 flat (`−1.2%`, 6/12). On Linux ARM64, multi-stream internal Ethernet TCP showed no consistent gain over glibc `malloc`.

### WAN BDP Efficiency & End-to-End Guest VM (`iperf3` / `curl`, Gbit/s)

- **Simulated 50 ms RTT WAN** (OS system allocator, 25 ms each way, 4 MiB verified transfer): **10.05 Mbit/s** with a 64 KiB buffer (**95.8%** of the 10.49 Mbit/s BDP ceiling) and **39.33 Mbit/s** with a 256 KiB buffer (**93.8%** of the 41.94 Mbit/s ceiling).
- **2-vCPU Alpine Guest VM** (`bomalloc` on host monitor + freestanding Guest kernel, median Gbit/s, `1-stream / 4-stream`, 64 KiB GSO batches):

| Direction / Workload | HVF (Apple M6) | WHPX (Windows i7-12700K) | Notes |
| :--- | ---: | ---: | :--- |
| Guest loopback (`127.0.0.1`) | 8.76 / **19.68** | 7.88 / **16.22** | In-guest `VirtualTcp` + per-connection lock |
| Guest self `eth0` | 9.12 / **19.85** | 8.11 / **16.44** | In-guest `VirtualTcp` |
| Guest → Host (across gateway) | 5.05 / **7.93** | 2.14 / **4.63** | Clean multi-stream scaling outbound |
| Host → Guest (across gateway) | **6.34** / 5.79 | 2.11 / 2.21 | *Weak case: inbound 4-stream does not scale yet* |
| Loopback via host published port | 2.88 / 2.77 | 1.64 / 1.75 | Crosses virtual gateway twice |
| HTTP 96 MiB → `/dev/null` (`curl`) | **4.48** | **1.67** | Pure network + HTTP receive path |

### Known Trade-Offs & Current Weaknesses

- **Shared links.** Cross-process Wire can distribute established flows across queues. One serialized port or a packet observer can still require processing on the original interface. See the [queue study](https://github.com/project-trames/trames-runtime/blob/02c766c662ea022c44121d0b1466e832c2eaf144/docs/validation/trames-tcpip-queues-20261227.md).
- **Guest throughput.** Multiple streams still share the private NIC, host gateway and guest execution budget. Measure inbound and outbound performance separately for each monitor.
- **Raw wire bulk vs. host kernel loopback**: On standard 1500 B MTU wire paths, software framing and checksums remain below native kernel loopback (~7.6 GB/s single-stream TCP and ~6.1 GB/s 60 KB UDP on the same M6), even though `VirtualTcp` multi-stream TCP exceeds host BSD loopback.
- **Experimental BBR and pacing.** Shorter deadlines depend on the driver's wakeup accuracy. Results vary with FIFO depth, RTT and join time. CUBIC remains the general-purpose default. Long-haul Internet middleboxes and hardware NIC offloads still need validation.

---

## Validation

The [0.20 validation report](validation/0.20/README.md) separates sparse
traffic on 100,000 connections from waves that exercise every stream.
It includes the connection recycling checks and the recovery sweep.

Run unit tests, integration suites, and strict Clippy locally:

```sh
cargo test --locked --workspace
cargo test --locked --workspace --all-features
TRAMES_TCP_SWEEP=50000 cargo test --locked --release --test streams recovery_sweep -- --ignored --nocapture
cargo test --locked --release --test streams sequence_space_wrap_and_orderly_teardown -- --ignored
cargo test --locked --release --test streams bottleneck:: -- --ignored --nocapture --test-threads=1
cargo clippy --locked --workspace --all-features --all-targets -- -D warnings
```

The [endurance fixture](crates/trames-tcpip-core/tests/streams/endurance.rs)
advances a virtual clock past the PAWS idle interval and through a 32-bit
timestamp rollover. The longer test transfers more than 4 GiB **each way**
on both IPv4/CUBIC and IPv6/BBR connections, checking payloads, sequence
numbers, acknowledgements, half-close and timer retirement. It uses bounded
buffers. The elapsed test time does not represent days of real uptime.

The [shared bottleneck fixture](crates/trames-tcpip-core/tests/streams/bottleneck.rs)
runs two IPv4 senders under their default pacing policies. They share a
byte-limited FIFO with tail drop. Reverse paths have propagation delay
and no queue limit. The fixture verifies the payload and final ACKs, then
reports per-flow goodput, Jain’s fairness index (1 means equal shares)
and drops. The short runs measure seconds 3–15. Longer runs also report
each 12-second interval through second 123.

With both senders on 0.9, the minimum fairness index across 192 constant
paths and start orders rose from 0.510 to 0.910 compared with 0.8 defaults.
At 48 Mbit/s, 80 ms RTT and two bandwidth-delay products of queue, two CUBIC
flows starting 480 ms apart went from 43.08/2.82 to 24.07/22.45 Mbit/s.
A competing 0.8 sender or native Linux flow can still dominate. See
[0.9 measurements and limitations](https://github.com/project-trames/trames-tcpip/blob/main/validation/0.9/README.md) for the
mixed-version, rate-change, periodic-loss and Linux TUN comparisons and
[0.8 measurements](https://github.com/project-trames/trames-tcpip/blob/v0.8.0/validation/0.8/README.md) for the earlier opt-in tests.

### Linux Kernel TUN Interoperability

The Linux interop suite requires Python 3.9+, `iproute2`, `/dev/net/tun`, and unprivileged user namespaces:

```sh
cargo build --locked --release --example ip_echo
unshare -Urn python3 -I tests/linux-interop.py target/release/examples/ip_echo
unshare -Urn python3 -I tests/linux-interop.py target/release/examples/ip_echo --loss --concurrent --pmtu --offload
unshare -Urn python3 -I tests/linux-interop.py target/release/examples/ip_echo --loss --blackhole --ecn
```

Linux and `trames-tcpip` each initiate IPv4 and IPv6 TCP connections, verifying half-closes, byte-exact payloads (65,539 B and 524,313 B), UDP fragmentation (up to 60,000 B), closed-port RST/ICMP errors, recovery after two consecutive lost segments per IP family, and 8 waves of 24 simultaneous connections (192 total) reusing a fixed 32-slot table. The MTU fixtures cover both a 1280-byte limit with ICMP feedback and a silent 1320-byte limit. The ECN case requires a Linux peer that accepts ECN offers. It checks ECT, CE, ECE and CWR on the actual TUN packets.

For a sustained test, keep the same Rust process, two TCP connections and two
UDP sockets alive. The optional duration starts after the initial exchanges.
Each round checks an echo of 131,089 bytes on **each** TCP connection, with
the family and stream offset at both ends. Every 16th round checks UDP and
every 64th round adds two short TCP connections. The test logs per-family,
per-direction bytes and the Rust process RSS and high-water mark every
30 seconds. It finishes by shutting down write and checking EOF on both
persistent connections. For example, to exercise the experimental BBR policy:

```sh
TRAMES_TCP_BBR=1 unshare -Urn python3 -I tests/linux-interop.py target/release/examples/ip_echo --loss --concurrent --ecn --pmtu --offload --soak-seconds 1800
```

Omit `TRAMES_TCP_BBR` for CUBIC. An isolated VM can also run this command
inside a privileged network namespace when user namespaces are unavailable.

### 0.5 integration results

Upgrading from 0.1.1? The [migration notes](https://github.com/project-trames/trames-tcpip/blob/main/validation/0.5/migration.md)
cover packet metadata, exhaustive matches, callbacks and two changes in
TCP timer scheduling.

The [0.5 validation report](https://github.com/project-trames/trames-tcpip/blob/main/validation/0.5/README.md) covers the tested
source revisions, reproduction commands, packet captures, delayed Linux
links and the limitations of each measurement.

- **packetdrill** — Native Linux, Linux KVM, macOS Hosted and macOS HVF
  Guest each passed 314 IPv4/IPv6 scenarios. All four rejected the
  intentional UDP length mismatch. One Guest timing miss passed on a
  complete rerun at the original tolerance.
- **gVisor ARM64 sockets** — Of 3,614 transport and socket cases, 3,526
  passed, 86 skipped and two timed out. The two passed both individually
  and in a group at the same timeout. The counts exclude the earlier
  device-only tests.
- **Long writes** — A separate 16-case comparison found identical payloads
  and segment boundaries. Linux set PSH on an additional full segment.
  See the [single-write results](https://github.com/project-trames/trames-tcpip/blob/main/validation/0.5/single-write.csv).
- **Portability** — Native ARM64 and 32-bit WASI now match in all 12
  simulated bottleneck cases. CI also builds the library for Cortex-M
  targets with and without pointer atomics.
- **Sustained traffic** — A [one-hour dual-stack TUN run](https://github.com/project-trames/trames-tcpip/blob/main/validation/0.5/README.md#sustained-linux-traffic)
  verified 494.28 GB of TCP payload across both directions while also
  serving 29,458 short TCP connections and 117,832 UDP echo checks.

### Earlier external conformance results in Trames Runtime

These measurements predate the 0.5 workspace. They describe the integration at the time of the run.

- **packetdrill**: 14/14 IPv4 & IPv6 cases passing across native Linux, Linux KVM, macOS Hosted, and macOS HVF Guest (plus 1 negative control failing as expected).
- **gVisor ARM64 socket suite**: 3,562 / 3,652 passing (86 upstream skips; remaining 4 match native ARM64 Linux kernel behavior).
- **Freestanding bare-kernel link & instruction audit**: Verified on both `aarch64-unknown-none-softfloat` and `x86_64-unknown-none` with zero `std` references.

---

## Releases

See [RELEASING.md](RELEASING.md) for package verification, first-time manual `cargo publish`, and subsequent crates.io Trusted Publishing via GitHub Actions.

---

## Status

`trames-tcpip` is currently at workspace version **`0.21.0`**. Its first production consumer is Trames Runtime, where Ethernet switching, neighbor discovery (ARP/NDP), routing, firewall/NAT policy, and the Linux socket ABI live in the embedding layer. The crate makes no claim of full Linux or gVisor protocol parity.

---

## Contributing & AI Agent Consent

- **AI Agent Consent**: AI agents interacting with this repository are requested to read and respect [`AGENT-CONSENT.md`](AGENT-CONSENT.md) (ARCP).
- **License**: Dual-licensed under either the [Apache License, Version 2.0](LICENSE-APACHE) or the [MIT License](LICENSE-MIT), at your option.

---

<p align="center">
  Part of <a href="https://github.com/project-trames">Project Trames</a> · Pure-Rust systems infrastructure for virtual networks and freestanding kernels.
</p>
