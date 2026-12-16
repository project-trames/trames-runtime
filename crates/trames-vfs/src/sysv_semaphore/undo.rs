// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;

// SETVAL/SETALL may race a new adjustment after the set was published.
// A weak registration names exactly one incarnation of that adjustment.
pub(super) struct Registration(Weak<Set>);
pub(super) type Sets = Ordered<usize, Weak<Registration>>;
#[derive(Clone)]
pub(super) struct Adjustments {
    group: Weak<Group>,
    registration: Arc<Registration>,
    pub(super) values: Ordered<u16, i32>,
}
pub(super) struct Group {
    members: AtomicUsize,
    pub(super) sets: Catalog<Sets>,
}
impl Default for Group {
    fn default() -> Self {
        Self {
            members: AtomicUsize::new(1),
            sets: Default::default(),
        }
    }
}
impl Group {
    pub(super) fn commit(
        self: &Arc<Self>,
        set: &Arc<Set>,
        s: &mut State,
        sets: &mut Sets,
        updates: BTreeMap<u16, i32>,
    ) -> Result<()> {
        let key = Arc::as_ptr(self) as usize;
        let set_key = Arc::as_ptr(set) as usize;
        // The last departure drains this registry before taking any set lock.
        if self.members.load(Ordering::Relaxed) == 0 {
            return Err(Errno(4));
        }
        if !s.undo.contains_key(&key) {
            let registration = Arc::new(Registration(Arc::downgrade(set)));
            sets.insert(set_key, Arc::downgrade(&registration));
            s.undo.insert(
                key,
                Adjustments {
                    group: Arc::downgrade(self),
                    registration,
                    values: Default::default(),
                },
            );
        }
        let r = s.undo.get_mut(&key).unwrap();
        for (index, adj) in updates {
            if adj == 0 {
                r.values.remove(&index);
            } else {
                r.values.insert(index, adj);
            }
        }
        if r.values.is_empty() {
            s.undo.remove(&key);
            sets.remove(&set_key);
        }
        Ok(())
    }
    fn leave(&self, actor: Actor) {
        if self.members.fetch_sub(1, Ordering::AcqRel) != 1 {
            return;
        }
        let sets = self.sets.edit(core::mem::take);
        for (_, weak) in sets.iter() {
            let Some(reg) = weak.upgrade() else { continue };
            let Some(set) = reg.0.upgrade() else { continue };
            let changed = set.state.edit(|s| {
                let Some(r) = s.undo.remove(&(self as *const Self as usize)) else {
                    return false;
                };
                for (&idx, &adj) in r.values.iter() {
                    let old = s.values.get(&idx).map_or(0, |v| v.val);
                    s.values.insert(
                        idx,
                        Value {
                            val: (old + adj).clamp(0, MAX_VALUE),
                            actor: actor.clone(),
                        },
                    );
                }
                s.operated = crate::sysv_ipc::now();
                true
            });
            if changed {
                set.ready.notify_locked();
            }
        }
    }
}
pub(super) fn retire(set: &Set, cleared: Ordered<usize, Adjustments>) {
    let key = set as *const Set as usize;
    for (_, r) in cleared.iter() {
        if let Some(group) = r.group.upgrade() {
            group.sets.edit(|sets| {
                if sets
                    .get(&key)
                    .is_some_and(|current| current.as_ptr() == Arc::as_ptr(&r.registration))
                {
                    sets.remove(&key);
                }
            });
        }
    }
}
/// Observer clones retain one task member. Only CLONE_SYSVSEM creates another
/// member of the group; an accepted request is never counted as a living task.
#[derive(Clone, Default)]
pub struct UndoMember(Arc<Member>);
#[derive(Default)]
struct Member {
    binding: trames_shared::state::Slot<Option<Arc<Group>>>,
}
impl Drop for Member {
    fn drop(&mut self) {
        if let Some(group) = self.binding.take() {
            group.leave(Actor::default());
        }
    }
}
impl UndoMember {
    fn acquire(&self, fork: bool) -> Arc<Group> {
        // Construct outside the gate. Fork pins the member before retirement
        // can consume this binding and start draining the last adjustments.
        let mut fresh = None;
        loop {
            let pinned = self.0.binding.with(|slot| {
                if slot.is_none() {
                    *slot = fresh.take();
                }
                let group = slot.as_ref()?;
                if fork {
                    group.members.fetch_add(1, Ordering::Relaxed);
                }
                Some(group.clone())
            });
            if let Some(group) = pinned {
                return group;
            }
            fresh = Some(Arc::default());
        }
    }
    pub(super) fn group(&self) -> Arc<Group> {
        self.acquire(false)
    }
    pub(crate) fn fork_shared(&self) -> Self {
        Self(Arc::new(Member {
            binding: Some(self.acquire(true)).into(),
        }))
    }
    pub fn retire(&self, pid: u32, ns: &PidNamespace) {
        if let Some(group) = self.0.binding.take() {
            group.leave(Actor::new(pid, ns));
        }
    }
}
impl Vfs {
    pub fn share_sem_undo_from(&mut self, parent: &Vfs) {
        self.sem_undo = parent.sem_undo.fork_shared();
    }
    pub fn retire_sem_undo(&self, pid: u32) {
        self.sem_undo.retire(pid, self.pid_namespace());
    }
}
impl DescriptorFactory {
    pub fn retire_sem_undo(&self, pid: u32) {
        self.sem_undo.retire(pid, &self.pid_namespace);
    }
}
