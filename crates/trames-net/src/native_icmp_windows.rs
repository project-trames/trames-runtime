// SPDX-License-Identifier: GPL-3.0-or-later
//! External Echo gateway over the native Windows ICMP API. Guest ICMP sockets
//! retain the existing Linux packet stack, identifiers, options and checksums.
use super::icmp_common::checksum;
pub(super) use super::icmp_common::Echo;
use super::*;
use alloc::collections::VecDeque;
use core::{sync::atomic::AtomicU64, sync::atomic::Ordering::Relaxed};
use trames_platform::{
    icmp::{Icmp, Options},
    NotifyReceiver, NotifySender,
};
const REQUESTS: usize = 32;
struct Packet {
    reply: trames_platform::icmp::Reply,
    identity: [u8; 4],
}
#[derive(Default)]
struct Queue {
    pending: usize,
    replies: VecDeque<Packet>,
    read_closed: bool,
    write_closed: bool,
}
#[derive(Clone, Copy)]
struct Config {
    local: SocketAddr,
    peer: Option<SocketAddr>,
    hop: u8,
    class: u8,
}
struct Inner {
    native: Icmp,
    config: Mutex<Config>,
    queue: Mutex<Queue>,
    ready: NotifyReceiver,
    notify: NotifySender,
    epochs: [AtomicU64; 2],
}
pub(super) struct Transport(Arc<Inner>);
impl Transport {
    pub(super) fn new(family: u32) -> Result<Self> {
        let (ready, notify) = trames_platform::notification().map_err(from_io)?;
        let ip = if family == 2 {
            IpAddr::V4(Ipv4Addr::UNSPECIFIED)
        } else {
            IpAddr::V6(Ipv6Addr::UNSPECIFIED)
        };
        Ok(Self(Arc::new(Inner {
            native: Icmp::new(family == 10).map_err(from_io)?,
            config: Mutex::new(Config {
                local: SocketAddr::new(ip, 0),
                peer: None,
                hop: 64,
                class: 0,
            }),
            queue: Mutex::default(),
            ready,
            notify,
            epochs: [AtomicU64::new(0), AtomicU64::new(0)],
        })))
    }
    pub(super) fn bind(&self, address: SocketAddr) -> Result<()> {
        if address.port() != 0 {
            return Err(NetError(95));
        }
        // Validate native source ownership now; the ICMP API applies the same
        // explicit address on every actual send. No UDP transport is retained.
        if !address.ip().is_unspecified() {
            let _ = UdpSocket::bind(SocketAddr::new(address.ip(), 0)).map_err(from_io)?;
        }
        self.0.config.lock().unwrap().local = address;
        Ok(())
    }
    pub(super) fn local_addr(&self) -> SocketAddr {
        self.0.config.lock().unwrap().local
    }
    pub(super) fn peer_addr(&self) -> Result<SocketAddr> {
        self.0.config.lock().unwrap().peer.ok_or(NetError(107))
    }
    pub(super) fn connect(&self, address: SocketAddr) {
        self.0.config.lock().unwrap().peer = Some(address);
    }
    pub(super) fn epoch(&self) -> [u64; 2] {
        self.0.epochs.each_ref().map(|epoch| epoch.load(Relaxed))
    }
    pub(super) fn next_len(&self) -> usize {
        self.0
            .queue
            .lock()
            .unwrap()
            .replies
            .front()
            .map_or(0, |packet| packet.reply.data.len() + 8)
    }
    pub(super) fn poll(&self, events: u16) -> u16 {
        let queue = self.0.queue.lock().unwrap();
        let _ = self.0.ready.clear();
        let mut ready = 0;
        if !queue.replies.is_empty() || queue.read_closed {
            ready |= 1;
        }
        if queue.pending + queue.replies.len() < REQUESTS && !queue.write_closed {
            ready |= 4;
        }
        if queue.read_closed && queue.write_closed {
            ready |= 16;
        }
        ready & (events | 8 | 16 | 32)
    }
    pub(super) fn shutdown(&self, how: u32) -> Result<()> {
        if how > 2 {
            return Err(NetError(22));
        }
        let mut queue = self.0.queue.lock().unwrap();
        if how != 1 {
            queue.read_closed = true;
            queue.replies.clear();
        }
        if how != 0 {
            queue.write_closed = true;
        }
        self.0.epochs.iter().for_each(|epoch| {
            epoch.fetch_add(1, Relaxed);
        });
        let _ = self.0.notify.notify();
        Ok(())
    }
    pub(super) fn send(
        &self,
        data: &[u8],
        peer: SocketAddr,
        endpoint: Arc<Endpoint>,
    ) -> Result<usize> {
        if !(8..=1400).contains(&data.len()) {
            return Err(NetError(90));
        }
        if data[0] != if peer.is_ipv4() { 8 } else { 128 } || data[1] != 0 {
            return Err(NetError(95));
        }
        let config = *self.0.config.lock().unwrap();
        {
            let mut queue = self.0.queue.lock().unwrap();
            if queue.write_closed {
                return Err(NetError(32));
            }
            if queue.pending + queue.replies.len() >= REQUESTS {
                return Err(NetError(11));
            }
            queue.pending += 1;
        }
        let inner = self.0.clone();
        let identity = data[4..8].try_into().unwrap();
        let result = self.0.native.send(
            config.local.ip(),
            peer.ip(),
            &data[8..],
            Options {
                hop: config.hop,
                traffic_class: config.class,
                dont_fragment: false,
            },
            Duration::from_secs(5),
            Box::new(move |result| {
                // Retain the accepted original endpoint and its quota until actual
                // native completion, including close/reuse on another worker.
                let mut queue = inner.queue.lock().unwrap();
                queue.pending -= 1;
                if !queue.read_closed {
                    if let Ok(reply) = result {
                        if reply.status == 0 {
                            queue.replies.push_back(Packet { reply, identity });
                            inner.epochs[0].fetch_add(1, Relaxed);
                        }
                    }
                }
                inner.epochs[1].fetch_add(1, Relaxed);
                let _ = inner.notify.notify();
                drop(queue);
                drop(inner);
                drop(endpoint);
            }),
        );
        if let Err(error) = result {
            let mut queue = self.0.queue.lock().unwrap();
            queue.pending -= 1;
            self.0.epochs[1].fetch_add(1, Relaxed);
            let _ = self.0.notify.notify();
            return Err(from_io(error));
        }
        Ok(data.len())
    }
    pub(super) fn set_option(&self, level: u32, name: u32, value: i32) -> Result<()> {
        let mut config = self.0.config.lock().unwrap();
        match (level, name) {
            (0, 2) if config.local.is_ipv4() => {
                if !(1..=255).contains(&value) {
                    return Err(NetError(22));
                }
                config.hop = value as u8;
            }
            (41, 16) if config.local.is_ipv6() => {
                if !(1..=255).contains(&value) {
                    return Err(NetError(22));
                }
                config.hop = value as u8;
            }
            (0, 1) if config.local.is_ipv4() => config.class = value as u8,
            (41, 67) if config.local.is_ipv6() => {
                if !(-1..=255).contains(&value) {
                    return Err(NetError(22));
                }
                config.class = value.max(0) as u8;
            }
            _ => return Err(NetError(92)),
        }
        Ok(())
    }
    pub(super) fn get_option(&self, level: u32, name: u32) -> Result<i32> {
        let config = self.0.config.lock().unwrap();
        match (level, name) {
            (0, 2) if config.local.is_ipv4() => Ok(config.hop.into()),
            (41, 16) if config.local.is_ipv6() => Ok(config.hop.into()),
            (0, 1) if config.local.is_ipv4() => Ok(config.class.into()),
            (41, 67) if config.local.is_ipv6() => Ok(config.class.into()),
            (41, 26) if config.local.is_ipv6() => Ok(1),
            _ => Err(NetError(92)),
        }
    }
}
impl AsFd for Transport {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.ready.as_fd()
    }
}
impl Socket {
    pub(super) fn recv_echo(&self, count: usize, flags: u32) -> Result<Received> {
        let NativeSocket::Echo(transport) = &self.native.socket else {
            return Err(NetError(95));
        };
        let mut queue = transport.0.queue.lock().unwrap();
        let _ = transport.0.ready.clear();
        let packet = queue.replies.front().ok_or(NetError(11))?;
        let source = packet.reply.source;
        let hop = packet.reply.hop;
        let mut data = vec![0u8; 8];
        data[0] = if self.family == 2 { 0 } else { 129 };
        data[4..8].copy_from_slice(&packet.identity);
        data.extend_from_slice(&packet.reply.data);
        if self.family == 10 {
            let mut pseudo = Vec::with_capacity(40 + data.len());
            let (IpAddr::V6(source), IpAddr::V6(destination)) =
                (packet.reply.source, packet.reply.destination)
            else {
                return Err(NetError(5));
            };
            pseudo.extend_from_slice(&source.octets());
            pseudo.extend_from_slice(&destination.octets());
            pseudo.extend_from_slice(&(data.len() as u32).to_be_bytes());
            pseudo.extend_from_slice(&[0, 0, 0, 58]);
            pseudo.extend_from_slice(&data);
            data[2..4].copy_from_slice(&checksum(&pseudo).to_be_bytes());
        } else {
            let check = checksum(&data);
            data[2..4].copy_from_slice(&check.to_be_bytes());
            if self.kind == 4 {
                let (IpAddr::V4(source), IpAddr::V4(destination)) =
                    (packet.reply.source, packet.reply.destination)
                else {
                    return Err(NetError(5));
                };
                let mut ip = vec![0u8; 20];
                ip[0] = 0x45;
                ip[8] = hop.ok_or(NetError(5))?;
                ip[9] = 1;
                ip[2..4].copy_from_slice(&((20 + data.len()) as u16).to_be_bytes());
                ip[12..16].copy_from_slice(&source.octets());
                ip[16..20].copy_from_slice(&destination.octets());
                let check = checksum(&ip);
                ip[10..12].copy_from_slice(&check.to_be_bytes());
                ip.extend(data);
                data = ip;
            }
        }
        let filtered = self.family == 10
            && self.kind == 4
            && self.echo.borrow().filter[129 / 32] & (1 << (129 % 32)) != 0;
        if flags & MSG_PEEK == 0 || filtered {
            queue.replies.pop_front();
            transport.0.epochs[1].fetch_add(1, Relaxed);
            let _ = transport.0.notify.notify();
        }
        if filtered {
            return Err(NetError(11));
        }
        self.echo.borrow_mut().hop = hop;
        let length = data.len();
        data.truncate(count);
        Ok(Received {
            stream_minimum: 0,
            packet_address: None,
            netlink_address: None,
            credentials: None,
            ip: Default::default(),
            packet_info: None,
            data,
            address: Some(SocketAddr::new(source, 0)),
            length,
            truncated: length > count,
        })
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn external_echo_wakes_the_original_wait_and_preserves_peek_payload_and_raw_headers() {
        for family in [2, 10] {
            let network = Network::new(NetworkMode::Loopback);
            let socket = network
                .socket(family, 3, if family == 2 { 1 } else { 58 })
                .unwrap();
            let peer: SocketAddr = if family == 2 {
                "127.0.0.1:0"
            } else {
                "[::1]:0"
            }
            .parse()
            .unwrap();
            socket.connect(peer).unwrap();
            let source = socket.wait_interests().remove(0).open().unwrap();
            assert_eq!(socket.poll(1).unwrap(), 0);
            let data = [
                if family == 2 { 8 } else { 128 },
                0,
                0,
                0,
                0x12,
                0x34,
                0,
                7,
                b'r',
                b'e',
                b'a',
                b'l',
            ];
            assert_eq!(socket.send(&data, 0, None), Ok(data.len()));
            assert_eq!(crate::test_wait::readable(source.as_fd(), 2000), 1);
            assert_eq!(socket.poll(1).unwrap(), 1);
            let received = socket.recv(128, MSG_PEEK).unwrap();
            let offset = if family == 2 { 20 } else { 0 };
            assert_eq!(received.data[offset], if family == 2 { 0 } else { 129 });
            assert_eq!(&received.data[offset + 4..offset + 8], &data[4..8]);
            assert_eq!(&received.data[offset + 8..], &data[8..]);
            assert_eq!(socket.recv(128, MSG_PEEK).unwrap().data, received.data);
            if family == 2 {
                assert_eq!(checksum(&received.data[..20]), 0);
                assert_eq!(checksum(&received.data[20..]), 0);
                assert!(received.data[8] > 0);
            } else {
                assert!(smoltcp::wire::Icmpv6Packet::new_unchecked(&received.data)
                    .verify_checksum(&Ipv6Addr::LOCALHOST, &Ipv6Addr::LOCALHOST));
            }
            let short = socket.recv(3, MSG_TRUNC).unwrap();
            assert_eq!(short.length, received.data.len());
            assert_eq!(short.data.len(), 3);
            assert!(short.truncated);
            assert_eq!(socket.poll(1).unwrap(), 0);
            assert!(matches!(socket.recv(128, 0), Err(NetError(11))));
        }
    }
}
