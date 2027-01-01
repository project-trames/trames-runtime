//! Downstream-style compatibility checks for the caller-facing API.
use std::error::Error;
use trames_tcpip_core::{
    iface::{Config, NextPoll, Progress, QueueError},
    socket::{tcp, udp},
    wire,
};

#[test]
fn public_literals_and_scheduling_precedence() {
    let config = Config {
        receive_clock: || 0,
        random_seed: 7,
        tcp_min_rto: std::time::Duration::from_millis(100),
        reassembly_bytes: 4096,
        batch: 32,
    };
    assert_eq!(config.batch, 32);
    let mut p = Progress {
        received: 1,
        transmitted: 1,
        blocked: true,
        budget_exhausted: true,
        udp_pressure: true,
    };
    assert_eq!(p.next_poll(), NextPoll::WaitForDevice);
    p.blocked = false;
    assert_eq!(p.next_poll(), NextPoll::Yield);
    p.budget_exhausted = false;
    assert_eq!(p.next_poll(), NextPoll::CheckDeadline);
    assert!(p.udp_pressure);
}

#[test]
fn protocol_errors_can_cross_an_application_error_boundary() {
    fn check(e: &dyn Error) {
        assert!(!e.to_string().is_empty());
        assert!(e.source().is_none());
    }
    check(&wire::Error::Exhausted);
    check(&QueueError::WrongTable);
    check(&tcp::Failure::Reset);
    check(&udp::SendError::BufferFull);
    #[cfg(feature = "routing")]
    check(&trames_tcpip_core::routing::Error::UnknownInterface);
    #[cfg(feature = "mdns")]
    check(&trames_tcpip_core::mdns::Error::InvalidRecord);
}

#[cfg(feature = "async")]
#[test]
fn async_errors_keep_the_original_cause() {
    use trames_tcpip_core::asynchronous::Error as Async;
    let e = Async::Connection(tcp::Failure::Reset);
    assert_eq!(
        e.source().unwrap().downcast_ref(),
        Some(&tcp::Failure::Reset)
    );
    let e = Async::Datagram(udp::SendError::BufferFull);
    assert_eq!(
        e.source().unwrap().downcast_ref(),
        Some(&udp::SendError::BufferFull)
    );
    let e = Async::Packet(wire::Error::Invalid);
    assert_eq!(
        e.source().unwrap().downcast_ref(),
        Some(&wire::Error::Invalid)
    );
    assert!(Async::Timeout.source().is_none());
}

#[cfg(feature = "dns")]
#[test]
fn connect_retains_dns_response_code() {
    use trames_tcpip_core::dns::{ConnectError, Error as Dns};
    let e = ConnectError::Dns(Dns::Server(5));
    assert!(e.to_string().contains('5'));
    assert_eq!(e.source().unwrap().downcast_ref(), Some(&Dns::Server(5)));
    assert!(ConnectError::Timeout.source().is_none());
}

#[test]
fn budgets_distinguish_autotuning_from_allocated_bytes() {
    use tcp::{BufferBudget, Socket};
    use trames_tcpip_core::iface::SocketSet;
    assert_eq!(BufferBudget::autotuned(65, 64), Err(wire::Error::Invalid));
    let mut sockets = SocketSet::new(vec![]);
    let h = sockets.add(Socket::with_buffer_budgets(
        BufferBudget::autotuned(4096, 65536).unwrap(),
        BufferBudget::fixed(2048),
    ));
    let usage = sockets.resources();
    assert_eq!(usage.tcp_receive.allocated_bytes, 0);
    assert_eq!(usage.tcp_receive.limit_bytes, 4096);
    assert_eq!(usage.tcp_receive.ceiling_bytes, 65536);
    assert_eq!(usage.tcp_send.ceiling_bytes, 2048);
    sockets.get_mut::<Socket>(h).resize_owned_buffer(true, 1024);
    assert_eq!(sockets.resources().tcp_receive.ceiling_bytes, 1024);
    sockets.add(Socket::new(usize::MAX, usize::MAX));
    let total = sockets.resources();
    assert_eq!(total.tcp_send.limit_bytes, usize::MAX);
    assert_eq!(total.tcp_receive.ceiling_bytes, usize::MAX);
    assert_eq!(total.tcp_receive.allocated_bytes, 0);
}

#[test]
fn active_open_errors_leave_closed_sockets_reusable() {
    use trames_tcpip_core::{
        iface::{Interface, IpCidr},
        socket::tcp::ConnectError::*,
        time::Instant,
    };
    let mut iface = Interface::new(Default::default(), Instant::ZERO);
    let dest: std::net::SocketAddr = "192.0.2.1:80".parse().unwrap();
    let mut s = tcp::Socket::new(1234, 5678);
    assert_eq!((s.recv_buffer_limit(), s.send_buffer_limit()), (1234, 5678));
    assert_eq!(
        s.try_connect(iface.context(), dest, 0),
        Err(InvalidLocalPort)
    );
    assert_eq!(
        s.try_connect(iface.context(), dest, 123),
        Err(NoSourceAddress)
    );
    assert_eq!(
        s.try_connect(iface.context(), ([0, 0, 0, 0], 80), 123),
        Err(InvalidRemoteAddress)
    );
    assert_eq!(
        s.try_connect(
            iface.context(),
            dest,
            ("::1".parse::<std::net::IpAddr>().unwrap(), 123)
        ),
        Err(AddressFamilyMismatch)
    );
    assert_eq!(
        s.connect(iface.context(), dest, 123),
        Err(wire::Error::Invalid)
    );
    assert_eq!(s.state(), tcp::State::Closed);
    assert_eq!(iface.transport_counters().active_opens, 0);
    iface.update_ip_addrs(|v| v.push(IpCidr::new("192.0.2.2".parse().unwrap(), 24)));
    s.try_connect(iface.context(), dest, 123).unwrap();
    assert_eq!(s.try_connect(iface.context(), dest, 123), Err(InUse));
    assert_eq!(iface.transport_counters().active_opens, 1);
}
