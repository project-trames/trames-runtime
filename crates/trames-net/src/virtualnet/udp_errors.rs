// SPDX-License-Identifier: GPL-3.0-or-later
//! All per-address transport handles for a UDP descriptor share one error queue.
use super::*;
use crate::ExtendedError;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
use trames_shared::{
    queue::{Record as Node, Records},
    state::Slot,
};
use trames_tcpip_core::wire::icmp::Report;

#[derive(Debug)]
struct Record {
    sequence: u64,
    peer: SocketAddr,
    error: ExtendedError,
    data: Vec<u8>,
}
impl Record {
    fn charge(len: usize) -> usize {
        core::mem::size_of::<Self>() + len
    }
}

#[derive(Default)]
struct Family {
    enabled: bool,
    records: Records<Record>,
    used: usize,
}
struct Queue {
    families: [Family; 2],
    next: u64,
    budget: usize,
}
impl Queue {
    // Both families share one receive budget and arrival order. A family can
    // be detached without walking, filtering or copying the other queue.
    fn head(&self) -> Option<usize> {
        let [v4, v6] = &self.families;
        match (v4.records.front(), v6.records.front()) {
            (Some(a), Some(b)) => Some(usize::from(
                a.target.sequence.wrapping_sub(b.target.sequence) as i64 > 0,
            )),
            (Some(_), None) => Some(0),
            (None, Some(_)) => Some(1),
            _ => None,
        }
    }
    fn available(&self) -> usize {
        self.budget
            .saturating_sub(self.families[0].used + self.families[1].used)
    }
}
pub(super) struct Errors {
    pending: AtomicU32,
    queued: AtomicBool,
    queue: Slot<Queue>,
}
impl core::fmt::Debug for Errors {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Errors")
            .field("pending", &self.pending)
            .field("queued", &self.queued)
            .finish_non_exhaustive()
    }
}
impl Default for Errors {
    fn default() -> Self {
        Self {
            pending: AtomicU32::new(0),
            queued: AtomicBool::new(false),
            queue: Slot::new(Queue {
                families: Default::default(),
                next: 0,
                budget: BUFFER,
            }),
        }
    }
}
impl Errors {
    pub fn ready(&self) -> bool {
        self.pending.load(Relaxed) != 0 || self.queued.load(Relaxed)
    }
    pub fn take_pending(&self) -> u32 {
        if self.pending.load(Relaxed) == 0 {
            0
        } else {
            self.pending.swap(0, Relaxed)
        }
    }
    pub fn check_pending(&self) -> Result<()> {
        let errno = self.take_pending();
        if errno == 0 {
            Ok(())
        } else {
            Err(NetError(errno))
        }
    }
    pub fn set_budget(&self, bytes: usize) {
        self.queue.with(|q| q.budget = bytes);
    }
    pub fn enabled(&self, v6: bool) -> bool {
        self.queue.with(|q| q.families[usize::from(v6)].enabled)
    }
    pub fn enable(&self, v6: bool, enable: bool) {
        let retired = self.queue.with(|q| {
            let family = &mut q.families[usize::from(v6)];
            family.enabled = enable;
            if enable {
                return None;
            }
            family.used = 0;
            let detached = core::mem::take(&mut family.records);
            self.queued.store(q.head().is_some(), Relaxed);
            Some(detached)
        });
        drop(retired);
    }
    fn report(
        &self,
        peer: SocketAddr,
        error: ExtendedError,
        data: &[u8],
        hard_connected: bool,
    ) -> bool {
        let index = usize::from(peer.is_ipv6());
        let charge = Record::charge(data.len());
        let errno = error.errno;
        // Avoid allocating a quote for a disabled or already full queue.
        let immediate = self.queue.with(|q| {
            if !q.families[index].enabled {
                if hard_connected {
                    self.pending.store(errno, Relaxed);
                }
                return Some(hard_connected);
            }
            (charge > q.available()).then_some(false)
        });
        if let Some(result) = immediate {
            return result;
        }
        let mut prepared = Some(Node::new(Record {
            sequence: 0,
            peer,
            error,
            data: data.to_vec(),
        }));
        self.queue.with(|q| {
            if q.families[index].enabled {
                if charge > q.available() {
                    return false;
                }
                let mut node = prepared.take().unwrap();
                Arc::get_mut(&mut node).unwrap().target.sequence = q.next;
                q.next = q.next.wrapping_add(1);
                let family = &mut q.families[index];
                family.used += charge;
                family.records.push(node);
                self.queued.store(true, Relaxed);
            } else if !hard_connected {
                return false;
            }
            self.pending.store(errno, Relaxed);
            true
        })
    }
    pub fn too_big(&self, peer: SocketAddr, mtu: u32) -> bool {
        self.report(
            peer,
            ExtendedError {
                errno: 90,
                origin: 1,
                kind: 0,
                code: 0,
                info: mtu,
                reporter: None,
            },
            &[],
            false,
        )
    }
    pub fn receive(&self, count: usize, v6_socket: bool) -> Result<Received> {
        let node = self.queue.with(|q| {
            let index = q.head().ok_or(NetError(11))?;
            let family = &mut q.families[index];
            let node = family.records.pop().unwrap();
            family.used -= Record::charge(node.target.data.len());
            let next = q.head();
            self.queued.store(next.is_some(), Relaxed);
            self.pending.store(
                next.map_or(0, |i| {
                    q.families[i].records.front().unwrap().target.error.errno
                }),
                Relaxed,
            );
            Ok(node)
        })?;
        let mut record = Arc::try_unwrap(node)
            .ok()
            .expect("private error record")
            .target;
        let length = record.data.len();
        record.data.truncate(count);
        if v6_socket {
            if let Some(IpAddr::V4(a)) = record.error.reporter {
                record.error.reporter = Some(a.to_ipv6_mapped().into());
            }
        }
        Ok(Received {
            stream_minimum: 0,
            netlink_address: None,
            packet_address: None,
            credentials: None,
            packet_info: None,
            ip: crate::ReceivedIp {
                ipv6: v6_socket,
                error: Some(Box::new(record.error)),
                ..Default::default()
            },
            data: record.data,
            address: Some(record.peer),
            length,
            truncated: count < length,
        })
    }
}
impl udp::ErrorReceiver for Errors {
    fn unreachable(
        &self,
        connected: bool,
        reporter: IpAddr,
        peer: SocketAddr,
        code: u8,
        quote: &[u8],
    ) -> bool {
        let kind = if peer.is_ipv6() { 1 } else { 3 };
        udp::ErrorReceiver::report(
            self,
            connected,
            reporter,
            peer,
            Report {
                kind,
                code,
                info: 0,
            },
            quote,
        )
    }
    fn report(
        &self,
        connected: bool,
        reporter: IpAddr,
        peer: SocketAddr,
        report: Report,
        quote: &[u8],
    ) -> bool {
        let v6 = peer.is_ipv6();
        let Report { kind, code, info } = report;
        if !report.unreachable(v6) {
            let (errno, hard) = match (v6, kind, code) {
                (false, 3, 4) | (true, 2, 0) => (90, true),
                (false, 11, _) | (true, 3, _) => (113, false),
                (false, 12, _) | (true, 4, _) => (71, true),
                _ => return false,
            };
            return self.report(
                peer,
                ExtendedError {
                    errno,
                    origin: if v6 { 3 } else { 2 },
                    kind,
                    code,
                    info,
                    reporter: Some(reporter),
                },
                quote,
                connected && hard,
            );
        }
        let (errno, hard) = match (v6, code) {
            (false, 3) | (true, 4) => (111, true),
            (false, 2) => (92, true),
            (false, 0 | 11) | (true, 0) => (101, false),
            (false, 1 | 12) | (true, 2 | 3) => (113, false),
            (true, 1 | 5 | 6) => (13, true),
            (false, 5) => (95, false),
            (false, 6 | 9) => (101, true),
            (false, 7) => (112, true),
            (false, 8) => (64, true),
            (false, 10 | 13..=15) => (113, true),
            _ => return false,
        };
        self.report(
            peer,
            ExtendedError {
                errno,
                origin: if v6 { 3 } else { 2 },
                kind: if v6 { 1 } else { 3 },
                code,
                info: 0,
                reporter: Some(reporter),
            },
            quote,
            hard && connected,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncated_wire_quotes_keep_data_and_error_queues_independent() {
        let fabric = Fabric::new().unwrap();
        let clients = fabric.environment(2, NetworkMode::Full).unwrap();
        let servers = fabric.environment(3, NetworkMode::Full).unwrap();
        let payload = vec![0xa5; 1400];
        for (family, server_ip, level, option) in [
            (2, IpAddr::from(v4(3)), 0, 11),
            (10, IpAddr::from(v6(3)), 41, 25),
        ] {
            let client = clients.socket(family, 2, 0).unwrap();
            let other = clients.socket(family, 2, 0).unwrap();
            let peer = SocketAddr::new(server_ip, 34561);
            client.set_option(level, option, 1).unwrap();
            client.connect(peer).unwrap();
            client.send(&payload, 0, None).unwrap();
            assert_eq!(client.get_option(1, 4), Ok(111));
            assert_eq!(client.poll(1), Ok(8));
            assert_eq!(other.poll(1), Ok(0));
            let sender = servers.socket(family, 2, 0).unwrap();
            sender.bind(peer).unwrap();
            sender.send(b"reply", 0, client.info().local).unwrap();
            assert_eq!(client.recv(10, 0).unwrap().data, b"reply");
            let record = client.recv(7, crate::MSG_ERRQUEUE).unwrap();
            assert!(record.truncated && record.length < payload.len() && record.length >= 7);
            assert_eq!(record.data, payload[..7]);
            assert_eq!(record.address, Some(peer));
            assert_eq!(record.ip.error.unwrap().reporter, Some(server_ip));
            assert_eq!(client.poll(1), Ok(0));
        }
    }

    #[test]
    fn reused_port_returns_the_error_to_the_same_flow_as_a_reply() {
        let fabric = Fabric::new().unwrap();
        let clients = fabric.environment(2, NetworkMode::Full).unwrap();
        let servers = fabric.environment(3, NetworkMode::Full).unwrap();
        let local: SocketAddr = "10.0.0.2:34501".parse().unwrap();
        let receivers = [
            clients.socket(2, 2, 0).unwrap(),
            clients.socket(2, 2, 0).unwrap(),
        ];
        for socket in &receivers {
            socket.set_option(1, 15, 1).unwrap();
            socket.set_option(0, 11, 1).unwrap();
            socket.bind(local).unwrap();
        }
        let mut chosen = [0; 2];
        for port in 34502..34534 {
            let remote = SocketAddr::new(v4(3).into(), port);
            receivers[0].send(b"probe", 0, Some(remote)).unwrap();
            let responder = servers.socket(2, 2, 0).unwrap();
            responder.bind(remote).unwrap();
            responder.send(b"reply", 0, Some(local)).unwrap();
            let mut owners = 0;
            for (index, socket) in receivers.iter().enumerate() {
                let error = socket.recv(5, crate::MSG_ERRQUEUE);
                let reply = socket.recv(5, MSG_DONTWAIT);
                match (error, reply) {
                    (Ok(error), Ok(reply)) => {
                        assert_eq!(error.data, b"probe");
                        assert_eq!(reply.data, b"reply");
                        owners += 1;
                        chosen[index] += 1;
                    }
                    (Err(NetError(11)), Err(NetError(11))) => {}
                    _ => panic!("flow ownership diverged"),
                }
            }
            assert_eq!(owners, 1);
        }
        assert!(chosen.iter().all(|&n| n > 0));
    }

    #[test]
    fn dual_stack_arrival_order_and_rearming_survive_wrap_and_resize() {
        let errors = Errors::default();
        errors.queue.with(|q| q.next = u64::MAX - 1);
        let v4 = "192.0.2.1:1234".parse().unwrap();
        let v6 = "[::1]:1234".parse().unwrap();
        errors.enable(false, true);
        errors.enable(true, true);
        let send = |peer, errno| {
            errors.report(
                peer,
                ExtendedError {
                    errno,
                    origin: 1,
                    kind: 0,
                    code: 0,
                    info: 0,
                    reporter: None,
                },
                &[errno as u8, 0],
                false,
            )
        };
        for (peer, errno) in [(v6, 111), (v4, 90), (v6, 101), (v4, 113)] {
            assert!(send(peer, errno));
        }
        errors.set_budget(Record::charge(2));
        assert!(!send(v6, 111));
        assert_eq!(errors.take_pending(), 113);
        for (peer, errno, next) in [(v6, 111, 90), (v4, 90, 101), (v6, 101, 113), (v4, 113, 0)] {
            let item = errors.receive(1, true).unwrap();
            assert_eq!(item.address, Some(peer));
            assert_eq!(item.ip.error.unwrap().errno, errno);
            assert_eq!(item.data, [errno as u8]);
            assert!(item.truncated);
            assert_eq!(errors.take_pending(), next);
        }
        assert!(!errors.ready());
        assert!(send(v4, 111));
        assert!(!send(v6, 90));
        errors.enable(false, false);
        assert!(send(v6, 90));
        assert_eq!(errors.receive(2, true).unwrap().address, Some(v6));
        assert!(!errors.ready());
    }
    #[test]
    fn queue_budget_includes_empty_records_and_disabling_one_family_preserves_the_other() {
        let errors = Errors::default();
        let v4 = "192.0.2.4:17".parse().unwrap();
        let v6 = "[::1]:17".parse().unwrap();
        errors.set_budget(2 * Record::charge(0));
        errors.enable(false, true);
        errors.enable(true, true);
        let report = |peer| {
            errors.report(
                peer,
                ExtendedError {
                    errno: 111,
                    origin: 1,
                    kind: 0,
                    code: 0,
                    info: 0,
                    reporter: None,
                },
                &[],
                false,
            )
        };
        assert!(report(v4) && report(v6));
        assert!(!report(v6));
        errors.enable(false, false);
        assert!(report(v6));
        assert_eq!(errors.receive(0, true).unwrap().address, Some(v6));
        assert_eq!(errors.take_pending(), 111);
        assert!(errors.ready());
        assert_eq!(errors.receive(0, true).unwrap().address, Some(v6));
        assert!(!errors.ready());
    }
}
