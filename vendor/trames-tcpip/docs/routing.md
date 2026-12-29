# Multiple interfaces and IP routing

Enable `routing` on `trames-tcpip-core`. It works with `no_std` and `alloc`
and adds no external dependency. A single-interface application can keep
driving `Interface` directly.

## Ownership and a first route

Each [`routing::Link`](../crates/trames-tcpip-core/src/routing/mod.rs)
owns a driver, an `Interface` and a `SocketSet`. Attach links under distinct
nonzero indices. Give every interface its own entropy seed and use the
same monotonic clock for all links. Keep socket handles paired with the
link that issued them. Two links can have the same handle, port number,
IPv6 link-local address and neighbor IP.

`Batch`, `Loopback`, `ethernet::Port` and `ethernet::autoconf::Client`
implement `routing::Driver`. A point-to-point device can use
`impl Driver for MyDevice {}`. For a multiaccess network implement
`transmit_via` so the link resolves the supplied next hop while preserving
the packet's destination. `Box<dyn Driver>` allows mixed driver types.
The [compiled example](../crates/trames-tcpip-core/src/routing/mod.rs)
uses two IP queues. The [Ethernet example](../crates/trames-tcpip-core/examples/routing.rs)
uses two ports with different MTUs.

```rust
use trames_tcpip_core::routing::{Action, Query, Route, Rule};

// Assume interface 2 owns 192.0.2.10/24 and interface 3 owns 198.51.100.10/24.
router.add_route(Route::default_via(2, "192.0.2.1".parse().unwrap(), 50))?;
router.add_route(Route::default_via(3, "198.51.100.1".parse().unwrap(), 100))?;
router.add_route(Route {
    table: 7,
    ..Route::default_via(3, "198.51.100.1".parse().unwrap(), 0)
})?;
router.add_rule(Rule {
    mark: 0x20,
    mask: 0xf0,
    ..Rule::new(100, Action::Lookup(7))
})?;

let q = Query::new("203.0.113.5".parse().unwrap());
assert_eq!(router.lookup(now, q)?.index, 2);
assert_eq!(router.lookup(now, q.marked(0x23))?.index, 3);
```

## Lookup order

1. `Query::on(index)` constrains the output device. Supply an explicit
   index for link-local addresses, multicast and limited broadcast.
   `Query::from(address)` constrains a local source to its owning link.
   A transit lookup includes the original source and an ingress index.
2. Rules run in increasing priority order. Each priority is unique.
   Source, destination, input index, bound output index and masked mark
   selectors are combined. A source selector needs a known source.
   A table miss continues to the next rule. `Blackhole` drops silently,
   `Prohibit` rejects administratively and `Unreachable` indicates no route.
3. The last lookup uses `MAIN` (254). It includes interface prefixes,
   Ethernet on-link and default routes, live DHCP and IPv6 router discovery
   state, and explicit main-table routes. Other tables contain explicit
   routes. Expired routes, suspended interfaces and unavailable preferred
   addresses are skipped. `Router::routes` enumerates the explicit entries.
4. Longest matching prefix wins, then lower metric, then lower interface
   index. An explicit route wins a complete tie with an automatic one.
   `Link::metric` controls automatic routes. An explicit route carries
   its own metric. Static lookup probes only populated prefix lengths and
   allocates no memory. Equal-cost traffic is deterministic.
5. A local source bind takes priority over the route's preferred source.
   IPv4 prefers an address on the gateway's subnet for off-link traffic.
   IPv6 uses the [single-link source rules](ipv6.md) and the selected
   next hop's advertised prefixes. Transit preserves source and destination.

`Route::direct` and `Route::via` clear host bits. The identity of a static
entry is its table, network prefix, metric and interface. `add_route`
rejects duplicates. `replace_route` validates before changing the entry.
`remove_route` removes by identity. Gateways must be on the link, including
link-local routers or a driver-supplied on-link prefix. Set `on_link` to
declare an otherwise off-subnet peer directly reachable. There is no
recursive gateway lookup.

## Local sockets and link changes

Call `Router::outbound(now, query)` before a new active open. Use the
returned owner and `path.source` for `tcp::Socket::connect`, set the
socket mark to the query mark and insert it into that owner's socket set.
Use one listener per participating link for a shared service. A UDP sender
can pass `path.mtu` to `send_slice_at` for a synchronous DF size check.
Unbound UDP and ICMP sends on the link consult its route for a source.
Explicit packet sources must still belong to that link at dispatch.
TCP segments and UDP datagrams use the smaller of the device, route and
applicable learned transport MTUs.

`down(index)` suspends the link and clears IP queues, driver state and
reassembly. `up(index, now, seed)` restarts acquisition. New lookups may
use a backup route. Existing sockets remain with their owner and elapsed
time counts toward their timers when the link resumes. Close sockets and
discard application-level queued data when moving to an unrelated network.
`detach(index)` returns the suspended link and removes static entries and
rules naming that index. Call `up` after attaching a suspended link again.

Multicast membership, IGMP, MLD and mDNS are local to each link. With the
`multicast` feature, the router supplies the attached index when a socket
subscription automatically enables membership tracking. Keep one mDNS
endpoint per link. Renew resolver configuration after lease changes.

## Poll loop and backpressure

1. Call `advance(now)` before ingesting Ethernet control frames or consulting
   time-dependent driver state. Feed frames to the corresponding port or
   client. Use `poll(now)` to publish learned routes and process input,
   timers, local sockets and output. Feed ordinary IP packets to a layer-3
   driver. Expand offload aggregates before transit.
2. Drain driver output independently. Acknowledge only accepted frames.
   A driver returning `Err(bytes)` must return the original buffer.
   `Link::blocked` identifies which driver needs writable readiness.
   Continue serving other links and ARP or NDP on the blocked one.
3. Poll again on application work, readable or writable events, or the
   earliest `poll_at(now)` deadline. A quiet router has no periodic timer.
   Application protocols such as [DNS](dns.md) can have additional deadlines.

`Router::with_limits(capacity, batch)` bounds three queues independently
per link. Local senders see backpressure. Overflow on local ingress or
transit drops the arriving packet and increments `queue_drops`. Ingress
order rotates. Local and transit output alternate when both are ready.
A blocked datagram and the remaining fragments stay on the selected link.
The router checks live policy again before handing a queued packet to the
driver. An invalidated path can discard an unsent suffix. Replacing a
gateway on the same link can change the next hop. After driver acceptance,
the driver owns neighbor resolution and queued frames. Use `down` before
changing the physical network and discard outstanding backend writes.

## Forwarding boundaries

Forwarding defaults to off. Set `link.forwarding.ipv4` or
`link.forwarding.ipv6` on each **ingress**, or use `Forwarding::BOTH`.
Local unicast is delivered only on the owning link. Loopback, link-local,
group delivery, directed broadcast and traffic claiming a local unicast
source do not cross links.

The [IPv4 path](https://www.rfc-editor.org/rfc/rfc1812#section-5.2)
checks the header checksum, consumes one TTL and can split a fragment
again while preserving ID, byte offsets, copied options and the original
more-fragments flag. DF causes a fragmentation-needed error. The
[IPv6 path](https://www.rfc-editor.org/rfc/rfc8200#section-5) consumes one
Hop Limit and reports Packet Too Big. Only the source fragments IPv6.
Reassembly belongs to local delivery.

Errors use a reverse route and quote the unchanged input. The router
limits diagnostics per ingress to a burst of ten and replenishes one
credit per 100 ms. It suppresses errors in response to errors, noninitial
fragments and unrouteable replies. See the
[ICMPv6 error rules](https://www.rfc-editor.org/rfc/rfc4443#section-2.4).
The [Linux fixture](../validation/0.13/README.md) checks error delivery
through native UDP sockets.

The module implements unicast forwarding within the wire parser's
supported header set. It does not implement dynamic routing protocols,
router advertisement origination, redirects, source routing, multicast
routing, NAT, firewall hooks, Ethernet switching or the Linux netlink ABI.
The embedding application retains host networking policy and I/O.
