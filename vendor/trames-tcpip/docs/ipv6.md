# IPv6 host configuration in 0.10

The default build supports static IP interfaces. `ethernet` adds the Ethernet
endpoint. `autoconf` includes Ethernet and adds a host client. All three use
the same transport implementation. No feature creates a thread, opens a host
socket or changes host routes or DNS settings.

## Choose an address configuration

| Network | Caller setup |
| --- | --- |
| Static addresses | Populate `Interface::update_ip_addrs`, or call `Port::configure` for Ethernet |
| Router advertisements and SLAAC | `Client::new` with a nonzero `Settings::interface_id` |
| Follow the router's M and O flags | `Client::with_ipv6` and `Dhcpv6Mode::Auto` |
| Always request IA_NA addresses | `Dhcpv6Mode::Stateful` |
| Request resolver settings only | `Dhcpv6Mode::Stateless` |
| Temporary SLAAC addresses | Set `Ipv6Options::temporary` and supply fresh random identifiers |
| IPv6 only | Set `Settings::dhcp_v4` to `false` and omit static IPv4 addresses |

Existing `Settings` literals still work. Use `Ipv6Options::default()` to keep
both new services disabled. See the [compiled example](../crates/trames-tcpip-core/src/ethernet/autoconf/mod.rs)
and the [Linux TAP fixture](../crates/trames-tcpip-core/examples/ip_echo.rs).
The port must support an IP MTU of at least 1280 bytes for IPv6. Its record
limit also bounds the dynamic tables. Budget room for simultaneous addresses,
including deprecated ones in use by older flows.

## Drive the link

1. Configure the port with static addresses, gateways and on-link prefixes.
   Construct the client once per link. The client owns the interface address
   list and republishes the static configuration with any dynamic entries.
2. Call `client.advance(now, &mut iface)` before receiving frames, then
   `client.ingest(frame, meta)` for each complete Ethernet frame. Call
   `advance` again to publish changes before starting new connections.
3. Pass the client as the `Device` to `iface.poll`. If another device wraps
   the client, forward `ipv6_mtu` as well as `mtu`. A valid router MTU affects
   TCP MSS and datagram sizing on IPv6 only. The effective limit is also
   bounded by any smaller learned path MTU.
4. Submit `front()` to the driver. Call `complete()` only after a successful
   write. Duplicate detection and DHCPv6 retry intervals start on completion.
   Continue accepting control traffic on backpressure. Wake on driver
   readiness or the earliest of the client and interface deadlines. After
   a blocked write, advance the clock and read `front()` again before retrying.
   An expired lease or a route change can invalidate the old frame. Recheck
   deadlines after completing output. Lifetimes continue while writes block.
5. On a link change call `restart(now, &mut iface, fresh_seed)`. It discards
   dynamic state, neighbor and driver queues, pending interface output and
   fragment reassembly. Static configuration and caller-owned sockets remain.
   The application still owns outstanding socket data and connection teardown.
   To change identity or static settings, construct a new client on a new port.

`advance` returns whether the published configuration changed. Read
`dns_servers()` and `search_domains()` after a change. DHCP values precede
RA values, duplicates are removed, and names use DNS presentation format
without a trailing dot. The caller chooses which resolver data to trust.
With [`dns`](dns.md), `dns::Config::from_client` takes a snapshot of both
lists. Reset the resolver when the network or trusted lists change.

## Source and next-hop selection

Explicit binds retain their chosen address while it is valid. With IPv6
autoconfiguration active the client drops outgoing data from an expired or
unassigned IPv6 source and counts it in `Stats::no_route`. A deprecated
address stays usable for existing traffic. For an unbound send, supply only
usable addresses on the chosen egress device. `iface::select_ipv6_source`
compares exact match, appropriate scope, deprecation, association with the
selected router, matching address label, temporary preference and common
prefix length, in that order. The common prefix is capped at the source
prefix length. The first candidate wins ties. This implements the single-link
source rules of [RFC 6724](https://www.rfc-editor.org/rfc/rfc6724#section-5).
It does not sort a list of DNS destinations or implement Mobile IPv6.

The client handles [router preferences and route information](https://www.rfc-editor.org/rfc/rfc4191)
including a `::/0` Route Information Option overriding the RA header for that
router. On-link status and autonomous address creation are independent.
For off-link destinations, the client first selects a reachable route by
longest prefix. When the source is known, equal-length matches prefer a
router advertising that source prefix, even with both L and A clear
([RFC 8028](https://www.rfc-editor.org/rfc/rfc8028#section-3.2)). Router
preference and a stable address tie-break resolve remaining ties. A failed
router loses to an available alternative.
Queued packets are checked against the new route before transmission.
The client retries a skipped preferred router only on actual demand. If all
matching routers failed, it tries the most specific preferred route again.
A solicited advertisement or upper-layer confirmation can restore knowledge
of reachability. Pass a confirmed neighbor address to `Client::confirm`.

`port().next_hop(destination)` looks up a unicast neighbor before source
selection. Use `port().next_hop_from(source, destination)` to see the
actual next hop of a bound socket or reply.
`port().config().gateway_v6` exposes the selected default. The source policy
uses live prefix advertisements from the selected next hop, as required by
[Rule 5.5](https://www.rfc-editor.org/rfc/rfc10076#section-3.2). An autonomous
prefix without L produces no connected route. An IA_NA is a /128 assignment.
A router can independently announce either prefix as on-link.

## DHCPv6 and temporary addresses

Use a persistent DUID including the type field and a stable IAID unique to
the interface. Supply unpredictable transaction IDs. Repeated transmissions
of one message reuse its ID. In automatic mode M requests addresses, O alone
requests other information, and a later M can upgrade the exchange. Clearing
a flag does not abandon a live lease. A restart reacquires configuration.

The [DHCPv6](https://www.rfc-editor.org/rfc/rfc9915) client supports the
four-message exchange and one IA_NA with multiple addresses. It limits the
association to what fits in a single renewal at the minimum IPv6 MTU, with
space for both client and server identifiers. It checks the DUID, IAID,
transaction and server, collects offers, renews at T1 and rebinds at T2.
`dhcpv6_state()` reports exchange progress. `dhcpv6_leases()` lists usable
addresses only after duplicate detection. Conflicting addresses are declined
individually. A valid lifetime of zero withdraws the named address.
Information-only replies use the information refresh timer. DHCPv6 supplies
no default router. Prefix delegation, persistent lease recovery, Rapid
Commit, Reconfigure, relay and server operation are outside this client.

For [temporary addresses](https://www.rfc-editor.org/rfc/rfc8981), provide
a callback backed by a secure random source. The timer seed is never used
as an interface identifier. Temporary addresses are capped at two days of
validity and one day of preferred use with randomized desynchronization,
and are also subject to the prefix lifetimes. Rotation starts before
deprecation to allow duplicate detection. A replacement becomes preferred
only after that check. Old addresses remain valid until expiry. Set
`prefer_temporary` to `false` to prefer stable sources for new connections.
`is_temporary` reports published temporary addresses. Missing randomness or
three consecutive generation or duplicate failures stop generation for that
prefix. Inspect `temporary_failures()` and `conflicts()` for diagnostics.
