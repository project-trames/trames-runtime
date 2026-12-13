// SPDX-License-Identifier: GPL-3.0-or-later
//! Checkpoint publication under the scheduler guard. A notification is a
//! hint, not a lease. Recheck all members of the alias group before claiming.
//! A scheduler pairs each domain with the same tally until retirement.

#[derive(Default, PartialEq, Eq)]
enum Phase {
    #[default]
    Idle,
    Published,
    Owned {
        source: bool,
    },
}

#[derive(Default)]
pub struct Publication(Phase);

#[derive(Default)]
pub struct Ready(usize);

impl Ready {
    pub fn any(&self) -> bool {
        self.0 != 0
    }
}

impl Publication {
    pub fn owned(&self) -> bool {
        matches!(self.0, Phase::Owned { .. })
    }

    pub fn owned_by_source(&self) -> bool {
        matches!(self.0, Phase::Owned { source: true })
    }

    /// No repeated polling of parked peers once published or claimed.
    #[must_use]
    pub fn publish_if(&mut self, ready: &mut Ready, eligible: impl FnOnce() -> bool) -> bool {
        if self.0 != Phase::Idle || !eligible() {
            return false;
        }
        ready.0 += 1;
        self.0 = Phase::Published;
        true
    }

    /// Retirement or an upgrade requiring the original CPU to return.
    /// An existing owner retains its scope through cancellation.
    pub fn withdraw(&mut self, ready: &mut Ready) -> bool {
        if self.0 != Phase::Published {
            return false;
        }
        ready.0 -= 1;
        self.0 = Phase::Idle;
        true
    }

    /// An executor can take a quiescent group before notification, and
    /// newly forked domains join an already owned scope directly.
    pub fn claim(&mut self, ready: &mut Ready, source: bool) {
        assert!(!self.owned());
        self.withdraw(ready);
        self.0 = Phase::Owned { source };
    }

    pub fn release(&mut self) {
        assert!(self.owned());
        self.0 = Phase::Idle;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn early_claim_and_upgrade_preserve_other_publications() {
        let mut ready = Ready::default();
        let mut first = Publication::default();
        let mut second = Publication::default();
        assert!(first.publish_if(&mut ready, || true));
        assert!(!first.publish_if(&mut ready, || panic!()));
        second.claim(&mut ready, true);
        assert!(second.owned_by_source());
        assert!(!second.withdraw(&mut ready));
        assert!(!second.publish_if(&mut ready, || panic!()));
        second.release();
        assert!(ready.any());
        assert!(!second.publish_if(&mut ready, || false));
        assert!(second.publish_if(&mut ready, || true));
        assert!(first.withdraw(&mut ready));
        assert!(!first.withdraw(&mut ready));
        assert!(ready.any());
        second.claim(&mut ready, false);
        assert!(!ready.any());
        assert!(second.owned() && !second.owned_by_source());
        assert!(first.publish_if(&mut ready, || true));
        second.release();
        assert!(ready.any());
        assert!(first.withdraw(&mut ready));
        assert!(!ready.any());
    }
}
