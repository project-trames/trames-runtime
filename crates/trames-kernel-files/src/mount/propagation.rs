// SPDX-License-Identifier: GPL-3.0-or-later
//! Per-view propagation policy. Group ownership and namespace publication
//! stay with the caller (Hosted references or Guest-local numeric IDs).
use alloc::vec::Vec;

pub const REC: u64 = 1 << 14;
pub const UNBINDABLE: u64 = 1 << 17;
pub const PRIVATE: u64 = 1 << 18;
pub const SLAVE: u64 = 1 << 19;
pub const SHARED: u64 = 1 << 20;
pub const MASK: u64 = UNBINDABLE | PRIVATE | SLAVE | SHARED;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Change {
    Private,
    Unbindable,
    Shared,
    Slave,
}
impl Change {
    pub fn decode(operation: u64) -> Result<Self, crate::Errno> {
        match operation {
            PRIVATE => Ok(Self::Private),
            UNBINDABLE => Ok(Self::Unbindable),
            SHARED => Ok(Self::Shared),
            SLAVE => Ok(Self::Slave),
            _ => Err(crate::Errno(22)),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct State<G> {
    pub shared: Option<G>,
    pub master: Option<G>,
    pub unbindable: bool,
    /// Nearest ancestor first, excluding the immediate master.
    pub lineage: Vec<G>,
}
impl<G> Default for State<G> {
    fn default() -> Self {
        Self {
            shared: None,
            master: None,
            unbindable: false,
            lineage: Vec::new(),
        }
    }
}
impl<G> State<G> {
    pub fn has_relations(&self) -> bool {
        self.shared.is_some() || self.master.is_some()
    }
    pub fn inherited_slave(mut self) -> Self {
        if let Some(shared) = self.shared.take() {
            if let Some(master) = self.master.replace(shared) {
                self.lineage.insert(0, master);
            }
        }
        self
    }
    pub fn resolved(mut self, alive: impl Fn(&G) -> bool) -> Self {
        self.lineage.retain(&alive);
        if self.master.as_ref().is_some_and(|g| !alive(g)) {
            self.master = (!self.lineage.is_empty()).then(|| self.lineage.remove(0));
        }
        self
    }
    pub fn masters(&self) -> impl Iterator<Item = &G> {
        self.master.iter().chain(&self.lineage)
    }
    /// All peer checks refer to the topology before the recursive change.
    /// Dropping the last peer preserves any upstream slave relationship.
    pub fn changed<E>(
        mut self,
        change: Change,
        has_peer: impl FnOnce(&G) -> bool,
        allocate: impl FnOnce() -> Result<G, E>,
    ) -> Result<Self, E> {
        match change {
            Change::Private => self = Self::default(),
            Change::Unbindable => {
                self = Self {
                    unbindable: true,
                    ..Self::default()
                }
            }
            Change::Shared => {
                self.unbindable = false;
                if self.shared.is_none() {
                    self.shared = Some(allocate()?);
                }
            }
            Change::Slave => {
                if self.shared.as_ref().is_some_and(has_peer) {
                    self = self.inherited_slave();
                } else {
                    self.shared = None;
                }
            }
        }
        Ok(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn peer_loss_and_singleton_slave() {
        let change =
            |s: State<u64>, op, peers, id| s.changed(op, |_| peers, || Ok::<_, ()>(id)).unwrap();
        let a = change(State::default(), Change::Shared, false, 1);
        assert_eq!(change(a.clone(), Change::Shared, true, 2), a);
        assert_eq!(change(a.clone(), Change::Slave, false, 0), State::default());
        let b = change(a, Change::Slave, true, 0);
        assert_eq!(b.master, Some(1));
        let c = change(b.clone(), Change::Shared, false, 3);
        assert_eq!(change(c.clone(), Change::Slave, false, 0), b);
        let d = change(c, Change::Slave, true, 0);
        assert_eq!(d.masters().copied().collect::<Vec<_>>(), [3, 1]);
        assert_eq!(d.clone().resolved(|g| *g == 1), b);
        assert_eq!(d.resolved(|_| false), State::default());
    }
    #[test]
    fn unbindable_and_mixed_operations() {
        assert!(Change::decode(SHARED | PRIVATE).is_err());
        assert!(Change::decode(SHARED | REC).is_err());
        let mut s = State::<u64>::default();
        for op in [UNBINDABLE, SHARED, PRIVATE] {
            s = s
                .changed(Change::decode(op).unwrap(), |_| false, || Ok::<_, ()>(1))
                .unwrap();
            assert_eq!(s.unbindable, op == UNBINDABLE);
            assert_eq!(s.has_relations(), op == SHARED);
        }
    }
}
