use super::*;
use trames_tcpip_core::{
    asynchronous::{Stack, StackError},
    socket::tcp::BufferBudget,
    time::Duration,
};

#[test]
fn admission_cancellation_timeout_and_udp_reuse_one_slot() {
    let [src, dst] = pair();
    let link = Link::default();
    let io = link.0.clone();
    let mut stack = Stack::builder(link, || 7)
        .address(IpCidr::new(src.ip(), 24))
        .socket_limit(1)
        .timeout(Duration::from_millis(25))
        .build()
        .unwrap();
    io.borrow_mut().drop_output = true;
    {
        let mut pending = pin!(stack.connect(dst));
        assert!(
            pending
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending()
        );
        assert_eq!(io.borrow().armed.as_ref().unwrap().1.deadline, Some(ms(25)));
    }
    assert_eq!(stack.resources().resident, 0);
    assert!(io.borrow().armed.is_none());
    {
        let mut pending = pin!(stack.connect(dst));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(pending.as_mut().poll(&mut cx).is_pending());
        io.borrow_mut().now = ms(25);
        assert!(matches!(
            pending.as_mut().poll(&mut cx),
            Poll::Ready(Err(StackError::Io(Error::Timeout)))
        ));
    }
    assert_eq!(stack.resources().resident, 0);
    io.borrow_mut().drop_output = false;
    {
        let mut udp = stack.bind_udp(src).unwrap();
        ready(udp.send_to(b"self", src)).unwrap();
        let (bytes, meta) = ready(udp.recv_from()).unwrap();
        assert_eq!(meta.endpoint, src);
        assert_eq!(bytes, b"self");
    }
    assert_eq!(stack.resources().resident, 0);
    let mut full = Stack::builder(Link::default(), || 0)
        .socket_limit(0)
        .build()
        .unwrap();
    assert!(matches!(full.listen(src), Err(StackError::NoSocket)));
    assert!(matches!(
        ready(full.connect(dst)),
        Err(StackError::NoSocket)
    ));
    assert!(matches!(
        Stack::builder(Link::default(), || 1)
            .tcp_buffers(BufferBudget::fixed(0), BufferBudget::fixed(4))
            .build(),
        Err(StackError::InvalidBudget)
    ));
}

// Two independent IP endpoints. A transmission arrives only at the peer.
struct Cable(Link, Rc<RefCell<Io>>);
impl Device for Cable {
    fn mtu(&self) -> usize {
        1500
    }
    fn receive(&mut self) -> Option<Packet> {
        self.0.receive()
    }
    fn transmit(&mut self, p: Vec<u8>, meta: PacketMeta) -> Result<(), Vec<u8>> {
        self.1.borrow_mut().rx.push_back((p, meta));
        Ok(())
    }
}
impl AsyncDevice for Cable {
    fn now(&self) -> Instant {
        self.0.now()
    }
    fn poll_wait(&mut self, cx: &mut Context<'_>, interest: Interest) -> Poll<()> {
        self.0.poll_wait(cx, interest)
    }
    fn cancel_wait(&mut self) {
        self.0.cancel_wait()
    }
}
fn cable() -> ([Cable; 2], [Rc<RefCell<Io>>; 2]) {
    let [a, b] = [Link::default(), Link::default()];
    let ends = [a.0.clone(), b.0.clone()];
    ([Cable(a, ends[1].clone()), Cable(b, ends[0].clone())], ends)
}
fn run_both(a: impl Future<Output = ()>, b: impl Future<Output = ()>, io: &[Rc<RefCell<Io>>; 2]) {
    let mut a = pin!(a);
    let mut b = pin!(b);
    let mut cx = Context::from_waker(Waker::noop());
    let (mut left, mut right) = (false, false);
    for n in 0..2000 {
        for end in io {
            end.borrow_mut().now = ms(n)
        }
        left = left || a.as_mut().poll(&mut cx).is_ready();
        right = right || b.as_mut().poll(&mut cx).is_ready();
        if left && right {
            return;
        }
    }
    panic!("stalled: {left} {right}");
}

#[test]
fn two_stacks_reaccept_after_half_close_and_preserve_time_wait() {
    for [src, dst] in [
        pair(),
        ["[2001:db8::1]:4000", "[2001:db8::2]:4200"].map(|s| s.parse().unwrap()),
    ] {
        let ([a, b], io) = cable();
        let endpoint = |link, addr: SocketAddr| {
            Stack::builder(link, || 9)
                .address(IpCidr::new(addr.ip(), if addr.is_ipv4() { 24 } else { 64 }))
                .tcp_buffers(BufferBudget::fixed(64), BufferBudget::fixed(3))
                .timeout(Duration::from_secs(1))
                .build()
                .unwrap()
        };
        let mut a = endpoint(a, src);
        let mut b = endpoint(b, dst);
        let data = b"abcdefgh";
        let client = async {
            for _ in 0..2 {
                let mut s = a.connect(dst).await.unwrap();
                assert_eq!(s.peer_addr(), dst);
                assert_eq!(s.local_addr().ip(), src.ip());
                s.write_all(data).await.unwrap();
                s.drain().await.unwrap();
                s.shutdown().await.unwrap();
                let mut buf = [0; 4];
                assert_eq!(s.read(&mut buf).await.unwrap(), 2);
                assert_eq!(&buf[..2], b"ok");
                assert_eq!(s.read(&mut buf).await.unwrap(), 0);
            }
        };
        let server = async {
            let mut listener = b.listen(dst).unwrap();
            for _ in 0..2 {
                let (mut s, peer) = listener.accept().await.unwrap();
                assert_eq!(peer.ip(), src.ip());
                let mut buf = [0; 9];
                let mut len = 0;
                loop {
                    let n = s.read(&mut buf[len..]).await.unwrap();
                    if n == 0 {
                        break;
                    }
                    len += n;
                }
                assert_eq!(&buf[..len], data);
                s.write_all(b"ok").await.unwrap();
                s.shutdown().await.unwrap();
            }
        };
        run_both(client, server, &io);
        a.poll();
        b.poll();
        assert_eq!(a.resources().resident, 2);
        assert_eq!(b.resources().resident, 0);
        io[0].borrow_mut().now = ms(63000);
        a.poll();
        assert_eq!(a.resources().resident, 0);
        assert!(a.poll_at().is_none());
    }
}

#[test]
fn write_all_timeout_reports_the_exact_enqueued_prefix() {
    let [src, dst] = pair();
    let ([client, server], io) = cable();
    let mut a = Stack::builder(client, || 1)
        .address(IpCidr::new(src.ip(), 24))
        .tcp_buffers(BufferBudget::fixed(32), BufferBudget::fixed(3))
        .timeout(Duration::from_millis(25))
        .build()
        .unwrap();
    let mut b = Stack::builder(server, || 2)
        .address(IpCidr::new(dst.ip(), 24))
        .build()
        .unwrap();
    let mut listener = b.listen(dst).unwrap();
    let mut held = None;
    let client = async {
        let mut s = a.connect(dst).await.unwrap();
        let error = s.write_all(b"abcdefgh").await.unwrap_err();
        assert_eq!(error.written, 3);
        assert_eq!(error.error, Error::Timeout);
    };
    let server = async {
        held = Some(listener.accept().await.unwrap().0);
    };
    run_both(client, server, &io);
    let mut data = [0; 8];
    assert_eq!(ready(held.as_mut().unwrap().read(&mut data)).unwrap(), 3);
    assert_eq!(&data[..3], b"abc");
}

#[cfg(feature = "dns")]
#[test]
fn host_open_uses_dns_then_transfers_only_the_winning_tcp_socket() {
    use trames_tcpip_core::{
        dns::{Record, rr},
        wire::dns::{Message, QR},
    };
    let [src, dst] = pair();
    let ([client, mut peer], io) = cable();
    let mut a = Stack::builder(client, || 7)
        .address(IpCidr::new(src.ip(), 24))
        .tcp_buffers(BufferBudget::fixed(32), BufferBudget::fixed(7))
        .dns(dst.ip())
        .socket_limit(2)
        .build()
        .unwrap();
    let mut iface = Interface::new(Default::default(), ms(0));
    iface.update_ip_addrs(|ips| ips.push(IpCidr::new(dst.ip(), 24)));
    let mut set = SocketSet::new(Vec::new());
    let mut dns = udp::Socket::new(PacketQueue::new(4, 4096), PacketQueue::new(4, 4096));
    dns.bind(SocketAddr::new(dst.ip(), 53)).unwrap();
    let u = set.add(dns);
    let mut tcp = tcp::Socket::new(1024, 1024);
    tcp.listen_queued(dst, 1).unwrap();
    let t = set.add(tcp);
    let server = async {
        let mut driver = Driver::new(&mut iface, &mut set, &mut peer);
        for _ in 0..2 {
            let (body, meta) = driver.recv_from(u, None).await.unwrap();
            let mut query = Message::parse(&body).unwrap();
            query.flags |= QR;
            if query.questions[0].kind == rr::A {
                query.answers.push(Record::new(
                    query.questions[0].name.clone(),
                    30,
                    dst.ip().into(),
                ));
            }
            driver
                .send_to(u, &query.encode().unwrap(), meta.endpoint, None)
                .await
                .unwrap();
        }
        driver.accept(t, None).await.unwrap();
    };
    let client = async {
        let s = a.connect_host("example.org", dst.port()).await.unwrap();
        assert_eq!(s.peer_addr(), dst);
    };
    run_both(client, server, &io);
    let usage = a.resources();
    assert_eq!(usage.resident, 1);
    assert_eq!(usage.tcp_send.limit_bytes, 7);
}

#[cfg(feature = "dns")]
#[test]
fn cancelling_dns_releases_transport_and_query_slots() {
    let [src, dst] = pair();
    let link = Link::default();
    let io = link.0.clone();
    io.borrow_mut().drop_output = true;
    let mut a = Stack::builder(link, || 7)
        .address(IpCidr::new(src.ip(), 24))
        .timeout(Duration::from_secs(10))
        .dns(dst.ip())
        .socket_limit(2)
        .build()
        .unwrap();
    for _ in 0..64 {
        {
            let mut lookup = pin!(a.connect_host("example.org", 80));
            let mut cx = Context::from_waker(Waker::noop());
            assert!(lookup.as_mut().poll(&mut cx).is_pending());
            assert!(lookup.as_mut().poll(&mut cx).is_pending());
            assert!(io.borrow().armed.as_ref().unwrap().1.deadline.unwrap() < ms(10000));
        }
        assert!(io.borrow().armed.is_none());
        assert_eq!(a.resources().resident, 0);
    }
}

#[test]
fn dropped_half_close_has_an_idle_deadline_and_releases_capacity() {
    let [src, dst] = pair();
    let ([client, server], io) = cable();
    let mut a = Stack::builder(client, || 1)
        .address(IpCidr::new(src.ip(), 24))
        .socket_limit(1)
        .build()
        .unwrap();
    let mut b = Stack::builder(server, || 2)
        .address(IpCidr::new(dst.ip(), 24))
        .build()
        .unwrap();
    run_both(
        async { drop(a.connect(dst).await.unwrap()) },
        async {
            let mut listener = b.listen(dst).unwrap();
            let _s = listener.accept().await.unwrap();
        },
        &io,
    );
    assert_eq!(a.resources().resident, 1);
    assert!(matches!(a.bind_udp(src), Err(StackError::NoSocket)));
    assert!(a.poll_at().is_some());
    a.poll();
    io[0].borrow_mut().now = ms(62000);
    a.poll();
    assert_eq!(a.resources().resident, 0);
    assert!(a.bind_udp(src).is_ok());
    let (_, _, sockets) = a.into_parts();
    assert!(sockets.is_empty());
}
