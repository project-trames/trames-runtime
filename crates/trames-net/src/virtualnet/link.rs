// SPDX-License-Identifier: GPL-3.0-or-later
//! L2 uplinks run on the existing fabric transaction and executor wait set.
use super::*;
use crate::ethernet::Frame;

#[derive(Clone)]
pub enum LinkWait {
    Local(Arc<LinkSignal>),
    #[cfg(not(target_os = "none"))]
    Wire(Arc<WireWait>),
}
impl LinkWait {
    pub fn wake(&self) {
        match self {
            Self::Local(s) => s.wake(),
            #[cfg(not(target_os = "none"))]
            Self::Wire(w) => w.wake(),
        }
    }
}

/// An owned uplink. Frames retain their existing shared storage. `None` floods
/// to peers; a learned peer targets that endpoint. Methods never block or spawn
/// workers. `has_pending` means runnable work, not a blocked transmit queue.
pub trait ExternalLink: Send {
    fn local_id(&self) -> u8;
    /// A physical Ethernet segment owns the router and neighbor replies.
    /// Peer-only fabric links retain the built-in virtual gateway.
    fn owns_gateway(&self) -> bool {
        false
    }
    /// True only for an explicitly negotiated, private terminating gateway.
    /// A wire, TAP, or an ordinary Ethernet device never accepts aggregates.
    fn private_tcp_gso(&self) -> bool {
        false
    }
    /// Separate entry so a raw oversized frame cannot opt into GSO.
    fn send_tcp_batch(&mut self, _frame: Frame) -> usize {
        1
    }
    /// A negotiated device can copy a generated header and the TCP
    /// aggregate into its own slot without first joining the two.
    fn send_tcp_parts(
        &mut self,
        source: [u8; 6],
        destination: [u8; 6],
        protocol: u16,
        ip: &[u8],
    ) -> usize {
        self.send_tcp_batch(Frame::build(source, destination, protocol, ip))
    }
    fn send(&mut self, peer: Option<u8>, frame: Frame) -> usize;
    fn receive(&mut self, limit: usize, out: &mut Vec<(u8, Frame)>);
    fn flush(&mut self) -> usize;
    fn has_pending(&self) -> bool;
    fn waiter(&self) -> LinkWait;
    fn close(&mut self);
}
pub(super) struct External {
    pub link: Uplink,
    pub nat: bool,
    // Remainder of one private receive turn, ahead of any new input.
    pub deferred: VecDeque<(u8, Frame, u16)>,
}
pub(super) enum Uplink {
    Device(Box<dyn ExternalLink>),
    Nic(Box<crate::virtio::Nic>),
    #[cfg(not(target_os = "none"))]
    Wire(Box<wire::Wire>),
}
impl core::ops::Deref for External {
    type Target = dyn ExternalLink;
    fn deref(&self) -> &Self::Target {
        match &self.link {
            Uplink::Device(link) => &**link,
            Uplink::Nic(link) => &**link,
            #[cfg(not(target_os = "none"))]
            Uplink::Wire(link) => &**link,
        }
    }
}
impl core::ops::DerefMut for External {
    fn deref_mut(&mut self) -> &mut Self::Target {
        match &mut self.link {
            Uplink::Device(link) => &mut **link,
            Uplink::Nic(link) => &mut **link,
            #[cfg(not(target_os = "none"))]
            Uplink::Wire(link) => &mut **link,
        }
    }
}
impl Drop for External {
    fn drop(&mut self) {
        self.close();
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[derive(Default)]
    struct State {
        incoming: Vec<(u8, Frame)>,
        sent: Vec<(Option<u8>, Frame)>,
        closed: bool,
        private: bool,
    }
    struct MemoryLink {
        id: u8,
        state: Arc<parking_lot::Mutex<State>>,
        wait: Arc<LinkSignal>,
    }
    impl ExternalLink for MemoryLink {
        fn local_id(&self) -> u8 {
            self.id
        }
        fn owns_gateway(&self) -> bool {
            self.state.lock().private
        }
        fn private_tcp_gso(&self) -> bool {
            self.state.lock().private
        }
        fn send_tcp_batch(&mut self, frame: Frame) -> usize {
            assert!(self.private_tcp_gso());
            self.send(None, frame)
        }
        fn send(&mut self, peer: Option<u8>, frame: Frame) -> usize {
            self.state.lock().sent.push((peer, frame));
            0
        }
        fn receive(&mut self, limit: usize, out: &mut Vec<(u8, Frame)>) {
            let mut state = self.state.lock();
            let count = limit.saturating_sub(out.len()).min(state.incoming.len());
            out.extend(state.incoming.drain(..count));
        }
        fn flush(&mut self) -> usize {
            0
        }
        fn has_pending(&self) -> bool {
            !self.state.lock().incoming.is_empty()
        }
        fn waiter(&self) -> LinkWait {
            LinkWait::Local(self.wait.clone())
        }
        fn close(&mut self) {
            self.state.lock().closed = true;
        }
    }
    #[test]
    fn memory_uplink_preserves_raw_l2_broadcast_learning_and_teardown_without_paths() {
        let state = Arc::new(parking_lot::Mutex::new(State::default()));
        let wait = Arc::<LinkSignal>::default();
        let fabric = Fabric::new().unwrap();
        let n = crate::Network::virtual_network(&fabric, 2, NetworkMode::Outbound).unwrap();
        use trames_shared::{HostProtocols, IoSignal, IoWake};
        #[derive(Default)]
        struct Task(HostProtocols);
        impl IoWake for Task {
            fn wake_io(&self, signal: &Arc<IoSignal>) {
                assert!(self.0.wake(signal));
            }
        }
        let task = Arc::<Task>::default();
        let target: Arc<dyn IoWake> = task.clone();
        task.0.register(n.protocol(), Arc::downgrade(&target));
        let progress = || {
            task.0
                .progress(&|| panic!("resident uplink opened a native descriptor"))
                .unwrap()
        };
        progress();
        assert!(!task.0.due());
        fabric
            .attach_link(
                Box::new(MemoryLink {
                    id: 2,
                    state: state.clone(),
                    wait: wait.clone(),
                }),
                false,
            )
            .unwrap();
        assert!(task.0.due());
        progress();
        assert!(task.0.due());
        progress();
        assert!(!task.0.due());
        assert!(task.0.external());
        let rejected = Arc::new(parking_lot::Mutex::new(State::default()));
        assert_eq!(
            fabric.attach_link(
                Box::new(MemoryLink {
                    id: 2,
                    state: rejected.clone(),
                    wait: wait.clone()
                }),
                false
            ),
            Err(NetError(16))
        );
        assert!(rejected.lock().closed);

        let raw = n.socket(17, 3, 3u16.to_be() as u32).unwrap();
        raw.bind_bytes(&crate::packet_socket::address(2, 3, 0, [0; 6]))
            .unwrap();
        let ours = [2, 0x54, 0x72, 0x61, 0, 2];
        let peer = [2, 9, 8, 7, 6, 5];
        let send = |dest, payload: &[u8]| {
            let frame = Frame::build(ours, dest, 0x88b5, payload);
            assert_eq!(
                raw.send_bytes(
                    &frame.0,
                    0,
                    Some(&crate::packet_socket::address(2, 0x88b5, 0, dest))
                ),
                Ok(frame.0.len())
            );
        };
        send(peer, b"unknown");
        assert_eq!(state.lock().sent.last().unwrap().0, None);
        progress();
        assert!(!task.0.due());
        state
            .lock()
            .incoming
            .push((3, Frame::build(peer, ours, 0x88b5, b"learn")));
        wait.wake();
        assert!(task.0.due());
        progress();
        assert!(state.lock().incoming.is_empty());
        assert!(wait.mirror.get().is_none());
        let mut received = false;
        while let Ok(packet) = raw.recv(2048, 0) {
            received |= &packet.data[14..] == b"learn";
        }
        assert!(received);
        send(peer, b"known");
        assert_eq!(state.lock().sent.last().unwrap().0, Some(3));
        send([255; 6], b"broadcast");
        assert_eq!(state.lock().sent.last().unwrap().0, None);
        drop(raw);
        drop(n);
        drop(fabric);
        assert!(state.lock().closed);
    }

    #[test]
    fn a_control_prefix_defers_large_aggregates_until_the_next_turn() {
        let state = Arc::new(parking_lot::Mutex::new(State {
            private: true,
            ..Default::default()
        }));
        let fabric = Fabric::new().unwrap();
        let _net = crate::Network::virtual_network(&fabric, 2, NetworkMode::Full).unwrap();
        fabric
            .attach_link(
                Box::new(MemoryLink {
                    id: 2,
                    state: state.clone(),
                    wait: Arc::default(),
                }),
                false,
            )
            .unwrap();
        let src = "192.0.2.2:80".parse().unwrap();
        let dst = "10.0.0.2:9090".parse().unwrap();
        let frame = |value, n| {
            Frame::build(
                gso::ROUTER,
                queue_link::mac(2),
                0x0800,
                &crate::conntrack::message(src, dst, 6, 0x18, &vec![value; n]),
            )
        };
        state.lock().incoming = vec![
            (1, frame(1, 16)),
            (1, frame(2, 64000)),
            (1, frame(3, 64000)),
            (1, frame(4, 64000)),
        ];
        let mut inner = fabric.0.borrow_mut();
        for (i, expected) in [1, 44, 44, 44].into_iter().enumerate() {
            let now = inner.now();
            inner.receive_external(now);
            inner.pump_ethernet();
            assert_eq!(inner.transit.len(), expected);
            assert!(inner.transit.drain(..).all(|p| p.bytes[40] == i as u8 + 1));
            assert_eq!(inner.external.as_ref().unwrap().deferred.len(), 3 - i);
            if i < 3 {
                assert_eq!(Fabric::protocol_delay(&mut inner), Some(Duration::ZERO));
            }
        }
    }
    #[test]
    fn private_gateway_transfers_batches_but_resegments_before_a_new_tap() {
        use std::net::TcpListener;
        use trames_shared::io::{ErrorKind, Read, Write};
        let state = Arc::new(parking_lot::Mutex::new(State {
            private: true,
            ..Default::default()
        }));
        let f = Fabric::new().unwrap();
        let id = 37;
        let net = crate::Network::virtual_network(&f, id, NetworkMode::Full).unwrap();
        f.attach_link(
            Box::new(MemoryLink {
                id,
                state: state.clone(),
                wait: Arc::default(),
            }),
            false,
        )
        .unwrap();
        let mut gateway = EthernetGateway::new(id, NetworkMode::Full).unwrap();
        gateway.host_services().unwrap();
        gateway.enable_private_tcp_gso();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let target = SocketAddr::new(HOST_V4, listener.local_addr().unwrap().port());
        let client = net.socket(2, 1, 0).unwrap();
        assert_eq!(client.connect(target), Err(NetError(115)));
        let deadline = Instant::now() + Duration::from_secs(8);
        let mut exchange = || {
            assert!(Instant::now() < deadline, "guest gateway did not progress");
            f.tick();
            let mut l = state.lock();
            let mut sent_larges = 0;
            let mut answers = vec![];
            for (_, frame) in l.sent.drain(..) {
                if frame.0.len() > 1514 {
                    let h = frame.tcp_gso_header().unwrap();
                    // 14 Ethernet + 20 IPv4 + 32 TCP including timestamps.
                    assert_eq!(&h[..2], &[0, 1]);
                    assert_eq!(u16::from_le_bytes([h[2], h[3]]), 66);
                    assert_eq!(u16::from_le_bytes([h[4], h[5]]), 1448);
                    let tcp =
                        trames_tcpip_core::wire::transport::Tcp::parse(&frame.payload()[20..])
                            .unwrap();
                    assert!(tcp.options.timestamp.is_some());
                    sent_larges += 1;
                    assert!(gateway.ingress_tcp_batch(&frame, &h));
                    continue;
                }
                if let Some(reply) = gateway.ingress(&frame) {
                    answers.push(reply);
                }
            }
            gateway.poll_slices(|eth, body, header| {
                let bytes = [eth.as_slice(), body].concat();
                let frame = Frame::new(&bytes).unwrap();
                assert_eq!(header, frame.tcp_gso_header());
                answers.push(frame);
            });
            let replies = answers.iter().filter(|a| a.0.len() > 1514).count();
            l.incoming
                .extend(answers.into_iter().map(|frame| (1, frame)));
            (sent_larges, replies)
        };
        while !client.connect_complete().unwrap() {
            exchange();
        }
        let (mut host, _) = listener.accept().unwrap();
        let data: Vec<_> = (0..8192).map(|i| (i % 251) as u8).collect();
        // A slow handshake can enable automatic pacing for a bulk write.
        // Verify delivery with the normal pacing policy, then prove GSO
        // on a multi-segment write below the four-MSS threshold.
        host.set_nonblocking(true).unwrap();
        for (payload, require_batch) in [(&data[..], false), (&data[..4096], true)] {
            assert_eq!(client.send(payload, 0, None), Ok(payload.len()));
            let mut sent = 0;
            let mut read = vec![0; payload.len()];
            let mut offset = 0;
            while offset < read.len() {
                sent += exchange().0;
                match host.read(&mut read[offset..]) {
                    Ok(0) => panic!("early EOF from the private gateway"),
                    Ok(n) => offset += n,
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {
                        std::thread::yield_now();
                    }
                    Err(e) => panic!("host read: {e:?}"),
                }
            }
            assert_eq!(read, payload);
            if require_batch {
                assert!(sent > 0, "no Guest TX batch: {:?}", f.offload_stats());
            }
        }
        host.set_nonblocking(false).unwrap();
        for observe in [false, true] {
            host.write_all(&data).unwrap();
            while exchange().1 == 0 {
                std::thread::yield_now();
            }
            // A batch has already left the gateway. Bind the observer before
            // handing the queued descriptor to the receiving stack.
            let mut inflight = core::mem::take(&mut state.lock().incoming);
            let tap = observe.then(|| {
                let s = net.socket(17, 3, 3u16.to_be().into()).unwrap();
                s.bind_bytes(&crate::packet_socket::address(2, 3, 0, [0; 6]))
                    .unwrap();
                s
            });
            state.lock().incoming.append(&mut inflight);
            let mut read = vec![];
            while read.len() < data.len() {
                exchange();
                match client.recv(data.len(), 0) {
                    Ok(p) => read.extend_from_slice(&p.data),
                    Err(NetError(11)) => {}
                    Err(e) => panic!("recv {e:?}"),
                }
            }
            assert_eq!(read, data);
            if let Some(s) = tap {
                let mut captured = 0;
                while let Ok(p) = s.recv(65536, MSG_DONTWAIT) {
                    let frame = Frame::new(&p.data).unwrap();
                    assert!(frame.0.len() <= 1514);
                    if frame.source() != [2, 0x54, 0x72, 0x61, 0, 1] || frame.protocol() != 0x800 {
                        continue;
                    }
                    let ip = frame.payload();
                    assert!(packet::valid_transport(ip));
                    let header = packet::header(ip).unwrap();
                    if header.protocol == 6 {
                        captured +=
                            trames_tcpip_core::wire::transport::Tcp::parse(&ip[header.offset..])
                                .unwrap()
                                .payload
                                .len();
                    }
                }
                assert_eq!(captured, data.len());
            }
        }
    }
}
