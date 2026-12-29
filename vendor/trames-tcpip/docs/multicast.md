# Multicast listeners

Enable `multicast` on `trames-tcpip-core`. Use it independently on an IP
device, with `ethernet` for a single Ethernet port, or with `autoconf`
for address lifetimes and duplicate detection. It requires only `alloc`.
The wire codecs are available in `trames-tcpip-wire::multicast`.

## Receiving UDP

```rust
use trames_tcpip_core::{
    iface::{Interface, SocketSet},
    multicast::Filter,
    socket::udp,
    storage::PacketQueue,
    time::Instant,
};
use std::net::IpAddr;

let now = Instant::ZERO;
let mut iface = Interface::new(Default::default(), now);
iface.enable_multicast(5);
let mut sockets = SocketSet::new(vec![]);
let mut listener = udp::Socket::new(PacketQueue::new(64, 65536), PacketQueue::new(8, 8192));
listener.bind(5353).unwrap();
listener.set_multicast_all(false);
let v4: IpAddr = "224.0.0.251".parse().unwrap();
let v6: IpAddr = "ff02::fb".parse().unwrap();
listener.join_multicast(v4).unwrap();
listener.join_multicast(v6).unwrap();
let sender: IpAddr = "192.0.2.8".parse().unwrap();
listener.set_multicast_filter(v4, Filter::include([sender])).unwrap();
let key = sockets.add(listener);
assert_eq!(iface.poll_at(now, &mut sockets), Some(now));
// Supply addresses and drive iface.poll(now, device, &mut sockets).
sockets.get_mut::<udp::Socket>(key).leave_multicast(v4).unwrap();
```

One `Interface` represents one egress link. Use an independent interface
and socket table per link, or use `Host` directly in a multi-link router.
The first socket membership implicitly enables link zero. Set a real
interface index before polling to scope receive filters, supply missing
ingress metadata and enable solicited-node listeners before any UDP join.
A nonzero `set_ingress_device` must match that index. Link-level joins
on `Interface` are useful for raw sockets and aggregate with UDP interests.

- `Filter::include` allows only the given sources. An empty list leaves.
  `Filter::exclude` allows the complement. An empty exclusion joins all
  sources. Duplicates collapse. A filter update replaces the previous
  interest atomically. For source-specific groups in `232/8` or `ff3x::/32`
  use INCLUDE with explicit sources. An embedder that needs Linux-style
  any-source joins in those ranges can construct a standalone `Host` with
  `Host::with_ssm_policy(seed, SsmPolicy::AllowAnySource)`. UDP sockets
  managed by `Interface` keep the stricter source requirement.
- All interested sockets on a port can receive a datagram, including
  sockets sharing a reuse group. Matching checks the bind, peer and device.
  The default `multicast_all` allows delivery to an otherwise matching
  socket without an explicit subscription when the link accepts that
  group and source. An explicit filter always applies.
- The link allows a source if at least one listener wants it. The
  all-hosts and all-nodes addresses are permanent. Local filtering remains
  active when communicating with an older querier.
- Each receiver has its own filter, wakeup, record limit and payload limit.
  `recv_shared` returns a reference-counted payload and metadata. `recv`
  returns an owned buffer and copies only when another owner remains.
  A truncating filter keeps just its own prefix. UDP offload aggregates
  split into individual datagrams before fan-out.
- `set_multicast_source` selects an IPv4 or IPv6 source on the chosen
  interface. Use an unspecified address to clear that family's selection.
  Per-message metadata takes precedence. The embedding application owns
  egress routing and must supply valid local addresses. A group bind is
  never used as a source.
- TTL and hop limit default to one. Use `set_multicast_hops` or override
  an individual packet through `PacketMeta`. Zero and IPv6 interface-local
  scope prevent wire transmission. Local delivery defaults to on and
  runs once before the first device write. Turn it off with
  `set_multicast_loop(false)` if the device reflects frames.

## Scheduling and link changes

Drive the usual `poll` and `poll_at` loop, including after joins, filter
updates, socket removal and address changes. Poll reconciles subscriptions
before accepting packets. Mutable socket borrows only invalidate the
aggregate when the membership or device actually changes. No periodic
scan or background thread is needed. A driver that cannot accept a report
retains the work in the host. Resume on writable readiness. As with other
transmissions, a frame accepted by a driver is now the driver's responsibility.

The host sends state changes and retransmits with jitter. It keeps source
changes separate from pending current-state responses. General responses
are spread across the response window. The initial robustness is two and
modern queries can update it. IGMPv1/v2 and MLDv1 compatibility is tracked
independently per family, including last-reporter behavior. Call
`set_multicast_compatibility(false, now)` for modern-only networks.
Older protocols cannot signal a source list to the upstream router.

Each generated modern message carries one record. Long INCLUDE, ALLOW and
BLOCK lists split to fit the MTU. EXCLUDE lists are truncated on the wire
and remain complete locally. Select normal IP link MTUs. A device too
small for even one record reports backpressure until its MTU is corrected.

`update_ip_addrs` maintains solicited-node membership even when multiple
IPv6 addresses map to the same group. The address client also tracks
tentative SLAAC, temporary and DHCPv6 addresses. MLD can report with an
unspecified source before a link-local address is usable. The host
advertises again after source acquisition. `Client::restart` flushes stale
link state and retains socket interests. Custom drivers should clear old
frames, update addresses and call `restart_multicast(seed)` on link change.

## Embedding a multi-link host

For each layer-three link, configure a `multicast::Host` with local
addresses and submit aggregated listeners via `replace_filters`. Use
`Filter::merge` to combine interests. Pass only locally addressed control
packets received on that link to `ingest`. The parser checks IP framing,
TTL or hop limit, Router Alert, checksums and declared records. Wake at
`deadline`, call `advance` for timer expiry, and call `dispatch` with the
link MTUs and a submission callback. A rejected packet leaves the source
cursor and retransmission count intact. Use `accepts` for link admission
and the socket filter for each receiver. `udp::Fanout` expects a checksum-
validated UDP datagram and applies per-receiver filtering and queue limits.

Multicast routing, PIM, bridge snooping and querier election are outside
the host implementation. The [0.11 checks](../validation/0.11/README.md)
and [example](../crates/trames-tcpip-core/examples/multicast.rs) exercise
UDP transport on the mDNS and SSDP groups. Enable [`mdns`](dns.md) for
multicast DNS and DNS-SD. SSDP message handling stays with the application.

Protocol references include [IGMPv3](https://www.rfc-editor.org/rfc/rfc9776.html),
[MLDv2](https://www.rfc-editor.org/rfc/rfc9777.html),
[source-specific membership](https://www.rfc-editor.org/rfc/rfc4604.html)
and the [source filter API](https://www.rfc-editor.org/rfc/rfc3678.html).
