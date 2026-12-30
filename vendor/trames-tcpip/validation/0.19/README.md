# Connection scale and buffer reuse in 0.19

The [connection example](../../crates/trames-tcpip-core/examples/connection_scale.rs)
establishes 10,000 in-memory TCP connections between two interfaces. Half use
IPv4 and half use IPv6. Each of the 20,000 endpoints has separate 4 KiB
send and receive budgets, timestamps enabled and immediate ACKs. Both
sides exchange wire packets in batches of up to 128 handshakes using a
synthetic protocol clock. All measurements use elapsed wall time.

## Measured results

Medians of seven runs per version and admission mode on an AArch64 Linux
VM with six vCPUs (Ubuntu 24.04.5, kernel 7.0.0-44-generic,
`rustc 1.101.0-nightly (4ebd25825 2026-10-15)`, default features,
release profile, system allocator). The version order alternated each round.
See [all 28 runs](samples.txt) and [the median calculation](medians.py).

| Admission | Version | Setup, ms | Lookup, ns | Message, ns | RSS increase, KiB | Removal, ms |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| Per-flow forwarder | 0.18 | 17.792 | 206 | 654 | 43,780 | 3.228 |
| Per-flow forwarder | 0.19 | 16.905 | 150 | 620 | 37,416 | 2.354 |
| Queued listener | 0.18 | 838.052 | 218 | 643 | 43,976 | 3.229 |
| Queued listener | 0.19 | 22.024 | 134 | 614 | 37,708 | 2.244 |

- `forward` creates one server socket per admitted flow. `listen` preloads
  5,000 listening sockets per address family on port 4100. Setup includes
  creating those slots, all handshakes, both endpoint lookups, checking
  established state and leaving the accept queue where applicable.
  The roughly 38× setup speedup is specific to the large shared backlog.
  The new index compares one candidate per distinct address, priority,
  device and reuse-port rank. More distinct bindings still cost more.
- Lookup averages one exact client tuple lookup per connection in a fixed
  permutation, including address generation and the handle check. Message
  time averages 256 rounds on 64 active connections, each sending 64 bytes.
  It includes packet handling, acknowledgements, and checking every byte.
  The other 9,936 connections stay idle. These are per-operation averages
  over batched work, independent of network latency.
- RSS is the change in Linux `VmRSS` from before connection setup to
  established and idle, before the first data burst. It includes both
  interfaces, handles and allocator effects. Peak usage and Guest memory
  are outside this measurement. The reduction here is 14.5% for the
  forwarder and 14.3% for the listener. On this build `tcp::Socket` went
  from 1,616 to 1,568 bytes and `SocketStorage` from 192 to 120 bytes.
- Removal times deleting both ends of all 10,000 connections. The example
  also checks that idle and empty tables have no pending wakeup, then
  reuses a slot and rejects its stale handle.

## Reproduction

Run in Bash on Linux from a checkout containing both commits. The reference is the previous
[0.18 commit](https://github.com/project-trames/trames-tcpip/commit/a78e6b2d4febf5a12116be24a109b584a68c88f0)
with exactly the same example file. Only the measured processes run under
the 128 MiB address-space limit. Both builds run outside it.

```bash
set -euo pipefail
work=$(mktemp -d)
mkdir "$work/reference" "$work/stack"
git archive a78e6b2d4febf5a12116be24a109b584a68c88f0 | tar x -C "$work/reference"
git archive 460209e8e46af5a952d69a977ea8406225852539 | tar x -C "$work/stack"
example=crates/trames-tcpip-core/examples/connection_scale.rs
cp "$work/stack/$example" "$work/reference/$example"
export CARGO_INCREMENTAL=0
(cd "$work/reference" && CARGO_TARGET_DIR="$work/base" cargo build --locked --release --example connection_scale)
(cd "$work/stack" && CARGO_TARGET_DIR="$work/current" cargo build --locked --release --example connection_scale)
(
  ulimit -v 131072
  for run in {1..7}; do
    order="reference stack"
    if (( run % 2 == 0 )); then order="stack reference"; fi
    for mode in forward listen; do
      for version in $order; do
        build=base
        if [[ $version == stack ]]; then build=current; fi
        echo "version=$version run=$run"
        "$work/$build/release/examples/connection_scale" 10000 256 "$mode"
      done
    done
  done
) > "$work/samples.txt"
python3 -B "$work/stack/validation/0.19/medians.py" "$work/samples.txt"
```

## Correctness checks

The [buffer tests](../../crates/trames-tcpip-core/tests/streams/buffers.rs)
exercise wrapped reads, short consumption, urgent marks, timestamps,
outstanding data, gaps and smaller live budgets. A separate burst uses
128 connections with one 8 KiB owned write each. The receive vector
retains the address of the contiguous receive ring. Trimming idle send
queues returns 1 MiB of payload capacity while preserving their limits.
This count covers queue storage only. The allocator decides when to
return pages to the OS.

The [listener test](../../crates/trames-tcpip-core/src/iface/table/listeners.rs)
compares indexed selection with a scan after changes to binding, admission
state and slot ownership. The [queue tests](../../crates/trames-tcpip-core/tests/streams/queues.rs)
cover borrowed tables, loaned slots, removal and regrowth.

```bash
cargo test --locked --workspace --all-features
TRAMES_TCP_SWEEP=16384 cargo test --release --locked --test streams extended_recovery_sweep -- --ignored
cargo test --release --locked --test streams sequence_space_wrap_and_orderly_teardown -- --ignored
```

The [0.18 bottleneck comparison](../0.18/README.md#bbr-and-receiver-flow-control)
also reproduced on 0.19. The eight simulations emitted the same 1,464
`Mbps=` lines, including the intermediate throughput and fairness samples.
The loss and reordering suite covered 16,384 seeds for each of four
clock and pacing combinations. The long transfer crossed the 32-bit
sequence boundary in each direction.

```bash
cargo test --locked --release --all-features --test streams bottleneck:: -- --ignored --nocapture --test-threads=1
cargo test --locked --release --all-features --test streams borrowed_receive_cost -- --ignored --nocapture --test-threads=1
```
