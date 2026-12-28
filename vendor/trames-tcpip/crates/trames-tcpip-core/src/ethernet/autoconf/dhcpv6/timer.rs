//! RFC 9915 sections 7.6, 14 and 15. Retransmission jitter is independent
//! of the caller-provided transaction IDs and the SLAAC IID source.
use super::*;

const DEFAULT_MAX: u32 = 3600;

#[derive(Default)]
struct Maximum {
    value: Option<u32>,
    advertised: Option<u32>,
}
impl Maximum {
    fn receive(&mut self, value: Option<u32>, advertise: bool) {
        let Some(n) = value.filter(|n| (60..=86400).contains(n)) else {
            return;
        };
        // RFC 9915 section 18.2.9. A disagreement between advertising
        // servers selects the default until a new exchange starts.
        if advertise {
            let previous = self.advertised.get_or_insert(n);
            if *previous != n {
                *previous = 0;
                self.value = None;
                return;
            }
        }
        self.value = Some(n);
    }
    fn millis(&self) -> u64 {
        u64::from(self.value.unwrap_or(DEFAULT_MAX)) * 1000
    }
}

pub(super) struct Timer {
    pub xid: [u8; 3],
    pub attempts: u32,
    pub next: Instant,
    first: Instant,
    previous: u64,
    jitter: Jitter,
    // Per-link token bucket with a burst of twenty and one refill/second.
    full_at: Instant,
    sol_max: Maximum,
    inf_max: Maximum,
}
impl Timer {
    pub fn new(seed: u64) -> Self {
        Self {
            xid: [0; 3],
            attempts: 0,
            next: NEVER,
            first: NEVER,
            previous: 0,
            jitter: Jitter(seed),
            full_at: Instant::ZERO,
            sol_max: Maximum::default(),
            inf_max: Maximum::default(),
        }
    }
    pub fn start(&mut self, phase: Dhcpv6State, now: Instant, xid: [u8; 3]) {
        self.sol_max.advertised = None;
        self.inf_max.advertised = None;
        self.xid = xid;
        self.attempts = 0;
        self.first = NEVER;
        self.previous = 0;
        self.next = match phase {
            Soliciting | InformationRequest => now + self.jitter.delay(1001),
            _ => now,
        };
    }
    pub fn maxima(&mut self, advertise: bool, sol: Option<u32>, inf: Option<u32>) {
        self.sol_max.receive(sol, advertise);
        self.inf_max.receive(inf, advertise);
    }
    pub fn ready_at(&self) -> Instant {
        self.next.max(Instant::from_micros(
            self.full_at.total_micros().saturating_sub(19_000_000),
        ))
    }
    pub fn elapsed(&self, now: Instant) -> u16 {
        ((now - self.first).as_millis() / 10).min(u128::from(u16::MAX)) as u16
    }
    pub fn sent(&mut self, phase: Dhcpv6State, now: Instant) {
        self.full_at = self.full_at.max(now) + Duration::from_secs(1);
        let (initial, max) = match phase {
            Soliciting => (1000, self.sol_max.millis()),
            Requesting => (1000, 30_000),
            InformationRequest => (1000, self.inf_max.millis()),
            Renewing | Rebinding => (10_000, 600_000),
            Declining => (1000, u64::MAX),
            _ => unreachable!(),
        };
        let rand = self.jitter.next();
        let jitter = |base: u64| base * (900 + u64::from(rand % 201)) / 1000;
        let delay = if self.attempts == 0 {
            self.first = now;
            if phase == Soliciting {
                initial + 1 + u64::from(rand % 100)
            } else {
                jitter(initial)
            }
        } else {
            self.previous + jitter(self.previous)
        };
        self.attempts = self.attempts.saturating_add(1);
        self.previous = if delay > max { jitter(max) } else { delay };
        self.next = now + Duration::from_millis(self.previous);
    }
}
