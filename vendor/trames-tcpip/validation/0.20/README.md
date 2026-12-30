# TCP connection scale, slot reuse and recovery in 0.20

Use [connection_scale](../../crates/trames-tcpip-core/examples/connection_scale.rs)
to measure two different workloads on the same pair of in-memory interfaces.
Each connection has a client and a server. IPv4 and IPv6 alternate. Each
socket has a 4 KiB budget in each direction, TCP timestamps and immediate
ACKs. The synthetic protocol clock advances in milliseconds. Setup, cleanup
and total run times use a wall clock. Neither mode opens host sockets.

The baseline is [460209e](https://github.com/project-trames/trames-tcpip/commit/460209e8e46af5a952d69a977ea8406225852539).
The 0.20 runs below used a candidate before a read-only change to the
Fast Open byte counters, extraction of the example's wall-clock driver
for deterministic testing, additional tests and documentation. The measured
workloads do not use Fast Open or read these counters. Separate
[Fast Open regressions](../../crates/trames-tcpip-core/tests/streams/fast_open.rs)
cover the handshake, early response, partial acknowledgement and fallback.
See the [connection guide](../../docs/connections.md) for the API.

## Large tables with 64 active senders

The [0.19 experiment](../0.19/README.md) describes the two admission paths.
`forward` creates a socket as each flow arrives. `listen` preallocates the
whole backlog. Setup includes allocating listeners, completing handshakes
in batches of 128, checking both endpoints and accepting queued streams.
Each trial then looks up every client tuple in a fixed permutation, sends
64 bytes on 64 connections for 256 rounds, checks payloads and ACKs, removes
both endpoints of every connection and checks a recycled handle. Lookup and
message costs are per-operation averages. Removal measures the local table
operations. The next experiment includes the full TCP close.

Linux used a six-vCPU AArch64 VM running Ubuntu 24.04.5, kernel 7.0.0-44,
Rust 1.101.0-nightly (4ebd25825), the system allocator and release builds
with default features. RSS is the change in `VmRSS` of the process holding
both endpoints, measured just after setup. It includes indexes, buffers
already allocated and the harness. The socket and slot types were 1,568
and 120 bytes in both builds.

Medians from the [paired runs](scale.csv) with the two background Linux
interop tests running, after other builds and Guest measurements stopped.
Columns in the table show 0.19 → 0.20. See the CSV for all four sizes.

| Pairs | Admission | Setup ms | Lookup ns | Message ns | RSS increase KiB | Removal ms |
| ---: | --- | ---: | ---: | ---: | ---: | ---: |
| 10,000 | forward | 18.196 → 18.602 | 185.5 → 181.5 | 702 → 689.5 | 37,418 → 37,418 | 2.637 → 2.653 |
| 10,000 | listen | 24.640 → 24.577 | 176.5 → 181.5 | 688.5 → 690 | 37,708 → 37,704 | 2.487 → 2.562 |
| 100,000 | forward | 198.235 → 201.325 | 405.5 → 403.5 | 711 → 708.5 | 371,832 → 371,832 | 30.315 → 30.284 |
| 100,000 | listen | 272.096 → 268.174 | 394.5 → 387 | 732.5 → 725 | 374,200 → 374,200 | 29.233 → 29.363 |

The [first matrix](scale-busy.csv) overlapped other builds on the host.
For example, median removal of the 200,000 endpoints with preallocated
listeners took 40.220 and 42.731 ms in that run. The gap fell from 6.2%
to 0.4% in the repeat. The two matrices are reported separately. Timings
vary with scheduling, including scheduling of the VM. The large-table
RSS measurements were stable across these runs.

For comparability, [scale.py](scale.py) runs the **same** 0.19 example
with a larger argument limit against both libraries. It rotates version
order each round and admission order every two rounds. Each matrix has
eight rounds per cell, or 128 fresh processes. Run in a checkout of the
0.20 sources on Linux with at least 768 MiB available to a single process.

```bash
set -eu -o pipefail
work=$(mktemp -d)
base=460209e8e46af5a952d69a977ea8406225852539
client=crates/trames-tcpip-core/examples
mkdir "$work/base" "$work/current"
git archive "$base" | tar x -C "$work/base"
git archive HEAD | tar x -C "$work/current"
sed 's/BATCH\.\.=10_000/BATCH..=100_000/' \
  "$work/base/$client/connection_scale.rs" > "$work/base/$client/sparse.rs"
cp "$work/base/$client/sparse.rs" "$work/current/$client/sparse.rs"
for v in base current; do
  (cd "$work/$v" && CARGO_INCREMENTAL=0 cargo build --release --locked --example sparse)
done
(ulimit -v 786432
 python3 validation/0.20/scale.py "$work/scale.csv" --run \
   "$work/base/target/release/examples/sparse" "$work/current/target/release/examples/sparse")
python3 validation/0.20/scale.py validation/0.20/scale.csv
python3 validation/0.20/scale.py validation/0.20/scale-busy.csv
```

## Waves that exercise every connection

The [soak driver](../../crates/trames-tcpip-core/examples/connection_scale/soak.rs)
keeps one established stream per family. Each wave adds the requested
number of short connections, alternating queued listeners and a forwarder.
All connections are established together before payload exchange begins.
Groups of up to 128 connections send a tagged 64-byte message each way.
The receiver checks the wave number, connection index, direction and
payload. Every sender must finish with an empty queue.

The short connections pass through a FIN exchange and TIME_WAIT. The
protocol clock skips ahead 60 seconds before reclaiming slots. A stale
handle from the previous wave must fail. After the first wave and every
32 waves thereafter, the test trims idle buffers, shrinks the tables to
two entries and checks that both long-lived streams still work. The final
drain requires zero sockets, zero slots, empty links and no pending timer
on either side. The pause between waves uses real time. A large wave may
finish slightly past the requested deadline.

The ordinary workspace tests run three waves of 257 short connections.
They cover both admission paths and a partial final batch without sleeping.

```sh
cargo test --locked --example connection_scale
cargo build --release --locked --example connection_scale
exe=target/release/examples/connection_scale
"$exe" 100000 256 forward
"$exe" 100000 256 listen
"$exe" soak 257 2 10 > short.log
python3 validation/0.20/churn.py short.log --pairs 257 --seconds 2
```

A six-second Linux run per size at 10,000, 25,000, 50,000 and 100,000
short connections completed 101, 39, 19 and 10 waves, respectively.
In the last case there were 100,002 live connections and 200,004 TCP
endpoints before each data phase. These are in-memory connections served
by one thread. Only the current group is transferring at a given instant.

## Deterministic recovery sweep

Each [trial](../../crates/trames-tcpip-core/tests/streams/impairment.rs)
exchanges 131,089 request bytes and 43,696 response bytes on a simulated
link. Each segment, including ACKs, has a 5% drop probability. Of the
survivors, 4% get an extra copy 2 ms later. Variable delays allow
reordering. Both send queues must drain and both receivers must match
the original data. Each of 1,048,576 seeds runs with 1 µs and 1 ms ticks,
with automatic and manually selected pacing.
The seed also selects the address family and options including SACK, BBR,
Reno, CUBIC, GSO and timestamps. The SACK rows partition the trials.
Four cases per seed give 4,194,304 cases per library version.

| Seed range, end exclusive | 0.19 | 0.20 |
| --- | --- | --- |
| 0–262144 | Linux | Windows |
| 262144–524288 | Windows | macOS |
| 524288–786432 | macOS | Windows |
| 786432–1048576 | macOS | Linux |

Both the [0.19 baseline](recovery.csv) and the [0.20 repeat](cross.csv)
passed all 4,194,304 cases. For each of the 256 groups, case count, p50,
p95, p99 and maximum ticks to idle and the total retransmitted segments
matched across builds. Each version counted 97,739,702 retransmitted
segments. The tables retain these group statistics. Matching quantiles
alone cannot establish identical packet traces for each seed.

macOS and Linux ran AArch64 builds using the same nightly. Windows used
x86-64 with Rust 1.97.1. An initial Windows wrapper missed the child exit
codes. Repeating all eight affected 0.19 blocks returned zero for each
block and reproduced the baseline CSV byte for byte.

To replay a block, choose its first seed, a multiple of 32,768.
Save stdout in `seed-START.log` in the corresponding
platform directory. Run all blocks assigned to each platform to recreate
the tables.

```sh
TRAMES_TCP_SWEEP=32768 TRAMES_TCP_SEED=0 cargo test --release --locked \
  --test streams extended_recovery_sweep -- --ignored --test-threads=2 --nocapture \
  > seed-0.log
python3 validation/0.20/recovery.py base.csv --collect linux19 windows19 mac19
python3 validation/0.20/recovery.py current.csv --collect linux20 windows20 mac20 --baseline base.csv
python3 validation/0.20/recovery.py validation/0.20/cross.csv --baseline validation/0.20/recovery.csv
```

## Linux dual-stack soak logs

Use an isolated Linux network namespace with iproute2 and /dev/net/tun.
The [validator](../summarize-soak.py) checks cumulative bytes, the short
connection schedule, RSS, duration and a single completion line after all
samples. Both plain TUN and TAP with ARP and NDP are supported, including
the complete dual-stack autoconfiguration reply sets. Redirect the output
of a single run to each file. Check the process status as well.

```sh
set -eu
cargo build --release --locked --example ip_echo --features autoconf
unshare -Urn python3 -I tests/linux-interop.py target/release/examples/ip_echo \
  --tap --loss --concurrent --ecn --blackhole --offload --soak-seconds 60 > tap.log
python3 validation/summarize-soak.py tap.log --seconds 60 > tap.csv
python3 -I validation/0.20/test_soak.py
```
