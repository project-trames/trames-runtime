# Reviewed skipped network cases

No skip is reclassified as a passing test or an implementation gap merely from its gate.

## test/syscalls/linux/iptables.cc:236 (1 cases)

initial_state_fixture: Checks a clean initial ruleset. Can be calibrated only in a fresh namespace, not against arbitrary host state.

Gate: GvisorPlatform() == Platform::kNative

- iptables / IPTablesTest.InitialState

## test/syscalls/linux/iptables.cc:442 (1 cases)

initial_state_fixture: Checks a clean initial ruleset. Can be calibrated only in a fresh namespace, not against arbitrary host state.

Gate: GvisorPlatform() == Platform::kNative

- iptables / IPTablesTest.RawTableInitialState

## test/syscalls/linux/packet_socket_dgram.cc:394 (2 cases)

upstream_unconditional_skip: Body contains unconditional GTEST_SKIP for upstream flakiness b/379932042; requires a separately labelled diagnostic variant.

Gate: 

- packet_socket_dgram / AllInetTests/CookedPacketTest.BindDrop/0
- packet_socket_dgram / AllInetTests/CookedPacketTest.BindDrop/1

## test/syscalls/linux/packet_socket_dgram.cc:454 (2 cases)

upstream_unconditional_skip: Body contains unconditional GTEST_SKIP for upstream flakiness b/379932042; requires a separately labelled diagnostic variant.

Gate: 

- packet_socket_dgram / AllInetTests/CookedPacketTest.ReceiveOutbound/0
- packet_socket_dgram / AllInetTests/CookedPacketTest.ReceiveOutbound/1

## test/syscalls/linux/packet_socket_raw.cc:325 (2 cases)

upstream_unconditional_skip: Body contains unconditional GTEST_SKIP for upstream flakiness b/379932042; requires a separately labelled diagnostic variant.

Gate: 

- packet_socket_raw / AllInetTests/RawPacketTest.SendFromUnspec/0
- packet_socket_raw / AllInetTests/RawPacketTest.SendFromUnspec/1

## test/syscalls/linux/socket_generic_test_cases.cc:356 (48 cases)

gvisor_specific_semantics: Tests gVisor defaults or behavior explicitly different from Linux (recvmmsg first-message timeout, OOBINLINE default, Unix TIOCINQ/TIOCOUTQ). Do not treat as Linux conformance requirements.

Gate: GvisorPlatform() == Platform::kNative || IsRunningWithHostinet()

- socket_abstract / AbstractUnixSockets/AllSocketPairTest.RecvmmsgTimeoutBeforeRecv/0
- socket_abstract / AbstractUnixSockets/AllSocketPairTest.RecvmmsgTimeoutBeforeRecv/1
- socket_abstract / AbstractUnixSockets/AllSocketPairTest.RecvmmsgTimeoutBeforeRecv/2
- socket_abstract / AbstractUnixSockets/AllSocketPairTest.RecvmmsgTimeoutBeforeRecv/3
- socket_abstract / AbstractUnixSockets/AllSocketPairTest.RecvmmsgTimeoutBeforeRecv/4
- socket_abstract / AbstractUnixSockets/AllSocketPairTest.RecvmmsgTimeoutBeforeRecv/5
- socket_abstract / AbstractUnixSockets/AllSocketPairTest.RecvmmsgTimeoutBeforeRecv/6
- socket_abstract / AbstractUnixSockets/AllSocketPairTest.RecvmmsgTimeoutBeforeRecv/7
- socket_abstract / AbstractUnixSockets/AllSocketPairTest.RecvmmsgTimeoutBeforeRecv/8
- socket_abstract / AbstractUnixSockets/AllSocketPairTest.RecvmmsgTimeoutBeforeRecv/9
- socket_abstract / AbstractUnixSockets/AllSocketPairTest.RecvmmsgTimeoutBeforeRecv/10
- socket_abstract / AbstractUnixSockets/AllSocketPairTest.RecvmmsgTimeoutBeforeRecv/11
- socket_ip_tcp_loopback / AllTCPSockets/AllSocketPairTest.RecvmmsgTimeoutBeforeRecv/0
- socket_ip_tcp_loopback / AllTCPSockets/AllSocketPairTest.RecvmmsgTimeoutBeforeRecv/1
- socket_ip_tcp_loopback / AllTCPSockets/AllSocketPairTest.RecvmmsgTimeoutBeforeRecv/2
- socket_ip_tcp_loopback / AllTCPSockets/AllSocketPairTest.RecvmmsgTimeoutBeforeRecv/3
- socket_ip_tcp_loopback / AllTCPSockets/AllSocketPairTest.RecvmmsgTimeoutBeforeRecv/4
- socket_ip_tcp_loopback / AllTCPSockets/AllSocketPairTest.RecvmmsgTimeoutBeforeRecv/5
- socket_ip_udp_loopback / AllUDPSockets/AllSocketPairTest.RecvmmsgTimeoutBeforeRecv/0
- socket_ip_udp_loopback / AllUDPSockets/AllSocketPairTest.RecvmmsgTimeoutBeforeRecv/1
- socket_ip_udp_loopback / AllUDPSockets/AllSocketPairTest.RecvmmsgTimeoutBeforeRecv/2
- socket_ip_udp_loopback / AllUDPSockets/AllSocketPairTest.RecvmmsgTimeoutBeforeRecv/3
- socket_ip_udp_loopback / AllUDPSockets/AllSocketPairTest.RecvmmsgTimeoutBeforeRecv/4
- socket_ip_udp_loopback / AllUDPSockets/AllSocketPairTest.RecvmmsgTimeoutBeforeRecv/5
- socket_domain / AllUnixDomainSockets/AllSocketPairTest.RecvmmsgTimeoutBeforeRecv/0
- socket_domain / AllUnixDomainSockets/AllSocketPairTest.RecvmmsgTimeoutBeforeRecv/1
- socket_domain / AllUnixDomainSockets/AllSocketPairTest.RecvmmsgTimeoutBeforeRecv/2
- socket_domain / AllUnixDomainSockets/AllSocketPairTest.RecvmmsgTimeoutBeforeRecv/3
- socket_domain / AllUnixDomainSockets/AllSocketPairTest.RecvmmsgTimeoutBeforeRecv/4
- socket_domain / AllUnixDomainSockets/AllSocketPairTest.RecvmmsgTimeoutBeforeRecv/5
- socket_domain / AllUnixDomainSockets/AllSocketPairTest.RecvmmsgTimeoutBeforeRecv/6
- socket_domain / AllUnixDomainSockets/AllSocketPairTest.RecvmmsgTimeoutBeforeRecv/7
- socket_domain / AllUnixDomainSockets/AllSocketPairTest.RecvmmsgTimeoutBeforeRecv/8
- socket_domain / AllUnixDomainSockets/AllSocketPairTest.RecvmmsgTimeoutBeforeRecv/9
- socket_domain / AllUnixDomainSockets/AllSocketPairTest.RecvmmsgTimeoutBeforeRecv/10
- socket_domain / AllUnixDomainSockets/AllSocketPairTest.RecvmmsgTimeoutBeforeRecv/11
- socket_filesystem / FilesystemUnixSockets/AllSocketPairTest.RecvmmsgTimeoutBeforeRecv/0
- socket_filesystem / FilesystemUnixSockets/AllSocketPairTest.RecvmmsgTimeoutBeforeRecv/1
- socket_filesystem / FilesystemUnixSockets/AllSocketPairTest.RecvmmsgTimeoutBeforeRecv/2
- socket_filesystem / FilesystemUnixSockets/AllSocketPairTest.RecvmmsgTimeoutBeforeRecv/3
- socket_filesystem / FilesystemUnixSockets/AllSocketPairTest.RecvmmsgTimeoutBeforeRecv/4
- socket_filesystem / FilesystemUnixSockets/AllSocketPairTest.RecvmmsgTimeoutBeforeRecv/5
- socket_filesystem / FilesystemUnixSockets/AllSocketPairTest.RecvmmsgTimeoutBeforeRecv/6
- socket_filesystem / FilesystemUnixSockets/AllSocketPairTest.RecvmmsgTimeoutBeforeRecv/7
- socket_filesystem / FilesystemUnixSockets/AllSocketPairTest.RecvmmsgTimeoutBeforeRecv/8
- socket_filesystem / FilesystemUnixSockets/AllSocketPairTest.RecvmmsgTimeoutBeforeRecv/9
- socket_filesystem / FilesystemUnixSockets/AllSocketPairTest.RecvmmsgTimeoutBeforeRecv/10
- socket_filesystem / FilesystemUnixSockets/AllSocketPairTest.RecvmmsgTimeoutBeforeRecv/11

## test/syscalls/linux/socket_generic_test_cases.cc:976 (48 cases)

gvisor_specific_semantics: Tests gVisor defaults or behavior explicitly different from Linux (recvmmsg first-message timeout, OOBINLINE default, Unix TIOCINQ/TIOCOUTQ). Do not treat as Linux conformance requirements.

Gate: !IsRunningOnGvisor() || IsRunningWithHostinet()

- socket_abstract / AbstractUnixSockets/AllSocketPairTest.GetSocketOutOfBandInlineOption/0
- socket_abstract / AbstractUnixSockets/AllSocketPairTest.GetSocketOutOfBandInlineOption/1
- socket_abstract / AbstractUnixSockets/AllSocketPairTest.GetSocketOutOfBandInlineOption/2
- socket_abstract / AbstractUnixSockets/AllSocketPairTest.GetSocketOutOfBandInlineOption/3
- socket_abstract / AbstractUnixSockets/AllSocketPairTest.GetSocketOutOfBandInlineOption/4
- socket_abstract / AbstractUnixSockets/AllSocketPairTest.GetSocketOutOfBandInlineOption/5
- socket_abstract / AbstractUnixSockets/AllSocketPairTest.GetSocketOutOfBandInlineOption/6
- socket_abstract / AbstractUnixSockets/AllSocketPairTest.GetSocketOutOfBandInlineOption/7
- socket_abstract / AbstractUnixSockets/AllSocketPairTest.GetSocketOutOfBandInlineOption/8
- socket_abstract / AbstractUnixSockets/AllSocketPairTest.GetSocketOutOfBandInlineOption/9
- socket_abstract / AbstractUnixSockets/AllSocketPairTest.GetSocketOutOfBandInlineOption/10
- socket_abstract / AbstractUnixSockets/AllSocketPairTest.GetSocketOutOfBandInlineOption/11
- socket_ip_tcp_loopback / AllTCPSockets/AllSocketPairTest.GetSocketOutOfBandInlineOption/0
- socket_ip_tcp_loopback / AllTCPSockets/AllSocketPairTest.GetSocketOutOfBandInlineOption/1
- socket_ip_tcp_loopback / AllTCPSockets/AllSocketPairTest.GetSocketOutOfBandInlineOption/2
- socket_ip_tcp_loopback / AllTCPSockets/AllSocketPairTest.GetSocketOutOfBandInlineOption/3
- socket_ip_tcp_loopback / AllTCPSockets/AllSocketPairTest.GetSocketOutOfBandInlineOption/4
- socket_ip_tcp_loopback / AllTCPSockets/AllSocketPairTest.GetSocketOutOfBandInlineOption/5
- socket_ip_udp_loopback / AllUDPSockets/AllSocketPairTest.GetSocketOutOfBandInlineOption/0
- socket_ip_udp_loopback / AllUDPSockets/AllSocketPairTest.GetSocketOutOfBandInlineOption/1
- socket_ip_udp_loopback / AllUDPSockets/AllSocketPairTest.GetSocketOutOfBandInlineOption/2
- socket_ip_udp_loopback / AllUDPSockets/AllSocketPairTest.GetSocketOutOfBandInlineOption/3
- socket_ip_udp_loopback / AllUDPSockets/AllSocketPairTest.GetSocketOutOfBandInlineOption/4
- socket_ip_udp_loopback / AllUDPSockets/AllSocketPairTest.GetSocketOutOfBandInlineOption/5
- socket_domain / AllUnixDomainSockets/AllSocketPairTest.GetSocketOutOfBandInlineOption/0
- socket_domain / AllUnixDomainSockets/AllSocketPairTest.GetSocketOutOfBandInlineOption/1
- socket_domain / AllUnixDomainSockets/AllSocketPairTest.GetSocketOutOfBandInlineOption/2
- socket_domain / AllUnixDomainSockets/AllSocketPairTest.GetSocketOutOfBandInlineOption/3
- socket_domain / AllUnixDomainSockets/AllSocketPairTest.GetSocketOutOfBandInlineOption/4
- socket_domain / AllUnixDomainSockets/AllSocketPairTest.GetSocketOutOfBandInlineOption/5
- socket_domain / AllUnixDomainSockets/AllSocketPairTest.GetSocketOutOfBandInlineOption/6
- socket_domain / AllUnixDomainSockets/AllSocketPairTest.GetSocketOutOfBandInlineOption/7
- socket_domain / AllUnixDomainSockets/AllSocketPairTest.GetSocketOutOfBandInlineOption/8
- socket_domain / AllUnixDomainSockets/AllSocketPairTest.GetSocketOutOfBandInlineOption/9
- socket_domain / AllUnixDomainSockets/AllSocketPairTest.GetSocketOutOfBandInlineOption/10
- socket_domain / AllUnixDomainSockets/AllSocketPairTest.GetSocketOutOfBandInlineOption/11
- socket_filesystem / FilesystemUnixSockets/AllSocketPairTest.GetSocketOutOfBandInlineOption/0
- socket_filesystem / FilesystemUnixSockets/AllSocketPairTest.GetSocketOutOfBandInlineOption/1
- socket_filesystem / FilesystemUnixSockets/AllSocketPairTest.GetSocketOutOfBandInlineOption/2
- socket_filesystem / FilesystemUnixSockets/AllSocketPairTest.GetSocketOutOfBandInlineOption/3
- socket_filesystem / FilesystemUnixSockets/AllSocketPairTest.GetSocketOutOfBandInlineOption/4
- socket_filesystem / FilesystemUnixSockets/AllSocketPairTest.GetSocketOutOfBandInlineOption/5
- socket_filesystem / FilesystemUnixSockets/AllSocketPairTest.GetSocketOutOfBandInlineOption/6
- socket_filesystem / FilesystemUnixSockets/AllSocketPairTest.GetSocketOutOfBandInlineOption/7
- socket_filesystem / FilesystemUnixSockets/AllSocketPairTest.GetSocketOutOfBandInlineOption/8
- socket_filesystem / FilesystemUnixSockets/AllSocketPairTest.GetSocketOutOfBandInlineOption/9
- socket_filesystem / FilesystemUnixSockets/AllSocketPairTest.GetSocketOutOfBandInlineOption/10
- socket_filesystem / FilesystemUnixSockets/AllSocketPairTest.GetSocketOutOfBandInlineOption/11

## test/syscalls/linux/socket_unix.cc:170 (36 cases)

gvisor_specific_semantics: Tests gVisor defaults or behavior explicitly different from Linux (recvmmsg first-message timeout, OOBINLINE default, Unix TIOCINQ/TIOCOUTQ). Do not treat as Linux conformance requirements.

Gate: !IsRunningOnGvisor()

- socket_abstract / AbstractUnixSockets/UnixSocketPairTest.TIOCINQSucceeds/0
- socket_abstract / AbstractUnixSockets/UnixSocketPairTest.TIOCINQSucceeds/1
- socket_abstract / AbstractUnixSockets/UnixSocketPairTest.TIOCINQSucceeds/2
- socket_abstract / AbstractUnixSockets/UnixSocketPairTest.TIOCINQSucceeds/3
- socket_abstract / AbstractUnixSockets/UnixSocketPairTest.TIOCINQSucceeds/4
- socket_abstract / AbstractUnixSockets/UnixSocketPairTest.TIOCINQSucceeds/5
- socket_abstract / AbstractUnixSockets/UnixSocketPairTest.TIOCINQSucceeds/6
- socket_abstract / AbstractUnixSockets/UnixSocketPairTest.TIOCINQSucceeds/7
- socket_abstract / AbstractUnixSockets/UnixSocketPairTest.TIOCINQSucceeds/8
- socket_abstract / AbstractUnixSockets/UnixSocketPairTest.TIOCINQSucceeds/9
- socket_abstract / AbstractUnixSockets/UnixSocketPairTest.TIOCINQSucceeds/10
- socket_abstract / AbstractUnixSockets/UnixSocketPairTest.TIOCINQSucceeds/11
- socket_filesystem / FilesystemUnixSockets/UnixSocketPairTest.TIOCINQSucceeds/0
- socket_filesystem / FilesystemUnixSockets/UnixSocketPairTest.TIOCINQSucceeds/1
- socket_filesystem / FilesystemUnixSockets/UnixSocketPairTest.TIOCINQSucceeds/2
- socket_filesystem / FilesystemUnixSockets/UnixSocketPairTest.TIOCINQSucceeds/3
- socket_filesystem / FilesystemUnixSockets/UnixSocketPairTest.TIOCINQSucceeds/4
- socket_filesystem / FilesystemUnixSockets/UnixSocketPairTest.TIOCINQSucceeds/5
- socket_filesystem / FilesystemUnixSockets/UnixSocketPairTest.TIOCINQSucceeds/6
- socket_filesystem / FilesystemUnixSockets/UnixSocketPairTest.TIOCINQSucceeds/7
- socket_filesystem / FilesystemUnixSockets/UnixSocketPairTest.TIOCINQSucceeds/8
- socket_filesystem / FilesystemUnixSockets/UnixSocketPairTest.TIOCINQSucceeds/9
- socket_filesystem / FilesystemUnixSockets/UnixSocketPairTest.TIOCINQSucceeds/10
- socket_filesystem / FilesystemUnixSockets/UnixSocketPairTest.TIOCINQSucceeds/11
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPairTest.TIOCINQSucceeds/0
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPairTest.TIOCINQSucceeds/1
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPairTest.TIOCINQSucceeds/2
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPairTest.TIOCINQSucceeds/3
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPairTest.TIOCINQSucceeds/4
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPairTest.TIOCINQSucceeds/5
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPairTest.TIOCINQSucceeds/6
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPairTest.TIOCINQSucceeds/7
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPairTest.TIOCINQSucceeds/8
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPairTest.TIOCINQSucceeds/9
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPairTest.TIOCINQSucceeds/10
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPairTest.TIOCINQSucceeds/11

## test/syscalls/linux/socket_unix.cc:196 (36 cases)

gvisor_specific_semantics: Tests gVisor defaults or behavior explicitly different from Linux (recvmmsg first-message timeout, OOBINLINE default, Unix TIOCINQ/TIOCOUTQ). Do not treat as Linux conformance requirements.

Gate: !IsRunningOnGvisor()

- socket_abstract / AbstractUnixSockets/UnixSocketPairTest.TIOCOUTQSucceeds/0
- socket_abstract / AbstractUnixSockets/UnixSocketPairTest.TIOCOUTQSucceeds/1
- socket_abstract / AbstractUnixSockets/UnixSocketPairTest.TIOCOUTQSucceeds/2
- socket_abstract / AbstractUnixSockets/UnixSocketPairTest.TIOCOUTQSucceeds/3
- socket_abstract / AbstractUnixSockets/UnixSocketPairTest.TIOCOUTQSucceeds/4
- socket_abstract / AbstractUnixSockets/UnixSocketPairTest.TIOCOUTQSucceeds/5
- socket_abstract / AbstractUnixSockets/UnixSocketPairTest.TIOCOUTQSucceeds/6
- socket_abstract / AbstractUnixSockets/UnixSocketPairTest.TIOCOUTQSucceeds/7
- socket_abstract / AbstractUnixSockets/UnixSocketPairTest.TIOCOUTQSucceeds/8
- socket_abstract / AbstractUnixSockets/UnixSocketPairTest.TIOCOUTQSucceeds/9
- socket_abstract / AbstractUnixSockets/UnixSocketPairTest.TIOCOUTQSucceeds/10
- socket_abstract / AbstractUnixSockets/UnixSocketPairTest.TIOCOUTQSucceeds/11
- socket_filesystem / FilesystemUnixSockets/UnixSocketPairTest.TIOCOUTQSucceeds/0
- socket_filesystem / FilesystemUnixSockets/UnixSocketPairTest.TIOCOUTQSucceeds/1
- socket_filesystem / FilesystemUnixSockets/UnixSocketPairTest.TIOCOUTQSucceeds/2
- socket_filesystem / FilesystemUnixSockets/UnixSocketPairTest.TIOCOUTQSucceeds/3
- socket_filesystem / FilesystemUnixSockets/UnixSocketPairTest.TIOCOUTQSucceeds/4
- socket_filesystem / FilesystemUnixSockets/UnixSocketPairTest.TIOCOUTQSucceeds/5
- socket_filesystem / FilesystemUnixSockets/UnixSocketPairTest.TIOCOUTQSucceeds/6
- socket_filesystem / FilesystemUnixSockets/UnixSocketPairTest.TIOCOUTQSucceeds/7
- socket_filesystem / FilesystemUnixSockets/UnixSocketPairTest.TIOCOUTQSucceeds/8
- socket_filesystem / FilesystemUnixSockets/UnixSocketPairTest.TIOCOUTQSucceeds/9
- socket_filesystem / FilesystemUnixSockets/UnixSocketPairTest.TIOCOUTQSucceeds/10
- socket_filesystem / FilesystemUnixSockets/UnixSocketPairTest.TIOCOUTQSucceeds/11
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPairTest.TIOCOUTQSucceeds/0
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPairTest.TIOCOUTQSucceeds/1
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPairTest.TIOCOUTQSucceeds/2
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPairTest.TIOCOUTQSucceeds/3
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPairTest.TIOCOUTQSucceeds/4
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPairTest.TIOCOUTQSucceeds/5
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPairTest.TIOCOUTQSucceeds/6
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPairTest.TIOCOUTQSucceeds/7
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPairTest.TIOCOUTQSucceeds/8
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPairTest.TIOCOUTQSucceeds/9
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPairTest.TIOCOUTQSucceeds/10
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPairTest.TIOCOUTQSucceeds/11

## test/syscalls/linux/socket_unix_cmsg.cc:754 (30 cases)

parameter_not_applicable: This parameter does not describe the stream/family behavior under test; do not force it on.

Gate: GetParam().type != SOCK_STREAM

- socket_abstract / AbstractUnixSockets/UnixSocketPairCmsgTest.ZeroFDPassCoalesceData/1
- socket_abstract / AbstractUnixSockets/UnixSocketPairCmsgTest.ZeroFDPassCoalesceData/2
- socket_abstract / AbstractUnixSockets/UnixSocketPairCmsgTest.ZeroFDPassCoalesceData/3
- socket_abstract / AbstractUnixSockets/UnixSocketPairCmsgTest.ZeroFDPassCoalesceData/4
- socket_abstract / AbstractUnixSockets/UnixSocketPairCmsgTest.ZeroFDPassCoalesceData/5
- socket_abstract / AbstractUnixSockets/UnixSocketPairCmsgTest.ZeroFDPassCoalesceData/7
- socket_abstract / AbstractUnixSockets/UnixSocketPairCmsgTest.ZeroFDPassCoalesceData/8
- socket_abstract / AbstractUnixSockets/UnixSocketPairCmsgTest.ZeroFDPassCoalesceData/9
- socket_abstract / AbstractUnixSockets/UnixSocketPairCmsgTest.ZeroFDPassCoalesceData/10
- socket_abstract / AbstractUnixSockets/UnixSocketPairCmsgTest.ZeroFDPassCoalesceData/11
- socket_filesystem / FilesystemUnixSockets/UnixSocketPairCmsgTest.ZeroFDPassCoalesceData/1
- socket_filesystem / FilesystemUnixSockets/UnixSocketPairCmsgTest.ZeroFDPassCoalesceData/2
- socket_filesystem / FilesystemUnixSockets/UnixSocketPairCmsgTest.ZeroFDPassCoalesceData/3
- socket_filesystem / FilesystemUnixSockets/UnixSocketPairCmsgTest.ZeroFDPassCoalesceData/4
- socket_filesystem / FilesystemUnixSockets/UnixSocketPairCmsgTest.ZeroFDPassCoalesceData/5
- socket_filesystem / FilesystemUnixSockets/UnixSocketPairCmsgTest.ZeroFDPassCoalesceData/7
- socket_filesystem / FilesystemUnixSockets/UnixSocketPairCmsgTest.ZeroFDPassCoalesceData/8
- socket_filesystem / FilesystemUnixSockets/UnixSocketPairCmsgTest.ZeroFDPassCoalesceData/9
- socket_filesystem / FilesystemUnixSockets/UnixSocketPairCmsgTest.ZeroFDPassCoalesceData/10
- socket_filesystem / FilesystemUnixSockets/UnixSocketPairCmsgTest.ZeroFDPassCoalesceData/11
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPairCmsgTest.ZeroFDPassCoalesceData/1
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPairCmsgTest.ZeroFDPassCoalesceData/2
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPairCmsgTest.ZeroFDPassCoalesceData/3
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPairCmsgTest.ZeroFDPassCoalesceData/4
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPairCmsgTest.ZeroFDPassCoalesceData/5
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPairCmsgTest.ZeroFDPassCoalesceData/7
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPairCmsgTest.ZeroFDPassCoalesceData/8
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPairCmsgTest.ZeroFDPassCoalesceData/9
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPairCmsgTest.ZeroFDPassCoalesceData/10
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPairCmsgTest.ZeroFDPassCoalesceData/11

## test/syscalls/linux/socket_ip_udp_generic.cc:502 (4 cases)

parameter_not_applicable: This parameter does not describe the stream/family behavior under test; do not force it on.

Gate: GetParam().domain != AF_INET

- socket_ip_udp_loopback / AllUDPSockets/UDPSocketPairTest.TClassRecvMismatch/0
- socket_ip_udp_loopback / AllUDPSockets/UDPSocketPairTest.TClassRecvMismatch/2
- socket_ip_udp_loopback / AllUDPSockets/UDPSocketPairTest.TClassRecvMismatch/3
- socket_ip_udp_loopback / AllUDPSockets/UDPSocketPairTest.TClassRecvMismatch/5

## test/syscalls/linux/socket_ipv4_udp_unbound.cc:96 (2 cases)

upstream_native_fixture_or_semantics: Upstream declares native behavior inconsistent or TODO-fix-for-native; requires a fresh isolated Linux oracle, not blind enabling.

Gate: GvisorPlatform() == Platform::kNative

- socket_ipv4_udp_unbound_loopback / IPv4UDPSockets/IPv4UDPUnboundSocketTest.IpMulticastLoopbackAddrNoDefaultSendIf/0
- socket_ipv4_udp_unbound_loopback / IPv4UDPSockets/IPv4UDPUnboundSocketTest.IpMulticastLoopbackAddrNoDefaultSendIf/1

## test/syscalls/linux/socket_ipv4_udp_unbound.cc:136 (2 cases)

upstream_native_fixture_or_semantics: Upstream declares native behavior inconsistent or TODO-fix-for-native; requires a fresh isolated Linux oracle, not blind enabling.

Gate: GvisorPlatform() == Platform::kNative

- socket_ipv4_udp_unbound_loopback / IPv4UDPSockets/IPv4UDPUnboundSocketTest.IpMulticastLoopbackNicNoDefaultSendIf/0
- socket_ipv4_udp_unbound_loopback / IPv4UDPSockets/IPv4UDPUnboundSocketTest.IpMulticastLoopbackNicNoDefaultSendIf/1

## test/syscalls/linux/socket_ipv4_datagram_based_socket_unbound.cc:49 (32 cases)

mixed_platform_capability_gate: ICMP setup combines native-mode and a positive raw-capability condition; changing only test mode may still skip. Validate fixture/permissions and the upstream condition first.

Gate: GvisorPlatform() == Platform::kNative || IsRunningWithHostinet() || ASSERT_NO_ERRNO_AND_VALUE(HaveRawIPSocketCapability( GetParam().domain, GetParam().protocol))

- socket_ipv4_datagram_based_socket_unbound_loopback / IPv4Sockets/IPv4DatagramBasedUnboundSocketTest.IpMulticastInvalidDrop/4
- socket_ipv4_datagram_based_socket_unbound_loopback / IPv4Sockets/IPv4DatagramBasedUnboundSocketTest.IpMulticastInvalidDrop/5
- socket_ipv4_datagram_based_socket_unbound_loopback / IPv4Sockets/IPv4DatagramBasedUnboundSocketTest.IpMulticastIfZero/4
- socket_ipv4_datagram_based_socket_unbound_loopback / IPv4Sockets/IPv4DatagramBasedUnboundSocketTest.IpMulticastIfZero/5
- socket_ipv4_datagram_based_socket_unbound_loopback / IPv4Sockets/IPv4DatagramBasedUnboundSocketTest.IpMulticastIfInvalidNic/4
- socket_ipv4_datagram_based_socket_unbound_loopback / IPv4Sockets/IPv4DatagramBasedUnboundSocketTest.IpMulticastIfInvalidNic/5
- socket_ipv4_datagram_based_socket_unbound_loopback / IPv4Sockets/IPv4DatagramBasedUnboundSocketTest.IpMulticastIfInvalidAddr/4
- socket_ipv4_datagram_based_socket_unbound_loopback / IPv4Sockets/IPv4DatagramBasedUnboundSocketTest.IpMulticastIfInvalidAddr/5
- socket_ipv4_datagram_based_socket_unbound_loopback / IPv4Sockets/IPv4DatagramBasedUnboundSocketTest.IpMulticastIfSetShort/4
- socket_ipv4_datagram_based_socket_unbound_loopback / IPv4Sockets/IPv4DatagramBasedUnboundSocketTest.IpMulticastIfSetShort/5
- socket_ipv4_datagram_based_socket_unbound_loopback / IPv4Sockets/IPv4DatagramBasedUnboundSocketTest.IpMulticastIfDefault/4
- socket_ipv4_datagram_based_socket_unbound_loopback / IPv4Sockets/IPv4DatagramBasedUnboundSocketTest.IpMulticastIfDefault/5
- socket_ipv4_datagram_based_socket_unbound_loopback / IPv4Sockets/IPv4DatagramBasedUnboundSocketTest.IpMulticastIfDefaultReqn/4
- socket_ipv4_datagram_based_socket_unbound_loopback / IPv4Sockets/IPv4DatagramBasedUnboundSocketTest.IpMulticastIfDefaultReqn/5
- socket_ipv4_datagram_based_socket_unbound_loopback / IPv4Sockets/IPv4DatagramBasedUnboundSocketTest.IpMulticastIfSetAddrGetReqn/4
- socket_ipv4_datagram_based_socket_unbound_loopback / IPv4Sockets/IPv4DatagramBasedUnboundSocketTest.IpMulticastIfSetAddrGetReqn/5
- socket_ipv4_datagram_based_socket_unbound_loopback / IPv4Sockets/IPv4DatagramBasedUnboundSocketTest.IpMulticastIfSetReqAddrGetReqn/4
- socket_ipv4_datagram_based_socket_unbound_loopback / IPv4Sockets/IPv4DatagramBasedUnboundSocketTest.IpMulticastIfSetReqAddrGetReqn/5
- socket_ipv4_datagram_based_socket_unbound_loopback / IPv4Sockets/IPv4DatagramBasedUnboundSocketTest.IpMulticastIfSetNicGetReqn/4
- socket_ipv4_datagram_based_socket_unbound_loopback / IPv4Sockets/IPv4DatagramBasedUnboundSocketTest.IpMulticastIfSetNicGetReqn/5
- socket_ipv4_datagram_based_socket_unbound_loopback / IPv4Sockets/IPv4DatagramBasedUnboundSocketTest.IpMulticastIfSetAddr/4
- socket_ipv4_datagram_based_socket_unbound_loopback / IPv4Sockets/IPv4DatagramBasedUnboundSocketTest.IpMulticastIfSetAddr/5
- socket_ipv4_datagram_based_socket_unbound_loopback / IPv4Sockets/IPv4DatagramBasedUnboundSocketTest.IpMulticastIfSetReqAddr/4
- socket_ipv4_datagram_based_socket_unbound_loopback / IPv4Sockets/IPv4DatagramBasedUnboundSocketTest.IpMulticastIfSetReqAddr/5
- socket_ipv4_datagram_based_socket_unbound_loopback / IPv4Sockets/IPv4DatagramBasedUnboundSocketTest.IpMulticastIfSetNic/4
- socket_ipv4_datagram_based_socket_unbound_loopback / IPv4Sockets/IPv4DatagramBasedUnboundSocketTest.IpMulticastIfSetNic/5
- socket_ipv4_datagram_based_socket_unbound_loopback / IPv4Sockets/IPv4DatagramBasedUnboundSocketTest.TestJoinGroupNoIf/4
- socket_ipv4_datagram_based_socket_unbound_loopback / IPv4Sockets/IPv4DatagramBasedUnboundSocketTest.TestJoinGroupNoIf/5
- socket_ipv4_datagram_based_socket_unbound_loopback / IPv4Sockets/IPv4DatagramBasedUnboundSocketTest.TestJoinGroupInvalidIf/4
- socket_ipv4_datagram_based_socket_unbound_loopback / IPv4Sockets/IPv4DatagramBasedUnboundSocketTest.TestJoinGroupInvalidIf/5
- socket_ipv4_datagram_based_socket_unbound_loopback / IPv4Sockets/IPv4DatagramBasedUnboundSocketTest.TestMultipleJoinsOnSingleSocket/4
- socket_ipv4_datagram_based_socket_unbound_loopback / IPv4Sockets/IPv4DatagramBasedUnboundSocketTest.TestMultipleJoinsOnSingleSocket/5

## test/syscalls/linux/socket_ipv4_datagram_based_socket_unbound.cc:280 (4 cases)

upstream_native_fixture_or_semantics: Upstream declares native behavior inconsistent or TODO-fix-for-native; requires a fresh isolated Linux oracle, not blind enabling.

Gate: GvisorPlatform() == Platform::kNative

- socket_ipv4_datagram_based_socket_unbound_loopback / IPv4Sockets/IPv4DatagramBasedUnboundSocketTest.TestJoinGroupNoIf/0
- socket_ipv4_datagram_based_socket_unbound_loopback / IPv4Sockets/IPv4DatagramBasedUnboundSocketTest.TestJoinGroupNoIf/1
- socket_ipv4_datagram_based_socket_unbound_loopback / IPv4Sockets/IPv4DatagramBasedUnboundSocketTest.TestJoinGroupNoIf/2
- socket_ipv4_datagram_based_socket_unbound_loopback / IPv4Sockets/IPv4DatagramBasedUnboundSocketTest.TestJoinGroupNoIf/3

## test/syscalls/linux/socket_ip_unbound.cc:224 (4 cases)

upstream_native_fixture_or_semantics: Upstream declares native behavior inconsistent or TODO-fix-for-native; requires a fresh isolated Linux oracle, not blind enabling.

Gate: GvisorPlatform() == Platform::kNative || IsRunningWithHostinet()

- socket_ip_unbound / IPUnboundSockets/IPUnboundSocketTest.CheckSkipECN/0
- socket_ip_unbound / IPUnboundSockets/IPUnboundSocketTest.CheckSkipECN/1
- socket_ip_unbound / IPUnboundSockets/IPUnboundSocketTest.CheckSkipECN/2
- socket_ip_unbound / IPUnboundSockets/IPUnboundSocketTest.CheckSkipECN/3

## test/syscalls/linux/socket_inet_loopback.cc:2241 (1 cases)

parameter_not_applicable: This parameter does not describe the stream/family behavior under test; do not force it on.

Gate: (param.type & SOCK_STREAM) == 0

- socket_inet_loopback / AllFamilies/SocketMultiProtocolInetLoopbackTest.DualStackV6AnyReuseAddrListenReservesV4Any/UDP

## test/syscalls/linux/socket_inet_loopback.cc:2284 (1 cases)

parameter_not_applicable: This parameter does not describe the stream/family behavior under test; do not force it on.

Gate: (param.type & SOCK_STREAM) == 0

- socket_inet_loopback / AllFamilies/SocketMultiProtocolInetLoopbackTest.DualStackV6AnyWithListenReservesEverything/UDP

## test/syscalls/linux/socket_inet_loopback.cc:2715 (1 cases)

parameter_not_applicable: This parameter does not describe the stream/family behavior under test; do not force it on.

Gate: param.type != SOCK_STREAM

- socket_inet_loopback / AllFamilies/SocketMultiProtocolInetLoopbackTest.MultipleBindsAllowedNoListeningReuseAddr/UDP

## test/syscalls/linux/socket_inet_loopback_nogotsan.cc:114 (1 cases)

parameter_not_applicable: This parameter does not describe the stream/family behavior under test; do not force it on.

Gate: param.type != SOCK_STREAM

- socket_inet_loopback_nogotsan / AllFamilies/SocketMultiProtocolInetLoopbackTest.TCPBindAvoidsOtherBoundPortsReuseAddr/UDP

## test/syscalls/linux/socket_inet_loopback_nogotsan.cc:170 (1 cases)

parameter_not_applicable: This parameter does not describe the stream/family behavior under test; do not force it on.

Gate: param.type != SOCK_DGRAM

- socket_inet_loopback_nogotsan / AllFamilies/SocketMultiProtocolInetLoopbackTest.UDPBindMayBindOtherBoundPortsReuseAddr/TCP

## test/syscalls/linux/socket_netlink_route.cc:3964 (1 cases)

new_kernel_behavior_review: Version-gated Linux 7.0 peer-netns ownership rule; source/semantic review and explicit compatibility-mode diagnostic needed.

Gate: version.major < 7

- socket_netlink_route / NetlinkRouteTest.VethAddRefusedPeerNetnsLeavesNothing

## test/syscalls/linux/socket_netlink_route.cc:400 (2 cases)

enable_candidate_with_linux_oracle: Link or route control assertions in a fresh namespace; candidate for explicit userspace-mode/native calibration, not an assumed missing implementation.

Gate: GvisorPlatform() == Platform::kNative

- socket_netlink_route / _/NetlinkSetLinkTest.ChangeLinkName/0
- socket_netlink_route / _/NetlinkSetLinkTest.ChangeLinkName/1

## test/syscalls/linux/socket_netlink_route.cc:524 (2 cases)

enable_candidate_with_linux_oracle: Link or route control assertions in a fresh namespace; candidate for explicit userspace-mode/native calibration, not an assumed missing implementation.

Gate: GvisorPlatform() == Platform::kNative

- socket_netlink_route / _/NetlinkSetLinkTest.ChangeMACAddress/0
- socket_netlink_route / _/NetlinkSetLinkTest.ChangeMACAddress/1

## test/syscalls/linux/socket_netlink_route.cc:1736 (2 cases)

enable_candidate_with_linux_oracle: Link or route control assertions in a fresh namespace; candidate for explicit userspace-mode/native calibration, not an assumed missing implementation.

Gate: !IsRunningOnGvisor()

- socket_netlink_route / NetlinkRouteIpv4AndIpv6Tests/NetlinkRouteIpInvariantTest.NewRoute/0
- socket_netlink_route / NetlinkRouteIpv4AndIpv6Tests/NetlinkRouteIpInvariantTest.NewRoute/1

## test/syscalls/linux/socket_netlink_route.cc:1833 (2 cases)

enable_candidate_with_linux_oracle: Link or route control assertions in a fresh namespace; candidate for explicit userspace-mode/native calibration, not an assumed missing implementation.

Gate: !IsRunningOnGvisor()

- socket_netlink_route / NetlinkRouteIpv4AndIpv6Tests/NetlinkRouteIpInvariantTest.DeleteRoute/0
- socket_netlink_route / NetlinkRouteIpv4AndIpv6Tests/NetlinkRouteIpInvariantTest.DeleteRoute/1

## test/syscalls/linux/socket_netlink_netfilter.cc:1555 (1 cases)

upstream_native_fixture_or_semantics: Upstream declares native behavior inconsistent or TODO-fix-for-native; requires a fresh isolated Linux oracle, not blind enabling.

Gate: GvisorPlatform() == Platform::kNative

- socket_netlink_netfilter / NetlinkNetfilterTest.ErrNewBaseChainWithInvalidChainType

## test/syscalls/linux/socket_netlink_netfilter.cc:1644 (1 cases)

gvisor_unsupported_feature_expectation: Asserts a gVisor-specific unsupported hook/flag behavior; compare Linux support and the declared Runtime subset before importing the expected rejection.

Gate: !IsRunningOnGvisor()

- socket_netlink_netfilter / NetlinkNetfilterTest.ErrUnsupportedNewNetDevBaseChain

## test/syscalls/linux/socket_netlink_netfilter.cc:1690 (1 cases)

gvisor_unsupported_feature_expectation: Asserts a gVisor-specific unsupported hook/flag behavior; compare Linux support and the declared Runtime subset before importing the expected rejection.

Gate: !IsRunningOnGvisor()

- socket_netlink_netfilter / NetlinkNetfilterTest.ErrUnsupportedNewInetBaseChainAtIngress

## test/syscalls/linux/socket_netlink_netfilter.cc:2071 (1 cases)

gvisor_unsupported_feature_expectation: Asserts a gVisor-specific unsupported hook/flag behavior; compare Linux support and the declared Runtime subset before importing the expected rejection.

Gate: !IsRunningOnGvisor()

- socket_netlink_netfilter / NetlinkNetfilterTest.ErrUnsupportedChainWithHardwareOffloadFlagSet

## test/syscalls/linux/socket_netlink_netfilter.cc:5986 (1 cases)

gvisor_unsupported_feature_expectation: Asserts a gVisor-specific unsupported hook/flag behavior; compare Linux support and the declared Runtime subset before importing the expected rejection.

Gate: !IsRunningOnGvisor()

- socket_netlink_netfilter / CompatConntrackTests/NetlinkNetfilterCompatTest.AddCompatRule/UnsupportedFlags

## test/syscalls/linux/socket_unix_unbound_abstract.cc:192 (2 cases)

parameter_not_applicable: This parameter does not describe the stream/family behavior under test; do not force it on.

Gate: (GetParam().type & SOCK_DGRAM) != 0

- socket_unix_unbound_abstract / AllUnixDomainSockets/UnboundAbstractUnixSocketPairTest.ListenZeroBacklog/4
- socket_unix_unbound_abstract / AllUnixDomainSockets/UnboundAbstractUnixSocketPairTest.ListenZeroBacklog/5

## test/syscalls/linux/socket_unix_peercred.cc:79 (10 cases)

parameter_not_applicable: This parameter does not describe the stream/family behavior under test; do not force it on.

Gate: Test requires SOCK_STREAM

- socket_unix_pair / AllUnixDomainSockets/UnixSocketPeerCredTest.PeerCredBeforeListen/1
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPeerCredTest.PeerCredBeforeListen/2
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPeerCredTest.PeerCredBeforeListen/3
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPeerCredTest.PeerCredBeforeListen/4
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPeerCredTest.PeerCredBeforeListen/5
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPeerCredTest.PeerCredBeforeListen/7
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPeerCredTest.PeerCredBeforeListen/8
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPeerCredTest.PeerCredBeforeListen/9
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPeerCredTest.PeerCredBeforeListen/10
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPeerCredTest.PeerCredBeforeListen/11

## test/syscalls/linux/socket_unix_peercred.cc:95 (10 cases)

parameter_not_applicable: This parameter does not describe the stream/family behavior under test; do not force it on.

Gate: Test requires SOCK_STREAM

- socket_unix_pair / AllUnixDomainSockets/UnixSocketPeerCredTest.PeerCredAfterListen/1
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPeerCredTest.PeerCredAfterListen/2
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPeerCredTest.PeerCredAfterListen/3
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPeerCredTest.PeerCredAfterListen/4
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPeerCredTest.PeerCredAfterListen/5
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPeerCredTest.PeerCredAfterListen/7
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPeerCredTest.PeerCredAfterListen/8
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPeerCredTest.PeerCredAfterListen/9
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPeerCredTest.PeerCredAfterListen/10
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPeerCredTest.PeerCredAfterListen/11

## test/syscalls/linux/socket_unix_peercred.cc:115 (10 cases)

parameter_not_applicable: This parameter does not describe the stream/family behavior under test; do not force it on.

Gate: Test requires SOCK_STREAM

- socket_unix_pair / AllUnixDomainSockets/UnixSocketPeerCredTest.AfterConnectClientPeerCred/1
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPeerCredTest.AfterConnectClientPeerCred/2
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPeerCredTest.AfterConnectClientPeerCred/3
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPeerCredTest.AfterConnectClientPeerCred/4
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPeerCredTest.AfterConnectClientPeerCred/5
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPeerCredTest.AfterConnectClientPeerCred/7
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPeerCredTest.AfterConnectClientPeerCred/8
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPeerCredTest.AfterConnectClientPeerCred/9
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPeerCredTest.AfterConnectClientPeerCred/10
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPeerCredTest.AfterConnectClientPeerCred/11

## test/syscalls/linux/socket_unix_peercred.cc:147 (10 cases)

parameter_not_applicable: This parameter does not describe the stream/family behavior under test; do not force it on.

Gate: Test requires SOCK_STREAM

- socket_unix_pair / AllUnixDomainSockets/UnixSocketPeerCredTest.AfterConnectServerPeerCred/1
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPeerCredTest.AfterConnectServerPeerCred/2
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPeerCredTest.AfterConnectServerPeerCred/3
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPeerCredTest.AfterConnectServerPeerCred/4
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPeerCredTest.AfterConnectServerPeerCred/5
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPeerCredTest.AfterConnectServerPeerCred/7
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPeerCredTest.AfterConnectServerPeerCred/8
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPeerCredTest.AfterConnectServerPeerCred/9
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPeerCredTest.AfterConnectServerPeerCred/10
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPeerCredTest.AfterConnectServerPeerCred/11

## test/syscalls/linux/socket_unix_peercred.cc:213 (10 cases)

parameter_not_applicable: This parameter does not describe the stream/family behavior under test; do not force it on.

Gate: Test requires SOCK_STREAM

- socket_unix_pair / AllUnixDomainSockets/UnixSocketPeerCredTest.PeerCredSurvivesPeerExit/1
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPeerCredTest.PeerCredSurvivesPeerExit/2
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPeerCredTest.PeerCredSurvivesPeerExit/3
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPeerCredTest.PeerCredSurvivesPeerExit/4
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPeerCredTest.PeerCredSurvivesPeerExit/5
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPeerCredTest.PeerCredSurvivesPeerExit/7
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPeerCredTest.PeerCredSurvivesPeerExit/8
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPeerCredTest.PeerCredSurvivesPeerExit/9
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPeerCredTest.PeerCredSurvivesPeerExit/10
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPeerCredTest.PeerCredSurvivesPeerExit/11

## test/syscalls/linux/socket_unix_peercred.cc:307 (10 cases)

parameter_not_applicable: This parameter does not describe the stream/family behavior under test; do not force it on.

Gate: Test requires SOCK_STREAM

- socket_unix_pair / AllUnixDomainSockets/UnixSocketPeerCredTest.PeerCredAcrossPIDNamespace/1
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPeerCredTest.PeerCredAcrossPIDNamespace/2
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPeerCredTest.PeerCredAcrossPIDNamespace/3
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPeerCredTest.PeerCredAcrossPIDNamespace/4
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPeerCredTest.PeerCredAcrossPIDNamespace/5
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPeerCredTest.PeerCredAcrossPIDNamespace/7
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPeerCredTest.PeerCredAcrossPIDNamespace/8
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPeerCredTest.PeerCredAcrossPIDNamespace/9
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPeerCredTest.PeerCredAcrossPIDNamespace/10
- socket_unix_pair / AllUnixDomainSockets/UnixSocketPeerCredTest.PeerCredAcrossPIDNamespace/11

## test/syscalls/linux/socket_unix_unbound_stream.cc:282 (12 cases)

legacy_kernel_behavior: Targets Linux 3.11 peek behavior and explicitly skips Linux >=4.3; not a modern Linux capability gap.

Gate: version.major > 4 || (version.major == 4 && version.minor >= 3)

- socket_unix_unbound_stream / AllUnixDomainSockets/UnixStreamSocketPairTest.SinglePeek/0
- socket_unix_unbound_stream / AllUnixDomainSockets/UnixStreamSocketPairTest.SinglePeek/1
- socket_unix_unbound_stream / AllUnixDomainSockets/UnixStreamSocketPairTest.SinglePeek/2
- socket_unix_unbound_stream / AllUnixDomainSockets/UnixStreamSocketPairTest.SinglePeek/3
- socket_unix_unbound_stream / AllUnixDomainSockets/UnixStreamSocketPairTest.SinglePeek/4
- socket_unix_unbound_stream / AllUnixDomainSockets/UnixStreamSocketPairTest.SinglePeek/5
- socket_unix_unbound_stream / AllUnixDomainSockets/UnixStreamSocketPairTest.SinglePeek/6
- socket_unix_unbound_stream / AllUnixDomainSockets/UnixStreamSocketPairTest.SinglePeek/7
- socket_unix_unbound_stream / AllUnixDomainSockets/UnixStreamSocketPairTest.SinglePeek/8
- socket_unix_unbound_stream / AllUnixDomainSockets/UnixStreamSocketPairTest.SinglePeek/9
- socket_unix_unbound_stream / AllUnixDomainSockets/UnixStreamSocketPairTest.SinglePeek/10
- socket_unix_unbound_stream / AllUnixDomainSockets/UnixStreamSocketPairTest.SinglePeek/11

## test/syscalls/linux/tuntap_hostinet.cc:31 (1 cases)

native_host_backend_not_selected: Expects hostinet to hide /dev/net/tun. Current virtual-packet backend deliberately exposes it, so this test is not applicable.

Gate: !IsRunningOnGvisor()

- tuntap_hostinet / TuntapHostInetTest.NoNetTun

