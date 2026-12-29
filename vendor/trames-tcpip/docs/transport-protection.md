# Transport resource limits and TCP sequence keys

## Provide a secret for each interface

For live traffic, call `Interface::new_with_isn_key(config, now, key)`. Obtain
the 16-byte key from the embedding system's cryptographic random source.
Generate `config.random_seed` independently. Handle an unavailable source
before constructing the interface. A clock, interface number or fixed seed
cannot replace this input. Keep the key private and stable for the interface
lifetime. Construct fresh interfaces for independently launched instances.

`Interface::new` preserves the existing API and deterministic tests. It has
only `Config::random_seed` available, which defaults to zero and also drives
other protocol fields. This constructor cannot supply an independent secret.

Both active and passive opens use an ordered encoding of address families,
addresses and big-endian ports. The offset uses Rust core's keyed SipHash-2-4
implementation. A monotonic clock in four-microsecond units and a counter for
consecutive opens advance the sequence. Retransmissions keep the original
number. Validated TIME_WAIT reuse retains its existing sequence continuity
rule. See [RFC 9293 section 3.4.1](https://www.rfc-editor.org/rfc/rfc9293.html#section-3.4.1).
Sequence selection does not authenticate a connection.

## Passive admission

A SYN first goes through the existing tuple lookup and listener ranking.
Retransmissions find their original child. An idle slot in the best address
and device class admits an ordinary handshake with full option negotiation.

### Overflow with a secret key

`Interface::new_with_isn_key` enables [SYN cookies](https://www.rfc-editor.org/rfc/rfc4987.html#section-3.6)
on IPv4 and IPv6. When all matching slots are occupied and a passive
half-open slot is available for eventual reuse, an admitted SYN gets a
stateless SYN-ACK. No new socket, tuple entry, retransmission timer or
listener growth event is created. The original handshake can still finish.

The sequence number contains a 28-bit keyed tag and a four-bit option
profile. The SipHash-2-4 input extends the ordered endpoint tuple with a
cookie domain, link and listener generations, ingress index, client ISN,
32-second time interval, profile and optional SYN-ACK timestamp. Verification accepts the current and
previous interval. Keep the interface clock monotonic. The tag checks the
handshake within a short window and does not authenticate the application
peer or provide single-use replay protection.

The profile records SACK permission and the largest MSS bucket no greater
than the peer's offer. The buckets are 1, 64, 256, 536, 1220, 1360, 1440 and
1460 bytes. Absent offers use the [IPv4 and IPv6 defaults](https://www.rfc-editor.org/rfc/rfc9293.html#section-3.7.1).

When both endpoints offer timestamps and the listener uses the built-in
millisecond clock, the SYN-ACK uses its low nine timestamp bits for both
window shifts and classic ECN. A shift code of 15 means scaling was absent.
The clock rounds toward the past by up to 511 ms so the next value can
advance normally across wrap. The full echo is authenticated with the
profile, keeping all 28 tag bits. The accepting child recovers the original
options even if another compatible slot has since opened. Without a shared
timestamp option or with a custom generator, the handshake omits timestamps,
window scaling and ECN. In either case the SYN window is unscaled.
A lost SYN-ACK requires the client to retry the SYN.

A valid final ACK goes through the receive filter and uses a matching idle
slot if one has opened. Otherwise it can replace the oldest passive
SYN-RECEIVED child of that listener. It can carry the first bytes and FIN.
Deferred accept still waits for its usual conditions. Overlapping slots of
a queued listener must agree on binding, device, specificity, affinity key
and receive filter. Give independent reuse-port listeners distinct stable
affinity keys via `Socket::set_bind_priority`.

A completed child, including one waiting for accept, stays in place.
A backlog full of completed children cannot accept more connections.
TIME_WAIT reuse requires an idle slot on the keyed path so the replacement
can inherit sequence continuity. A `Forwarder` retains its own admission
policy for detached flows.

Overflow SYN-ACKs acknowledge only the SYN. They neither issue a Fast Open
cookie nor act on early data. The client can resend those bytes with the
final ACK. Recycling a slot discards any pending early data, response and
permit belonging to its previous connection.

### Compatibility constructor

`Interface::new` lacks an independent secret and keeps
[oldest half-open recycling](https://www.rfc-editor.org/rfc/rfc4987.html#section-3.4).
A new SYN can displace a slow client under sustained pressure. A rejecting
filter leaves the previous handshake intact.

## Out-of-order bytes

The advertised right edge bounds payload. Each separately allocated run
also costs 128 accounting bytes for the span and possible SACK range.
The admission limit is `clamp(receive_budget / 128, 4, 256)` runs per socket.
The charge estimates metadata and does not describe allocator overhead.
Shrinking the budget preserves existing bytes and restricts new allocations.

Adjacent runs with the same arrival stamp merge in either direction.
Different stamps retain separate storage and form a single contiguous SACK
range. Earlier arrivals keep their bytes. At the cap, a run can grow, a bridge
can release space, and in-order data can fill a hole. A new run over budget
stops admission at that offset. The receiver acknowledges only retained
bytes and leaves the remainder for retransmission.

## Automatic replies

Each bucket starts full. Refill uses the caller's monotonic clock when
a reply is needed. There is no periodic service. IPv4 and IPv6 share
interface budgets. The per-connection budget follows a stream when it
moves to a private queue. Regular data ACKs and exact accepted resets
do not require a challenge token.

| Reply | Scope | Burst | Tokens per second |
| --- | --- | ---: | ---: |
| Overflow SYN-ACK | Interface | 256 | 1000 |
| Unmatched TCP reset | Interface | 64 | 100 |
| ICMP port unreachable | Interface | 32 | 10 |
| ICMP Echo Reply | Interface | 32 | 100 |
| TCP challenge and exceptional repeat replies | Socket | 2 | 2 |
| Router diagnostics | Ingress link | 10 | 10 |

The socket budget covers challenges, rejected sequence and timestamp
checks, future ACKs and immediate SYN-ACK repeats. See
[RFC 5961 section 7](https://www.rfc-editor.org/rfc/rfc5961.html#section-7).
Interface budgets can suppress legitimate replies during a burst.
They do not provide per-source fairness or a host-wide traffic cap.

Use `Interface::protection_stats()` to observe recycled opens, reassembly
pressure and suppressed replies. Private queue deltas return with the
socket owner. The fields `syn_cookies_sent`, `syn_cookies_accepted`,
`syn_cookies_invalid` and `syn_cookies_limited` count generated replies,
completed cookie handshakes, failed validations and suppressed replies.
Router diagnostics retain their separate `errors_limited` count.

## Regression checks

Run `cargo test --locked --workspace --all-features`. The in-memory
[cookie handshakes](../crates/trames-tcpip-core/tests/streams/cookies.rs),
[listener and reply tests](../crates/trames-tcpip-core/tests/streams/protection.rs),
[datagram tests](../crates/trames-tcpip-core/tests/datagrams.rs) and
[reassembly tests](../crates/trames-tcpip-core/src/socket/tcp/receive.rs)
exercise admission, ACK progress, credit recovery and ordered delivery.
