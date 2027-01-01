#![cfg(feature = "async")]
use std::{
    cell::RefCell,
    collections::VecDeque,
    future::Future,
    net::SocketAddr,
    pin::pin,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    task::{Context, Poll, Wake, Waker},
};
use trames_tcpip_core::{
    asynchronous::{AsyncDevice, Driver, Error, Interest},
    device::{Device, Packet, PacketMeta},
    iface::{Interface, IpCidr, SocketHandle, SocketSet},
    socket::{tcp, udp},
    storage::PacketQueue,
    time::Instant,
};

#[derive(Default)]
struct Count(AtomicUsize);
impl Wake for Count {
    fn wake(self: Arc<Self>) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}
impl Count {
    fn take(&self) -> usize {
        self.0.swap(0, Ordering::Relaxed)
    }
}
#[derive(Default)]
struct Io {
    now: Instant,
    tx: usize,
    blocked: bool,
    drop_output: bool,
    rx: VecDeque<Packet>,
    armed: Option<(Waker, Interest)>,
    cancellations: usize,
    race: bool,
}
impl Io {
    fn signal(&mut self) {
        let (w, _) = self.armed.take().unwrap();
        w.wake();
    }
}
#[derive(Default)]
struct Link(Rc<RefCell<Io>>);
impl Device for Link {
    fn mtu(&self) -> usize {
        1500
    }
    fn receive(&mut self) -> Option<Packet> {
        self.0.borrow_mut().rx.pop_front()
    }
    fn transmit(&mut self, p: Vec<u8>, meta: PacketMeta) -> Result<(), Vec<u8>> {
        let mut io = self.0.borrow_mut();
        if io.blocked {
            return Err(p);
        }
        io.tx += 1;
        if !io.drop_output {
            io.rx.push_back((p, meta));
        }
        Ok(())
    }
}
impl AsyncDevice for Link {
    fn now(&self) -> Instant {
        self.0.borrow().now
    }
    fn poll_wait(&mut self, cx: &mut Context<'_>, interest: Interest) -> Poll<()> {
        let mut io = self.0.borrow_mut();
        io.armed = Some((cx.waker().clone(), interest));
        if std::mem::take(&mut io.race) {
            io.blocked = false;
            return Poll::Ready(());
        }
        Poll::Pending
    }
    fn cancel_wait(&mut self) {
        let mut io = self.0.borrow_mut();
        io.armed = None;
        io.cancellations += 1;
    }
}
fn ms(n: u64) -> Instant {
    Instant::from_millis(n)
}
fn pair() -> [SocketAddr; 2] {
    ["192.0.2.1:4000", "192.0.2.2:4200"].map(|a| a.parse().unwrap())
}
fn setup() -> (Interface, SocketSet<'static>, Link, [SocketHandle; 2]) {
    let mut iface = Interface::new(Default::default(), ms(0));
    let mut set = SocketSet::new(Vec::new());
    let h = pair().map(|addr| {
        iface.update_ip_addrs(|v| v.push(IpCidr::new(addr.ip(), 24)));
        let mut u = udp::Socket::new(PacketQueue::new(4, 100), PacketQueue::new(1, 10));
        u.bind(addr).unwrap();
        set.add(u)
    });
    (iface, set, Link::default(), h)
}
fn ready<T>(future: impl Future<Output = T>) -> T {
    let mut f = pin!(future);
    let Poll::Ready(out) = f.as_mut().poll(&mut Context::from_waker(Waker::noop())) else {
        panic!("unexpected suspension")
    };
    out
}
#[test]
fn idle_reader_is_cancel_safe_and_replaces_its_waker() {
    let (mut iface, mut set, mut link, [a, b]) = setup();
    let io = Rc::clone(&link.0);
    let mut driver = Driver::new(&mut iface, &mut set, &mut link);
    let wakes = Arc::new(Count::default());
    let second = Arc::new(Count::default());
    {
        let mut recv = pin!(driver.recv_from(b, None));
        for count in [&wakes, &second] {
            let w = Waker::from(count.clone());
            assert!(
                recv.as_mut()
                    .poll(&mut Context::from_waker(&w))
                    .is_pending()
            );
            assert_eq!(
                io.borrow().armed.as_ref().unwrap().1,
                Interest {
                    writable: false,
                    deadline: None
                }
            );
            assert_eq!(count.take(), 0);
        }
        io.borrow_mut().signal();
        assert_eq!(wakes.take(), 0);
        assert_eq!(second.take(), 1);
    }
    assert_eq!(io.borrow().cancellations, 1);
    assert!(io.borrow().armed.is_none());
    ready(driver.send_to(a, b"", pair()[1], None)).unwrap();
    let (data, meta) = ready(driver.recv_from(b, None)).unwrap();
    assert!(data.is_empty());
    assert_eq!(meta.endpoint, pair()[0]);
    assert_eq!(
        ready(driver.send_to(a, &[1; 11], pair()[1], None)),
        Err(Error::Datagram(udp::SendError::BufferFull))
    );
}
#[test]
fn retained_output_never_self_wakes_and_cancellation_keeps_the_packet() {
    let (mut iface, mut set, mut link, [a, b]) = setup();
    let io = Rc::clone(&link.0);
    io.borrow_mut().blocked = true;
    let mut driver = Driver::new(&mut iface, &mut set, &mut link);
    ready(driver.send_to(a, b"held", pair()[1], None)).unwrap();
    let wakes = Arc::new(Count::default());
    let w = Waker::from(wakes.clone());
    let mut cx = Context::from_waker(&w);
    {
        let mut recv = pin!(driver.recv_from(b, Some(ms(90))));
        assert!(recv.as_mut().poll(&mut cx).is_pending());
        assert_eq!(
            io.borrow().armed.as_ref().unwrap().1,
            Interest {
                writable: true,
                deadline: Some(ms(90))
            }
        );
        assert_eq!(wakes.take(), 0);
    }
    assert_eq!(io.borrow().tx, 0);
    io.borrow_mut().race = true;
    let mut recv = pin!(driver.recv_from(b, None));
    assert!(recv.as_mut().poll(&mut cx).is_pending());
    assert_eq!(wakes.take(), 1);
    let Poll::Ready(Ok((bytes, _))) = recv.as_mut().poll(&mut cx) else {
        panic!()
    };
    assert_eq!(bytes, b"held");
    assert_eq!(io.borrow().tx, 1);
    assert_eq!(io.borrow().cancellations, 2);
}
#[test]
fn deadline_and_stale_handle_do_not_consume_a_replacement_socket() {
    let (mut iface, mut set, mut link, [a, b]) = setup();
    let io = Rc::clone(&link.0);
    let socket = set.remove(b);
    let replacement = set.add(socket);
    assert_eq!(replacement.slot(), b.slot());
    let mut driver = Driver::new(&mut iface, &mut set, &mut link);
    ready(driver.send_to(a, b"data", pair()[1], None)).unwrap();
    assert_eq!(
        ready(driver.recv_from(b, None)).unwrap_err(),
        Error::InvalidSocket
    );
    assert_eq!(
        ready(driver.write(replacement, b"hello", None)),
        Err(Error::InvalidSocket)
    );
    let (bytes, _) = ready(driver.recv_from(replacement, Some(ms(0)))).unwrap();
    assert_eq!(bytes, b"data");
    let mut recv = pin!(driver.recv_from(replacement, Some(ms(33))));
    let mut cx = Context::from_waker(Waker::noop());
    assert!(recv.as_mut().poll(&mut cx).is_pending());
    assert_eq!(io.borrow().armed.as_ref().unwrap().1.deadline, Some(ms(33)));
    io.borrow_mut().now = ms(33);
    assert!(matches!(
        recv.as_mut().poll(&mut cx),
        Poll::Ready(Err(Error::Timeout))
    ));
    assert!(io.borrow().armed.is_none());
}
#[test]
fn connection_retransmit_deadline_wins_and_user_timeout_does_not_close_tcp() {
    let (mut iface, mut set, mut link, _) = setup();
    let [src, dst] = pair();
    let mut s = tcp::Socket::new(4096, 4096);
    s.connect(iface.context(), dst, src).unwrap();
    let h = set.add(s);
    let io = Rc::clone(&link.0);
    io.borrow_mut().drop_output = true;
    let mut driver = Driver::new(&mut iface, &mut set, &mut link);
    {
        let mut f = pin!(driver.connected(h, Some(ms(1250))));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(f.as_mut().poll(&mut cx).is_pending());
        assert_eq!(
            io.borrow().armed.as_ref().unwrap().1.deadline,
            Some(ms(1000))
        );
        io.borrow_mut().now = ms(1000);
        assert!(f.as_mut().poll(&mut cx).is_pending());
        assert_eq!(io.borrow().tx, 2);
        assert_eq!(
            io.borrow().armed.as_ref().unwrap().1.deadline,
            Some(ms(1250))
        );
        io.borrow_mut().now = ms(1250);
        assert_eq!(f.as_mut().poll(&mut cx), Poll::Ready(Err(Error::Timeout)));
    }
    assert_eq!(
        driver.sockets.get::<tcp::Socket>(h).state(),
        tcp::State::SynSent
    );
}
#[test]
fn tcp_stream_prefix_ack_and_half_close_use_the_same_queues() {
    let (mut iface, mut set, mut link, _) = setup();
    let [src, dst] = pair();
    let mut server = tcp::Socket::new(64, 64);
    server.listen_queued(dst, 1).unwrap();
    let b = set.add(server);
    let mut client = tcp::Socket::new(64, 5);
    client.connect(iface.context(), dst, src).unwrap();
    let a = set.add(client);
    let mut driver = Driver::new(&mut iface, &mut set, &mut link);
    ready(driver.connected(a, None)).unwrap();
    assert_eq!(ready(driver.accept(b, None)), Ok((dst, src)));
    assert_eq!(ready(driver.write(a, b"hello world", None)), Ok(5));
    let mut buf = [0; 8];
    assert_eq!(ready(driver.read(b, &mut buf, None)), Ok(5));
    assert_eq!(&buf[..5], b"hello");
    driver.device.0.borrow_mut().now = ms(100);
    assert_eq!(ready(driver.drain_tcp(a, None)), Ok(()));
    driver.sockets.get_mut::<tcp::Socket>(a).close();
    assert_eq!(ready(driver.read(b, &mut buf, None)), Ok(0));
    assert_eq!(ready(driver.write(b, b"tail", None)), Ok(4));
    assert_eq!(ready(driver.read(a, &mut buf, None)), Ok(4));
    assert_eq!(&buf[..4], b"tail");
}

#[path = "async/stack.rs"]
mod stack;
