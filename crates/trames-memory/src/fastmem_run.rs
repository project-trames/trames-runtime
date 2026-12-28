// SPDX-License-Identifier: GPL-3.0-or-later
//! One write grant for a previously untouched, paid anonymous extent.
//! No per-page handles exist until a consumer needs a stable byte identity.
use super::*;

const PAGE: usize = crate::PAGE_SIZE as usize;

enum Phase {
    Pending,
    Bound(usize),
    Retired,
}

struct State {
    phase: Phase,
    slot: Option<Slot>,
    // Split only on the first individual page transfer or partial unmap.
    // Competing candidates pin the same slot through publication.
    pieces: Vec<Option<Arc<Slot>>>,
}

impl State {
    fn retire(&mut self) {
        if let Phase::Bound(target) = self.phase {
            Alias::retire_range(target, self.slot.as_ref().unwrap().len);
        }
        self.phase = Phase::Retired;
    }

    fn split(&mut self) {
        if let Some(mut slot) = self.slot.take() {
            self.pieces = (0..slot.len)
                .step_by(PAGE)
                .map(|i| {
                    Some(Arc::new(Slot {
                        slab: slot.slab.clone(),
                        offset: slot.offset + i,
                        len: PAGE,
                    }))
                })
                .collect();
            slot.len = 0;
        }
    }
}

pub(crate) struct RunStorage {
    state: Mutex<State>,
    len: usize,
}

/// Exclusive ownership of a window interval. Losing the handle always
/// withdraws the interval before the arena can be reused.
pub struct FastmemBlock(Arc<RunStorage>);

impl RunStorage {
    pub(crate) fn new(
        allocator: &mut FastmemAllocator,
        base: u64,
        len: usize,
    ) -> Option<Arc<Self>> {
        let slot = allocator.allocate_slot(base, len).ok()?;
        Some(Arc::new(Self {
            state: Mutex::new(State {
                phase: Phase::Pending,
                slot: Some(slot),
                pieces: Vec::new(),
            }),
            len,
        }))
    }

    // SAFETY: the caller has published this exact storage in the mm, owns
    // a fresh reservation interval and keeps it alive until the handle drops.
    pub(crate) unsafe fn bind(self: &Arc<Self>, target: usize) -> Option<FastmemBlock> {
        let mut state = self.state.lock().unwrap();
        if !matches!(state.phase, Phase::Pending) {
            return None; // a host access won the race with the installer
        }
        let slot = state.slot.as_ref().unwrap();
        let source = slot.slab.allocation.pointer + slot.offset;
        // SAFETY: one contiguous shared slot, paid before installation.
        if !unsafe { crate::mmu::host::clone_alias(source as *mut _, target as *mut _, self.len) } {
            state.phase = Phase::Retired;
            return None;
        }
        state.phase = Phase::Bound(target);
        Some(FastmemBlock(self.clone()))
    }

    pub(crate) fn page(&self, offset: usize) -> Option<Arc<dyn HardwareStorage>> {
        let mut state = self.state.lock().unwrap();
        // No raw pointer, COW source, exclusive or borrow can escape while
        // the coarse write grant is live. Retired runs never bind again.
        state.retire();
        state.split();
        let piece = state.pieces.get(offset / PAGE)?.clone()?;
        drop(state);
        let slab = piece.slab.clone();
        let pointer = slab.allocation.pointer + piece.offset;
        // SAFETY: this candidate pins the exact subslot. Only the winning
        // Store publication can expose a gate and access the bytes.
        let mapping = unsafe { SharedMapping::from_allocation(pointer as *mut u8, PAGE, piece) };
        Some(Arc::new(FastmemStorage {
            mapping,
            gate: Arc::default(),
            slab: Some(slab),
        }))
    }

    // Only a committed detach or page transfer can release this ownership.
    pub(crate) fn release(&self, offset: usize, len: usize) {
        let mut state = self.state.lock().unwrap();
        state.retire();
        if len == self.len {
            let slot = state.slot.take();
            let pieces = core::mem::take(&mut state.pieces);
            drop(state);
            drop((slot, pieces));
        } else {
            state.split();
            for slot in &mut state.pieces[offset / PAGE..(offset + len) / PAGE] {
                *slot = None;
            }
        }
    }
}

impl FastmemBlock {
    pub fn byte_len(&self) -> usize {
        self.0.len
    }

    pub fn active(&self) -> bool {
        matches!(self.0.state.lock().unwrap().phase, Phase::Bound(_))
    }

    /// # Safety
    /// The current mm read scope covers this RW grant. Source bytes are
    /// disjoint from the reservation and any alias of the guest range.
    pub unsafe fn try_write_split(&self, offset: usize, bytes: &[u8]) -> bool {
        if bytes.is_empty() || bytes.len() > 64 || offset > self.0.len - bytes.len() {
            return false;
        }
        let Ok(state) = self.0.state.try_lock() else {
            return false;
        };
        let Phase::Bound(target) = state.phase else {
            return false;
        };
        // SAFETY: the same grant pins both pages throughout the raw store.
        unsafe { crate::raw::copy(bytes.as_ptr(), (target + offset) as *mut u8, bytes.len()) };
        true
    }
}

impl Drop for FastmemBlock {
    fn drop(&mut self) {
        self.0.state.lock().unwrap().retire();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unaligned_slot_runs_cannot_overlap_and_split_pages_survive_reuse() {
        if crate::host_mapping_granule() != PAGE {
            return;
        }
        let mut allocator = FastmemAllocator::default();
        let start = 63 * PAGE;
        let run = RunStorage::new(&mut allocator, start as u64, 66 * PAGE).unwrap();
        let slab = allocator.next.slab.upgrade().unwrap();
        for offset in [62, 63, 64, 100, 127, 128] {
            assert!(slab.take_at(offset * PAGE, 2 * PAGE).is_none());
        }
        assert!(slab.take_at(62 * PAGE, PAGE).is_some());
        assert!(slab.take_at(129 * PAGE, PAGE).is_some());
        let page = run.page(PAGE).unwrap();
        let other = run.page(PAGE).unwrap();
        assert_eq!(page.pointer(), other.pointer());
        run.release(PAGE, PAGE);
        assert!(run.page(PAGE).is_none());
        drop(run);
        assert!(slab.take_at(start, PAGE).is_some());
        assert!(slab.take_at(start + PAGE, PAGE).is_none());
        drop(other);
        // SAFETY: the winning subslot is still pinned, without any aliases.
        unsafe { page.pointer().write_volatile(74) };
        drop(page);
        let reused = slab.take_at(start + PAGE, PAGE).unwrap();
        let pointer = slab.allocation.pointer + reused.offset;
        assert_eq!(unsafe { (pointer as *const u8).read_volatile() }, 0);
    }

    #[test]
    fn first_individual_access_cancels_or_withdraws_a_racing_install() {
        if crate::host_mapping_granule() != PAGE {
            return;
        }
        let window = crate::FastmemReservation::new(33).unwrap();
        let target = window.base();
        let mut allocator = FastmemAllocator::default();
        let barrier = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            for _ in 0..32 {
                let run = RunStorage::new(&mut allocator, 0, 16 * PAGE).unwrap();
                let peer = scope.spawn({
                    let run = run.clone();
                    let barrier = &barrier;
                    move || {
                        barrier.wait();
                        run.page(3 * PAGE).unwrap()
                    }
                });
                barrier.wait();
                // SAFETY: the whole interval is reserved by this test and
                // only this thread installs or recycles its arena alias.
                let stale = unsafe { run.bind(target) };
                let _page = peer.join().unwrap();
                assert!(stale.as_ref().is_none_or(|h| !h.active()));
                assert!(unsafe { run.bind(target) }.is_none());
                let next = RunStorage::new(&mut allocator, 0, 16 * PAGE).unwrap();
                let live = unsafe { next.bind(target) }.unwrap();
                drop(stale);
                // SAFETY: stale teardown cannot affect the new grant.
                unsafe { (target as *mut u8).write_volatile(84) };
                drop(live);
                let owner = next.page(0).unwrap();
                assert_eq!(unsafe { owner.pointer().read_volatile() }, 84);
            }
        });
    }
}
