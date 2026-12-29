# Private TCP queues in 0.15

The tests exercise queue ownership with real transport state and an in-memory
device. The [Runtime measurements](https://github.com/project-trames/trames-runtime/blob/main/docs/validation/trames-tcpip-guest-queues-20261229.md)
cover a separate experiment with a virtual machine, descriptor rings and a
terminating gateway. A count of available queues alone cannot predict throughput.

## Reproduce

Run these commands from the workspace root.

```sh
cargo test --locked -p trames-tcpip-core --test streams queues::
cargo test --locked -p trames-tcpip-core --test datagrams offload::
cargo test --locked --workspace --all-features
```

## What the checks cover

- [Steering](../../crates/trames-tcpip-core/tests/datagrams/offload.rs)
  uses both IP families and widths 1, 2, 3, 4, 7, 8 and 64. With port
  striping, a run of as many ports as queues ending at port 65535 visits
  every queue once. Reply traffic returns to the same index. Within an
  aligned 256-port block each increment advances the queue by one. At a
  block boundary the starting index can change. A stride of two can miss
  half the queues on even widths. Use the default full-tuple hash when
  port allocation is arbitrary. Keep the selected mapping stable.
- [Descriptor credits](../../crates/trames-tcpip-core/tests/streams/queues.rs)
  cover IPv4 and IPv6 data with four full segments and a short tail.
  One negotiated TX slot and one RX slot suffice. Missing negotiation,
  a mismatched record limit, an oversized segment, missing metadata and
  exhausted receive credit leave the record with the caller. Overwriting
  the original slot immediately after delivery leaves the payload intact.
- Ordered handoff preserves earlier queued input, rejects control traffic
  and returns the original handles, timers and counters. A receiver can
  take data with zero TX slots. An independent receiver can send its ACK
  and return to the parent while the first waits for TX space.

## Integration limits

The driver supplies the worker, clock, packet lifetime and routing checks.
Set the offload maximum only for a link that preserves the explicit TCP
segment size. Check both endpoints before steering. Keep a failed record
and its suffix in order. Bound each turn, run `poll_with_credit` even with
zero output credit, and drain any pending output before changing devices.
Segment tagged records before handing them to an ordinary wire or to an
observer that needs every original packet.
