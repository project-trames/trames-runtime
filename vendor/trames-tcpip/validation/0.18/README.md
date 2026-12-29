# TCP handshake and pacing checks for 0.18

## Linux interoperability

The [TUN fixture](../../tests/linux-fast-open.py) ran three times on
AArch64 Linux in separate, disposable network namespaces. Every row
below ran once per namespace with a cold connection followed by a new
connection on the same path. The kernel reported `TCPI_OPT_SYN_DATA`
only for the second connection in all four cases. Each endpoint checked
the 14-byte echo. The Linux endpoint also checked for EOF immediately
after the echo.

| Rust role | IP | SYN bytes, cold / warm | SYN-ACK bytes, cold / warm |
| --- | --- | ---: | ---: |
| Client | IPv4 | 0 / 14 | 0 / 0 |
| Server | IPv4 | 0 / 14 | 0 / 14 |
| Client | IPv6 | 0 / 14 | 0 / 0 |
| Server | IPv6 | 0 / 14 | 0 / 14 |

The server rows use the optional synchronous echo responder. Native
Linux uses `MSG_FASTOPEN` as a client and `TCP_FASTOPEN` on a listener.
The script requires Python 3, iproute2, TUN and a kernel with Fast Open
support. It enables both roles inside the new namespace, brings up the
test link and drops sudo credentials before running the endpoints.

```sh
cargo build --locked --release --example fast_open
sudo unshare -n python3 -IB tests/linux-fast-open.py target/release/examples/fast_open
```

[Stream tests](../../crates/trames-tcpip-core/tests/streams/fast_open.rs)
cover retransmission, rejected and partially acknowledged early bytes,
duplicate SYNs, cache lifetime, listener quota, packet filters, bounded
buffers and displacement by a verified overflow handshake. The
[cookie tests](../../crates/trames-tcpip-core/tests/streams/cookies.rs)
also exercise timestamp wrap, altered echoes, a new accepting slot,
scaling, ECN and fallback with custom or absent clocks. These tests do
not cover every Internet path or middlebox. Early data requires
[application replay handling](../../docs/fast-open.md).

## BBR and receiver flow control

The new [receiver test](../../crates/trames-tcpip-core/tests/streams/congestion.rs)
keeps 256 KiB queued. It advertises 512 bytes for 16 rounds, then opens
the receive window to 256 KiB. Each direction has 10 ms simulated delay.
The sender polls every millisecond during the first reopened RTT.
The comparison used the same test on [0.17.0](https://github.com/project-trames/trames-tcpip/tree/v0.17.0)
and 0.18.0 on Apple silicon. The 0.17.0 run fails the new minimum.

| Version | Phase before reopening | Payload in the next 20 ms |
| --- | --- | ---: |
| 0.17.0 | ProbeBW | 1,460 bytes |
| 0.18.0 | Startup | 14,600 bytes |

Only a flight that actually exhausts the advertised window gets the new
delivery-sample restriction. Marking every flight with a receive window
below the congestion window reduced throughput on some paths with long
ACK gaps. The final condition preserved all 1,464 printed throughput and
fairness rows, including intermediate samples, across eight ignored
bottleneck tests. Their `Mbps=` lines in output order have SHA-256
`6e4bf2eec39239ce12f532f2fdf1d0fc57d1c5f657619f5780ed22ff3e3d82fd`
on both versions. This comparison measures simulated TCP delivery.
It does not measure host execution speed.

After an idle interval with no bytes in flight, BBR clears the old
aggregation and queue samples before computing the first pacing budget.
It can leave Drain or a sufficiently long ProbeRTT pause while keeping
the congestion bound. Only fresh samples update the minimum RTT.
CUBIC remains the default.

```sh
cargo test --locked --all-features --test streams fast_open::
cargo test --locked --all-features --test streams cookies::
cargo test --locked --all-features --test streams bbr_does_not_mistake -- --nocapture
cargo test --locked --release --all-features --test streams bottleneck:: \
    -- --ignored --nocapture --test-threads=1 | grep 'Mbps=' | shasum -a 256
```
