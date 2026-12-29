# TCP receive and ACK timing in 0.14

These measurements cover three different costs on 2026-12-29. The receiver
test times entry into this library. The FIFO simulation compares controllers
on a shared link. The [Runtime study](https://github.com/project-trames/trames-runtime/blob/main/docs/validation/trames-tcpip-ingress-20261229.md)
measures the embedding layer, including Hosted gateway downloads and actual
Guest traffic. All rates in the simulation are decimal Mbit/s.

## Borrowed input

The same driver buffer goes through two paths in the same release build.
The control copies it into the owned device queue before `Interface::poll`.
The other path parses a `TcpIngress`, calls `Interface::receive_tcp` and
polls for output. Both validate checksums and send immediate ACKs. The timer
includes input and ACK construction. It excludes the sender, application
read, byte comparison and ACK delivery. The test verifies every read and
checks that the ACK empties the sender queue.

| System | IP | Payload | Copy and poll, ns | Borrow and poll, ns | Time saved |
|---|---|---:|---:|---:|---:|
| macOS | IPv4 | 1,460 B | 209.2 | 202.1 | 3.4% |
| macOS | IPv6 | 1,440 B | 217.4 | 207.8 | 4.4% |
| macOS | IPv4 | 60 KiB | 1,953.5 | 1,190.5 | 39.1% |
| macOS | IPv6 | 60 KiB | 1,955.5 | 1,205.4 | 38.4% |
| Linux | IPv4 | 1,460 B | 223.8 | 207.0 | 7.5% |
| Linux | IPv6 | 1,440 B | 230.2 | 211.5 | 8.1% |
| Linux | IPv4 | 60 KiB | 2,411.1 | 1,506.8 | 37.5% |
| Linux | IPv6 | 60 KiB | 2,448.9 | 1,470.5 | 40.0% |

[Raw measurements](ingress.csv) give total nanoseconds over 65,536
single-segment or 4,096 aggregate records per run, after 32 warmups.
Each cell reports the median per record from six runs, alternating order.
Both builds used rustc 1.101.0-nightly (4ebd25825) on an Apple M6 with
macOS 27.0.1 and a six-vCPU Linux 7.0.0-44 ARM64 VM on the same host.
The data stays hot. A device that already transfers ownership of a `Vec`
does not pay the control's extra copy. Accepted bytes still enter TCP
storage and may need reassembly. Timer noise matters for the small records.

`checksum::Sum` accumulates in native byte order, preserving the odd
byte across scatter/gather boundaries, then converts the folded result
once. Both paths in this table include that change. The wire tests compare
against a separate network-order sum across odd splits, carry-heavy runs
and the 256 KiB reduction boundary.

```sh
cargo test --release --locked --test streams ingress::borrowed_receive_cost -- --ignored --nocapture
cargo test --locked --test streams ingress::
cargo test --locked -p trames-tcpip-wire --test packets
```

## A shared FIFO with delayed ACK delivery

The [fixture](../../crates/trames-tcpip-core/tests/streams/bottleneck.rs)
runs two complete connections. BBR sends on the first. The second uses
BBR or CUBIC. The byte-limited FIFO charges IP headers. Both return paths
begin smooth. At 2 s the fixture starts delaying replies in FIFO order.
Goodput counts application payload received between 3 and 15 s. We verify
the byte sequence through drain. The Jain index is one for equal rates.

* The 24 controls and 96 slotted cases use two BDPs of queue, 48 or
  96 Mbit/s, 8 to 80 ms base RTT and a second sender starting 0 or 480 ms
  after the first. Each slot lasts half, one, one and a half or two RTTs.
  All its ACKs arrive together.
* Another 96 cases use 24, 64 or 128 Mbit/s, 12 to 60 ms RTT, one or
  three BDPs and a 375 ms offset. ACKs arrive over the first sixteenth of
  the next slot. The asymmetric cases leave the second sender's return
  path smooth.

Each cell compares the [0.13 implementation](https://github.com/project-trames/trames-tcpip/tree/59f4e3fe24df7a982888941986cbfc7037d8f133)
with the 0.14 implementation under the same fixture. Utilization is
combined goodput divided by capacity. Means weight individual cases equally.
Drops are totals from the forward FIFO over each entire run, including
startup and drain. [All 216 pairs](trains.csv) include per-flow throughput
and drops. Precision follows the fixture's three decimal places.

| ACK profile | Other sender | Cases | Mean utilization | Worst utilization | Mean Jain | Drops |
|---|---|---:|---:|---:|---:|---:|
| Smooth | BBR | 12 | 95.81% → 95.81% | 94.29% → 94.29% | 0.992 → 0.992 | 367 → 367 |
| Smooth | CUBIC | 12 | 96.51% → 96.51% | 95.46% → 95.46% | 0.998 → 0.998 | 699 → 699 |
| Slotted | BBR | 48 | 66.15% → 94.53% | 7.77% → 82.87% | 0.949 → 0.988 | 2,680 → 2,138 |
| Slotted | CUBIC | 48 | 77.34% → 95.53% | 9.81% → 82.30% | 0.861 → 0.987 | 5,590 → 5,547 |
| Spread | BBR | 24 | 66.75% → 92.17% | 18.84% → 81.20% | 0.966 → 0.995 | 1,834 → 3,099 |
| Spread | CUBIC | 24 | 87.08% → 91.26% | 45.96% → 63.13% | 0.816 → 0.901 | 3,287 → 3,182 |
| Asymmetric | BBR | 24 | 94.79% → 95.06% | 84.71% → 90.25% | 0.800 → 0.910 | 2,288 → 3,114 |
| Asymmetric | CUBIC | 24 | 93.12% → 93.94% | 65.66% → 77.27% | 0.783 → 0.899 | 1,669 → 2,252 |

At 96 Mbit/s, 32 ms RTT and 64 ms ACK slots, two simultaneous BBR senders
went from 3.723 and 3.737 to 45.597 and 45.478 Mbit/s. Neither version lost
a packet there. The secondary delay bound had been charging the first ACK's
entire return wait to the forward queue. After two clustered observations
the bound discounts a gap of at most two base RTTs. It allows up to four
quarter-RTT updates' worth of growth at once. Distributed samples resume
ordinary queue accounting.

The experimental BBRv1-style controller also uses a bounded adaptation of
[ACK aggregation estimation in the BBR working draft](https://datatracker.ietf.org/doc/html/draft-ietf-ccwg-bbr-07#section-5.5.9).
During ProbeBW it compares newly delivered bytes against expected delivery,
tracking bursts at least four times the estimated rate over ten measured
rounds. Each sample is capped at the current congestion window. The allowance
ignores small bursts and cannot exceed 100 ms at the current bandwidth.
It only affects the steady-state window target. It clears on idle restart
or congestion feedback. Pacing, probe thresholds and the flight limit after
loss or ECN still apply. `Socket::bbr_ack_allowance()` exposes the target
increment before those limits.

CUBIC remains the default. This controller does not implement the complete
BBRv3 draft. The spread and asymmetric results show a cost of keeping more
data in flight. Some senders lose more packets, and the lowest mixed-flow
Jain index with spread ACKs is 0.645. A deterministic return clock cannot
predict Internet queueing, hardware scheduling or wireless losses.

### Reproduce the comparison

Use the same fixture on both sides. Only the new implementation runs
the focused `ack_silence_does_not_collapse_a_shared_bottleneck` regression
in the ordinary test suite. The paired sweep verifies payloads and drain
on both versions.

```sh
work=$(mktemp -d)
git archive 59f4e3fe24df7a982888941986cbfc7037d8f133 | tar -xf - -C "$work"
case_file=crates/trames-tcpip-core/tests/streams/bottleneck.rs
cp "$case_file" "$work/$case_file"
(cd "$work" && cargo test --release --locked --test streams high_bdp_ack_trains -- --ignored --nocapture --test-threads=1) > "$work/old.log"
cargo test --release --locked --test streams high_bdp_ack_trains -- --ignored --nocapture --test-threads=1 > "$work/new.log"
export CARGO_TARGET_WASM32_WASIP1_RUNNER="node --no-warnings $PWD/validation/wasi-run.cjs"
cargo test --release --locked --all-features --target wasm32-wasip1 --test streams high_bdp_ack_trains -- --ignored --nocapture --test-threads=1 > "$work/wasm.log"
python3 validation/0.14/trains.py "$work/old.log" "$work/new.log" "$work/wasm.log" > "$work/trains.csv"
diff -u validation/0.14/trains.csv "$work/trains.csv"
```

## Additional checks

* Native and WASI matched on the 216 rows above and the existing 28
  bottleneck controls. The macOS default suite passed 177 tests. The
  all-feature runs passed 290 tests on each of macOS and Linux ARM64.
  The 13 ignored stream tests were exercised separately in release mode,
  including four 16,384-case recovery sweeps and sequence-space wrap.
* The isolated Linux TUN test ran with both controllers, IPv4 and IPv6,
  eight waves of 24 simultaneous connections, segmentation offload,
  four deliberate TCP segment drops, ECN feedback, a 1500 to 1280 byte
  PMTU change and a three-minute soak per controller. Both completed.
  The soak transferred 4,811,621,745 bytes per family per direction with
  BBR and 6,468,848,883 with CUBIC. These are integrity checks on a local
  TUN with other work running. Use the controlled FIFO for comparisons.
* The workspace passes rustfmt and Clippy with warnings denied, rustdoc,
  Rust 1.88 checks and the freestanding and embedded target matrix.

```sh
cargo test --workspace --locked --all-features
TRAMES_TCP_SWEEP=16384 cargo test --release --locked --all-features --test streams -- --ignored
bash validation/check-width.sh
cargo build --release --locked --example ip_echo
sudo unshare -n env TRAMES_TCP_BBR=1 python3 -I tests/linux-interop.py target/release/examples/ip_echo --loss --concurrent --ecn --pmtu --offload --soak-seconds 180
```

Omit `env TRAMES_TCP_BBR=1` for the default policy.
