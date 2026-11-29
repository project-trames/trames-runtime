# Native SO_REUSEPORT / nc listening — 2026-11-29

OpenBSD netcat's `nc -l` failed with `Couldn't set SO_REUSEPORT: Protocol not
available`. Virtual TCP/UDP already implemented Linux option 15, but the native
socket option mapping and captured worker control admission omitted it.

The native endpoint now sets and queries the original host socket's
`SO_REUSEPORT` through socket2, which supplies the host-specific option constant.
Guest nonzero integers enable it and zero disables it, matching
[Linux's SOL_SOCKET handling](https://github.com/torvalds/linux/blob/v6.12/net/core/sock.c).
The worker whitelist admits both setsockopt and getsockopt. Existing hybrid
saved-option replay transfers it into a lazily created guest branch. No new
thread, service, lock or mirrored option state is introduced.

The implementation and regressions were completed as a batch before validation:

- Apple AArch64: all 217 trames-net tests and 23 related trames-linux tests
  passed, 240 total, no skips or timeouts.
- Linux AArch64 CI VM: the same 240 tests passed. Existing virtual reuse-port
  owner and per-flow receiver tests remain passing.
- Both hosts passed Clippy for the affected libraries/tests with warnings denied.
  The aarch64-apple-ios trames-net build check also passed.
- New transport tests query the actual native reuse-port flag, toggle negative,
  zero and positive values, bind two sockets to the same port, listen on both
  TCP sockets, and reject a third non-reuse socket. They cover TCP/UDP and both
  IP families without relying on SO_REUSEADDR to hide a missing reuse-port flag.
- Direct syscall tests cover TCP/UDP, IPv4/IPv6, native/virtual paths, scalar
  normalization, truncated getsockopt output, short input, inaccessible memory
  and preservation of option state after failed setters. The hybrid replay test
  also exercises a captured original worker control.
- Original Alpine netcat-openbsd 1.229.1-r0 passed twelve end-to-end cases on
  the Apple-host interpreter: IPv4/IPv6 at 1/4 CPUs, native listener bidirectional
  transfers twice on the same port, and virtual listener/client bidirectional
  transfers. All returned zero without stderr warnings. A valid stdin pipe is
  supplied to native nc; each unchanged verified Alpine base is initialized once.

Netcat APK SHA-256:
`f9adc9def6aa99c8530c4986ca432ae92e4a3773730a65ff0ba4e749d05feb63`.
The original nc, libbsd and libmd binaries were imported through the CLI's normal
file interface. The first fixture incorrectly targeted Alpine's existing BusyBox
nc symlink and was rejected with EEXIST; using a distinct executable path fixed
the fixture without changing the original program or the production import API.

Raw bounded receipts are under the product's ignored
`target/validation-reuseport-20261129/`; Linux per-test output is under
`target/local-ci/io/socket-qos-20261129/reuseport-regression/`. This batch does not
claim a new full gVisor sweep or identical native-host load-balancing policies.
