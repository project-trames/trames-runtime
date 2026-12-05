# Network implementation and coverage inventory

reviewed group-name selection including Unix IPC; generic I/O related groups are listed separately

This is a source/record audit, not packet-level conformance certification.

| Feature | Implementation | Scope | Source |
| --- | --- | --- | --- |
| socket_syscall_abi | partial | Core socket entrypoints exist for both guest ISAs; argument/option coverage is separate. | crates/trames-linux/src/network.rs:16 |
| AF_UNIX | partial | Guest stream/datagram/seqpacket IPC and credentials; no pathname-to-host Unix socket passthrough. | crates/trames-vfs/src/descriptor_factory.rs:291 |
| TCP | partial | IPv4/IPv6 streams, readiness, state, retransmission and selected socket options; not full Linux TCP implementation. | crates/trames-net/src/virtualnet/sockets.rs:913 |
| UDP | partial | IPv4/IPv6 datagrams, buffering, multicast and error queues; packet-level scope tracked independently. | crates/trames-net/src/virtualnet/sockets.rs:565 |
| ICMP | partial | IPv4/IPv6 ping/raw paths and selected ICMP errors; not every ICMP message/control behavior. | crates/trames-net/src/virtualnet/mod.rs:1967 |
| raw_IP | partial | Virtual raw endpoints admit selected protocols 1/6/17/58/255, not arbitrary protocol endpoint implementations. | crates/trames-net/src/virtualnet/mod.rs:1974 |
| SCTP_DCCP_MPTCP | unsupported | No virtual SCTP/DCCP/MPTCP transport endpoint implementation. Opaque forwarding is not endpoint support. | crates/trames-net/src/virtualnet/mod.rs:1985 |
| other_socket_families | unsupported | Virtual socket families outside Unix/INET/INET6/NETLINK/PACKET, e.g. VSOCK/CAN/ALG, are not implemented by this path. | crates/trames-net/src/lib.rs:537 |
| netlink_route_netfilter_uevent | partial | Protocols 0/12/15 accepted; only implemented message/attribute subsets are supported. | crates/trames-net/src/netlink.rs:371 |
| netlink_generic_sock_diag | unsupported | NETLINK_GENERIC and NETLINK_SOCK_DIAG are rejected; /proc views are not diagnostic-netlink implementation. | crates/trames-net/src/netlink.rs:371 |
| routes_rules_nft_conntrack | partial | Shared route/rule/firewall/NAT/conntrack controls; not all Linux extensions and expressions. | crates/trames-net/src/rtnetlink.rs:223 |
| AF_PACKET_rings | partial | RAW/DGRAM, capture, filters and V1/V2/V3 RX-ring paths; not all Linux packet/offload APIs. | crates/trames-net/src/packet_socket.rs:639 |
| classic_socket_BPF | partial | Verified classic socket filters; distinct from general networking eBPF. | crates/trames-net/src/lib.rs:1149 |
| XDP_TC_eBPF | unsupported | No general XDP/TC networking eBPF or Linux qdisc subsystem. | docs/architecture/packet-networking.md:127 |
| links_bridge_veth_dummy | partial | Dummy, bridge, veth creation and implemented controls; other link kinds rejected. | crates/trames-net/src/rtnetlink.rs:517 |
| bridge_VLAN_filtering | partial | 802.1Q port VLAN/PVID/tag filtering exists; VLAN endpoint netdevices and stacked/service tags are separate missing features. | crates/trames-net/src/rtnetlink_ethernet.rs:39 |
| STP_multicast_snooping | unsupported | Enabling STP or multicast snooping is rejected; disabling/zero attributes can be accepted. | crates/trames-net/src/rtnetlink_ethernet.rs:12 |
| tunnel_overlay_link_devices | unsupported | No VXLAN/GRE/WireGuard/bond/VRF link-kind creation in the virtual link dispatcher. | crates/trames-net/src/rtnetlink.rs:517 |
| ARP_NDP_neighbors | partial | Actual ARP/NS/NA and bounded pending/retry cache; not the complete Linux NUD state machine. | crates/trames-net/src/ethernet_neighbor.rs:7 |
| IPv6_RA_SLAAC | unsupported | Stored IPv6 knobs do not constitute an autonomous RA/SLAAC implementation. | crates/trames-net/src/netdev_ipv6.rs:24 |
| TUN_TAP | partial | Single queue, PI/no-PI, persistence toggle, poll and descriptor lifetime; persistence is implemented despite older documentation. | crates/trames-linux/src/ioctl.rs:143 |
| TUN_owner_group_multiqueue_vnet_offload | unsupported | Owner/group delegation, multiqueue, virtio header, checksum/TSO offload are not admitted. Only offload=0 is accepted. | crates/trames-linux/src/ioctl.rs:151 |
| TCP_INFO | partial | 104-byte basic diagnostic snapshot; unimplemented counters remain zero. | crates/trames-net/src/lib.rs:1139 |
| application_protocols | out_of_scope | TLS/HTTP/QUIC belong to guest libraries/applications; QUIC uses UDP and does not require a new IP socket protocol. | docs/architecture/packet-networking.md:1 |

## Socket syscall entries

- aarch64: 18/18 named socket entrypoints. Presence only; restrictions above still apply.
- amd64: 18/18 named socket entrypoints. Presence only; restrictions above still apply.

## Saved gVisor coverage

76 reviewed groups, 10609 cases: {'passed': 10257, 'skipped': 348, 'timeout': 2, 'failed': 2}.

Reviewed skip decisions: {'initial_state_fixture': 2, 'upstream_unconditional_skip': 6, 'gvisor_specific_semantics': 168, 'parameter_not_applicable': 101, 'upstream_native_fixture_or_semantics': 13, 'mixed_platform_capability_gate': 32, 'new_kernel_behavior_review': 1, 'enable_candidate_with_linux_oracle': 8, 'gvisor_unsupported_feature_expectation': 4, 'legacy_kernel_behavior': 12, 'native_host_backend_not_selected': 1}.

See skip-review.md and inventory.json for every exact skip, reviewed decision and original source context. Candidates require Linux calibration; they are not a blanket enable-list.
