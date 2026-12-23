// SPDX-License-Identifier: GPL-3.0-or-later
//! Short, object-local state exchanges. A callback can only inspect resident
//! scalars, clone existing references or move prepared values. Return the
//! previous value to the caller for destruction after unlocking. Never call
//! a provider, wait for a byte guard or allocate under this lock.
#[cfg(not(feature = "hosted"))]
use crate::{queue::Gate, Lock};
use alloc::sync::{Arc, Weak};
#[cfg(feature = "hosted")]
use parking_lot::Mutex as Gate;

/// Weak registrations in a page or provider. A single owner lives inline.
/// Readers pin one immutable list. Promotion and pruning allocate and retire
/// outside the object gate, including the final weak reference to a dead page.
pub struct WeakSet<T: ?Sized>(Slot<Targets<T>>);
enum Targets<T: ?Sized> {
    Inline(Option<Weak<T>>),
    Several(Arc<[Weak<T>]>),
}
impl<T: ?Sized> Default for WeakSet<T> {
    fn default() -> Self {
        Self(Slot::new(Targets::Inline(None)))
    }
}
impl<T: ?Sized> Targets<T> {
    fn entries(&self) -> &[Weak<T>] {
        match self {
            Self::Inline(one) => one.as_slice(),
            Self::Several(many) => many,
        }
    }
    fn same(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Inline(None), Self::Inline(None)) => true,
            (Self::Inline(Some(a)), Self::Inline(Some(b))) => a.ptr_eq(b),
            (Self::Several(a), Self::Several(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }
}
impl<T: ?Sized> WeakSet<T> {
    fn snapshot(&self) -> Targets<T> {
        self.0.with(|current| match current {
            Targets::Inline(one) => Targets::Inline(one.clone()),
            Targets::Several(many) => Targets::Several(many.clone()),
        })
    }
    pub fn with_snapshot<R>(&self, read: impl FnOnce(&[Weak<T>]) -> R) -> R {
        read(self.snapshot().entries())
    }
    pub fn inspect<R>(&self, read: impl Fn(&[Weak<T>]) -> R) -> R {
        loop {
            let old = self.snapshot();
            let result = read(old.entries());
            if self.0.with(|current| current.same(&old)) {
                return result;
            }
        }
    }
    pub fn insert(&self, target: &Arc<T>) {
        self.update(target, true);
    }
    pub fn remove(&self, target: &Arc<T>) {
        self.update(target, false);
    }
    fn update(&self, target: &Arc<T>, insert: bool) {
        let key = Arc::as_ptr(target);
        loop {
            let old = self.snapshot();
            let matches = |w: &Weak<T>| core::ptr::addr_eq(w.as_ptr(), key);
            if old.entries().iter().any(matches) == insert {
                return;
            }
            let mut live = old
                .entries()
                .iter()
                .filter(|w| !matches(w) && w.strong_count() != 0)
                .cloned()
                .chain(insert.then(|| Arc::downgrade(target)));
            let mut next = match (live.next(), live.next()) {
                (a, None) => Targets::Inline(a),
                (Some(a), Some(b)) => Targets::Several(match live.next() {
                    None => Arc::new([a, b]),
                    Some(c) => [a, b, c].into_iter().chain(live).collect(),
                }),
                _ => unreachable!(),
            };
            if self.0.with(|current| {
                if !current.same(&old) {
                    return false;
                }
                core::mem::swap(current, &mut next);
                true
            }) {
                return;
            }
        }
    }
}

/// An object-local callback or owner. Upgrade only pins the target. Never
/// call it or release the displaced weak allocation under the resident gate.
pub struct WeakTarget<T: ?Sized>(Slot<Option<alloc::sync::Weak<T>>>);
impl<T: ?Sized> Default for WeakTarget<T> {
    fn default() -> Self {
        Self(Slot::default())
    }
}
impl<T: ?Sized> WeakTarget<T> {
    pub fn upgrade(&self) -> Option<Arc<T>> {
        self.0
            .with(|current| current.as_ref().and_then(alloc::sync::Weak::upgrade))
    }
    /// A reclaim pass may skip a contended target without blocking.
    pub fn try_upgrade(&self) -> Option<Arc<T>> {
        self.0
            .try_with(|current| current.as_ref().and_then(alloc::sync::Weak::upgrade))
            .flatten()
    }
    /// Returns true only when installing a different object.
    pub fn bind(&self, target: &Arc<T>) -> bool {
        self.install(target, false)
    }
    pub fn bind_if_expired(&self, target: &Arc<T>) -> bool {
        self.install(target, true)
    }
    fn install(&self, target: &Arc<T>, preserve_live: bool) -> bool {
        let mut next = Some(Arc::downgrade(target));
        self.0.with(|current| {
            if current.as_ref().is_some_and(|old| {
                if preserve_live {
                    old.strong_count() != 0
                } else {
                    old.ptr_eq(next.as_ref().unwrap())
                }
            }) {
                return false;
            }
            core::mem::swap(current, &mut next);
            true
        })
    }
}

pub struct Slot<T>(Gate<T>);

/// One retry owned by an operation. Checking readiness may enter an external
/// provider, so only pin its wait object while holding the local gate. A
/// resubmission may use the very same wait object for a different request.
pub struct RetrySlot<T>(Slot<(u64, Option<T>)>);
impl<T> Default for RetrySlot<T> {
    fn default() -> Self {
        Self(Slot::default())
    }
}
impl<T> RetrySlot<T> {
    pub fn replace(&self, next: T) -> Option<T> {
        self.0.with(|(generation, current)| {
            *generation = generation.wrapping_add(1);
            current.replace(next)
        })
    }
    /// Only clone existing handles or read scalars in the snapshot callback.
    pub fn snapshot<W>(&self, pin: impl FnOnce(&T) -> W) -> Option<W> {
        self.0.with(|(_, current)| current.as_ref().map(pin))
    }
    pub fn take_ready<W>(
        &self,
        pin: impl FnOnce(&T) -> W,
        ready: impl FnOnce(W) -> bool,
    ) -> Option<T> {
        let (selected, wait) = self
            .0
            .with(|(generation, current)| Some((*generation, pin(current.as_ref()?))))?;
        if !ready(wait) {
            return None;
        }
        self.0.with(|(generation, current)| {
            if *generation == selected {
                current.take()
            } else {
                None
            }
        })
    }
}

impl<T> From<T> for Slot<T> {
    fn from(value: T) -> Self {
        Self::new(value)
    }
}
impl<T: Default> Default for Slot<T> {
    fn default() -> Self {
        Self::new(T::default())
    }
}
impl<T> Slot<T> {
    pub fn new(value: T) -> Self {
        Self(Gate::from(value))
    }
    #[inline]
    pub fn get_mut(&mut self) -> &mut T {
        self.0.get_mut()
    }
    #[inline]
    pub fn with<R>(&self, f: impl FnOnce(&mut T) -> R) -> R {
        #[cfg(feature = "hosted")]
        let mut state = self.0.lock();
        #[cfg(not(feature = "hosted"))]
        let mut state = self.0.guard();
        f(&mut *state)
    }
    #[inline]
    fn try_with<R>(&self, f: impl FnOnce(&mut T) -> R) -> Option<R> {
        #[cfg(feature = "hosted")]
        let mut state = self.0.try_lock()?;
        #[cfg(not(feature = "hosted"))]
        let mut state = self.0.try_guard()?;
        Some(f(&mut *state))
    }
    #[inline]
    pub fn replace(&self, value: T) -> T {
        self.with(|slot| core::mem::replace(slot, value))
    }
}
impl<T> Slot<Option<T>> {
    /// Transfer the original value to a single consumer. Cancellation and
    /// completion can race without running its destructor under the gate.
    #[inline]
    pub fn take(&self) -> Option<T> {
        self.with(Option::take)
    }
    /// Opportunistic handoff. A busy owner and an empty slot are both a miss.
    #[inline]
    pub fn try_take(&self) -> Option<T> {
        self.try_with(Option::take).flatten()
    }
}
impl<T: Copy> Slot<T> {
    #[inline]
    pub fn get(&self) -> T {
        self.with(|slot| *slot)
    }
}
impl<T: ?Sized> Slot<alloc::sync::Arc<T>> {
    #[inline]
    pub fn load(&self) -> alloc::sync::Arc<T> {
        self.with(|slot| slot.clone())
    }
}
impl<T: ?Sized> Slot<Option<alloc::sync::Arc<T>>> {
    #[inline]
    pub fn load(&self) -> Option<alloc::sync::Arc<T>> {
        self.with(|slot| slot.clone())
    }
}

impl<S> Slot<S> {
    // A reader keeps an immutable Arc. Usually there is no reader, so edit
    // the unique object in place. Otherwise prepare a private copy outside
    // the short gate. A racing publisher invalidates only the preparation,
    // never the caller's one-shot mutation or its return value.
    fn edit_arc<T: Clone, R>(
        &self,
        locate: fn(&mut S) -> Option<&mut Arc<T>>,
        change: impl FnOnce(&mut T) -> R,
    ) -> Option<R> {
        let mut change = Some(change);
        let mut prepared: Option<(Arc<T>, Arc<T>)> = None;
        loop {
            let previous = self.with(|state| {
                let Some(current) = locate(state) else {
                    return Ok(None);
                };
                if let Some((old, next)) = &mut prepared {
                    if Arc::ptr_eq(current, old) {
                        core::mem::swap(current, next);
                    }
                }
                if let Some(value) = Arc::get_mut(current) {
                    Ok(Some(change.take().unwrap()(value)))
                } else {
                    Err(current.clone())
                }
            });
            match previous {
                Ok(result) => return result,
                Err(pin) => {
                    let private = Arc::new((*pin).clone());
                    prepared = Some((pin, private));
                }
            }
        }
    }
}
impl<T: Clone> Slot<Arc<T>> {
    /// Exchange scalars or prepared handles once. Clone, allocation and
    /// destruction of retired versions run outside the slot. Return displaced
    /// resources from the callback so their destructors also run outside.
    pub fn edit<R>(&self, change: impl FnOnce(&mut T) -> R) -> R {
        self.edit_arc(|value| Some(value), change).unwrap()
    }
}
impl<T: Clone> Slot<Option<Arc<T>>> {
    /// Like Slot::edit, but leave an absent object absent.
    pub fn edit_present<R>(&self, change: impl FnOnce(&mut T) -> R) -> Option<R> {
        self.edit_arc(Option::as_mut, change)
    }
}

/// Published metadata with exactly one structural writer (e.g. the original
/// mm) and independent observers. Use only when updates are serialized by
/// the owner. Concurrent writers need a different admission protocol.
/// Hosted updates its original table in place. Guest readers keep an
/// immutable root; writers clone persistent handles, edit outside the slot
/// and publish the whole version. No node allocation or drop under the gate.
pub struct SingleWriter<T>(
    #[cfg(feature = "hosted")] parking_lot::RwLock<T>,
    #[cfg(not(feature = "hosted"))] Slot<alloc::sync::Arc<T>>,
);
impl<T: Default> Default for SingleWriter<T> {
    fn default() -> Self {
        Self::new(T::default())
    }
}
impl<T> SingleWriter<T> {
    /// Short, nonblocking edit only. No allocation, reclamation or external
    /// callbacks under the gate. A pinned reader or pending publisher forces
    /// the normal out-of-gate copy path. Return None only without mutation.
    #[cfg(not(feature = "hosted"))]
    pub fn try_edit_unique<R>(&self, apply: impl FnOnce(&mut T) -> Option<R>) -> Option<R> {
        self.0.with(|slot| apply(alloc::sync::Arc::get_mut(slot)?))
    }

    pub fn new(value: T) -> Self {
        #[cfg(feature = "hosted")]
        {
            Self(parking_lot::RwLock::new(value))
        }
        #[cfg(not(feature = "hosted"))]
        {
            Self(Slot::new(alloc::sync::Arc::new(value)))
        }
    }
    #[inline]
    pub fn read(&self) -> impl core::ops::Deref<Target = T> + '_ {
        #[cfg(feature = "hosted")]
        {
            self.0.read()
        }
        #[cfg(not(feature = "hosted"))]
        {
            self.0.load()
        }
    }
}
impl<T: Clone> SingleWriter<T> {
    /// Mutate in place when the caller holds exclusive `&mut` access to this
    /// `SingleWriter`, avoiding copy-on-write cloning of persistent structures
    /// when no reader holds a previous snapshot.
    pub fn edit_exclusive(&mut self, apply: impl FnOnce(&mut T)) {
        #[cfg(feature = "hosted")]
        apply(self.0.get_mut());
        #[cfg(not(feature = "hosted"))]
        {
            if let Some(inner) = alloc::sync::Arc::get_mut(self.0.get_mut()) {
                apply(inner);
                return;
            }
            self.edit(apply);
        }
    }
    /// Move the underlying value out in O(1) when exclusively owned, falling
    /// back to cloning if an external reader still holds a snapshot.
    pub fn take_exclusive(&mut self) -> T
    where
        T: Default,
    {
        #[cfg(feature = "hosted")]
        {
            core::mem::take(self.0.get_mut())
        }
        #[cfg(not(feature = "hosted"))]
        {
            if let Some(inner) = alloc::sync::Arc::get_mut(self.0.get_mut()) {
                return core::mem::take(inner);
            }
            self.0.get_mut().as_ref().clone()
        }
    }
    pub fn edit(&self, apply: impl FnOnce(&mut T)) {
        #[cfg(feature = "hosted")]
        apply(&mut *self.0.write());
        #[cfg(not(feature = "hosted"))]
        {
            use alloc::sync::Arc;
            let previous = self.0.load();
            let mut next = previous.as_ref().clone();
            apply(&mut next);
            let mut prepared = Some(Arc::new(next));
            let published = self.0.with(|slot| {
                if !Arc::ptr_eq(slot, &previous) {
                    return false;
                }
                core::mem::swap(slot, prepared.as_mut().unwrap());
                true
            });
            assert!(published, "overlapping structural writers");
        }
    }
}

/// Multi-writer metadata. Edits and observations must be repeatable and
/// independent of other locks. Never perform admission, I/O, wakeups or
/// accounting in them. Hosted retains its in-place table. Guest prepares
/// a private replacement and validates the pinned version before publication.
/// Empty objects (including every untouched physical page) need no allocation.
#[derive(Default)]
pub struct Catalog<T>(
    #[cfg(feature = "hosted")] parking_lot::RwLock<T>,
    #[cfg(not(feature = "hosted"))] Slot<Option<alloc::sync::Arc<T>>>,
);

impl<T> Catalog<T> {
    /// Fill an unpublished catalog from already prepared storage.
    pub fn get_unique_mut(&mut self) -> Option<&mut T> {
        #[cfg(feature = "hosted")]
        {
            Some(self.0.get_mut())
        }
        #[cfg(not(feature = "hosted"))]
        {
            Arc::get_mut(self.0.get_mut().as_mut()?)
        }
    }

    /// Short, nonblocking edit only. No allocation, reclamation or external
    /// callbacks under the gate. A pinned reader or pending publisher forces
    /// the normal out-of-gate copy path. Return None only without mutation.
    #[cfg(not(feature = "hosted"))]
    pub fn try_edit_unique<R>(&self, apply: impl FnOnce(&mut T) -> Option<R>) -> Option<R> {
        self.0
            .with(|slot| apply(alloc::sync::Arc::get_mut(slot.as_mut()?)?))
    }

    pub fn new(value: T) -> Self {
        #[cfg(feature = "hosted")]
        {
            Self(parking_lot::RwLock::new(value))
        }
        #[cfg(not(feature = "hosted"))]
        {
            Self(Slot::new(Some(alloc::sync::Arc::new(value))))
        }
    }
}
impl<T: Default> Catalog<T> {
    #[cfg(not(feature = "hosted"))]
    fn same(a: &Option<alloc::sync::Arc<T>>, b: &Option<alloc::sync::Arc<T>>) -> bool {
        match (a, b) {
            (Some(a), Some(b)) => alloc::sync::Arc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        }
    }

    /// Validate after reading as an observer may sample live atomic counters
    /// whose contributions are folded into the next version on removal.
    pub fn inspect<R>(&self, read: impl Fn(&T) -> R) -> R {
        #[cfg(feature = "hosted")]
        {
            read(&self.0.read())
        }
        #[cfg(not(feature = "hosted"))]
        loop {
            let old = self.0.load();
            let result = match &old {
                Some(value) => read(value),
                None => read(&T::default()),
            };
            if self.0.with(|current| Self::same(current, &old)) {
                return result;
            }
        }
    }
}
impl<T: Clone + Default> Catalog<T> {
    /// Consume one stable snapshot after releasing the object gate. Unlike
    /// inspect, this callback is never replayed and may notify other objects.
    /// Resident versions are already immutable, so pin the original snapshot.
    pub fn with_snapshot<R>(&self, consume: impl FnOnce(&T) -> R) -> R {
        #[cfg(feature = "hosted")]
        {
            let snapshot = self.0.read().clone();
            consume(&snapshot)
        }
        #[cfg(not(feature = "hosted"))]
        {
            let snapshot = self.0.load();
            match snapshot.as_deref() {
                Some(value) => consume(value),
                None => consume(&T::default()),
            }
        }
    }

    pub fn edit<R>(&self, apply: impl Fn(&mut T) -> R) -> R {
        self.edit_and_publish(apply, |_| {})
    }

    /// Commit related state on two distinct objects in caller-defined order.
    /// Use the same order for all nested access (e.g. directory before object).
    /// Like edit_with_commit, apply may replay and must not change anything
    /// outside the supplied versions. Publish only a scalar from the winner.
    pub fn edit_pair<U: Clone + Default, R>(
        &self,
        second: &Catalog<U>,
        apply: impl Fn(&mut T, &mut U) -> R,
        publish: impl FnOnce(&R),
    ) -> R {
        #[cfg(feature = "hosted")]
        {
            let mut first = self.0.write();
            let mut other = second.0.write();
            let result = apply(&mut first, &mut other);
            publish(&result);
            result
        }
        #[cfg(not(feature = "hosted"))]
        {
            let mut publish = Some(publish);
            loop {
                // The edit may rely on invariants spanning both inputs, even
                // in a losing attempt. Pin the pair at one point in time.
                let Some((a, b)) = self
                    .0
                    .with(|first| second.0.try_with(|other| (first.clone(), other.clone())))
                else {
                    continue;
                };
                let mut left = a.as_deref().cloned().unwrap_or_default();
                let mut right = b.as_deref().cloned().unwrap_or_default();
                let result = apply(&mut left, &mut right);
                let mut left = Some(Arc::new(left));
                let mut right = Some(Arc::new(right));
                // Never spin on a second gate while preemption is disabled.
                // Stale versions and all destructors stay outside both gates.
                let done = self.0.with(|first| {
                    Self::same(first, &a)
                        && second.0.try_with(|other| {
                            if !Catalog::same(other, &b) {
                                return false;
                            }
                            core::mem::swap(first, &mut left);
                            core::mem::swap(other, &mut right);
                            publish.take().unwrap()(&result);
                            true
                        }) == Some(true)
                });
                if done {
                    return result;
                }
            }
        }
    }

    /// Only a scalar mirror of the committed value may be written by
    /// `publish`. It runs exactly once, under the same short publication gate.
    pub fn edit_and_publish<R>(&self, apply: impl Fn(&mut T) -> R, publish: impl FnOnce(&T)) -> R {
        self.edit_with_commit(apply, |value, _| publish(value))
    }

    /// Publish a scalar from the winning edit, including a bit on a displaced
    /// object. Failed preparations must never invalidate an object. Return the
    /// original handle in R so its destruction runs after the publication gate.
    pub fn edit_with_commit<R>(
        &self,
        apply: impl Fn(&mut T) -> R,
        publish: impl FnOnce(&T, &R),
    ) -> R {
        #[cfg(feature = "hosted")]
        {
            let mut value = self.0.write();
            let result = apply(&mut value);
            publish(&value, &result);
            result
        }
        #[cfg(not(feature = "hosted"))]
        {
            let mut publish = Some(publish);
            loop {
                let old = self.0.load();
                let mut next = old.as_deref().cloned().unwrap_or_default();
                let result = apply(&mut next);
                let mut prepared = Some(alloc::sync::Arc::new(next));
                if self.0.with(|current| {
                    if !Self::same(current, &old) {
                        return false;
                    }
                    core::mem::swap(current, &mut prepared);
                    publish.take().unwrap()(current.as_deref().unwrap(), &result);
                    true
                }) {
                    return result;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use crate::intervals::Regions;
    use alloc::sync::Arc;
    #[test]
    fn weak_members_promote_prune_and_demote_without_invalidating_readers() {
        let set = WeakSet::default();
        let first = Arc::new(1);
        let other = Arc::new(2);
        let last = Arc::new(3);
        set.insert(&first);
        set.insert(&first);
        assert!(matches!(set.snapshot(), Targets::Inline(Some(_))));
        set.insert(&other);
        set.with_snapshot(|members| {
            set.insert(&last);
            assert_eq!(set.inspect(|m| m.len()), 3);
            drop(other);
            set.remove(&first);
            assert_eq!(members.len(), 2);
            assert!(members[1].upgrade().is_none());
            assert!(matches!(set.snapshot(), Targets::Inline(Some(_))));
        });
        assert_eq!(Arc::weak_count(&first), 0);
        set.remove(&last);
        assert_eq!(Arc::weak_count(&last), 0);
        assert!(matches!(set.snapshot(), Targets::Inline(None)));
    }
    #[test]
    fn concurrent_weak_registration_keeps_each_live_identity_once() {
        let set = WeakSet::default();
        let owners = core::array::from_fn::<_, 8, _>(Arc::new);
        std::thread::scope(|scope| {
            for owner in &owners {
                let set = &set;
                scope.spawn(move || {
                    for _ in 0..100 {
                        set.insert(owner);
                        set.remove(owner);
                    }
                    set.insert(owner);
                });
            }
        });
        set.inspect(|entries| {
            assert_eq!(entries.len(), owners.len());
            for owner in &owners {
                assert_eq!(Arc::weak_count(owner), 1);
            }
        });
    }
    #[cfg(not(feature = "hosted"))]
    #[test]
    fn pinned_page_directories_force_private_publication() {
        let pages = SingleWriter::new(1);
        let old = pages.read();
        assert!(pages.try_edit_unique::<()>(|_| panic!()).is_none());
        pages.edit(|current| *current = 2);
        assert_eq!(*old, 1);
        assert_eq!(pages.try_edit_unique(|n| Some(*n)), Some(2));

        let catalog = Catalog::new(3);
        catalog.with_snapshot(|old| {
            assert!(catalog.try_edit_unique::<()>(|_| panic!()).is_none());
            catalog.edit(|current| *current = 4);
            assert_eq!(*old, 3);
        });
        assert_eq!(catalog.try_edit_unique(|n| Some(*n)), Some(4));
    }

    #[test]
    fn opportunistic_transfer_never_waits_or_duplicates_an_owner() {
        let slot = Slot::new(Some(17));
        slot.with(|owner| {
            assert_eq!(slot.try_take(), None);
            assert_eq!(*owner, Some(17));
        });
        let start = std::sync::Barrier::new(4);
        std::thread::scope(|scope| {
            let peers = core::array::from_fn::<_, 4, _>(|_| {
                scope.spawn(|| {
                    start.wait();
                    slot.try_take()
                })
            });
            let owners: alloc::vec::Vec<_> = peers
                .into_iter()
                .filter_map(|peer| peer.join().unwrap())
                .collect();
            assert_eq!(owners, [17]);
        });
        assert_eq!(slot.take(), None);
    }

    #[test]
    fn retry_probe_reentry_and_competing_consumers_keep_the_new_request() {
        let retries = RetrySlot::default();
        let wait = Arc::new(1);
        assert!(retries.replace((wait.clone(), 1)).is_none());
        let lost = retries.take_ready(
            |r| r.0.clone(),
            |probe| {
                assert!(Arc::ptr_eq(&probe, &wait));
                assert_eq!(retries.replace((wait.clone(), 2)).unwrap().1, 1);
                true
            },
        );
        assert!(lost.is_none());
        assert!(retries.take_ready(|r| r.1, |_| false).is_none());
        assert_eq!(retries.snapshot(|r| r.1), Some(2));
        let both = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            let claim = || {
                retries
                    .take_ready(
                        |r| r.1,
                        |_| {
                            both.wait();
                            true
                        },
                    )
                    .map(|r| r.1)
            };
            let other = scope.spawn(claim);
            let here = claim();
            let there = other.join().unwrap();
            assert_ne!(here, there);
            assert_eq!(here.or(there), Some(2));
        });
        assert!(retries.snapshot(|r| r.1).is_none());
    }
    #[test]
    fn weak_targets_rebind_after_expiry_and_reclaim_skips_an_active_slot() {
        let slot = WeakTarget::default();
        let first = Arc::new(1);
        let second = Arc::new(2);
        assert!(slot.bind(&first));
        assert!(!slot.bind(&first));
        assert!(!slot.bind_if_expired(&second));
        slot.0.with(|_| assert!(slot.try_upgrade().is_none()));
        assert_eq!(*slot.try_upgrade().unwrap(), 1);
        drop(first);
        assert!(slot.upgrade().is_none());
        assert!(slot.bind_if_expired(&second));
        assert_eq!(*slot.upgrade().unwrap(), 2);
        assert_eq!(Arc::strong_count(&second), 1);
    }
    #[test]
    fn a_publish_during_clone_supersedes_the_private_copy() {
        struct Value(u32, alloc::sync::Weak<Slot<Arc<Value>>>);
        impl Clone for Value {
            fn clone(&self) -> Self {
                if let Some(slot) = self.1.upgrade() {
                    slot.replace(Arc::new(Value(7, Default::default())));
                }
                Self(self.0, self.1.clone())
            }
        }
        let slot = Arc::new_cyclic(|weak| Slot::new(Arc::new(Value(3, weak.clone()))));
        let pinned = slot.load();
        slot.edit(|value| value.0 += 1);
        assert_eq!(pinned.0, 3);
        assert_eq!(slot.load().0, 8);
    }
    #[test]
    fn pinned_edits_clone_outside_the_gate_and_do_not_replay_commits() {
        use core::sync::atomic::{AtomicUsize, Ordering::Relaxed};
        let edits = AtomicUsize::new(0);
        let versions = Slot::new(Arc::new(0usize));
        let initial = versions.load();
        let start = std::sync::Barrier::new(6);
        std::thread::scope(|scope| {
            for _ in 0..6 {
                scope.spawn(|| {
                    start.wait();
                    for _ in 0..256 {
                        let pinned = versions.load();
                        let before = *pinned;
                        versions.edit(|counter| {
                            assert_eq!(*counter, edits.fetch_add(1, Relaxed));
                            *counter += 1;
                        });
                        assert_eq!(*pinned, before);
                    }
                });
            }
        });
        assert_eq!(*initial, 0);
        assert_eq!(*versions.load(), 6 * 256);
        let absent: Slot<Option<Arc<u32>>> = Slot::default();
        assert_eq!(absent.edit_present(|_| panic!()), None::<()>);
        absent.replace(Some(Arc::new(4)));
        let pin = absent.load().unwrap();
        assert_eq!(absent.edit_present(|v| core::mem::replace(v, 8)), Some(4));
        assert_eq!(*pin, 4);
        assert_eq!(*absent.load().unwrap(), 8);
    }
    #[test]
    fn snapshot_callbacks_can_edit_the_same_catalog_without_replay() {
        let table = Catalog::new(3u64);
        table.with_snapshot(|snapshot| {
            table.edit(|value| *value += 4);
            assert_eq!(*snapshot, 3);
        });
        assert_eq!(table.inspect(|value| *value), 7);
    }
    #[test]
    fn competing_edits_commit_once_and_publish_in_order() {
        use core::sync::atomic::{AtomicUsize, Ordering::Relaxed};
        let commits = AtomicUsize::new(0);
        let table = Catalog::<usize>::default();
        let start = std::sync::Barrier::new(8);
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    start.wait();
                    for _ in 0..512 {
                        let own = table.edit_and_publish(
                            |n| {
                                *n += 1;
                                *n
                            },
                            |n| assert_eq!(commits.fetch_add(1, Relaxed) + 1, *n),
                        );
                        assert!(table.inspect(|n| *n) >= own);
                    }
                });
            }
        });
        assert_eq!(commits.into_inner(), 4096);
        assert_eq!(table.inspect(|n| *n), 4096);
    }
    #[test]
    fn paired_publication_preserves_independent_writes_and_commits_once() {
        use core::sync::atomic::{AtomicUsize, Ordering::Relaxed};
        let left = Catalog::new(0usize);
        let right = Catalog::new((0usize, 0usize));
        let commits = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    for _ in 0..256 {
                        left.edit_pair(
                            &right,
                            |a, b| {
                                assert_eq!(*a, b.0);
                                *a += 1;
                                b.0 += 1;
                                *a
                            },
                            |n| assert_eq!(commits.fetch_add(1, Relaxed) + 1, *n),
                        );
                    }
                });
            }
            scope.spawn(|| {
                for _ in 0..512 {
                    right.edit(|b| b.1 += 1);
                }
            });
        });
        assert_eq!(commits.into_inner(), 1024);
        assert_eq!(left.inspect(|a| *a), 1024);
        assert_eq!(right.inspect(|b| *b), (1024, 512));
    }
    #[test]
    fn publication_never_tears_index_and_generation() {
        let view = Arc::new(SingleWriter::new((Regions::default(), 0_u64)));
        let start = std::sync::Barrier::new(5);
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    start.wait();
                    for _ in 0..8192 {
                        let published = view.read();
                        assert_eq!(published.0.bytes(), published.1);
                        assert_eq!(published.0.count() as u64, published.1);
                    }
                });
            }
            start.wait();
            for k in 0..2048 {
                view.edit(|(tree, version)| {
                    tree.replace(2 * k, 2 * k + 1, Some(1u8));
                    *version += 1;
                });
            }
        });
        assert_eq!(view.read().0.bytes(), 2048);
    }
    #[cfg(not(feature = "hosted"))]
    #[test]
    fn readers_keep_the_old_root_across_publication() {
        let tree = SingleWriter::new(Regions::<u8>::default());
        tree.edit(|t| t.replace(0, 4096, Some(1)));
        let retained = tree.read();
        tree.edit(|t| {
            assert!(!crate::spin::current().disabled());
            t.replace(0, 4096, Some(3));
            assert_eq!(tree.read().at(0), Some(1));
        });
        assert_eq!(retained.at(0), Some(1));
        assert_eq!(tree.read().at(0), Some(3));
    }
}
