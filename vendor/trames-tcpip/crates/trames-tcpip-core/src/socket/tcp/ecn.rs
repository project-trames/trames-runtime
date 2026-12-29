//! Classic ECN negotiation and congestion signalling (RFC 3168).
use super::input::after;
use super::*;
use crate::wire::transport::{CWR, ECE};

/// Configure before the first SYN. A retransmitted active SYN falls back
/// to ordinary TCP when the original offer did not receive a response.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum EcnMode {
    #[default]
    Disabled,
    /// Accept a peer's offer without initiating negotiation.
    Passive,
    /// Offer ECN on outbound opens and accept it on inbound opens.
    Active,
}

#[derive(Debug, Default)]
pub(super) struct Ecn {
    mode: EcnMode,
    offered: bool,
    pub enabled: bool,
    echo: bool,
    cwr: bool,
    reduced: Option<u32>,
}
impl Ecn {
    pub fn accepts(&self, t: Tcp<'_>) -> bool {
        self.mode != EcnMode::Disabled && t.has(ECE) && t.has(CWR)
    }
    pub fn syn(&mut self, active: bool, retry: bool) -> u8 {
        if active {
            self.offered = self.mode == EcnMode::Active && !retry;
            if self.offered {
                return ECE | CWR;
            }
        } else if self.enabled {
            return ECE;
        }
        0
    }
    pub fn negotiate(&mut self, t: Tcp<'_>) {
        self.enabled = if t.has(ACK) {
            self.offered && t.has(ECE) && !t.has(CWR)
        } else {
            self.accepts(t)
        };
    }
    pub fn reduced(&mut self, next: u32) {
        if self.enabled {
            self.cwr = true;
            self.reduced = Some(next);
        }
    }
    pub fn aggregate(&self) -> bool {
        !self.echo && !self.cwr
    }
    pub fn output(&mut self, flags: &mut u8, class: &mut u8, new_data: bool) {
        *class &= !3;
        if !self.enabled || *flags & (SYN | RST) != 0 {
            return;
        }
        if self.echo {
            *flags |= ECE;
        }
        if new_data {
            *class |= 2; // ECT(0). Never mark pure ACKs or retransmissions.
            if core::mem::take(&mut self.cwr) {
                *flags |= CWR;
            }
        }
    }
}
impl Socket {
    pub fn set_ecn(&mut self, mode: EcnMode) {
        self.ecn.mode = mode;
    }
    pub fn ecn_negotiated(&self) -> bool {
        self.ecn.enabled
    }
    pub(super) fn receive_ecn(&mut self, t: Tcp<'_>, class: u8) {
        if !self.ecn.enabled {
            return;
        }
        if t.has(CWR) {
            self.ecn.echo = false;
        }
        if class & 3 == 3 && !t.payload.is_empty() {
            self.ecn.echo = true;
            self.immediate = true;
        }
    }
    pub(super) fn congestion_echo(&mut self, t: Tcp<'_>) -> bool {
        if !self.ecn.enabled {
            return false;
        }
        // Retire the marker on ordinary progress too, before the sequence
        // space can wrap. MTU repacketization also uses the repair queue but
        // has not cut the window. Only an actual reduction suppresses ECE.
        if self.ecn.reduced.is_some_and(|end| after(t.ack, end)) {
            self.ecn.reduced = None;
        }
        if !t.has(ECE) || self.tx.flight == 0 {
            return false;
        }
        if self.ecn.reduced.is_none() {
            self.congestion_event(self.path.cwnd, CongestionEvent::Ecn);
        }
        true
    }
}
