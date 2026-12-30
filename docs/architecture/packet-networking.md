# Guest Ethernet and packet networking

Mac and iPad use the same userspace Linux network implementation. Guest-owned
links carry real Ethernet frames; ordinary native root-namespace TCP/UDP keeps
its BSD socket path. No host NIC, host bridge, host TAP, or host firewall is
configured. There is no protocol broker or coordinator thread.

## Protocol stack

[trames-tcpip](../../vendor/trames-tcpip/README.md) provides the IP device,
TCP, UDP, ICMP and raw endpoints. The vendored Rust workspace builds with
`no_std` and `alloc`. [REVISION](../../vendor/trames-tcpip/REVISION) pins
the [upstream source](https://github.com/project-trames/trames-tcpip).
`trames-net` owns the Linux socket API, policy, routing, neighbors, Ethernet
and native egress. Hosted and Guest callers use the same protocol implementation.

The namespace tables and netlink handlers use the stack's `IpCidr` for
prefix validation, network addresses and directed broadcast detection.
The forwarding hook calls `wire::ip::decrement_hop_limit` exactly once
after choosing an egress and before the forward filter. Linux rule order,
route ties, marks and connection tracking stay in `trames-net`. The
[multi-interface router](../../vendor/trames-tcpip/docs/routing.md)
is an optional driver for standalone embeddings. Runtime does not enable
an additional routing pass on guest traffic.

Each node supplies its own address list, entropy seed, monotonic clock and
queue-backed IP port. The interface indexes listeners, connected tuples,
pending work and deadlines. Handles distinguish generations of a reused
slot. The fabric drives the interface on input, socket changes and timer
expiry. Its existing gateway approves external TCP connections before
opening a transparent endpoint. The separate upstream flow admission API
allows application-owned IP links to accept new flows. Runtime requires
no host TUN device.

Node creation obtains an independent 16-byte TCP sequence key and an
8-byte general seed in one request to the deployment entropy provider.
Both Hosted and Guest return an error if that source is unavailable.
The [transport limits](../../vendor/trames-tcpip/docs/transport-protection.md)
cover out-of-order storage, automatic replies and passive admission.

A new SYN can replace a TIME_WAIT entry only after the sequence or
timestamp check and successful admission by a listening endpoint or
forwarder. If passive opens fill the listener, both Hosted and Guest
answer new connections with stateless SYN cookies. A verified ACK uses
a matching idle slot or recycles the listener's oldest passive half-open
child. A conservative MSS bucket and SACK permission survive overflow.
With the built-in clock and a timestamp offer, the authenticated echo
also restores window scaling, timestamps and classic ECN. Otherwise
the handshake omits those three options. A TIME_WAIT replacement
waits for an idle slot to preserve sequence continuity. A stale SYN,
a queue full of completed children or a rejecting socket filter leaves
the old entry and its deadline intact.

The [Fast Open API](../../vendor/trames-tcpip/docs/fast-open.md) is
opt-in for direct stack users. Runtime keeps normal application traffic
on the standard handshake. Enabling replayable requests requires an
application decision. No new Linux socket flags are exposed by this pin.

Runtime reads the stack's named `transport_metrics()` when filling
`TCP_INFO`. Durations are converted to microseconds at the ABI boundary
and the congestion window to whole segments. See the
[connection lifecycle guide](../../vendor/trames-tcpip/docs/connections.md)
for handle lifetimes and the distinction between outstanding bytes and
data still waiting for transmission.

## DNS

The native proxy and the virtual gateway share request ownership in
[`trames-net`](../../crates/trames-net/src/dns.rs). Before a raw reply can
complete a Hosted or Guest request, the [DNS codec](../../vendor/trames-tcpip/docs/dns.md)
checks the transaction ID, response bit, opcode, single question, name,
type and class. A truncated reply with a complete matching question can
still reach the client for TCP retry. A mismatched reply completes the
original request with SERVFAIL.

The platform resolver still supplies host answers. Local `.trames` names
follow live endpoint leases with TTL zero. `trames-kernel-net` keeps the
dependency-free ABI, request policy and stream framing. The upstream stub
resolver, Happy Eyeballs connector and DNS-SD publisher are opt-in library
APIs. Updating the codec opens no new listeners or external connections.

## Multicast listeners

Each guest Ethernet, bridge, veth, TAP or TUN link has its own
[IGMP and MLD host](../../vendor/trames-tcpip/docs/multicast.md).
The existing fabric advances query timers and retransmits reports. A link
joins a source when any socket wants it, and withdraws that interest when
the last such socket leaves or closes. The socket keeps its own INCLUDE or
EXCLUDE list. Address replacement and link recovery reannounce subscriptions.
Loopback keeps local filters without emitting reports.

On static guest links the existing neighbor discovery path handles solicited
nodes immediately. The first IPv6 subscription or valid MLD query starts
advertising the solicited-node groups. This keeps an idle unicast link free
of unsolicited control traffic. TUN carries IP packets directly. Ethernet
uses multicast MAC addresses. Incoming and outgoing control packets use
the namespace packet hooks and do not create tracked connections.

Virtual UDP sockets implement IPv4 source membership options and the
protocol-independent `MCAST_*` group and source filters. The virtual stack
allows any-source joins on source-specific group ranges for Linux applications.
The standalone interface defaults to requiring explicit sources there.
Each matching socket has its own packet filter, queue budget and readiness
notification. Receivers can share the same payload. A zero multicast TTL
or hop limit always suppresses link transmission. The
[Linux comparison](../validation/trames-tcpip-multicast-20261229.md)
records the cases where that differs from the reference kernel.

This scope covers guest-managed sockets. A wildcard hybrid socket spanning
both host and guest networks rejects membership changes. The bridge retains
its existing multicast flooding policy. Multicast routing, PIM, snooping
and application-level service discovery remain outside this listener API.

## Data path

An IP socket resolves its actual next hop with ARP or IPv6 NDP. The resulting
Ethernet frame crosses veth endpoints, bridges and private Trames links by
MAC/VLAN, independently of destination IP. Arbitrary EtherTypes and RAW source
MACs are preserved. A static FDB entry can redirect normal UDP to a TAP sink;
there is no parallel IP shortcut that bypasses the bridge.

Each bridge owns its forwarding database. Known unicast goes to the learned
port; unknown unicast, broadcast and multicast flood eligible ports. Learning,
port state, hairpin and independent flood flags apply on the actual path. Static
forwarding entries and local MAC entries are distinct. Dynamic entries age
lazily (Linux clock ticks, default 300 seconds; zero disables expiry). Port
removal/detachment clears its learned entries and neighbor state. Local veth
attachments that would create a known bridge cycle are rejected.

802.1Q filtering supports access/trunk ports, PVIDs, tagged/untagged egress,
VLAN membership and range updates. VLAN configuration is validated before
publication. Filtering is off by default, as on Linux. With filtering enabled,
unknown VLANs cannot cross ports. The bridge local endpoint has its own VLAN
membership. Endpoint VLAN netdevices and stacked/service tags are separate,
unimplemented features.

ARP requests/replies and IPv6 NS/NA are actual observable packets. A bounded
neighbor cache holds unresolved datagrams, retries probes, releases pending
traffic on resolution and reports failed/stale neighbors. Explicit entries
remain authoritative. NDP validates hop limit, checksum and options and handles
DAD requests. This is basic reachability probing, not a complete Linux NUD,
router-advertisement, SLAAC or neighbor-proxy implementation.

The existing IPv4/IPv6 routes, nftables filter/NAT and connection tracking remain
at IP endpoints. Optional bridge IP filtering uses the same hooks. Only this
filtering path reassembles fragmented datagrams before L4 matching, then
restores wire fragments. A plain bridge forwards fragments without inspecting
transport headers. Virtual gateway endpoints also reassemble wire fragments
before flow lookup; large native UDP replies are fragmented for Ethernet MTU.

## Private TCP and packet visibility

Two accepted endpoints of one established TCP connection can share a
connection lock. The registry retains the original handles and generations.
Activation checks both tuples, routes, link and neighbor state, unmodified
conntrack entries and empty transit queues. A private loopback pair or two
directly attached Ethernet neighbors can qualify. A separate permit covers
a resumable data syscall. The actual transport borrow lasts only for the IO
operation. No pair holder waits for the registry or a topology writer.
Other pairs can transmit concurrently even while the registry is busy.

The two TCP engines exchange typed segments directly from the sender's
retransmission queue. New data is grouped into at most 64 logical segments
and 65,535 IP bytes. The advertised MSS, congestion window, receive credit,
ACKs and protocol deadlines still apply. The typed path avoids constructing
and checksumming a byte representation. Counters account for the logical
packets and headers. Only delivered traffic refreshes connection expiry.

Each turn rechecks topology revisions, capture, firewall state and connection
liveness. Control operations, timers and teardown put both original sockets,
queued bytes and pending readiness edges back in the interface before access.
A busy resumable operation returns a subscription. Link faults, raw readers,
packet sockets, socket filters, NAT, policy routes, bridge forwarding and
external Ethernet peers use the packet path. These controls remain serialized
within their fabric. A registry lookup or wake publication is separate from
moving stream data. Callbacks run after release.

### Private outbound gateway connections

An active Hosted open can use the same per-connection lock after the
gateway has admitted the flow and both TCP sockets are established. The
client, router-side TCP socket and the gateway's native relay stay together.
The relay leaves the gateway table while borrowed, so there is still just
one reader for its host socket. A turn checks readiness and transfers a
bounded amount of data on the calling worker. Other connections can advance
without acquiring the fabric registry. Handshake, policy, publication and
close still run on the fabric.

This requires the original tuple, a direct route to the private router,
a live neighbor and an unchanged traffic class. A shared external link,
pending packets, link faults or packet observation prevent activation.
The normal gateway and a borrowed relay use the same code for short writes,
urgent marks, errors and half-close. Control and driver turns restore both
sockets and the relay before inspecting the table or registering waiters.
If the data reader consumes a terminal event, it also schedules the handoff
so the driver can observe EOF without another native edge.

A standalone single-socket read with the default low-water mark can wait
on the relay's native socket. The wait holds a reference to the socket and
releases the connection lock. The caller's timeout, the next protocol
deadline and a 20 ms handoff bound limit that wait. A registered driver,
custom low-water mark or multiple wait sources use the fabric wait path.

### TCP queues between Hosted processes

Two directly connected Trames peers can use several streams under the
same Wire listener. Each peer advertises its queue count in an optional
locked `mq-ID` record tied to its current listener. `Fabric::attach_named`
uses the available parallelism. `attach_with_queues` accepts a limit, with
zero selecting the original TL2 v1 stream. Both peers use the smaller
advertised count and the same `QueueMap` seed. Each direction of a TCP flow
uses its queue index from the SYN onwards. The extra TL2 v2 streams open
on demand. A missing advertisement keeps the v1 protocol. ARP, neighbor
discovery, broadcasts and datagrams retain their original link.

When an identified inbound stream disconnects, Wire invalidates that
peer's queue advertisement. A nonblocking peek on the unused direction
of each matching sender retires confirmed closed streams, including
cached TL2 v1 streams. The next flush accounts for the remaining frames
once. A live reverse stream retains its write offset and queue.

The fabric owns port binding, listeners, handshakes, policy and close.
For established, accepted streams with an unchanged direct route and
neighbor, it lends the original sockets, their timers and the matching
Wire channel to one `TcpQueue`. Several flows can hash to one queue.
Different queues can progress on existing application workers. A short
data borrow covers that queue only. The driver observes the same wait
sources, handles ready or due queues and incorporates their deadlines
into the next wake. It can deliver a read edge on one queue while another
is busy. Completed callbacks run after releasing the data and registry locks.

Each owner reads the monotonic clock after obtaining the queue. Reading it
before the borrow can put a driver behind an intervening application send
and cause PAWS to reject valid data. Local pairs and Wire queues use the
same microsecond origin as the parent interface. TCP timestamp options
still count milliseconds. The next wake follows the earliest deadline or
readiness event. No periodic tick is needed.

Each direction charges complete records, including partially written ones,
against its existing 2 MiB limit. A queue only asks TCP to produce as many
full MTU frames as can fit after reserving one ordinary port batch for
handoff. At zero credit the queue still accepts data and ACKs. A writable
event resumes output. The ordinary path also checks for write edges between
batches when it has a blocked queue.

One credit covers one physical IP packet. TCP can prepare up to 64
consecutive segments within the remaining credits, poll work and ring
space. It assigns individual IPv4 IDs and checksums. A queued Wire write
keeps the length and Ethernet header alongside the owned IP buffer and
submits both slices in order. On input, the direct path checks the
addresses, protocol, lengths, checksums and socket eligibility while the
record is still in the read buffer. The steering decision and
`TcpQueue::receive_checked` share a borrowed `TcpIngress`. Only accepted
IP bytes move into the queue. The first exception and everything that follows stay in order
for ordinary frame processing. Both paths count against the same read
budget and use the existing record format.

When a negotiated queue has no partial input, the reader can consume
complete records directly from the shared scratch buffer. It saves an
incomplete header, a partial packet or bytes beyond the current budget in
the channel before reusing the scratch space. A short read ending at a
complete, accepted record can end the turn. The existing subscription
handles new input. A single flow with an empty send queue can also start
a write without a speculative read if there is no buffered input, pending
output, read notification or due deadline. A shared owner still services
the other flows. Readiness changes are published after the turn.

An ordinary TL2 v1 stream can fill during a fabric turn, which may send
several batches between input polls. If a blocked stream has less than a
port batch of room, the link checks for pending writable events once per
flush before retrying the send. Each slot accounts for the complete IP
packet, Ethernet header and record length. Partial writes retain their
full charge. A slow peer can still exhaust the bounded FIFO. The check
does not wait for a reader or enlarge the queue.

Packets still carry Ethernet and IP headers and TCP checksums. A control
segment, unknown flow or change in eligibility hands the channel and
unprocessed input back in order. Control operations recover the same
slot generations, ready events, counters, partial frames and write offsets
before accessing sockets. NAT, packet observation, raw input, filtering and
policy routes retain ordinary packet processing. Hosted Wire and the
private Guest NIC share this transport handoff. Their framing, queue
selection and readiness sources remain device specific.

### Private Guest gateway

The HVF and WHPX monitors negotiate a private, fixed set of virtio-net
split rings at boot for a terminating gateway. A Guest carrying the
`TRMSMQ01` boot tag can accept a `NET2` grant. The monitor uses the
active CPU count, capped at 64 pairs and one pair per 128 MiB of boot
RAM. It reduces the count until all pairs fit together on one side of
the device hole. The kernel checks the complete extent against the launch
prefix, RAM limit and CPU grant before acknowledging any pair. Ring
indices and doorbell offsets stay fixed for the life of the device.

At 512 MiB or more, each pair reserves two rings with 32 slots of 64 KiB
plus ring metadata. The TCP offload offer and acknowledgement occupy
unused words after each TX available ring and its event index. An older
monitor, older kernel or single CPU uses the original `NET1` pair with
the same optional offload negotiation. Below 512 MiB the device uses a
single pair with 256 slots of 2 KiB per ring. Framed Ethernet streams
and the inherited Linux vhost TAP remain single-pair devices.

For external TCP and negotiated unicast UDP, the kernel and monitor derive
the same queue index from the wire addresses and ports in either direction.
The NET2 mapping uses
`QueueMap::with_port_striping` with seed `0x54524d534d513031`. Sequential
ephemeral ports advance across queues within a 256-port block. Arbitrary
flows can share a queue. A different queue cannot open a second native
connection for the same tuple. Queue zero owns router traffic, publications,
UDP ports 0 and 53, multicast, control traffic and fragment reassembly.
A completed external IP datagram can move from queue zero to its transport
owner after reassembly. Unnegotiated UDP stays on queue zero.

On private multiqueue NICs, each successful external TCP open records
the next queue index in its node. An implicit connect starts the ordinary
port search at a candidate for that index, if one is found within two
queue widths. This avoids cancellation of source and destination port
offsets when opening successive connections to different ports. The
hint never excludes a port. Existing bind, tuple and TIME_WAIT checks
still apply. An explicit binding, including a port assigned by `bind(0)`,
keeps its port and contributes its actual queue to the rotation.
Router services and single-queue NICs keep their original selection.

UDP steering and segmentation require the `TRMSUD01` image marker at
`0x10fe0`, the earlier `TRMSMQ01` marker and a large private ring. The
monitor writes `0x5544` in the third offer word of every TX pair. The
kernel verifies the complete set before posting descriptors. Older images
and monitors keep their previous TCP behavior. These words are private
to the terminating gateway. TAP, vhost and ordinary Ethernet links use
individual datagrams.

The private ten-byte header uses type 5 for UDP, a little-endian payload
offset of 42 or 62 including Ethernet, and a nonzero UDP payload segment
size. The other fields are zero. A tagged record carries at most 128
datagrams. A short final datagram closes the run. Both ends validate the
lengths, IP family, checksums and logical MTU even if the entire aggregate
fits one MTU. Empty datagrams travel separately. An untagged large UDP
datagram follows ordinary IP fragmentation.

For `sendmmsg` the calling task can defer the fabric poll for a group
of up to 16 messages, flushing before another message would cross 32 KiB.
One larger message can travel on its own. Each message keeps its own
destination, control data, return length and fault boundary. A partial
return or wait flushes the accepted prefix. No queue lock spans a user
memory access. `recvmmsg` retains the per-message copyout and truncation
rules. Only sockets that enable `UDP_GRO` can receive a grouped payload
and its segment size.

The first exchange follows ordinary routing and connection tracking.
Bidirectional, untranslated UDP can then reuse the private route for
single packets and tagged runs. Each turn checks routing, policy, device,
neighbor, observers and flow lifetime again. Loss of eligibility expands
the run in order before the ordinary hooks. A queue may join consecutive
compatible packets after those hooks. It flushes the run on a different
header, control traffic or end of turn. The gateway still sends each
datagram separately to the native socket. On return it only joins replies
with matching metadata and recoverable headers. If the RX ring is full the
pending output retains its tag. A bounded Guest receive turn may deliver a
prefix and must drain its remaining datagrams before the next descriptor.

The Guest moves a pair's cursors, posted slots and backlog together with
its established sockets. Each pair signals its own waiting operations.
The existing shared interrupt also signals the fabric for control traffic
and deadlines. A wait registration can inspect driver state without
reclaiming unrelated queues. A control change reserves active queues
before restoration and releases its permits on contention. A busy
queue yields its next admission to a waiting control operation.

The monitor keeps independent connection tables, native sockets and
timers for each pair. Its existing event loop combines native waits and
rotates the first pair on each turn. A vCPU handling a TX doorbell can
advance a burst of at least four outstanding descriptors on its pair.
Only one caller advances each pair at a time. A contended caller skips
that turn and the doorbell wakes the event loop. No new thread or exit
is required to assist. This is a private board ABI with a shared interrupt.
It has no guest-programmable RSS table or run-time queue resizing.

Only a negotiated descriptor can carry a TCPv4 or TCPv6 batch. The virtio
header declares the TCP payload limit and header length. There are no partial
checksums or cross-VM pointers. The monitor copies the bounded descriptor
before validation. The Guest and gateway check complete checksums at the VM
boundary. Neither endpoint grants a route or access to a host service based
on an offload tag. Before a newly observed packet can reach a filter, tap,
or ordinary link, the stack reconstructs the individual TCP segments with
their sequence numbers, flags, IP lengths and transport checksums. A regular
large datagram retains its normal IP fragmentation semantics.

On Guest transmission, the ring writer copies the virtio header, Ethernet
header and IP bytes directly into a free slot. A blocked transmission keeps
the complete record in the bounded backlog. On the monitor side, a private
snapshot of all transmitted bytes remains mandatory. The gateway borrows
that snapshot after checking Ethernet framing. On the return path, a
synchronous callback writes the separate headers and IP data into a Guest
RX slot. Its slices expire when the callback returns.

The default software TX backlog remains FIFO. A board can call
`Nic::set_fq_codel(Some(config))` before `Fabric::attach_nic` to enable
[FQ-CoDel](../../vendor/trames-tcpip/validation/0.17/README.md) independently
on each pair. The stock Session board leaves this off. A packet with
immediate ring credit goes straight into a descriptor. Waiting frames use
the pair's own byte deficits, enqueue timestamps and per-flow delay
controllers. There is no new worker, timer or board capability.

`virtio::FqCodelConfig` sets the byte budget per pair. The software record
limit is also capped at one ring depth. A tagged batch occupies one record
but pays for every segment's headers, including Ethernet and VLAN. Marking
ECN on a shared frame preserves earlier observer snapshots. A borrowed TCP
owner takes the entire scheduler with the pair. Changing or disabling the
policy requires all pairs back with empty software queues and no pending
UDP aggregate. A successful change resets the per-pair counters.

`Nic::fq_codel_stats(index)` counts only queued traffic and returns `None`
for a disabled or borrowed pair. `Nic::flush` reports deferred losses once,
in logical packets. Service depends on ring completions. Delay after the
device takes ownership remains outside the controller.

After policy checks and earlier input, an eligible receiver can pass a
checked IP record directly to `Interface::receive_tcp`. This still runs
TCP sequence, timestamp, checksum and window checks and accounts for the
original segment count. A pending record, changed socket or new observer
returns the packet to ordered processing with its segmentation metadata.
When a control packet precedes a batch, the Guest retains the suffix
for the next turn so that expanding several aggregates cannot overrun
the transit port. A `TRMSMQ01` image also supports RX refill notifications
on a single pair, including the small-memory layout. When such a ring
runs out of slots, the monitor arms a refill doorbell and retains the
unsent suffix of one bounded turn. It suspends native readiness for that
pair until the Guest returns space. The remaining queues continue
independently. An older kernel keeps the original drop-on-full policy.

When a Session exits normally, the last executor gives closing TCP
connections on the Guest NIC one shared second to receive their final
ACKs. It subscribes to the existing completion signal before processing
the rings and releases the fabric before waiting for a completion or
protocol deadline. Acknowledged FINs no longer turn into resets during
namespace teardown. An ordinary descriptor close keeps its asynchronous
behavior. An aborted Session or namespace drop skips this wait.

Ordinary stream reads can hand an entire receive allocation to the caller.
A partial read copies its prefix. Peeking, truncation and urgent data
retain their Linux behavior. The gateway writes the first contiguous
part of a wrapped receive queue to the native socket and leaves any
suffix queued until writable. In the other direction a new connection
offers 16 KiB for the first native read. Full offers double the next
request up to 256 KiB. Reads below one quarter of a full offer halve it
down to 16 KiB. A ring boundary, a short available window and an urgent
byte leave the estimate alone.

The existing gateway pass can reclaim empty TCP queues after 30 seconds
without accepted TCP traffic. This adds no timer or background worker.
Receive credit, pending data and logical buffer limits survive reclamation.
The [stack measurements](../../vendor/trames-tcpip/validation/0.19/README.md)
cover in-memory connections and separate the effect of listener indexing
from the cost of per-flow admission.

The gateway can acknowledge Guest data before the host socket accepts
the last bytes. After joining the vCPUs, the monitor gives streams that
received a Guest FIN one additional second in total to write this suffix.
It waits for native writability across all pairs without holding a fabric
lock. It accepts no new connections during this step. These bounds apply
only after the application has finished. If a peer never reads, either
side can still discard pending data on timeout.

## Linux controls

| Interface | Implemented scope |
| --- | --- |
| `ip link` | veth, bridge, namespace moves for movable links, master attachment, link state and existing interface controls |
| `bridge link` | AF_BRIDGE port state, hairpin, learning, unicast/multicast/broadcast flood controls |
| `bridge fdb` | AF_BRIDGE neighbor dump, add/replace/delete; dynamic, static and local entries; MAC moves and lazy aging |
| `bridge vlan` | AF_BRIDGE SETLINK/DELLINK and dumps, PVID/untagged flags, VLAN ranges |
| `ip neigh` | IPv4/IPv6 dumps and explicit add/change/replace/delete, plus traffic-learned ARP/NDP cache |
| AF_PACKET | RAW/DGRAM, actual frame capture/injection, protocol/interface binding, outgoing suppression, promiscuous/all-multicast/multicast membership, peek/truncation and poll/epoll |
| Classic socket BPF | Verified `SO_ATTACH_FILTER`, detach/lock, actual Ethernet-byte loads and snap lengths |
| `/dev/net/tun` | Single-queue TUN and TAP, persistence toggle, optional PI, ioctl configuration, interface reporting, read/write, poll/epoll and nonpersistent final-close cleanup |

Mutating controls require the existing guest capabilities. Manual link/FDB/
neighbor updates notify the existing rtnetlink subscription groups. Dynamic
learning and lazy expiration are currently visible through dumps, without
asynchronous learning/aging multicast notifications. Unsupported bridge options
(e.g. enabling STP or multicast snooping) return an error instead of advertising
an implementation.

With PI enabled, TUN/TAP has the four-byte Linux `tun_pi` header. TUN carries IP;
TAP carries the complete Ethernet frame and preserves its outer EtherType.
Final close removes nonpersistent interfaces and their routes; dup/fork retain
the original open file and namespace. `TUNSETPERSIST` controls persistence.
Owner/group delegation, multiqueue, vnet headers and checksum/GSO offloads are
not advertised.

## Ownership, wakeups and isolation

The original fabric transaction moves frames; switches and neighbor tables own
their state. Broadcast actions share immutable frame storage. Work queues,
neighbor pending data and fragment caches are bounded. Stable-MAC FDB hits use
a read lock and relaxed timestamp update; MAC moves update that bridge's table.
Absent packet observers, capture skips its observer/queue lock and packet copy.

Private Trames networks transport length-framed Ethernet through nonblocking
Unix streams. Each outbound stream owns its partial-write offset and bounded
2 MiB pending-frame queue. A frame is retained across short writes; actual
writable readiness resumes a blocked connection. Wire allocates one 64 KiB
read buffer on first input and one per independently driven channel on
first activation. Each receiving stream retains its own
incomplete header or payload. Decoding accepts full-size IP datagrams across
reads. The existing executor observes one stable resource event source.
Learned unicast avoids directory discovery. Flooding discovers peers only
within that named network. The link is internal to Trames. The 0.6 queue
extension interoperates with the 0.5 v1 link in both directions. Other
version pairs require separate validation. The link never exposes the LAN's
L2 segment. STP/RSTP, distributed loop detection, LACP and multicast snooping are
not implemented; userspace relays must not form forwarding cycles. The bounded
work slice/queues contain floods, but do not make a cyclic topology useful.

Virtual UDP applies SO_RCVBUF/SO_SNDBUF before bind and to live sockets.
Packet descriptors derive from the byte budget (including zero-length
messages). An empty receive queue may accept one complete UDP datagram
or raw IP packet larger than SO_RCVBUF. The full size stays charged while
a reader peeks, until the datagram is consumed. Shrinking
below occupied data preserves the queue and blocks enqueue until it drains.
The IP port carries whole datagrams through routing and NAT. Egress fragments
IPv4 and IPv6 at the selected link MTU. A busy port retains unsent packets
for retry.
When an accepted datagram leaves a UDP queue at least three quarters full
by bytes or records, or unable to fit another equal datagram, a Hosted
sender gives a waiting reader priority on unlock. After an outer release
it yields once to runnable readers. Full-queue drops never wait or retry.
Guest uses the usual scheduler notifications. A contended empty read can
reuse EAGAIN only for the last completed transaction of a local fabric with
no dynamic sources. Delivery, errors and shutdown invalidate this hint.
TCP half-close also
notifies local waiters after unlock, including when the peer window is zero.
A full nonblocking writer advances its own pending protocol work before
returning EAGAIN, without reacquiring the fabric or borrowing a guest task.

Endpoint fragment caches retain received spans and charge up to 4 MiB
per IP family. Pressure evicts the least recently updated incomplete
datagram. Each receive batch shares a monotonic timestamp. Adding a span
updates the existing entry and preserves the first fragment's expiry.
IPv4 entries expire after 30 seconds and IPv6 uses the network namespace
timeout. Overlaps invalidate a datagram. An IPv6 atomic fragment bypasses
incomplete entries even when its ID matches. Pure bridge forwarding does
not reassemble packets.

The fabric owns registration, packet processing, forwarding, shared protocol
timers and control operations. Only dirty nodes, queued ingress and due
deadlines poll interfaces. Buffered reads do not advance unrelated nodes.
Eligible private TCP data uses a local pair or a Wire queue as described above. Empty policy
and non-translating conntrack hits avoid redundant rule locks, route lookups
and transport checksum rewrites.

A weak protocol-resource handle registers its actual native/Unix event sources
and earliest protocol deadline with the existing executor. It can complete ARP
and deliver a queued UDP datagram after the sending guest task goes to sleep,
without borrowing that task's CPU or address space. Idle resources have no
periodic timer. No new polling bus, resource-service thread, task authority,
guest-memory authority or global guest stop is introduced. Callbacks run after
fabric/topology locks are released; executor progress runs outside its queue
mutex. Final namespace-group close retires the subscriptions.

Native-only applications do not create a fabric/event poller for this facility.
Their normal TCP byte capability remains independent. Packet sockets cannot
capture the host's native traffic or bind to the direct host-backed interface.
Classic socket BPF is separate from seccomp and `bpf()`; this does not add XDP,
TC or general networking eBPF. Existing IP protocol/extension-header limits
continue to apply.

## Reproducing the Linux ABI check

Run these commands from the trames-ipad checkout, which contains the runtime
submodule. The standalone fixture exercises interface ioctls, socket BPF, epoll, TUN UDP
round trips, TAP, bridge/VLAN rtnetlink controls and opaque frame forwarding:

```sh
python3 runtime/scripts/build-packet-fixture.py target/packet-tun/packet-tun
cargo build -p trames-cli --locked
target/debug/trames-run --network full --cpus 1 --max-instructions 100000000 target/packet-tun/packet-tun
target/debug/trames-run --network full --cpus 2 --max-instructions 100000000 target/packet-tun/packet-tun
```

## Protocol stack replacement — 2026-12-26

The [migration report](../validation/trames-tcpip-20261226.md) records the
pinned upstream version, platform checks, Linux interoperability, original
gVisor socket results and paired measurements against the previous stack.
The [offload report](../validation/trames-tcpip-offload-20261226.md) covers
small datagrams, per-connection TCP execution, private device negotiation
and measured HVF and WHPX guest transfers.
The [multi-queue report](../validation/trames-tcpip-queues-20261227.md)
compares the previous Wire path, one queue and automatic steering for
bulk TCP, RTT and mixed traffic.
The [0.7 report](../validation/trames-tcpip-pacing-20261228.md) compares
the same automatic steering across two stack versions, including process
CPU time, retransmissions, pacing and loss recovery.
The [0.8 report](../validation/trames-tcpip-fairness-20261228.md) covers
contention, bidirectional traffic, queue reads and cross-version transfers.
The [0.14 report](../validation/trames-tcpip-ingress-20261229.md) measures
Hosted gateway concurrency, Wire throughput and latency, and Guest
transfers over the private virtio link.
The [0.15 report](../validation/trames-tcpip-guest-queues-20261229.md)
compares one, two, four and eight Guest queue pairs on a fixed CPU grant,
including throughput, CPU cost, concurrent echo latency and mixed versions.
The [0.16 report](../validation/trames-tcpip-udp-20261230.md) covers
Guest UDP, batch system calls, IPv4 and IPv6 HTTP/3, interactive probes
and mixed generations of the monitor and kernel.
The [0.17 report](../validation/trames-tcpip-fq-codel-20261230.md) covers
the optional per-pair TX scheduler, deterministic loaded-link simulations,
and Guest interoperability with one or eight queue pairs.
The [0.18 report](../../vendor/trames-tcpip/validation/0.18/README.md)
covers Fast Open with Linux in both directions, SYN cookie negotiation
and BBR after receiver stalls.
The [0.19 report](../validation/trames-tcpip-scale-20261230.md) covers
idle memory, receive buffers and eight concurrent Guest TCP streams
with a stalled reader.
The [0.20 connection tests](../../vendor/trames-tcpip/validation/0.20/README.md)
cover tables with 100,000 connections, slot reuse and loss recovery.
The [Guest and Windows report](../validation/trames-tcpip-placement-20261230.md)
measures queue sharing with a simultaneous latency probe, checks native
dual-stack gateway teardown and covers Wire reconnection and Windows
poll handle lifetimes.

## Validation checkpoint — 2026-11-17

Implementation commit: `3a729258770cad9ed50035aaa4397d3ab8a6cb9a`.

- Shared runtime local CI: all eight shell steps pass, with 1,635 tests passing
  and 31 existing skips. Format, all-target/all-feature Clippy, release build
  and the physical-memory reclaim example pass.
- Interpreter Linux conformance: 490 pass, three existing skips. The Linux ABI
  fixture above passes with one and two CPUs using the final runtime sources.
- Mac product workflow checks 1–10 pass. The embedded-Vulkan Dev app builds;
  its signed hardware executor passes the same ABI fixture with two CPUs in a
  disposable rootfs/store. Existing installed environments are not replaced.
- iPad `trames-ffi` checks for `aarch64-apple-ios`. This is compile coverage;
  physical-iPad TAP/VPN acceptance is not claimed.
- Regressions include actual FDB redirect of socket traffic, ARP/NDP wire
  messages, VLAN tag rewrite/isolation, real opaque-frame BPF/promiscuity,
  atomic/authorized Netlink controls and manual notifications, learning/aging,
  port teardown, loop rejection and fragmented UDP through bridge IP filtering.
- Original protocol-resource tests cover reentrant notification, one-shot host
  event rearming, no idle timer/poller allocation, final resource retirement,
  and ARP completion across separate fabrics while the sender has no network
  wait. No new runtime service thread is used.

The transport/queue follow-up and current TCP/UDP measurements are recorded in
[the fix report](../validation/internal-network-fixes-20261117.md). The
[original baseline](../validation/internal-network-tcp-udp-20261117.md) retains
the failures that motivated these changes.
It covers native loopback, shared internal Ethernet and independent fabrics
joined by private Unix links, with concurrent senders/receivers, RTT, one/four
flows and UDP loss/burst retention. Completion status and loss remain explicit;
shared-fabric lock contention is a remaining scaling limit.

```sh
python3 runtime/scripts/benchmark-ethernet.py 3 0.75 3000 > tcp-udp.csv
```

This supersedes the original single-threaded UDP send/consume harness. Its
figures are a different workload and must not be compared as a before/after
speedup. The reports retain the host/internal MTU difference and unpaced UDP loss;
short-packet smoke tests alone are not bulk-transfer acceptance.

References: [Linux bridge](https://docs.kernel.org/networking/bridge.html),
[packet sockets](https://man7.org/linux/man-pages/man7/packet.7.html),
[classic socket BPF](https://docs.kernel.org/networking/filter.html),
[TUN/TAP](https://docs.kernel.org/networking/tuntap.html),
[ARP](https://www.rfc-editor.org/rfc/rfc826.html),
[IPv6 neighbor discovery](https://www.rfc-editor.org/rfc/rfc4861.html).
