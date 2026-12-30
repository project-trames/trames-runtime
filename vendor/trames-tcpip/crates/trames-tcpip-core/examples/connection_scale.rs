//! Establish a large dual-stack population, then move bytes on a sparse
//! subset. No host sockets or external traffic. Timings use a
//! wall clock, TCP uses the same synthetic clock at both endpoints.
//!
//! `connection_scale PAIRS ROUNDS forward|listen` keeps 64 senders active.
//! `connection_scale soak SHORT_PAIRS SECONDS PAUSE_MS` exchanges tagged
//! data on every connection, then closes the short flows and reuses their slots.
use std::{
    collections::VecDeque,
    net::{IpAddr, SocketAddr},
    time::Instant as Wall,
};
use trames_tcpip_core::{
    device::{Device, PacketMeta},
    iface::{
        Config, Decision, Flow, Forwarder, Interface, IpCidr, SocketHandle, SocketSet,
        SocketStorage,
    },
    socket::tcp::{Socket, State},
    time::Instant,
    wire::transport::Tcp,
};

const BATCH: usize = 128;
const MAX_PAIRS: usize = 100_000;
const BUFFER: usize = 4096;
const ACTIVE: usize = 64;
type Frame = (Vec<u8>, PacketMeta);

fn socket() -> Socket {
    let mut tcp = Socket::new(BUFFER, BUFFER);
    tcp.set_ack_delay(None);
    tcp.set_timestamps(true);
    tcp
}

#[derive(Default)]
struct Endpoint {
    input: VecDeque<Frame>,
    output: VecDeque<Frame>,
}
impl Device for Endpoint {
    fn mtu(&self) -> usize {
        1500
    }
    fn receive(&mut self) -> Option<Frame> {
        self.input.pop_front()
    }
    fn transmit(&mut self, p: Vec<u8>, m: PacketMeta) -> Result<(), Vec<u8>> {
        self.output.push_back((p, m));
        Ok(())
    }
}

struct Accept;
impl Forwarder for Accept {
    fn tcp(&mut self, _: Flow, _: Tcp<'_>) -> Decision<Socket> {
        Decision::accept(socket())
    }
    fn opened(&mut self, _: Flow, _: u8, _: SocketHandle) {}
}

struct Side {
    addresses: [IpAddr; 2],
    link: Endpoint,
    iface: Interface,
    set: SocketSet<'static>,
}

impl Side {
    fn new(v4: &str, v6: &str) -> Self {
        let addresses = [v4.parse().unwrap(), v6.parse().unwrap()];
        let mut iface = Interface::new(Config::default(), Instant::ZERO);
        iface.update_ip_addrs(|list| {
            list.push(IpCidr::new(addresses[0], 24));
            list.push(IpCidr::new(addresses[1], 64));
        });
        Self {
            addresses,
            link: Endpoint::default(),
            iface,
            set: SocketSet::new(Vec::new()),
        }
    }
    fn addr(&self, i: usize, server: bool) -> SocketAddr {
        let port = if server { 4100 } else { 1024 + i / 2 };
        SocketAddr::new(self.addresses[i % 2], port.try_into().unwrap())
    }
    fn pass(&mut self, other: &mut Self, now: Instant) {
        loop {
            let p = self
                .iface
                .poll_with_forwarder(now, &mut self.link, &mut self.set, &mut Accept);
            self.iface.drain_tcp_ready().for_each(drop);
            other.link.input.append(&mut self.link.output);
            if !p.budget_exhausted {
                break;
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn rss_kib() -> Option<usize> {
    std::fs::read_to_string("/proc/self/status")
        .ok()?
        .lines()
        .find_map(|s| s.strip_prefix("VmRSS:"))?
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}
#[cfg(not(target_os = "linux"))]
fn rss_kib() -> Option<usize> {
    None
}

type Pair = (SocketHandle, SocketHandle);

fn establish(
    a: &mut Side,
    b: &mut Side,
    handles: &mut Vec<Pair>,
    count: usize,
    queued: bool,
    start: u64,
) -> u64 {
    let offset = handles.len();
    let now = Instant::from_millis;
    if queued {
        for i in offset..offset + count {
            let mut s = socket();
            s.listen_queued(b.addr(i, true), count.div_ceil(2)).unwrap();
            b.set.add(s);
        }
    }
    for first in (0..count).step_by(BATCH) {
        let epoch = start + (first / BATCH) as u64 * 4;
        let last = (first + BATCH).min(count);
        for i in offset + first..offset + last {
            let mut tcp = socket();
            let (local, peer) = (a.addr(i, false), b.addr(i, true));
            tcp.connect(a.iface.context(), peer, local).unwrap();
            a.set.add(tcp);
        }
        a.pass(b, now(epoch));
        b.pass(a, now(epoch + 1));
        a.pass(b, now(epoch + 2));
        b.pass(a, now(epoch + 3));
        while b.iface.pop_filled_listener().is_some() {}
        for i in offset + first..offset + last {
            let (local, peer) = (a.addr(i, false), b.addr(i, true));
            let client = a.set.tcp_flow(now(epoch + 3), local, peer, 0).unwrap();
            let server = b.set.tcp_flow(now(epoch + 3), peer, local, 0).unwrap();
            assert_eq!(a.set.get::<Socket>(client).state(), State::Established);
            assert_eq!(b.set.get::<Socket>(server).state(), State::Established);
            if queued {
                let s = b.set.get_mut::<Socket>(server);
                assert!(s.accept_ready());
                s.leave_accept_queue();
            }
            handles.push((client, server));
        }
    }
    start + count.div_ceil(BATCH) as u64 * 4
}

#[path = "connection_scale/soak.rs"]
mod soak;

fn main() {
    let mut args = std::env::args().skip(1);
    let first = args.next();
    if first.as_deref() == Some("soak") {
        return soak::run(args);
    }
    let count = first.map(|s| s.parse().unwrap()).unwrap_or(10_000usize);
    let rounds = args.next().map(|s| s.parse().unwrap()).unwrap_or(256usize);
    let queued = match args.next().as_deref() {
        None | Some("forward") => false,
        Some("listen") => true,
        _ => panic!("choose forward or listen"),
    };
    assert!(args.next().is_none());
    assert!((BATCH..=MAX_PAIRS).contains(&count));
    assert!((1..=65_536).contains(&rounds));
    let mut a = Side::new("192.0.2.1", "2001:db8::1");
    let mut b = Side::new("192.0.2.2", "2001:db8::2");
    let start_rss = rss_kib();
    let mut handles = Vec::with_capacity(count);
    let time = Wall::now();
    let now = Instant::from_millis;
    let epoch = establish(&mut a, &mut b, &mut handles, count, queued, 0);
    let setup_us = time.elapsed().as_micros();
    for s in [&mut a, &mut b] {
        assert_eq!(s.set.len(), count);
        assert_eq!(s.iface.poll_at(now(epoch + 3), &mut s.set), None);
    }
    let ready_rss = rss_kib();
    let time = Wall::now();
    // A deterministic permutation for the published populations.
    for k in 0..count {
        let i = ((k as u64 * 104_729) % count as u64) as usize;
        let (local, peer) = (a.addr(i, false), b.addr(i, true));
        assert_eq!(
            a.set.tcp_flow(now(epoch + 3), local, peer, 0),
            Some(handles[i].0)
        );
    }
    let lookup_ns = time.elapsed().as_nanos() / count as u128;
    let time = Wall::now();
    for round in 0..rounds {
        let at = epoch + 10 + 4 * round as u64;
        let group = (0..ACTIVE).map(|j| (j, &handles[((j * count / ACTIVE) & !1) | (j & 1)]));
        for (j, &(client, _)) in group.clone() {
            let payload = [(j + round) as u8; 64];
            assert_eq!(
                a.set
                    .get_mut::<Socket>(client)
                    .send_slice(&payload)
                    .unwrap(),
                payload.len()
            );
        }
        a.pass(&mut b, now(at));
        b.pass(&mut a, now(at + 1));
        a.pass(&mut b, now(at + 2));
        for (j, &(client, server)) in group {
            assert_eq!(a.set.get::<Socket>(client).send_queue(), 0);
            let mut out = [0; 64];
            assert_eq!(
                b.set
                    .get_mut::<Socket>(server)
                    .recv_slice(&mut out)
                    .unwrap(),
                out.len()
            );
            assert_eq!(out, [(j + round) as u8; 64]);
        }
        b.pass(&mut a, now(at + 3));
    }
    let message_ns = time.elapsed().as_nanos() / (rounds * ACTIVE) as u128;
    println!(
        "pairs={count} queued={queued} active={ACTIVE} rounds={rounds} tcp={} slot={} setup_us={setup_us} lookup_ns={lookup_ns} message_ns={message_ns} rss_delta_kib={}",
        size_of::<Socket>(),
        size_of::<SocketStorage>(),
        start_rss
            .zip(ready_rss)
            .map(|(a, b)| b.saturating_sub(a).to_string())
            .unwrap_or_else(|| "unavailable".into())
    );
    let time = Wall::now();
    for &(client, server) in &handles {
        a.set.remove(client);
        b.set.remove(server);
    }
    let remove_us = time.elapsed().as_micros();
    for s in [&mut a, &mut b] {
        assert!(s.set.is_empty());
        assert_eq!(
            s.iface
                .poll_at(now(epoch + 10 + 4 * rounds as u64), &mut s.set),
            None
        );
    }
    let next = a.set.add(socket());
    assert_eq!(next.slot(), handles[0].0.slot());
    assert!(!a.set.contains(handles[0].0));
    println!(
        "removed={} remove_us={remove_us} stale_handle_rejected=true",
        count * 2
    );
}
