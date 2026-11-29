# SSH socket QoS — 2026-11-29

OpenSSH's `setsockopt socket 3 IP_TOS 184: Protocol not available` exposed
missing TCP IP_TOS handling. This batch adds IPv4 IP_TOS and IPv6 IPV6_TCLASS
to native socket controls, worker admission and virtual TCP. Existing scalar
syscall parsing supplies Linux's byte/int IP_TOS ABI; no new dispatch service
or coordinator thread is introduced.

Native controls change the retained host socket. Virtual TCP retains independent
IPv4/IPv6 values, applies them to new listener slots and active connections,
and emits them on SYN, SYN-ACK, data and immediate replies. The existing trusted
gateway transfers the class to its native transport before connecting and when
subsequent guest packets change class. Hybrid worker updates also replay into
the lazily created guest branch.

TCP applications change DSCP while retaining transport ECN bits; IPv4 integer
values truncate to a byte, and IPv6 accepts -1 (default zero) through 255.
UDP retains application-selected ECN bits. The reference is Linux v6.12
[IPv4 socket options](https://github.com/torvalds/linux/blob/v6.12/net/ipv4/ip_sockglue.c)
and [IPv6 socket options](https://github.com/torvalds/linux/blob/v6.12/net/ipv6/ipv6_sockglue.c).
Native IPv6 uses host libc constants and a local integer buffer, including on
iOS where socket2 does not expose the traffic-class accessor.

Validation on Apple AArch64 and the existing Linux AArch64 CI VM:

- Each host: all 216 trames-net library tests and 22 related trames-linux
  network/direct-control tests passed, 238 total with no skips or timeouts.
  The first pass had 237 passes and one incorrect new assertion: a handshake
  ACK sent before changing QoS legitimately retained the previous class. Only
  that capture test was corrected and rerun, passing on both hosts.
- Packet capture checks actual IPv4 and IPv6 SYN/SYN-ACK/data/ACK headers,
  connected updates, passive inheritance, reset and invalid-value behavior.
  Separate regressions inspect the actual native gateway transport and hybrid
  option replay. Syscall tests cover IP_TOS lengths 0/1/2/4, truncated readback,
  inaccessible memory and untouched output tails.
- Clippy for trames-net/trames-linux libraries and tests with warnings denied
  passed on both hosts. iOS simulator trames-net compilation passed.
- Original Alpine OpenSSH 10.0_p1-r11 connected, authenticated with a public key,
  executed `echo TRAMES_SSH_QOS_OK` and exited zero in all eight combinations:
  native/virtual network, IPv4/IPv6 and 1/4 interpreter CPUs. IPQoS was explicitly
  `ef` (184); no setsockopt warning occurred. The automatic test provides a real
  stdin pipe; inheriting the tool's absent stdin initially caused an unrelated
  host-console POLLNVAL after successful authentication.

Original OpenSSH APK: Alpine v3.22 main/aarch64,
SHA-256 `8df7c09e340fefe4c0e46a9af5eb41be6f40fff7eb35906d8e0258b477f50063`.
The verified existing Alpine base archive and unmodified extracted SSH/crypto/
zlib payloads were imported through the normal CLI file interface. A modified
rootfs archive was correctly rejected by the existing distribution verifier.
Raw commands, bounded-test receipts and SSH logs are under the product's ignored
`target/validation-socket-qos-20261129/`; Linux per-test output is under
`target/local-ci/io/socket-qos-20261129/regression/`.

This is targeted socket-QoS acceptance. It does not claim a new full gVisor run
or physical-iPad SSH workload test.
