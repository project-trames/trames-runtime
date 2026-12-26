use std::{collections::VecDeque, net::SocketAddr, time::Duration};
use trames_tcpip_core::{
    device::{Device, PacketMeta},
    iface::{Config, Interface, IpCidr, SocketHandle, SocketSet},
    socket::tcp::{CongestionControl, Failure, Socket, State},
    time::Instant,
    wire::{
        ip::IpPacket,
        transport::{ACK, FIN, RST, SYN, Tcp},
    },
};
type Frame = (Vec<u8>, PacketMeta);
#[derive(Default)]
struct Link {
    rx: VecDeque<Frame>,
    tx: VecDeque<Frame>,
}
impl Device for Link {
    fn mtu(&self) -> usize {
        1500
    }
    fn receive(&mut self) -> Option<Frame> {
        self.rx.pop_front()
    }
    fn transmit(&mut self, p: Vec<u8>, m: PacketMeta) -> Result<(), Vec<u8>> {
        self.tx.push_back((p, m));
        Ok(())
    }
}
struct Side {
    iface: Interface,
    set: SocketSet<'static>,
    link: Link,
    h: SocketHandle,
}
impl Side {
    fn new(addr: SocketAddr, dest: Option<SocketAddr>, window: usize) -> Self {
        let mut iface = Interface::new(
            Config {
                receive_clock: || 77,
                ..Default::default()
            },
            Instant::ZERO,
        );
        iface.update_ip_addrs(|ips| {
            ips.push(IpCidr::new(addr.ip(), if addr.is_ipv4() { 24 } else { 64 }))
        });
        let mut t = Socket::new(window, 256 * 1024);
        t.enable_receive_timestamps(true);
        if let Some(peer) = dest {
            t.connect(iface.context(), peer, addr).unwrap();
        } else {
            t.listen_queued(addr, 10).unwrap();
        }
        let mut set = SocketSet::new(Vec::new());
        let h = set.add(t);
        set.get_mut::<Socket>(h).observe_io(Some(h));
        Self {
            iface,
            set,
            link: Link::default(),
            h,
        }
    }
    fn socket(&mut self) -> &mut Socket {
        self.set.get_mut::<Socket>(self.h)
    }
    fn poll(&mut self, ms: u64) {
        let p = self
            .iface
            .poll(Instant::from_millis(ms), &mut self.link, &mut self.set);
        assert!(!p.budget_exhausted, "protocol work did not quiesce");
    }
    fn deadline(&mut self, ms: u64) -> Option<u64> {
        self.iface
            .poll_at(Instant::from_millis(ms), &mut self.set)
            .map(Instant::total_millis)
    }
    fn send(&mut self, other: &mut Self, ms: u64) {
        self.poll(ms);
        other.link.rx.append(&mut self.link.tx);
    }
}
fn pair(v6: bool, window: usize) -> (Side, Side) {
    let (local, remote) = if v6 {
        ("[fd00::1]:3000", "[fd00::2]:4000")
    } else {
        ("10.0.0.1:3000", "10.0.0.2:4000")
    };
    let local = local.parse().unwrap();
    let remote = remote.parse().unwrap();
    (
        Side::new(local, Some(remote), window),
        Side::new(remote, None, window),
    )
}
fn segment(f: &Frame) -> Tcp<'_> {
    Tcp::parse(IpPacket::parse(&f.0).unwrap().payload).unwrap()
}
fn connected(v6: bool, capacity: usize) -> (Side, Side) {
    let (mut a, mut b) = pair(v6, capacity);
    a.send(&mut b, 0);
    assert_eq!(segment(&b.link.rx[0]).flags, SYN);
    b.send(&mut a, 1);
    assert_eq!(segment(&a.link.rx[0]).flags, SYN | ACK);
    a.send(&mut b, 2);
    assert_eq!(segment(&b.link.rx[0]).flags, ACK);
    b.send(&mut a, 3);
    a.send(&mut b, 4);
    b.poll(5);
    assert!(b.socket().accept_ready());
    b.socket().leave_accept_queue();
    assert_eq!(a.socket().state(), State::Established);
    assert_eq!(b.socket().state(), State::Established);
    assert_eq!(a.deadline(5), None);
    assert_eq!(b.deadline(5), None);
    (a, b)
}
#[test]
fn handshake_data_and_both_halves_close() {
    for v6 in [true, false] {
        let (mut a, mut b) = connected(v6, 256 * 1024);
        a.socket().send_slice(b"hello").unwrap();
        a.send(&mut b, 8);
        b.poll(9);
        assert_eq!(b.socket().receive_timestamp(5), Some(77));
        assert_eq!(b.deadline(9), Some(19));
        b.send(&mut a, 19);
        a.poll(20);
        assert_eq!(a.socket().send_queue(), 0);
        assert_eq!(b.socket().peek(5).unwrap(), b"hello");
        b.socket().discard_received(5).unwrap();
        a.socket().close();
        a.send(&mut b, 30);
        assert!(segment(&b.link.rx[0]).has(FIN));
        b.send(&mut a, 31);
        a.poll(32);
        assert_eq!(b.socket().state(), State::CloseWait);
        assert_eq!(a.socket().state(), State::FinWait2);
        b.socket().send_slice(b"tail").unwrap();
        b.socket().close();
        b.send(&mut a, 33);
        a.send(&mut b, 34);
        b.poll(35);
        assert_eq!(a.socket().peek(4).unwrap(), b"tail");
        assert_eq!(a.socket().state(), State::TimeWait);
        assert_eq!(b.socket().state(), State::Closed);
        a.poll(60034);
        assert_eq!(a.socket().state(), State::Closed);
    }
}
#[test]
fn lost_syn_and_refusal() {
    let (mut a, mut b) = pair(false, 65536);
    a.poll(0);
    let first = a.link.tx.pop_front().unwrap();
    assert_eq!(a.deadline(0), Some(1000));
    a.poll(999);
    assert!(a.link.tx.is_empty());
    a.send(&mut b, 1000);
    assert_eq!(segment(&b.link.rx[0]).seq, segment(&first).seq);
    assert_eq!(a.deadline(1000), Some(3000));
    b.set.remove(b.h);
    b.send(&mut a, 1001);
    assert_eq!(segment(&a.link.rx[0]).flags, RST | ACK);
    a.poll(1002);
    assert_eq!(a.socket().take_failure(), Some(Failure::Refused));
    assert_eq!(a.socket().take_failure(), None);
    assert_eq!(a.deadline(1002), None);
}
#[test]
fn transfer_with_reorder_drop_and_duplicates() {
    for mode in [CongestionControl::Reno, CongestionControl::Cubic] {
        let (mut a, mut b) = connected(true, 256 * 1024);
        a.socket().set_congestion_control(mode);
        let data: Vec<u8> = (0..90000).map(|i| (i % 251) as u8).collect();
        assert_eq!(a.socket().send_slice(&data), Ok(data.len()));
        a.poll(10);
        assert_eq!(a.link.tx.len(), 10);
        let mut packets = std::mem::take(&mut a.link.tx);
        packets.remove(2);
        packets.remove(4);
        b.link.rx.push_back(packets[0].clone());
        while let Some(p) = packets.pop_back() {
            b.link.rx.push_back(p);
        }
        for i in 1..200 {
            b.send(&mut a, 10 + 10 * i);
            a.send(&mut b, 11 + 10 * i);
            if a.socket().send_queue() == 0 {
                break;
            }
        }
        assert_eq!(a.socket().send_queue(), 0);
        assert_eq!(b.socket().peek(data.len()).unwrap(), data);
        assert!(a.iface.transport_counters().retrans_segs >= 2);
    }
}
#[test]
fn window_backpressure_and_data_survive_live_resize() {
    let (mut a, mut b) = connected(false, 2048);
    a.socket().send_slice(&[9; 7000]).unwrap();
    a.send(&mut b, 10);
    b.send(&mut a, 11);
    a.poll(12);
    assert_eq!(b.socket().recv_queue(), 2048);
    assert_eq!(a.socket().send_queue(), 7000 - 2048);
    a.socket().resize_owned_buffer(false, 2);
    assert_eq!(a.socket().send_slice(&[8]), Ok(0));
    b.socket().resize_owned_buffer(true, 64);
    assert_eq!(b.socket().recv_queue(), 2048);
    b.socket().discard_received(2048).unwrap();
    b.socket().resize_owned_buffer(true, 8192);
    b.send(&mut a, 13);
    a.send(&mut b, 14);
    b.send(&mut a, 15);
    // Nagle holds the short tail until the first flight is acknowledged.
    assert_eq!(b.socket().recv_queue(), 3 * 1460);
    a.send(&mut b, 16);
    b.send(&mut a, 17);
    assert_eq!(b.deadline(17), Some(25));
    b.send(&mut a, 25);
    a.send(&mut b, 26);
    b.send(&mut a, 27);
    b.send(&mut a, 37);
    a.poll(38);
    assert_eq!(b.socket().recv_queue(), 7000 - 2048);
    assert_eq!(a.socket().send_queue(), 0);
    assert!(a.socket().can_send());
}
#[test]
fn deadlines_cork_defer_and_user_timeout() {
    let (mut a, mut b) = pair(false, 65536);
    b.socket().set_defer_accept(1);
    a.send(&mut b, 0);
    b.send(&mut a, 1);
    a.send(&mut b, 2);
    b.send(&mut a, 3);
    a.poll(4);
    assert!(!b.socket().accept_ready());
    assert_eq!(b.deadline(4), Some(1003));
    b.poll(1003);
    assert!(b.socket().accept_ready());
    a.socket()
        .set_user_timeout(Some(Duration::from_millis(100)));
    assert_eq!(a.deadline(5000), None);
    a.socket().set_cork(true);
    a.socket().send_slice(b"x").unwrap();
    a.poll(5000);
    assert!(a.link.tx.is_empty());
    assert_eq!(a.deadline(5000), Some(5200));
    a.poll(5200);
    assert_eq!(a.link.tx.len(), 1);
    assert_eq!(a.deadline(5200), Some(5300));
    a.poll(5300);
    assert_eq!(a.socket().take_failure(), Some(Failure::TimedOut));
}

#[test]
fn mixed_packet_loss_corruption_and_ack_loss() {
    for algorithm in [CongestionControl::Cubic, CongestionControl::Reno] {
        let (mut a, mut b) = connected(false, 65536);
        a.socket().set_congestion_control(algorithm);
        let data: Vec<_> = (0..32000).map(|i| (i % 251) as u8).collect();
        a.socket().send_slice(&data).unwrap();
        let mut sequence = 3u32;
        let mut clock = 5;

        for _ in 0..200 {
            for is_data in [true, false] {
                let (sender, receiver) = if is_data {
                    (&mut a, &mut b)
                } else {
                    (&mut b, &mut a)
                };
                sender.poll(clock);
                while let Some(mut packet) = sender.link.tx.pop_front() {
                    sequence += 1;
                    if sequence.is_multiple_of(7) {
                        continue;
                    }
                    if sequence.is_multiple_of(11) {
                        *packet.0.last_mut().unwrap() ^= 1;
                    }
                    receiver.link.rx.push_back(packet);
                }
            }
            if b.socket().recv_queue() == data.len() {
                break;
            }
            if a.link.rx.is_empty() && b.link.rx.is_empty() {
                clock = a
                    .deadline(clock)
                    .into_iter()
                    .chain(b.deadline(clock))
                    .min()
                    .unwrap()
                    .max(clock);
            }
        }
        assert_eq!(b.socket().recv_queue(), data.len());
        assert_eq!(b.socket().peek(data.len()).unwrap(), data);
    }
}

#[test]
fn selective_repairs_two_holes_before_a_round_trip() {
    let (mut a, mut b) = connected(false, 65536);
    let n = a.socket().send_mss();
    let bytes: Vec<_> = (0..10 * n).map(|i| (i % 251) as u8).collect();
    a.socket().send_slice(&bytes).unwrap();
    a.poll(8);
    let burst = std::mem::take(&mut a.link.tx);
    assert_eq!(burst.len(), 10);
    for (i, p) in burst.iter().enumerate() {
        if i != 0 && i != 4 {
            b.link.rx.push_back(p.clone());
        }
    }
    b.send(&mut a, 9);
    a.poll(10);
    // No ACK for a repair has made the return trip.
    let repairs: Vec<_> = a
        .link
        .tx
        .iter()
        .map(|p| (segment(p).seq, segment(p).payload))
        .collect();
    let lost: Vec<_> = [0, 4]
        .map(|i| (segment(&burst[i]).seq, segment(&burst[i]).payload))
        .to_vec();
    assert_eq!(repairs, lost);
    b.link.rx.append(&mut a.link.tx);
    b.send(&mut a, 11);
    a.poll(12);
    assert_eq!(a.socket().send_queue(), 0);
    assert_eq!(b.socket().peek(bytes.len()).unwrap(), bytes);
    assert_eq!(a.iface.transport_counters().retrans_segs, 2);
}

#[test]
fn newest_sack_first_and_duplicates_are_reported_once() {
    let (mut a, mut b) = connected(true, 65536);
    let m = a.socket().send_mss();
    a.socket().send_slice(&vec![23; m * 6]).unwrap();
    a.poll(8);
    let burst = std::mem::take(&mut a.link.tx);
    let block = |i: usize| {
        let seq = segment(&burst[i]).seq;
        (seq, seq.wrapping_add(m as u32))
    };
    for i in [5, 2, 2] {
        b.link.rx.push_back(burst[i].clone());
    }
    b.poll(9);
    let opt = |i: usize| segment(&b.link.tx[i]).options.sack;
    assert_eq!(opt(0)[0], block(5));
    assert_eq!(opt(1)[..2], [block(2), block(5)]);
    assert_eq!(opt(2)[..3], [block(2), block(2), block(5)]);
    b.link.tx.clear();
    for i in [0, 1, 3, 4, 0, 5] {
        b.link.rx.push_back(burst[i].clone());
    }
    b.poll(10);
    let latest = segment(b.link.tx.back().unwrap());
    assert_eq!(latest.options.sack, [block(5), (0, 0), (0, 0), (0, 0)]);
    assert_eq!(b.socket().recv_queue(), m * 6);
}

#[test]
fn stale_notifications_do_not_match_a_recycled_slot() {
    let (mut a, _) = pair(false, 1024);
    let first = a.h;
    let peer = a.socket().remote_endpoint().unwrap();
    let own = a.socket().local_endpoint().unwrap();
    assert_eq!(a.set.tcp_flow(Instant::ZERO, own, peer, 0), Some(first));
    a.set.remove(first);
    let replacement = a.set.add(Socket::new(1024, 1024));
    assert_ne!(first, replacement);
    assert!(!a.set.contains(first));
    assert!(a.set.contains(replacement));
    assert_eq!(a.set.len(), 1);
    assert_eq!(a.set.tcp_flow(Instant::ZERO, own, peer, 0), None);
    assert_eq!(a.deadline(0), None);
}

#[test]
fn user_timeout_tracks_probes_and_a_blocked_window_but_not_idle_time() {
    let (mut a, mut b) = connected(false, 4096);
    let user = Some(Duration::from_millis(80));
    a.socket().set_user_timeout(user);
    assert_eq!(a.deadline(10), None);
    a.socket().set_keep_alive(Some(Duration::from_millis(100)));
    let first = a.deadline(10).unwrap();
    a.send(&mut b, first);
    b.send(&mut a, first + 1);
    a.poll(first + 2);
    let second = a.deadline(first + 2).unwrap();
    assert_eq!(second, first + 102);
    a.poll(second);
    assert_eq!(a.deadline(second), Some(second + 80));
    a.socket().set_keep_alive(None);
    assert_eq!(a.deadline(second), None);
    a.poll(second + 500);
    assert_eq!(a.socket().state(), State::Established);

    let (mut a, mut b) = connected(false, 1024);
    a.socket().set_user_timeout(user);
    a.socket().send_slice(&[5; 1025]).unwrap();
    a.send(&mut b, 10);
    b.send(&mut a, 11);
    a.poll(12);
    assert_eq!(a.socket().send_queue(), 1);
    assert_eq!(a.deadline(12), Some(92));
    a.poll(91);
    assert_eq!(a.socket().state(), State::Established);
    a.poll(92);
    assert_eq!(a.socket().failure(), Some(Failure::TimedOut));
}

#[test]
fn lost_window_update_recovers_from_a_persist_probe() {
    let (mut a, mut b) = connected(true, 1024);
    a.socket().send_slice(&[1; 1025]).unwrap();
    a.send(&mut b, 10);
    b.send(&mut a, 11);
    a.poll(12);
    let deadline = a.deadline(12).unwrap();
    b.socket().discard_received(1024).unwrap();
    b.poll(13);
    assert_eq!(b.link.tx.len(), 1);
    b.link.tx.clear();
    a.send(&mut b, deadline);
    assert_eq!(b.link.rx.len(), 1);
    b.send(&mut a, deadline + 1);
    a.send(&mut b, deadline + 2);
    b.send(&mut a, deadline + 3);
    b.send(&mut a, deadline + 13);
    a.poll(deadline + 14);
    assert_eq!(b.socket().peek(1).unwrap(), b"\x01");
    assert_eq!(a.socket().send_queue(), 0);
    assert_eq!(a.deadline(deadline + 14), None);
}

#[test]
fn an_idle_interface_arms_the_active_timeout_when_it_sends_the_syn() {
    let (mut a, mut b) = pair(false, 65536);
    let now = 3_600_000;
    a.send(&mut b, now);
    assert_eq!(a.socket().state(), State::SynSent);
    assert_eq!(a.deadline(now), Some(now + 1000));
    assert_eq!(segment(&b.link.rx[0]).flags, SYN);
    b.send(&mut a, now + 1);
    a.send(&mut b, now + 2);
    b.poll(now + 3);
    assert!(b.socket().accept_ready());
    assert_eq!(a.deadline(now + 3), None);
}

#[test]
fn new_syn_can_reopen_time_wait_only_after_a_listener_admits_it() {
    for v6 in [false, true] {
        let (mut original, _) = pair(v6, 8192);
        original.poll(0);
        let stale = original.link.tx.pop_front().unwrap();
        let (mut a, mut b) = connected(v6, 8192);
        let remote = b.socket().local_endpoint().unwrap();
        let local = a.socket().local_endpoint().unwrap();

        b.socket().close();
        b.send(&mut a, 10);
        let old_fin = segment(&a.link.rx[0]).seq;
        a.send(&mut b, 11);
        b.poll(12);
        a.socket().close();
        a.send(&mut b, 13);
        b.send(&mut a, 14);
        a.poll(15);
        assert_eq!(a.socket().state(), State::Closed);
        assert_eq!(b.socket().state(), State::TimeWait);

        let mut client = Socket::new(8192, 8192);
        client.connect(a.iface.context(), remote, local).unwrap();
        a.h = a.set.add(client);
        a.send(&mut b, 16);
        let fresh = b.link.rx[0].clone();
        b.poll(17);
        // No listener yet, so the old tuple must keep its timer.
        assert_eq!(b.socket().state(), State::TimeWait);
        assert_eq!(b.deadline(17), Some(60014));
        b.link.tx.clear();

        let mut listener = Socket::new(8192, 8192);
        listener.listen_queued(remote, 1).unwrap();
        let slot = b.set.add(listener);
        b.link.rx.push_back(stale);
        b.poll(18);
        assert_eq!(b.socket().state(), State::TimeWait);
        assert_eq!(b.set.get::<Socket>(slot).state(), State::Listen);

        #[derive(Debug)]
        struct Reject;
        impl trames_tcpip_core::socket::ReceiveFilter for Reject {
            fn keep(&self, _: &[u8]) -> usize {
                0
            }
        }
        b.set
            .get_mut::<Socket>(slot)
            .set_receive_filter(Some(std::sync::Arc::new(Reject)));
        b.link.rx.push_back(fresh.clone());
        b.poll(19);
        assert_eq!(b.socket().state(), State::TimeWait);
        assert_eq!(b.deadline(19), Some(60014));
        assert_eq!(b.set.get::<Socket>(slot).state(), State::Listen);
        b.set.get_mut::<Socket>(slot).set_receive_filter(None);
        b.link.rx.push_back(fresh);
        b.send(&mut a, 19);
        assert_eq!(b.socket().state(), State::Closed);
        assert_eq!(b.set.get::<Socket>(slot).state(), State::SynReceived);
        let reply = segment(&a.link.rx[0]);
        assert_eq!(reply.flags, SYN | ACK);
        assert!((reply.seq.wrapping_sub(old_fin) as i32) > 0);
        a.send(&mut b, 20);
        b.poll(21);
        assert_eq!(a.socket().state(), State::Established);
        assert!(b.set.get::<Socket>(slot).accept_ready());
        assert_eq!(b.deadline(21), None);
    }
}

#[test]
fn forwarder_may_defer_and_then_admit_a_reopened_tuple() {
    use trames_tcpip_core::iface::{Decision, Flow, Forwarder};
    #[derive(Default)]
    struct Admission {
        ready: bool,
        opened: Option<SocketHandle>,
    }
    impl Forwarder for Admission {
        fn tcp(&mut self, _: Flow, _: Tcp<'_>) -> Decision<Socket> {
            if self.ready {
                Decision::accept(Socket::new(8192, 8192))
            } else {
                Decision::Drop
            }
        }
        fn opened(&mut self, _: Flow, _: u8, h: SocketHandle) {
            assert!(self.opened.replace(h).is_none());
        }
    }
    let (mut a, mut b) = connected(true, 8192);
    let local = a.socket().local_endpoint().unwrap();
    let peer = b.socket().local_endpoint().unwrap();
    b.socket().close();
    b.send(&mut a, 10);
    a.send(&mut b, 11);
    b.poll(12);
    a.socket().close();
    a.send(&mut b, 13);
    b.send(&mut a, 14);
    a.poll(15);
    let mut app = Admission::default();
    let mut fresh = Socket::new(8192, 8192);
    fresh.connect(a.iface.context(), peer, local).unwrap();
    a.h = a.set.add(fresh);
    a.send(&mut b, 16);
    let syn = b.link.rx[0].clone();
    b.iface
        .poll_with_forwarder(Instant::from_millis(17), &mut b.link, &mut b.set, &mut app);
    assert!(app.opened.is_none());
    assert!(b.link.tx.is_empty());
    assert_eq!(b.socket().state(), State::TimeWait);
    app.ready = true;
    b.link.rx.push_back(syn);
    b.iface
        .poll_with_forwarder(Instant::from_millis(18), &mut b.link, &mut b.set, &mut app);
    assert_eq!(b.socket().state(), State::Closed);
    let h = app.opened.unwrap();
    assert_ne!(b.h, h);
    b.send(&mut a, 19);
    a.send(&mut b, 20);
    b.poll(21);
    assert_eq!(b.set.get::<Socket>(h).state(), State::Established);
    assert_eq!(a.socket().state(), State::Established);
}
