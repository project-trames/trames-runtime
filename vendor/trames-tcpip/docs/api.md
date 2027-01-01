# Public API on the way to 1.0

0.21 keeps the public interfaces of 0.20.1. Cargo treats the two minor
series as distinct, so update both dependencies together if you use both
directly. Importing packet types through `trames_tcpip_core::wire` always
uses the version selected by core. Mixing versions creates distinct Rust types.

For one endpoint at a time start with [the async stack](async.md).
For explicit scheduling and multiple queues see [connection management](connections.md).

## Compatibility policy

The following surfaces are candidates for the 1.0 contract. The source
compatibility check covers both crates, including optional features.

| Surface | Caller-visible contract |
| --- | --- |
| `wire` packet modules, `buf` and `checksum` | Borrowed views, emitters, buffer ownership, explicit checksum policy and typed parse failures |
| `core::time`, `device`, `storage` | Monotonic time, packet metadata, device retry ownership, bounded queues |
| `core::iface` | Configuration, scheduling, socket generations, flow admission, queue loans and counters |
| `core::socket` | TCP, UDP, ICMP, raw sockets, typed errors and byte budgets |
| `ethernet`, `autoconf`, `routing`, `multicast` | Opt-in link handling, address configuration, route selection and group membership |
| `dns`, `mdns`, `async` | Opt-in resolvers, service discovery and [async sockets](async.md) |

Here `core` denotes the trames-tcpip-core crate. Both crates use `no_std`
with `alloc`. The current Rust floor is 1.88.0. The compiler check covers
that floor separately from the API comparison.

- Preserve the existing fields of `iface::Config` and `iface::Progress`.
  Existing struct literals and exhaustive patterns must keep compiling.
  Prefer methods or separate options for new controls. Use
  `..Config::default()` to inherit defaults you do not need to change.
- New diagnostic snapshots and handoff errors are non-exhaustive. Read
  fields by name and allow a fallback when matching an extensible enum.
  The original `transport_info()`, `attach()` and `restore()` remain available.
- Protocol errors implement `core::error::Error` and `Display`. Match typed
  variants in code. Messages may change. Async and DNS connection errors
  expose the underlying cause through `source()` when present.
- BBR remains experimental. Rate estimates, congestion heuristics, packet
  batching, exact timer choices and performance measurements can change.
  The API check still covers the public signatures. Private link offloads
  require agreement between the driver and its peer. Rust memory layout,
  internal handles and allocator behavior are outside the wire contract.

## Check a change

Use a checkout containing the `v0.20.1` tag. The API job compares the
default and all-feature builds separately, with a minor release policy
even across pre-1.0 releases. This makes a removed method fail the check
even when the version change would normally permit it.

```sh
cargo +stable install --locked cargo-semver-checks --version 0.52.0
RUSTUP_TOOLCHAIN=stable sh .github/check-api.sh
cargo +stable test --workspace --locked --all-features
```

Review reported breaks before advancing the baseline in
[`check-api.sh`](https://github.com/project-trames/trames-tcpip/blob/main/.github/check-api.sh). For an intentional break, document
the migration and test a downstream consumer before changing the baseline.
A signature check cannot establish timer behavior, queue ownership, target
specifics or interoperability. See the [connection guide](connections.md)
and [downstream tests](../crates/trames-tcpip-core/tests/api.rs).
