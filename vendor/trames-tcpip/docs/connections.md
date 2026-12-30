# Managing TCP connections

An interface and its socket set form one ownership domain. Keep that pair
with its event loop. Use the same monotonic time origin for all of its
queues. An application may choose a fixed socket count even when it has
an allocator.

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

## Drive the next turn

After each `poll` or `poll_with_forwarder`, process application events.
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
Dropping a nonempty queue abandons the loan. See the
[queue contract](../crates/trames-tcpip-core/src/iface/tcp_queue.rs).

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
