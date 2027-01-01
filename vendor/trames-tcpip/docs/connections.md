# Managing TCP connections

An interface and its socket set form one ownership domain. Keep that pair
with its event loop. Use the same monotonic time origin for all of its
queues. An application may choose a fixed socket count even when it has
an allocator.

For serial client or server applications the [async stack](async.md) owns
these components. Use this lower layer for custom scheduling and handoff.

`tcp::Socket::try_connect` returns a typed `tcp::ConnectError` before
starting a handshake. The existing `connect` maps these precondition errors
to `wire::Error::Invalid`. Inspect `failure()` for later network errors.
Use `recv_buffer_limit()` and `send_buffer_limit()` to read the current
logical budgets without passing a direction flag.

## Choose a table and handle delayed events

A mutable slice of `SocketStorage` fixes the slot count. A `Vec` can grow.
Both require an allocator for indexes, boxed sockets and payloads. A byte
budget for one stream does not limit the number of accepted connections.

```rust
use trames_tcpip_core::{iface::{SocketSet, SocketStorage}, socket::tcp};

let mut slots = [SocketStorage::EMPTY];
let mut set = SocketSet::new(&mut slots[..]);
let first = set.try_add(tcp::Socket::new(4096, 4096)).unwrap();
let waiting = set.try_add(tcp::Socket::new(4096, 4096)).unwrap_err();
set.remove(first);
let second = set.try_add(waiting).unwrap();
assert_eq!(first.slot(), second.slot());
assert!(set.try_remove(first).is_none());
assert!(set.contains(second));
```

Keep the full `SocketHandle` with delayed work. Independent sets can issue
equal handles, so keep the set identity with events crossing event loops.
Use `try_get` and `try_get_mut` to borrow a resident socket of the expected
type. Use `try_remove` when processing a close that may already have run.
The existing `add`, `get`, `get_mut` and `remove` are useful when a failed
precondition represents a programming error.

A full fixed table returns the original input from `try_add` before boxing
it. Apply admission policy to that result. The fallible operations do not
catch allocator failures. For an unbounded source of opens, avoid an
unbounded queue of rejected sockets in the caller.

## Limit admission and observe payload memory

`set_socket_limit(Some(n))` caps occupied slots, including listeners,
non-TCP sockets and queue loans. It works on either storage kind.
`Some(0)` pauses admission. Lowering the limit keeps existing sockets,
including loans returning to their original slots. `None` removes the policy
limit. The physical bound on a borrowed table still applies. `capacity()`
reports storage and can exceed the admission ceiling. `has_room()` accounts
for both limits and availability of a new generation.

```rust
use trames_tcpip_core::{iface::SocketSet, socket::tcp::{BufferBudget, Socket}};

let mut set = SocketSet::new(Vec::new());
set.set_socket_limit(Some(64));
let rx = BufferBudget::autotuned(4096, 65536).unwrap();
let tx = BufferBudget::fixed(8192);
let h = set.try_add(Socket::with_buffer_budgets(rx, tx)).unwrap();
let r = set.resources();
assert_eq!(r.tcp_receive.limit_bytes, 4096);
assert_eq!(r.tcp_receive.ceiling_bytes, 65536);
assert_eq!(r.tcp_send.allocated_bytes, 0);
assert!(set.try_remove(h).is_some());
```

The two budgets define logical payload limits before the handshake. An
inverted range returns `wire::Error::Invalid`. Choose a nonzero initial
budget when waiting for progress to trigger automatic growth. An explicit
resize disables growth in that direction.

`SocketSet::resources()` walks slots and TCP receive gaps without changing
deadlines. Call it on demand. `resident + reserved` equals the table's
`len()`. A loan's TCP bytes appear only in `TcpQueue::resources()`. For a
consistent combined sample, keep ownership fixed across both reads.

| Per-direction total | Meaning |
| --- | --- |
| `queued_bytes` | Readable bytes on receive, unsent plus unacknowledged bytes on send |
| `limit_bytes` | Current logical budgets, which can shrink below outstanding data |
| `ceiling_bytes` | Upper budgets including possible automatic growth |
| `allocated_bytes` | Payload capacity, including out-of-order storage on receive |

These measurements overlap and saturate at `usize::MAX`. They exclude
metadata, packet rings and non-TCP payloads. A slot cap alone cannot
bound total process memory.

## Drive the next turn

After each `poll` or `poll_with_forwarder`, process application events.
`progress.next_poll()` returns `WaitForDevice`, `Yield` or `CheckDeadline`
in that priority order. Check `udp_pressure` independently.
If using readiness notifications, drain the event lists each turn and
recheck the socket state. Changes made through a mutable socket borrow
are reconciled when calling `poll` or `poll_at`.

| Observation | Caller action |
| --- | --- |
| `progress.blocked` | Let the device make progress. A retained packet makes `poll_at` due immediately, so rearming that timer alone can spin. |
| `progress.budget_exhausted` | Schedule another turn after other runnable work. |
| `progress.udp_pressure` | Give datagram readers an opportunity to free receive credit. |
| Otherwise, `poll_at` returns a deadline | Arm a one-shot timer. On a coarse clock round the absolute microsecond deadline up. |
| Otherwise, `poll_at` returns `None` | Disarm the timer. New input, application I/O or configuration changes can still require a poll. |

A queue loan keeps the original slot reserved. While a `TcpQueue` owns a
stream, the parent's `len` includes it and its `iter`, `contains` and
fallible accessors cannot return it. Keep the flow on that queue.
Finish pending I/O and restore it to its original interface and table
before processing a control packet, changing routes or closing it.
Use `try_attach` and `try_restore` to diagnose a failed handoff. On
`PendingInput`, poll the queue. On `PendingOutput`, drain the ordered output
and poll with fresh device credit. A wrong table or interface leaves all
loans in place. The boolean methods use the same checks.

For irreversible shutdown only, stop steering, invalidate external packets,
then call `queue.discard(&mut set)`. Success consumes the queue and retires
its slots, dropping buffered data and pending work without sending FIN or RST.
A wrong table returns the original queue in `Err`. Keep that value for retry.
Dropping a nonempty queue without restoring or discarding leaves its slots
reserved. To recover after a worker exits, stop steering and drop all
queues belonging to this table. `set.reclaim_abandoned_tcp()` returns
`None` while any queue survives. Otherwise it returns `Some(count)` with
the number of newly freed slots. Lost transports cannot be recovered.
See the [queue contract](../crates/trames-tcpip-core/src/iface/tcp_queue.rs).

## Interpret a stream snapshot

`tcp::Socket::transport_metrics()` works on a shared borrow and returns
[`TransportMetrics`](../crates/trames-tcpip-core/src/socket/tcp/mod.rs).
It allocates no storage and arms no deadlines.

| Field | Meaning |
| --- | --- |
| `rto` | Retransmission timeout including backoff, as a `Duration`. |
| `smoothed_rtt` | `Option<Duration>`, with `None` before a usable sample. |
| `rtt_variance` | RTT deviation used in the timeout calculation, as a `Duration`. |
| `send_mss` | Maximum ordinary TCP segment payload in bytes. |
| `congestion_window_bytes` | Controller window before receiver credit and pacing constraints. |
| `receive_credit_bytes` | Remaining credit in the most recent advertised window. |
| `unacked_bytes` | Payload awaiting a cumulative ACK, including SACKed bytes and outstanding Fast Open data. |
| `unsent_bytes` | Queued payload outside the current flight, including any Fast Open suffix returned for ordinary delivery. |

The last two fields sum to `send_queue()`. FIN and SYN consume sequence
space separately. A handshake ACK ends the early flight. A later ordinary
transmission counts only the bytes still outstanding. The original
six-element `transport_info()` array remains available. Its first three
values are microseconds with zero for an absent RTT, and its last three
are byte counts.

For memory use, measure `buffer_allocation` separately from `buffer_limit`.
Call `trim_idle_tcp_buffers` on a caller-chosen sweep, then `shrink_to_fit`
if an owned table has a free suffix. A live or loaned slot keeps its
position. A smaller table or ring releases capacity to the allocator.
Process RSS depends on when the allocator returns pages to the OS.

See the [scale and churn results](../validation/0.20/README.md) for
separate tests of peak population, slot reuse and long-lived streams.
