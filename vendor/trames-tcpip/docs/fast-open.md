# TCP Fast Open

[Fast Open](https://www.rfc-editor.org/rfc/rfc7413.html) lets a returning
client include a request in the SYN. A server with a replay-safe handler
can include the answer in the SYN-ACK. Use ordinary TCP for operations
such as purchases or credential changes. A request can be replayed or
processed even when the connection never completes. The cookie checks a
previous exchange at an IP address. It supplies no user identity,
confidentiality or guarantee of a single execution.

## Client

Use `tcp::Socket::connect_fast_open(cx, peer, local, request)` instead of
`connect`. The result is the number of bytes queued, up to the send budget.
Keep the rest for a later write. A successful return says nothing yet
about delivery. Reuse the interface across connections.

1. On a cold path the first SYN asks for a cookie. After the SYN-ACK the
   stack sends the queued request normally.
2. On a warm path the SYN carries at most one segment, limited by the
   cached peer MSS, the current local MSS and option space. Early bytes
   stay in the send queue. The SYN-ACK retires only the confirmed prefix.
3. On loss the next SYN omits the option and data. Any remaining bytes
   travel in order after the handshake. The application should never
   resubmit the already queued prefix on fallback.

Each interface lazily caches up to 64 paths by source IP, server address
and port, device and mark. The local port can change. An issued cookie
expires from the cache after one hour. A negative response suppresses
Fast Open on that path for 60 seconds, including when a rejection supplies
a replacement cookie. `Interface::set_fast_open_cache_limit` clears existing
entries and sets the bound. Zero forces plain handshakes. Call
`clear_fast_open_cache` on network changes outside the interface's own
link reset.

## Listener

Generate an independent random 16-byte key for the service. Keep it private
and separate from the initial sequence key and public flow hash seed. Pass
clones of one `tcp::FastOpenListener::new(key, pending_limit)` to
`socket.set_fast_open_listener(Some(listener.clone()))` on each listening
slot before receiving SYNs. Sharing the group also shares its limit on
unconfirmed early opens. Zero disables issuance and early acceptance.
Ordinary listeners remain unchanged.

The server issues an eight-byte cookie bound to the client's IP address,
local service endpoint and hour of the interface clock. It accepts the
current and previous hour. Give a restarted clock a fresh key. Invalid
cookies can receive a replacement. A full group or a request that exceeds
the initial receive window falls back to ordinary delivery. A
[stateless overflow handshake](transport-protection.md#overflow-with-a-secret-key)
always defers application bytes.

Two ways to read a valid early request are available.

- Read the socket's receive queue directly while it is in `SynReceived`.
  Queued accept readiness still waits for the final ACK. A reset, timeout
  or recycled slot discards unconsumed early bytes.
- Install a short `with_responder` function on the group before cloning it.
  It runs synchronously in the polling thread. Parse a complete request
  before committing a response. `Some(n)` consumes the whole input and
  queues the first `n` bytes of the supplied output. `None` or an
  out-of-range length leaves the request for ordinary reads. The first
  SYN-ACK can carry a bounded prefix. Only unacknowledged bytes remain
  for normal transmission. Do not block inside this function.

`socket.fast_open_info()` counts early payload bytes sent, acknowledged
and received on that socket. The counts exclude SYN sequence numbers,
ordinary payload and retries. Acknowledgement is a transport observation.
The application protocol still owns framing and replay handling.

The [runnable echo fixture](../crates/trames-tcpip-core/examples/fast_open.rs)
exercises both roles with Linux. Its fixed key belongs only to the
disposable test network. See the [test procedure](../validation/0.18/README.md).
