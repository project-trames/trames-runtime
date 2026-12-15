// SPDX-License-Identifier: GPL-3.0-or-later
//! Physical slots for frozen worker epochs. Retained observations always own
//! the original allocation even after replacement at the same address.
use super::{host, P, WINDOW};
use alloc::sync::Arc;

pub(crate) struct Slot {
    pub(crate) owner: Arc<host::Mapping>,
    pub(crate) offset: usize,
    fresh: bool,
}
impl Slot {
    pub fn new(owner: Arc<host::Mapping>, offset: usize, fresh: bool) -> Arc<Self> {
        owner.retain_slot(offset);
        Arc::new(Self {
            owner,
            offset,
            fresh,
        })
    }
    pub fn pointer(&self) -> *mut u8 {
        self.owner.kernel.as_ptr().wrapping_add(self.offset)
    }
    pub fn initialize(&self, bytes: &[u8; P]) {
        // SAFETY: Pool returns a new slot only when no earlier owner can still
        // observe its bytes. Initialization finishes before frame publication.
        unsafe {
            core::ptr::copy_nonoverlapping(bytes.as_ptr(), self.pointer(), P);
        }
    }
    pub fn initialize_zero(&self) {
        if !self.fresh {
            self.initialize(&[0; P]);
        }
    }
}
impl Drop for Slot {
    fn drop(&mut self) {
        self.owner.release_slot(self.offset);
    }
}

// With a single frame per allocation there is no peer slot to share a
// window with. The last owner releases it directly to the frame allocator.
#[cfg(not(any(unix, windows)))]
#[derive(Default, Clone)]
pub(crate) struct Pool;
#[cfg(not(any(unix, windows)))]
impl Pool {
    pub fn prune(&self) {}
    pub fn slot(&self, _space: u64, _address: u64) -> Option<Arc<Slot>> {
        const {
            assert!(WINDOW == P);
        }
        Some(Slot::new(Arc::new(host::Mapping::new()?), 0, true))
    }
}

#[cfg(any(unix, windows))]
pub(crate) use windows::Pool;
#[cfg(any(unix, windows))]
mod windows {
    use super::*;
    use alloc::{boxed::Box, collections::BTreeMap, sync::Weak, vec};
    use parking_lot::Mutex;
    #[derive(Default)]
    struct PhysicalWindow {
        owner: Weak<host::Mapping>,
        slots: Box<[Weak<Slot>]>,
        used: Box<[bool]>,
    }
    type Windows = BTreeMap<(u64, u64), Arc<Mutex<PhysicalWindow>>>;
    #[derive(Clone, Default)]
    pub(crate) struct Pool {
        windows: Arc<Mutex<Windows>>,
    }
    impl Pool {
        pub fn prune(&self) {
            self.windows.lock().retain(|_, window| {
                // A pending slot request keeps its window registered even before
                // allocation. Never wait for host mapping while holding membership.
                Arc::strong_count(window) != 1
                    || window
                        .try_lock()
                        .is_none_or(|window| window.owner.strong_count() != 0)
            });
        }
        pub fn slot(&self, space: u64, address: u64) -> Option<Arc<Slot>> {
            let base = address & !(WINDOW as u64 - 1);
            let offset = (address - base) as usize;
            let window = self
                .windows
                .lock()
                .entry((space, base))
                .or_default()
                .clone();
            let mut entry = window.lock();
            if entry.slots.is_empty() {
                entry.slots = (0..WINDOW / P).map(|_| Weak::new()).collect();
                entry.used = vec![false; WINDOW / P].into_boxed_slice();
            }
            let owner = match entry
                .owner
                .upgrade()
                .filter(|_| entry.slots[offset / P].strong_count() == 0)
            {
                Some(owner) => owner,
                None => {
                    let owner = Arc::new(host::Mapping::new()?);
                    entry.owner = Arc::downgrade(&owner);
                    entry.slots.fill_with(Weak::new);
                    entry.used.fill(false);
                    owner
                }
            };
            let slot = Slot::new(owner, offset, !entry.used[offset / P]);
            entry.used[offset / P] = true;
            entry.slots[offset / P] = Arc::downgrade(&slot);
            Some(slot)
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use alloc::vec::Vec;
        #[test]
        fn executor_pools_share_windows_without_reusing_live_slots() {
            let pool = Pool::default();
            let start = Arc::new(std::sync::Barrier::new(4));
            let joins: Vec<_> = (0..4)
                .map(|index| {
                    let pool = pool.clone();
                    let start = start.clone();
                    std::thread::spawn(move || {
                        start.wait();
                        let slot = pool.slot(1, (index * P) as u64).unwrap();
                        slot.initialize(&[index as u8 + 1; P]);
                        slot
                    })
                })
                .collect();
            let slots: Vec<_> = joins.into_iter().map(|join| join.join().unwrap()).collect();
            for (index, slot) in slots.iter().enumerate() {
                assert!(Arc::ptr_eq(&slot.owner, &slots[0].owner));
                // SAFETY: retained test slots have disjoint initialized storage.
                assert_eq!(unsafe { slot.pointer().read() }, index as u8 + 1);
            }
            let replacement = pool.clone().slot(1, 0).unwrap();
            assert!(!Arc::ptr_eq(&replacement.owner, &slots[0].owner));
            replacement.initialize(&[42; P]);
            // SAFETY: both live generations retain their own initialized storage.
            assert_eq!(unsafe { slots[0].pointer().read() }, 1);
            assert_eq!(unsafe { replacement.pointer().read() }, 42);
        }

        #[test]
        fn pruning_and_other_spaces_do_not_wait_for_an_allocating_window() {
            let pool = Pool::default();
            let window = Arc::new(Mutex::new(PhysicalWindow::default()));
            pool.windows.lock().insert((1, 0), window.clone());
            let held = window.lock();
            let remote = pool.clone();
            let (tx, rx) = std::sync::mpsc::channel();
            let join = std::thread::spawn(move || {
                remote.prune();
                let slot = remote.slot(2, 0).unwrap();
                tx.send(slot).unwrap();
            });
            let slot = rx.recv_timeout(core::time::Duration::from_secs(5)).unwrap();
            join.join().unwrap();
            assert!(Arc::ptr_eq(&pool.windows.lock()[&(1, 0)], &window));
            drop(held);
            drop(window);
            pool.prune();
            assert!(!pool.windows.lock().contains_key(&(1, 0)));
            assert!(pool.windows.lock().contains_key(&(2, 0)));
            drop(slot);
            pool.prune();
            assert!(pool.windows.lock().is_empty());
        }

        #[test]
        fn a_reused_worker_slot_zeroes_retired_data() {
            let pool = Pool::default();
            let first = pool.slot(1, 0x40000).unwrap();
            first.initialize(&[42; P]);
            let peer = pool.slot(1, 0x41000).unwrap();
            let owner = first.owner.clone();
            drop(first);
            let reused = pool.slot(1, 0x40000).unwrap();
            assert!(Arc::ptr_eq(&reused.owner, &owner));
            assert!(!reused.fresh);
            reused.initialize_zero();
            // SAFETY: retained exclusive unpublished test slots.
            assert!(unsafe { core::slice::from_raw_parts(reused.pointer(), P) }
                .iter()
                .all(|&b| b == 0));
            peer.initialize_zero();
        }
    }
}
