// SPDX-License-Identifier: GPL-3.0-or-later
//! Original environment/UID allowance and original-mm pinned perf pages.
use super::*;

#[derive(Default)]
pub(crate) struct Accounts {
    usage: Catalog<resources::Usage>,
    pub(super) settings: Arc<Settings>,
}
#[derive(Clone)]
pub(crate) struct Policy {
    accounts: Arc<Accounts>,
    uid: u32,
    limits: MemoryResourceLimits,
    privileged: bool,
}
pub(super) struct Charge {
    accounts: Arc<Accounts>,
    uid: u32,
    mm: u64,
    user: u64,
    pinned: u64,
}
impl Policy {
    pub(crate) fn new(vfs: &Vfs) -> Self {
        Self {
            accounts: vfs.credentials.user_namespace.overflow().1.clone(),
            uid: vfs.credentials.uid,
            limits: vfs.memory_resource_limits.clone(),
            privileged: vfs.credentials.has_cap(capabilities::IPC_LOCK),
        }
    }
    pub(super) fn alias(&self, mm: u64, bytes: u64) -> Charge {
        self.accounts
            .usage
            .edit(|state| state.alias(self.uid, bytes));
        Charge {
            accounts: self.accounts.clone(),
            uid: self.uid,
            mm,
            user: bytes,
            pinned: 0,
        }
    }
    pub(super) fn reserve(&self, mm: u64, bytes: u64, cpus: usize) -> Result<Charge> {
        let allowance = self.accounts.settings.allowance(cpus);
        let limit = (!self.privileged && self.accounts.settings.get(Setting::Paranoid) >= 0)
            .then(|| self.limits.locked());
        let (user, extra) = self
            .accounts
            .usage
            .edit(|state| state.reserve(self.uid, mm, bytes, allowance, limit))?;
        Ok(Charge {
            accounts: self.accounts.clone(),
            uid: self.uid,
            mm,
            user,
            pinned: extra,
        })
    }
}
impl Drop for Charge {
    fn drop(&mut self) {
        self.accounts
            .usage
            .edit(|state| state.release(self.uid, self.mm, self.user, self.pinned));
    }
}
