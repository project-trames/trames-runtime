# FQ-CoDel in 0.17

The optional [egress queue](../../crates/trames-tcpip-core/src/device/fq_codel.rs)
combines byte-based flow scheduling from [RFC 8290](https://www.rfc-editor.org/rfc/rfc8290.html)
with per-bucket delay control from [RFC 8289](https://www.rfc-editor.org/rfc/rfc8289.html).
The caller controls service rate through downstream credit. The scheduler
does not shape traffic or start a worker.

## A loaded link with small, periodic messages

The [fixture](../../crates/trames-tcpip-core/tests/streams/bottleneck/fq_codel.rs)
uses two independent pairs of stack TCP endpoints, one UDP probe flow and
a single simulated transmitter. Each policy runs the same eight cases.
The [24 recorded rows](samples.csv) matched on native macOS, Linux and
32-bit WASI. These are simulated queue delays. They exclude the probe's
own serialization, propagation, any return trip and application processing.

| Policy | UDP wait p99 across cases | Probes dequeued | Lowest TCP Jain index | TCP goodput change vs paired FIFO |
| --- | ---: | ---: | ---: | ---: |
| FIFO with tail drop | 117.851–119.958 ms | 2,399/2,400 | 0.69800 | baseline |
| FQ-CoDel with drops | 0.596–2.735 ms | 2,400/2,400 | 0.99974 | −4.14% to −0.65% |
| FQ-CoDel with ECN | 0.570–2.794 ms | 2,400/2,400 | 0.99972 | −5.02% to 0.00% |

The largest goodput cost occurred with two IPv4 CUBIC streams at 32 Mbit/s.
FIFO delivered 30.6981 Mbit/s combined. The two streams had a Jain index
of 0.69800. With ECN, FQ-CoDel delivered 29.1565 Mbit/s and the index
rounded to 1.00000. Probe p99 fell from 119.749 to 0.608 ms in that case.

Across the eight runs per policy, FIFO discarded 1,188 packets on overflow.
FQ-CoDel discarded 528 packets with marking off. With marking on it recorded
413 CE decisions and zero drops. The counters cover the full run including
warm-up and drain. A mark on a particular link depends on both the packet's
ECN bits and the device's ability to update them.

## Method

- The matrix combines IPv4 or IPv6, 8 or 32 Mbit/s, and a CUBIC sender
  paired with CUBIC or experimental BBR. Both TCP pairs negotiate ECN.
  Distinct source ports select the two streams and a third port selects UDP.
- Propagation is 20 ms each way. Only forward data crosses the serializer.
  Each IP packet occupies `ceil(IP bytes * 8 / Mbit per second)` microseconds.
  All policies have a 120 ms byte budget at the selected rate and a
  10,240-record cap. FQ-CoDel uses seed `0x4651`, 1,024 buckets, a 1,500-byte
  quantum and MTU, a 5 ms target and a 100 ms interval.
- After the handshakes, the fixture offers TCP data every millisecond from
  0.5 s to 8 s. It measures application bytes delivered from 2 s to 8 s.
  The Jain index is `(a + b)² / (2 × (a² + b²))` for those two rates.
  After input stops the test drains both streams and checks every byte.
- During the six measured seconds it injects one 64-byte UDP payload every
  20 ms. Each row reports nearest-rank percentiles for dequeued probes and
  counts missing probes separately. The table gives the range of per-case
  p99 values. Actual arrivals change with TCP feedback.

## Reproduce

Run from the workspace root. The normal suite includes a short loaded
link comparison. The extended test checks every case for data integrity,
progress and, for both FQ-CoDel policies, a p99 below 5 ms, a Jain index
above 0.95 and delivery of every probe.

```sh
cargo test --workspace --locked --all-features
cargo test --release --locked --all-features -p trames-tcpip-core \
  --test streams compare_loaded_links -- --ignored --nocapture --test-threads=1 \
  > target/loaded-links.log
python3 validation/0.17/samples.py < target/loaded-links.log > target/loaded-links.csv
diff -u validation/0.17/samples.csv target/loaded-links.csv
```

## Embedding choices

Use a stable seed per link. A collision in `QueueMap` shares one FIFO and
one delay controller. The default queue has 1,024 buckets, a 1,514-byte
quantum and MTU, a 5 ms target, a 100 ms interval and ECN enabled. The
10,240-record and 32 MiB wire-byte bounds include any refused device head.
They measure traffic stored, excluding allocator overhead. Under pressure the
largest byte backlog loses a batch from its head. One reserved retry keeps
its position and incurs no new deficit or marking decision.

The `egress` adapter advertises ordinary MTU packets and accepts ownership
even if congestion later causes a drop. Check `stats()` for queue occupancy,
CE decisions and logical packet losses. Retry a blocked `drain` on writable
readiness. If a drain uses its budget with backlog remaining, schedule
another bounded turn. A fully writable underlying FIFO can hide downstream
delay from the scheduler.

Use `QueuePacket` to retain link frames or private offload tags. A tagged
record is handed off as one unit. Accounting includes the repeated IP,
transport and supplied link headers of every segment. A large record can
still occupy the link for one long transmission. Split it before enqueue
when finer scheduling is required. The [queue tests](../../crates/trames-tcpip-core/tests/datagrams/fq_codel.rs)
cover collisions, tiny quanta, limits, retries, IP checksums and offload
accounting.
