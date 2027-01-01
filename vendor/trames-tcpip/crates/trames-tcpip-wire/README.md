# trames-tcpip-wire

[![Crates.io](https://img.shields.io/crates/v/trames-tcpip-wire?style=flat-square&color=f06b45)](https://crates.io/crates/trames-tcpip-wire)
[![docs.rs](https://img.shields.io/docsrs/trames-tcpip-wire?style=flat-square&color=4c9aff)](https://docs.rs/trames-tcpip-wire)
[![Rust 1.88+ no_std](https://img.shields.io/badge/Rust-1.88%2B%20%7C%20no__std-b65437?style=flat-square&logo=rust&logoColor=white)](https://github.com/project-trames/trames-tcpip)
[![unsafe forbidden](https://img.shields.io/badge/unsafe-forbidden-2e7d32?style=flat-square)](https://github.com/project-trames/trames-tcpip/blob/main/crates/trames-tcpip-wire/src/lib.rs)
[![License: Apache-2.0 OR MIT](https://img.shields.io/badge/license-Apache--2.0%20OR%20MIT-7c5269?style=flat-square)](https://github.com/project-trames/trames-tcpip/blob/main/LICENSE-MIT)

**Borrowed packet views, emitters, checksums, and reusable packet storage for Ethernet, IPv4, IPv6, ICMP, UDP, and TCP in `#![no_std]` safe Rust.**

`trames-tcpip-wire` enforces `#![no_std]` + `alloc` and `#![forbid(unsafe_code)]`, has zero external dependencies, and separates structural packet parsing from caller-selected checksum policy.

The `link` module includes Ethernet/IPv4 ARP. The `dhcpv4` module parses the primary options field and emits bounded client requests. Use `ndp::Neighbor` for IPv6 neighbor solicitations and advertisements, and `ndp::RouterAdvertisement` for router and prefix options. These views check the ICMPv6 checksum, hop limit and option boundaries and reject fragmentation.

## Highlights

`transport::FastOpen::REQUEST` and `FastOpen::cookie(bytes)` represent
TCP option 34. The codec accepts even cookie lengths from 4 through 16
bytes. It ignores duplicate or semantically invalid Fast Open options
and omits them on parsed segments without SYN. Use `..Default::default()`
in `Options` literals to leave the new `fast_open` field clear.

Feed `checksum::Sum::add` consecutive slices of a packet, even when a
16-bit word straddles two buffers. `finish` returns the same checksum as
`checksum::internet` on the concatenated bytes. Version 0.14 accumulates
native-endian words and converts the folded result once.

Use `ip::decrement_hop_limit` after validating a transit packet. It
updates IPv4 TTL and the header checksum or IPv6 Hop Limit. An expired
packet stays intact for an ICMP quotation. The optional
[core router](https://github.com/project-trames/trames-tcpip/blob/main/docs/routing.md)
adds next-hop selection and per-link queues.

`dns` reads and writes questions and resource records, preserves binary
labels and TXT strings, expands compressed names, and frames messages for
TCP. Use `Question::matches_reply` before accepting a truncated reply and
`Message::encode_response` to fit a UDP budget at record boundaries. The
[DNS guide](https://github.com/project-trames/trames-tcpip/blob/main/docs/dns.md)
also covers the core resolver and mDNS.

`multicast` parses IGMPv1/v2/v3 and MLDv1/v2 queries and reports with borrowed
source and record iterators. Its emitters produce complete membership reports
with IP headers, Router Alert and checksums. See the
[host integration guide](https://github.com/project-trames/trames-tcpip/blob/main/docs/multicast.md).

As of 0.10, `dhcpv6` parses client and server messages, IA_NA and IAADDR options. `write_option` and `emit_option` build nested options in caller storage. `ndp::RouteInformation` decodes and normalizes route prefixes and preferences. `domain::SearchList` validates uncompressed DHCPv6 and DNSSL names before exposing the first label.

- **Zero-Dependency `#![no_std]` Safe Rust**: Compiles cleanly for freestanding targets (`aarch64-unknown-none-softfloat`, `x86_64-unknown-none`) with `#![forbid(unsafe_code)]`.
- **Borrowed Zero-Copy Views**: Parse Ethernet (with 802.1Q VLAN tags), IPv4, IPv6 (with extension/fragment headers), ICMP/ICMPv6, UDP, and TCP directly from `&[u8]` slices.
- **Truncated ICMP Quotation Parser**: Dedicated `IpPacket::quoted` parser for ICMP error quotations whose inner payload is truncated below the original header length.
- **Caller-Controlled Checksums**: Parsing validates packet framing without forcing checksum verification; validate or update IPv4/transport checksums explicitly (including incremental updates).
- **Reusable Packet Buffers**: [`buf`](https://docs.rs/trames-tcpip-wire/latest/trames_tcpip_wire/buf/index.html) provides bounded, header-reserved packet storage for low-allocation transmit/receive loops.

For TCP payloads already in the output buffer, reserve
`Tcp::header_len()` bytes at the front and call `Tcp::emit_in_place`
on the complete segment. It writes the header and covers the existing
payload in the checksum. `Tcp::emit_with_tail` remains available when the
payload wraps in a separate ring buffer.

## Quick Start

The example uses the published 0.20 series. If you also use core, prefer
its `trames_tcpip_core::wire` re-export so the packet types match. See the
[API policy](https://github.com/project-trames/trames-tcpip/blob/main/docs/api.md).

```toml
[dependencies]
trames-tcpip-wire = "0.20.1"
```

Emit and parse an IPv4 UDP packet:

```rust
use core::net::{IpAddr, Ipv4Addr};
use trames_tcpip_wire::{
    ip::{IpHeader, IpPacket, UDP},
    transport::{Udp, valid_checksum},
};

let src = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1));
let dst = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 2));
let udp = Udp { src_port: 12345, dst_port: 4200, payload: b"hello" };

let mut wire = [0u8; 20 + 8 + 5];
let udp_len = udp.emit(src, dst, &mut wire[20..]).unwrap();
IpHeader::new(src, dst, UDP).emit(&mut wire, udp_len).unwrap();

let ip = IpPacket::parse(&wire).unwrap();
assert!(ip.valid_checksum());
assert!(valid_checksum(ip.header.source, ip.header.destination, UDP, ip.payload));
let parsed = Udp::parse(ip.payload).unwrap();
assert_eq!(parsed.payload, b"hello");
```

## Related Crates

- [`trames-tcpip-core`](https://crates.io/crates/trames-tcpip-core): Caller-driven IP interface and TCP, UDP, ICMP, and raw IP socket engine built on `trames-tcpip-wire` (also re-exports this crate as `trames_tcpip_core::wire`).

## Documentation & Benchmarks

- [Main Repository, Architecture & Benchmarks](https://github.com/project-trames/trames-tcpip#readme)
- [AI Agent Consent (`AGENT-CONSENT.md`)](https://github.com/project-trames/trames-tcpip/blob/main/AGENT-CONSENT.md)

## License

Dual-licensed under either the [Apache License, Version 2.0](https://github.com/project-trames/trames-tcpip/blob/main/LICENSE-APACHE) or the [MIT License](https://github.com/project-trames/trames-tcpip/blob/main/LICENSE-MIT), at your option.
