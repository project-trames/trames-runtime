// SPDX-License-Identifier: GPL-3.0-or-later
//! Entry-scoped filter decisions. A live entry can service multiple internal
//! helpers. Only an owned decision with the original architectural arguments
//! may cross a scheduling boundary.
use super::{control::Member, Verdict, Version};
use alloc::sync::Arc;

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Call {
    pub number: u32,
    pub pc: u64,
    pub args: [u64; 6],
}

pub struct Accepted<M> {
    owner: Arc<M>,
    call: Call,
    verdict: Verdict,
}
impl<M> Accepted<M> {
    pub fn verdict(&self) -> &Verdict {
        &self.verdict
    }
    pub fn for_call(&self, owner: &Arc<M>, call: Call) -> Option<Verdict> {
        (Arc::ptr_eq(owner, &self.owner) && self.call == call).then_some(self.verdict)
    }
    /// A retained root can be resumed with a new original task binding.
    /// A different source identity must never donate a decision to it.
    pub fn rebind(&mut self, from: &Arc<M>, to: &Arc<M>) -> bool {
        if !Arc::ptr_eq(from, &self.owner) {
            return false;
        }
        self.owner = to.clone();
        true
    }
}

/// Each cache is permanently bound to one policy owner. Published revisions
/// stay alive with that owner, so an address comparison is sufficient for
/// reuse. Capturing an unchanged revision does not touch a reference count.
pub struct Entries<M> {
    owner: Arc<M>,
    captured: Option<(usize, Version)>,
    verdict: Option<(Call, Verdict)>,
}
impl<M> Clone for Entries<M> {
    fn clone(&self) -> Self {
        Self {
            owner: self.owner.clone(),
            captured: self.captured.clone(),
            verdict: self.verdict,
        }
    }
}
impl<M: Member> Entries<M> {
    pub fn new(owner: Arc<M>) -> Self {
        Self {
            owner,
            captured: None,
            verdict: None,
        }
    }
    pub fn owner(&self) -> &Arc<M> {
        &self.owner
    }
    pub fn clear(&mut self) {
        self.captured = None;
        self.verdict = None;
    }
    pub fn version(&self) -> &Version {
        self.captured
            .as_ref()
            .map_or_else(|| self.owner.policy().current(), |(_, v)| v)
    }
    pub fn capture(&mut self) {
        self.verdict = None;
        let current = self.owner.policy().current();
        let id = core::ptr::from_ref(current).addr();
        if self.captured.as_ref().is_none_or(|(old, _)| *old != id) {
            self.captured = Some((id, current.clone()));
        }
    }
    /// Only filtered entries need an eager evaluation. The caller can account
    /// for that evaluation without putting counters in the production kernel.
    pub fn begin(&mut self, call: Call) -> bool {
        self.capture();
        let version = self.version();
        if version.mode() == 0 {
            return false;
        }
        self.verdict = Some((call, version.evaluate(call.number, call.pc, call.args)));
        true
    }
    pub fn verdict(&self, call: Call, evaluated: impl FnOnce()) -> Verdict {
        self.verdict
            .filter(|(original, _)| *original == call)
            .map(|(_, v)| v)
            .unwrap_or_else(|| {
                evaluated();
                self.version().evaluate(call.number, call.pc, call.args)
            })
    }
    /// Seal the live decision before the caller releases its register bank.
    pub fn accept(&self, call: Call, evaluated: impl FnOnce()) -> Accepted<M> {
        Accepted {
            owner: self.owner.clone(),
            call,
            verdict: self.verdict(call, evaluated),
        }
    }
    pub fn denied(&self, call: Call, evaluated: impl FnOnce()) -> Option<Accepted<M>> {
        self.verdict.as_ref()?;
        let verdict = self.verdict(call, evaluated);
        (!verdict.allowed()).then(|| Accepted {
            owner: self.owner.clone(),
            call,
            verdict,
        })
    }
    pub fn restore(&mut self, saved: &Accepted<M>, call: Call) -> bool {
        let Some(verdict) = saved.for_call(&self.owner, call) else {
            return false;
        };
        self.capture();
        self.verdict = Some((call, verdict));
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::seccomp::{Filter, Instruction, Published, ALLOW};
    use alloc::vec;

    struct Task(Published);
    impl Member for Task {
        type Task = ();
        fn policy(&self) -> &Published {
            &self.0
        }
        fn live_task(&self) -> Option<()> {
            Some(())
        }
        fn set_no_new_privs(_: &()) {}
        fn refresh(self: &Arc<Self>, _: &()) {}
    }

    fn task() -> Arc<Task> {
        Arc::new(Task(Published::new(Version::default())))
    }
    fn install(task: &Task, code: u32) {
        let filter = Filter::validate(vec![Instruction {
            code: 6,
            yes: 0,
            no: 0,
            value: code,
        }])
        .unwrap();
        task.0.install(&Arc::new(filter)).unwrap();
    }
    const CALL: Call = Call {
        number: 172,
        pc: 0x4004,
        args: [1, 2, 3, 4, 5, 6],
    };

    #[test]
    fn restore_rejects_different_owners_and_registers_without_disturbing_the_live_entry() {
        let owner = task();
        let next = task();
        install(&owner, ALLOW);
        let mut entries = Entries::new(owner.clone());
        assert!(entries.begin(CALL));
        let mut saved = entries.accept(CALL, || panic!());
        install(&owner, 0x50007);
        assert!(entries.begin(CALL));
        assert!(entries.denied(CALL, || panic!()).is_some());
        for n in 0..8 {
            let mut other = CALL;
            match n {
                0 => other.number += 1,
                1 => other.pc += 4,
                _ => other.args[n - 2] ^= 1 << 48,
            }
            assert!(!entries.restore(&saved, other));
            assert_eq!(entries.verdict(CALL, || panic!()).data(), 7);
        }
        assert!(entries.restore(&saved, CALL));
        assert!(entries.verdict(CALL, || panic!()).allowed());
        let mut resumed = Entries::new(next.clone());
        assert!(!resumed.restore(&saved, CALL));
        assert!(!saved.rebind(&next, &owner));
        assert!(saved.rebind(&owner, &next));
        assert!(!entries.restore(&saved, CALL));
        assert!(resumed.restore(&saved, CALL));
        assert!(resumed.verdict(CALL, || panic!()).allowed());
    }

    #[test]
    fn changed_input_cannot_relabel_a_cached_verdict() {
        let owner = task();
        let op = |code, value| Instruction {
            code,
            yes: 0,
            no: 0,
            value,
        };
        let filter = Filter::validate(vec![
            op(0x20, 60),
            Instruction {
                no: 1,
                ..op(0x15, 0)
            },
            op(6, ALLOW),
            op(6, 0x5000d),
        ])
        .unwrap();
        owner.0.install(&Arc::new(filter)).unwrap();
        let mut e = Entries::new(owner);
        assert!(e.begin(CALL));
        let mut other = CALL;
        other.args[5] |= 1 << 32;
        let mut evaluated = 0;
        assert_eq!(
            e.denied(other, || evaluated += 1).unwrap().verdict().data(),
            13
        );
        assert_eq!(e.accept(other, || evaluated += 1).verdict().data(), 13);
        assert_eq!(evaluated, 2);
        assert!(e.denied(CALL, || panic!()).is_none());
        assert!(e.accept(CALL, || panic!()).verdict().allowed());
    }
}
