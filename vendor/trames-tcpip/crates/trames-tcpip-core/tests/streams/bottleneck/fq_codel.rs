//! Two real stack TCP senders and a small periodic UDP probe share one
//! simulated, byte-limited egress. Only one packet can serialize at once.
use super::*;
use trames_tcpip_core::{
    device::fq_codel::{Config as QueueConfig, FqCodel},
    socket::tcp::EcnMode,
    wire::{
        ip::{IpHeader, UDP},
        transport::Udp,
    },
};

const START: u64 = 500 * MS;
const MEASURE: u64 = 2000 * MS;
const STOP: u64 = 8000 * MS;
const PERIOD: u64 = 20 * MS;
const PROBES: usize = ((STOP - MEASURE) / PERIOD) as usize;

#[derive(Debug, Clone, Copy)]
enum Policy {
    Fifo,
    FairDrop,
    FairEcn,
}

struct LinkQueue {
    fifo: VecDeque<Frame>,
    bytes: usize,
    limit: usize,
    lost: usize,
    scheduler: Option<FqCodel>,
}
impl LinkQueue {
    fn new(policy: Policy, mbps: u64) -> Self {
        let limit = (mbps * 120 * MS / 8) as usize;
        let scheduler = match policy {
            Policy::Fifo => None,
            _ => Some(
                FqCodel::new(QueueConfig {
                    byte_limit: limit as u32,
                    quantum: 1500,
                    mtu: 1500,
                    seed: 0x4651,
                    ecn: matches!(policy, Policy::FairEcn),
                    ..Default::default()
                })
                .unwrap(),
            ),
        };
        Self {
            fifo: VecDeque::new(),
            bytes: 0,
            limit,
            lost: 0,
            scheduler,
        }
    }
    fn push(&mut self, now: u64, p: Frame) {
        if let Some(q) = &mut self.scheduler {
            q.enqueue(Instant::from_micros(now), p);
        } else if p.0.len() + self.bytes <= self.limit && self.fifo.len() < 10240 {
            self.bytes += p.0.len();
            self.fifo.push_back(p);
        } else {
            self.lost += 1;
        }
    }
    fn pop(&mut self, now: u64) -> Option<Frame> {
        if let Some(q) = &mut self.scheduler {
            return q.dequeue(Instant::from_micros(now));
        }
        let p = self.fifo.pop_front()?;
        self.bytes -= p.0.len();
        Some(p)
    }
    fn busy(&self) -> bool {
        self.scheduler.as_ref().is_some_and(|q| !q.is_empty()) || !self.fifo.is_empty()
    }
}

fn addresses(id: usize, v6: bool) -> (SocketAddr, SocketAddr) {
    let (mut a, b) = if v6 {
        (
            "[fd00::1]:3000".parse::<SocketAddr>().unwrap(),
            "[fd00::2]:4000",
        )
    } else {
        ("10.0.0.1:3000".parse().unwrap(), "10.0.0.2:4000")
    };
    a.set_port(a.port() + id as u16);
    (a, b.parse().unwrap())
}

fn bulk(id: usize, v6: bool, mode: CongestionControl, delay: u64) -> Flow {
    let (a, b) = addresses(id, v6);
    let mut s = Side::new(a, Some(b), LIMIT);
    let mut r = Side::new(b, None, LIMIT);
    s.socket().set_ecn(EcnMode::Active);
    r.socket().set_ecn(EcnMode::Passive);
    let mut flow = Flow::with_peers(mode, id, delay, delay, (s, r));
    assert!(flow.sender.socket().ecn_negotiated());
    assert!(flow.receiver.socket().ecn_negotiated());
    flow
}

fn probe(v6: bool, now: u64) -> Frame {
    let (a, b) = addresses(2, v6);
    let h = IpHeader::new(a.ip(), b.ip(), UDP);
    let mut p = vec![0; h.size() + 8 + 64];
    h.emit(&mut p, 72).unwrap();
    Udp {
        src_port: a.port(),
        dst_port: b.port(),
        payload: &[0x51; 64],
    }
    .emit(a.ip(), b.ip(), &mut p[h.size()..])
    .unwrap();
    (
        p,
        PacketMeta {
            mark: now as u32,
            ..Default::default()
        },
    )
}

struct ResultRow {
    p99: u64,
    missing: usize,
    mbps: f64,
    jain: f64,
    signals: u64,
}

fn run(policy: Policy, v6: bool, speed: u64, second: CongestionControl) -> ResultRow {
    let delay = 20 * MS;
    let mut flows = [bulk(0, v6, Cubic, delay), bulk(1, v6, second, delay)];
    let mut queue = LinkQueue::new(policy, speed);
    let mut pipe: VecDeque<(u64, usize, Vec<u8>)> = VecDeque::new();
    let mut now = START;
    let mut available = START;
    let mut probes = Vec::new();
    let mut bytes = [0usize; 2];
    let mut turns = 0;
    while now < STOP + 60_000 * MS {
        while pipe.front().is_some_and(|&(at, _, _)| at <= now) {
            let (_, i, p) = pipe.pop_front().unwrap();
            flows[i].receive(p);
        }
        for (i, flow) in flows.iter_mut().enumerate() {
            flow.advance(now, START, STOP);
            if now == MEASURE {
                bytes[i] = flow.received;
            }
            if now == STOP {
                bytes[i] = flow.received - bytes[i];
            }
        }
        // Alternate the tie break. Both queues receive the same offered
        // application workload. Actual packet arrivals follow TCP feedback.
        let first = turns & 1;
        turns += 1;
        loop {
            let mut progressed = false;
            for id in [first, 1 - first] {
                if let Some(p) = flows[id].transmit() {
                    queue.push(
                        now,
                        (
                            p,
                            PacketMeta {
                                mark: id as u32,
                                ..Default::default()
                            },
                        ),
                    );
                    progressed = true;
                }
            }
            if !progressed {
                break;
            }
        }
        if (MEASURE..STOP).contains(&now) && now.is_multiple_of(PERIOD) {
            queue.push(now, probe(v6, now));
        }
        if now >= available
            && let Some((ip, meta)) = queue.pop(now)
        {
            // One service completion per event. A probe records only
            // egress waiting time, before its own serialization.
            available = now + (ip.len() as u64 * 8).div_ceil(speed);
            if meta.mark < 2 {
                pipe.push_back((available + delay, meta.mark as usize, ip));
            } else {
                let p = IpPacket::parse(&ip).unwrap();
                assert!(p.valid_checksum());
                assert_eq!(Udp::parse(p.payload).unwrap().payload, &[0x51; 64]);
                probes.push(now - u64::from(meta.mark));
            }
        }
        if now >= STOP && !queue.busy() && pipe.is_empty() && flows.iter_mut().all(Flow::drained) {
            break;
        }
        let mut next = (now / MS + 1) * MS;
        if queue.busy() {
            next = next.min(available);
        }
        if let Some((at, _, _)) = pipe.front() {
            next = next.min(*at);
        }
        for f in &mut flows {
            next = f.next(now, next);
        }
        assert!(next > now);
        now = next;
    }
    for f in &mut flows {
        assert!(f.drained());
        assert!(f.sent > 0);
        assert_eq!(f.received, f.sent);
    }
    assert!(!queue.busy());
    assert!(!probes.is_empty());
    probes.sort_unstable();
    let percentile = |p: usize| probes[(probes.len() * p).div_ceil(100) - 1];
    let [a, b] = bytes.map(|n| n as f64 * 8.0 / (STOP - MEASURE) as f64);
    let jain = (a + b).powi(2) / (2. * (a * a + b * b));
    let stats = queue
        .scheduler
        .as_ref()
        .map(FqCodel::stats)
        .unwrap_or_default();
    let drops = queue.lost as u64 + stats.dropped_limit;
    assert_eq!(stats.dropped_invalid, 0);
    let missing = PROBES - probes.len();
    println!(
        "queue={policy:?} family={} speed={speed} peer={second:?} first_mbps={a:.4} second_mbps={b:.4} sum_mbps={:.4} jain={jain:.5} delivered={} missing={missing} p50_us={} p95_us={} p99_us={} max_us={} overflow={drops} codel_drop={} ce={}",
        if v6 { 6 } else { 4 },
        a + b,
        probes.len(),
        percentile(50),
        percentile(95),
        percentile(99),
        probes.last().unwrap(),
        stats.dropped_codel,
        stats.marked
    );
    ResultRow {
        p99: percentile(99),
        missing,
        mbps: a + b,
        jain,
        signals: stats.dropped_codel + stats.marked,
    }
}

#[test]
fn interactive_delay_and_bulk_progress() {
    let base = run(Policy::Fifo, false, 8, Cubic);
    let fair = run(Policy::FairEcn, false, 8, Cubic);
    assert_eq!(fair.missing, 0);
    assert!(fair.signals > 0);
    assert!(fair.p99 < base.p99);
    assert!(fair.mbps > 6. && fair.jain > 0.9);
}

#[test]
#[ignore = "Extended FIFO, FQ-CoDel drop and ECN comparison"]
fn compare_loaded_links() {
    for v6 in [false, true] {
        for speed in [8, 32] {
            for peer in [Cubic, Bbr] {
                for policy in [Policy::Fifo, Policy::FairDrop, Policy::FairEcn] {
                    let row = run(policy, v6, speed, peer);
                    assert!(row.mbps > 0. && row.jain > 0.5);
                    if !matches!(policy, Policy::Fifo) {
                        assert_eq!(row.missing, 0);
                        assert!(row.p99 < 5 * MS && row.jain > 0.95);
                        assert!(row.signals > 0 && row.mbps > 0.85 * speed as f64);
                    }
                }
            }
        }
    }
}
