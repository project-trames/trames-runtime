// SPDX-License-Identifier: GPL-3.0-or-later
//! Short, object-local state exchanges. A callback can only inspect resident
//! scalars, clone existing references or move prepared values. Return the
//! previous value to the caller for destruction after unlocking. Never call
//! a provider, wait for a byte guard or allocate under this lock.
#[cfg(not(feature = "hosted"))]
use crate::{queue::Gate, Lock};
#[cfg(feature = "hosted")]
use parking_lot::Mutex as Gate;

pub struct Slot<T>(Gate<T>);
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
    pub fn with<R>(&self, f: impl FnOnce(&mut T) -> R) -> R {
        #[cfg(feature = "hosted")]
        let mut state = self.0.lock();
        #[cfg(not(feature = "hosted"))]
        let mut state = self.0.guard();
        f(&mut *state)
    }
    #[inline]
    pub fn replace(&self, value: T) -> T {
        self.with(|slot| core::mem::replace(slot, value))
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

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use crate::intervals::Regions;
    use alloc::sync::Arc;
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
