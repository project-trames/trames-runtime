# Name resolution and service discovery

Use the features on `trames-tcpip-core`. The default endpoint allocates no
resolver, cache or multicast listener. Both crates use `no_std` with `alloc`.
The embedding application owns the clock, entropy, interfaces and sockets.
The library opens no host sockets, reads no host configuration and starts no
background task.

| Feature | What the caller gets |
| --- | --- |
| Wire crate, always available | DNS labels, questions, typed records, compressed messages and TCP framing |
| `dns` | Stub resolver, UDP and TCP adapter, Happy Eyeballs TCP connections |
| `dns,autoconf` | Resolver configuration from the [address client](ipv6.md) |
| `mdns` | Includes `dns` and [`multicast`](multicast.md), adds link-scoped browsing and publication |

The [Unix example](../crates/trames-tcpip-core/examples/dns.rs) connects
these pieces to one Ethernet port. The [Linux test](../validation/0.12/README.md)
provides a peer in an isolated namespace.

## Messages

`wire::dns::Name` is an absolute sequence of length-prefixed labels. Parsing
accepts a trailing dot, escaped literal characters and decimal `\DDD` octets.
ASCII comparison ignores case. `encoded()` and `labels()` preserve the original
bytes. Use `kind.prepend(instance.as_bytes())` for a literal service label
such as `Office.2` and `Name::reverse(ip)` for a PTR owner. Applications handle
internationalized host name conversion before constructing a wire name.

`Message::parse` validates complete sections and expands backward compression
pointers into owned names. `Question::single` accepts a complete question
even if a later record was cut off. `Question::matches_reply` checks QR,
opcode, transaction ID, class, type and name for a standard single question.
Check the peer and transport separately. `encode_response(limit)` keeps
complete records and sets TC on overflow. `frame` prefixes a TCP message
and `stream_message` borrows the first complete body. Consume exactly two
prefix bytes plus that body's length once accepted. Keep incomplete input.

The codec handles A, AAAA, CNAME, PTR, SRV, TXT, NS, MX, SOA and NSEC.
Unrecognized data stays opaque. Relocate it only when its format permits
that. NSEC exposes a type bitmap for local negative answers and performs
no signature validation. The high class bit remains intact for mDNS.

## One resolver per network

```rust
use trames_tcpip_core::{
    dns::{Config, Resolver, Sockets, rr},
    iface::SocketSet,
    time::Instant,
};

let now = Instant::ZERO;
let mut set = SocketSet::new(Vec::new());
let cfg = Config::from_servers(&["192.0.2.53".parse().unwrap()]);
let mut resolver = Resolver::new(cfg).unwrap();
// Example seed. Supply randomness from the platform in a real application.
let mut transport = Sockets::open(&mut set, 1234).unwrap();
let token = resolver.lookup(now, "host.example.".parse().unwrap(), rr::AAAA).unwrap();
```

1. Drive device input and `Interface::poll`. Call
   `transport.drive(now, &mut resolver, &mut iface, &mut set, random)`
   after receive readiness and when due. The callback supplies fresh random
   `u16` values for transaction IDs and ephemeral port offsets. The adapter
   owns its UDP socket and any short-lived TCP sockets in this set.
2. `resolver.take(token)` yields an answer or terminal error exactly once.
   `None` means pending or already consumed. Cancel abandoned tokens. Completed
   results occupy slots until taken or cancelled, including cache hits.
3. Poll the interface again for queued output and honor device backpressure.
   Combine `transport.poll_at(now, &resolver)` with interface, port, connection
   and application deadlines. Wait on readiness when output is blocked.
4. Call `transport.close(&mut set)` before replacing the socket set or link.
   Use `resolver.reset(new_config)` to invalidate answers and report
   `NetworkChanged` on old tokens. Call `Connect::poll` or `cancel` to remove
   active connection attempts. Reopen sockets on the new link.

Transport owners can instead call `advance`, `dispatch`, `receive` and `failed`
directly. The callback sees one raw DNS message and either UDP or TCP. Add
and strip the length prefix for TCP. Returning `false` leaves the request
ready without charging an attempt. Provide the matching token and ID on a
transport failure. A matched truncated UDP reply retries that server over
TCP. Timeouts and retryable server errors advance through the server list.
Defaults allow two passes with two seconds per server on the first pass
and four on the second.

`lookup` sends an absolute name. `search` tries the absolute name first at
`ndots` or above (one by default), then configured suffixes, then the
absolute name if still untried. Only NXDOMAIN and NODATA move to a new
candidate. A terminal unescaped dot disables suffixes. By default `.local`
names and alias targets stay off unicast DNS. Choose `mdns` for those names.
Set `allow_local` explicitly only for a private unicast zone that needs it.

`Config::from_client` snapshots the current DNS servers and suffixes. Compare
the lists after address changes. Reset on a link change even if the new
server has the same address. An empty list produces `NoServers` until new
configuration arrives.

### Resource limits and cache

Defaults are 32 query slots, 128 cached RRsets or negative entries and a
24-hour TTL cap. Set `cache_entries` to zero to disable the cache. The
earliest expiry is evicted first. Positive results use the shortest TTL in
the set and any CNAME chain. Each alias and terminal set expires separately.
Up to 16 links can be followed across packets. Unsolicited additional
records never populate the unicast cache. NXDOMAIN applies across types
and NODATA applies only to the queried type. Both require an enclosing SOA
for caching and use the lower of its TTL and MINIMUM. Timeouts and server
failures do not create negative entries.

### Happy Eyeballs

`Connect::start` reserves AAAA and A requests together. Drive the resolver,
then call `Connect::poll` on input, TCP progress or `Connect::poll_at`.
A first IPv4 answer waits up to 50 ms for IPv6. Addresses alternate between
families and preserve resolver order within a family. New attempts normally
start 250 ms apart, with a 10 ms floor after an outright failure. Defaults
allow two simultaneous attempts, five seconds per handshake and 30 seconds
including DNS. `Timing` controls these choices. Provide enough socket slots
for the resolver and competing handshakes. A successful poll transfers one
established `SocketHandle` to the caller. Losing sockets and pending DNS
tokens are released. Call `cancel` if the application abandons the race.

## Local discovery and publication

Create an `mdns::Endpoint` and add `endpoint.socket()` to the link's
`SocketSet`. Choose `Families::V4`, `V6` or `Dual` according to configured
addresses. The socket joins `224.0.0.251` and/or `ff02::fb` on UDP 5353.
The feature uses the same interface membership engine as other UDP listeners.

```rust
use trames_tcpip_core::{mdns::{Endpoint, Publication, Service}, time::Instant};

let now = Instant::ZERO;
let mut endpoint = Endpoint::new(Default::default(), 42).unwrap();
let browse = endpoint.browse(now, "_http._tcp.local.".parse().unwrap()).unwrap();
let mut service = Service::new("Office.2", browse.name.clone(), 8080).unwrap();
service.txt.push(b"path=/".to_vec());
endpoint.publish(now, Publication {
    host: "desk.local.".parse().unwrap(),
    addresses: vec!["192.0.2.10".parse().unwrap()],
    services: vec![service],
}).unwrap();
```

- Call `drive(now, socket)` for readable input and due work. Include `poll_at()`
  in the event loop. Custom I/O can use `receive`, `advance` and `dispatch`
  with the actual destination and hop limit. Send with hop limit 255. The
  endpoint requires 255 for responses and direct unicast requests. It accepts
  multicast queries with a lower nonzero hop limit. Unicast replies are
  accepted only for recent unicast-response probes. After a blocked write,
  resume on writable readiness. An accepted family is never repeated while
  the other family is waiting.
- `browse` subscribes to a service type. The browser tracks eligible PTR
  instances, their SRV/TXT records and target A/AAAA records. `services`
  returns snapshots once a PTR, SRV and at least one usable address are
  present. TXT can arrive later. Re-read after input or at the earliest
  `expires`. `Service::attribute` preserves the difference between a missing
  key, a flag, and an empty value. `query` and `records` also support direct
  host and reverse queries and service type `enumeration()`. `absent` checks
  live synthesized NSEC data. `stop` removes a subscription and unused
  dependencies. Repeated identical subscriptions share one registration.
- Shared browse queries back off to one hour. Known answers suppress redundant
  traffic. Active records refresh near 80%, 85%, 90% and 95% of their TTL.
  Cache flush allows a packet burst to finish. TTL-zero goodbye records
  expire after a one-second grace interval unless refreshed.
- Publish one host and its services as a group. Three probes precede two
  announcements. Simultaneous probes compare sorted uncompressed record data.
  The losing peer defers one second. A live conflict during probing surfaces
  as `Status::Conflict(name)`. Supply a new name and publish again. A later
  conflict restarts probing. A shared service PTR never claims exclusive
  ownership. Call `withdraw` and keep driving until `Status::Idle`, then
  flush the socket's queued output before removal.
- Defaults bound the endpoint to 256 records, 64 explicit or derived
  questions and 16 waiting replies. A publication including its synthesized
  negative records must fit one 1,232-byte payload. Oversize publications
  return `TooLarge` before sending any probe. Create a new endpoint and
  socket on a link change. Discovery is scoped to one link.

This release covers a stub resolver and local DNS-SD. Recursive zone service,
DNSSEC validation, encrypted DNS transports, wide-area service registration,
automatic conflict renaming and application protocols such as HTTP or SSDP
remain outside these modules.

## Protocol references

The message and cache rules follow [DNS](https://www.rfc-editor.org/rfc/rfc1035.html),
[IPv6 DNS](https://www.rfc-editor.org/rfc/rfc3596.html),
[SRV](https://www.rfc-editor.org/rfc/rfc2782.html) and
[negative caching](https://www.rfc-editor.org/rfc/rfc2308.html).
Connection scheduling draws on [Happy Eyeballs v2](https://www.rfc-editor.org/rfc/rfc8305.html).
Link discovery uses [mDNS](https://www.rfc-editor.org/rfc/rfc6762.html)
and [DNS-SD](https://www.rfc-editor.org/rfc/rfc6763.html).
