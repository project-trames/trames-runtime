// SPDX-License-Identifier: GPL-3.0-or-later
//! Cross-task access rules. The caller supplies one snapshot of the target,
//! the original mm's dumpability and the applicable domain relationship.
use super::{
    capabilities::SYS_PTRACE,
    namespace::{capable, Hierarchy},
    Identity,
};

#[derive(Clone, Copy)]
pub enum Mode {
    /// Proc links, protected files and proc memory use filesystem IDs
    /// and the caller's effective capability set.
    Filesystem,
    /// pidfd, process transfer, ptrace and perf use real IDs and permitted bits.
    Real,
}

pub struct Inspection<'a, N> {
    pub mode: Mode,
    pub same_group: bool,
    pub require_cap: bool,
    pub dumpable: bool,
    /// Metadata-only proc snapshots may not carry the live mm handle.
    pub mm_namespace: Option<&'a N>,
}

impl<N: Hierarchy> Identity<N> {
    pub fn may_inspect(
        &self,
        target: &Self,
        access: Inspection<'_, N>,
        domain_allows: impl FnOnce() -> bool,
    ) -> bool {
        if access.same_group && !access.require_cap {
            return true;
        }
        let privileged = capable(&target.user_namespace, self, SYS_PTRACE);
        if access.require_cap && !privileged {
            return false;
        }
        if access.same_group {
            return true;
        }
        if !domain_allows() {
            return false;
        }
        // A task in a newly-created namespace may have authority over the
        // target credentials without authority over the original executable.
        if !access.dumpable {
            return privileged
                && access.mm_namespace.is_none_or(|owner| {
                    owner == &target.user_namespace || capable(owner, self, SYS_PTRACE)
                });
        }
        if privileged {
            return true;
        }
        let (uid, gid, mask) = match access.mode {
            Mode::Filesystem => (self.fsuid, self.fsgid, self.caps.effective),
            Mode::Real => (self.uid, self.gid, self.caps.permitted),
        };
        self.user_namespace == target.user_namespace
            && [target.uid, target.euid, target.suid] == [uid; 3]
            && [target.gid, target.egid, target.sgid] == [gid; 3]
            && target.caps.permitted & !mask == 0
    }

    /// Voluntary tracing checks the tracer's permitted set and domain,
    /// independently of attach-style ID and dumpability checks.
    pub fn may_trace_me(
        &self,
        tracee: &Self,
        scope: u32,
        domain_allows: impl FnOnce() -> bool,
    ) -> bool {
        scope != 3
            && ((scope != 2
                && self.user_namespace == tracee.user_namespace
                && tracee.caps.permitted & !self.caps.permitted == 0)
                || capable(&tracee.user_namespace, self, SYS_PTRACE))
            && domain_allows()
    }
}
