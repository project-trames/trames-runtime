//! Byte-limited FIFO shared by the native and mixed-version experiments.
use std::collections::VecDeque;
use trames_tcpip_core::socket::tcp::CongestionControl;
#[path = "service.rs"]
mod service;
pub(super) use service::Profile;
use service::Service;

pub(super) const MS: u64 = 1000;
const START: u64 = 500 * MS;
const MEASURE: u64 = 3_000 * MS;
const WINDOW: u64 = 12_000 * MS;

// Each endpoint owns both peers of a plain IP stream. Packets in the
// shared queue carry no implementation-specific metadata or offloads.
pub(super) trait Endpoint {
    fn receive(&mut self, packet: Vec<u8>);
    fn transmit(&mut self) -> Option<Vec<u8>>;
    fn advance(&mut self, now: u64, start: u64, stop: u64);
    fn next(&mut self, now: u64, until: u64) -> u64;
    fn drained(&mut self) -> bool;
    fn totals(&self) -> (usize, usize);
}

pub(super) struct Case {
    pub modes: [CongestionControl; 2],
    pub mbps: u64,
    pub rtt: u64,
    pub depth: u64,
    pub tick: u64,
    pub stagger: u64,
    pub windows: u64,
}

fn rates(bytes: [usize; 2], elapsed: u64) -> (f64, f64, f64) {
    let [a, b] = bytes.map(|n| n as f64 * 8.0 / elapsed as f64);
    let jain = (a + b).powi(2) / (2.0 * (a * a + b * b));
    (a, b, jain)
}

impl Case {
    pub fn delay(&self) -> u64 {
        self.rtt * MS / 2
    }

    pub fn run(
        self,
        flows: [&mut dyn Endpoint; 2],
        window: impl FnMut(u64, f64),
    ) -> (f64, f64, f64) {
        self.run_profile(flows, Profile::Constant, window, |_, _, _, _| {})
    }

    pub fn run_profile(
        self,
        mut flows: [&mut dyn Endpoint; 2],
        profile: Profile,
        mut window: impl FnMut(u64, f64),
        mut phase: impl FnMut(u64, f64, f64, f64),
    ) -> (f64, f64, f64) {
        let delay = self.delay();
        let Self {
            modes,
            mbps,
            rtt,
            depth,
            tick,
            stagger,
            windows,
        } = self;
        let stop = MEASURE + windows * WINDOW;
        let mut link = Service::<2>::new(mbps, rtt, depth, profile, MEASURE, stop);
        let third = (stop - MEASURE) / 3;
        let mut checkpoint = [0; 2];
        let mut pipe: VecDeque<(u64, usize, Vec<u8>)> = VecDeque::new();
        let mut measured = [0; 2];
        let mut previous = [0; 2];
        let mut now = START;
        while now < stop + 60_000 * MS {
            while pipe.front().is_some_and(|&(at, _, _)| at <= now) {
                let (_, id, frame) = pipe.pop_front().unwrap();
                flows[id].receive(frame);
            }
            for (id, flow) in flows.iter_mut().enumerate() {
                flow.advance(now, START + stagger * MS * id as u64, stop);
                if now == MEASURE {
                    measured[id] = flow.totals().1;
                    previous[id] = flow.totals().1;
                    checkpoint[id] = measured[id];
                } else if now == stop {
                    measured[id] = flow.totals().1 - measured[id];
                }
            }
            if profile != Profile::Constant
                && now > MEASURE
                && now <= stop
                && (now - MEASURE).is_multiple_of(third)
            {
                let n = (now - MEASURE) / third;
                let bytes = core::array::from_fn(|i| {
                    let received = flows[i].totals().1;
                    received - core::mem::replace(&mut checkpoint[i], received)
                });
                let (a, b, jain) = rates(bytes, third);
                println!(
                    "profile={profile:?} phase={n} Mbps={a:.3},{b:.3} J={jain:.3} drops={:?} injected={:?}",
                    link.drops, link.injected
                );
                phase(n, a, b, jain);
            }
            if windows > 1 && now > MEASURE && now <= stop && (now - MEASURE).is_multiple_of(WINDOW)
            {
                let bytes = core::array::from_fn(|i| {
                    let received = flows[i].totals().1;
                    received - core::mem::replace(&mut previous[i], received)
                });
                let (a, b, jain) = rates(bytes, WINDOW);
                let end = now / 1_000_000;
                println!(
                    "end={end}s {depth}BDP {modes:?} stagger={stagger}ms Mbps={a:.3},{b:.3} J={jain:.3}"
                );
                assert!(a > 0.0 && b > 0.0, "no progress in window ending at {end}s");
                window(end, jain);
            }
            // Rotate the tie-break each tick. Charge complete IP packets, with
            // fractional serialization time carried over between packets.
            let first = (now / tick) as usize & 1;
            loop {
                let mut sent = false;
                for id in [first, 1 - first] {
                    let Some(frame) = flows[id].transmit() else {
                        continue;
                    };
                    sent = true;
                    if let Some(end) = link.admit(now, id, frame.len()) {
                        let due = end.div_ceil(tick) * tick;
                        pipe.push_back((due + delay, id, frame));
                    }
                }
                if !sent {
                    break;
                }
            }
            if now >= stop && flows.iter_mut().all(|f| f.drained()) {
                break;
            }
            // Refill once per ms in both modes. The fine loop also wakes for
            // each packet arrival and protocol deadline between refills.
            let mut next = (now / MS + 1) * MS;
            if tick == 1 {
                if let Some((at, _, _)) = pipe.front() {
                    next = next.min(*at);
                }
                for f in &mut flows {
                    next = f.next(now, next);
                }
            }
            assert!(next > now);
            now = next;
        }
        for (f, bytes) in flows.iter_mut().zip(measured) {
            let (sent, received) = f.totals();
            assert_eq!(received, sent, "{modes:?}");
            assert!(f.drained());
            assert!(bytes != 0, "no goodput for {modes:?}");
        }
        let (a, b, jain) = rates(measured, stop - MEASURE);
        println!(
            "{mbps}Mbps {rtt}ms {depth}BDP {modes:?} tick={tick}us stagger={stagger}ms Mbps={a:.3},{b:.3} J={jain:.3} drops={},{} windows={windows}",
            link.drops[0], link.drops[1]
        );
        (a, b, jain)
    }
}
