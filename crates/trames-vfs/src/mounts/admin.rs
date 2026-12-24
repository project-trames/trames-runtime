// SPDX-License-Identifier: GPL-3.0-or-later
//! Structural transactions belong to one original mount namespace. A busy
//! namespace parks its caller on existing readiness; it never requests a
//! coordinator operation or occupies a guest CPU while waiting.
use super::*;

use crate::operation::{Gate, Permit};
use trames_shared::state::Catalog;

#[derive(Default)]
pub(crate) struct Admin {
    transaction: Arc<Gate>,
    // Only related namespaces share admission. Weak entries never pin a tree.
    namespaces: Catalog<Vec<alloc::sync::Weak<MountTable>>>,
}
impl Admin {
    pub(super) fn register(&self, table: &Arc<MountTable>) {
        self.namespaces.edit(|namespaces| {
            namespaces.retain(|n| n.strong_count() != 0);
            namespaces.push(Arc::downgrade(table));
        });
    }
    pub(super) fn namespaces(&self) -> Vec<MountNamespace> {
        self.namespaces.inspect(|entries| {
            entries
                .iter()
                .filter_map(|n| n.upgrade().map(MountNamespace))
                .collect()
        })
    }
    pub(crate) fn try_enter(&self) -> Option<Permit> {
        self.transaction.try_enter()
    }
    pub(crate) fn for_caller(&self) -> Result<Permit> {
        self.transaction.for_caller()
    }
    pub(crate) fn ready(&self) -> bool {
        self.transaction.ready()
    }
    pub(crate) fn subscribe(&self, signal: &Arc<IoSignal>) -> IoSubscription {
        self.transaction.subscribe(signal)
    }
}

/// The same transaction domain used by mount, propagation and unshare.
/// Only the short-lived permit, never a namespace borrow, enters task birth.
pub struct MountCopySource(Arc<Admin>);
pub struct MountCopy(Permit);

impl Vfs {
    pub fn mount_copy_source(&self) -> Result<MountCopySource> {
        self.mount_admin().map(MountCopySource)
    }
}

impl MountCopySource {
    pub fn try_enter(&self) -> Option<MountCopy> {
        self.0.try_enter().map(MountCopy)
    }
    pub fn subscribe(&self, signal: &Arc<IoSignal>) -> IoSubscription {
        self.0.subscribe(signal)
    }
}

impl MountCopy {
    /// Check the child's credentials after CLONE_NEWUSER has taken effect.
    pub fn apply(self, child: &mut Vfs) -> Result<()> {
        if !child.credentials.has_local_cap(capabilities::SYS_ADMIN) {
            return Err(Errno(1));
        }
        if !Arc::ptr_eq(&child.mount_admin()?.transaction, &self.0.gate()) {
            return Err(Errno(22));
        }
        child.unshare_mounts_locked()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn idle_admin_observers_cannot_block_each_other() {
        let admin = Admin::default();
        let start = std::sync::Barrier::new(4);
        let busy = std::thread::scope(|scope| {
            let workers = core::array::from_fn::<_, 4, _>(|_| {
                scope.spawn(|| {
                    start.wait();
                    (0..16384).filter(|_| !admin.ready()).count()
                })
            });
            workers
                .into_iter()
                .map(|w| w.join().unwrap())
                .sum::<usize>()
        });
        assert_eq!(busy, 0, "no transaction owns the namespace");
        let lease = admin.try_enter().unwrap();
        assert!(!admin.ready());
        drop(lease);
        assert!(admin.ready());
    }
}
