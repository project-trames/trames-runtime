# Native Windows socket events and packet metadata

These are host resource foundations for the complete Win32 network port. The
full `trames-net` integration is still in progress; this checkpoint does not
claim a complete Windows guest network stack or a runnable full guest session.

## Resource behavior

- One `SocketEvents` belongs to each original nonblocking socket endpoint.
  Winsock event selection is not installed independently for descriptor clones.
  The observer retains the native socket and removes its selection before close.
- `DatagramIo` acquires the provider-specific `WSARecvMsg`/`WSASendMsg` entry
  points once per original socket. Ancillary data is copied through bounded,
  aligned host storage. `SOCKET` values retain their full native width.
- Packet info uses native `IP_PKTINFO`/`IPV6_PKTINFO`. Selected source addresses
  are sent as native control messages; no guest control-message pointers are
  passed to Winsock. The existing network layer receives a full datagram before
  applying guest count/truncation rules.
- Coalesced notifications retain the original Unix datagram pair on Unix and
  use a manual-reset event on Windows. The resource's original deciding-state
  transaction covers clearing and publication, with no new service thread.

## Validation

Real host: `192.168.2.2`, Windows 11 x64, native Rust MSVC toolchain.

- `windows::socket_events`: 1 passed. Initial write, incoming data, and shutdown
  events refer to the original TCP connection after its original handle closes.
- `windows::datagram`: 2 passed. Independent IPv4 and IPv6 loopback peers verify
  payload, peer address, destination address, and the actual selected reply source.
  Both first and second datagrams wake the original event observer, validating
  re-enabling after `WSARecvMsg` on this host.
- `notify::tests`: 1 passed on Windows and Apple. Coalesced wakes clear and the
  same original receiver wakes again after clearing.
- Apple `direct_dns::tests`: 9 passed after replacing its notification transport.
- `trames-platform --all-targets`, Linux amd64 GNU: check passed.
- `trames-platform --all-targets`, Windows amd64 MSVC: clippy with warnings denied
  passed.

Previously validated shared-memory, Wayland, DNS, and interface tests were not
rerun for this additive host-resource checkpoint. Logs were collected under
`C:\Users\a123e\source\repos\` on the real Windows host.
