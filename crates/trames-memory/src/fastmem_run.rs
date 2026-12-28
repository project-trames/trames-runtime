// SPDX-License-Identifier: GPL-3.0-or-later
//! One write grant for a previously untouched, paid anonymous extent.
//! No per-page handles exist until a consumer needs a stable byte identity.
use super::*;

const PAGE: usize = crate::PAGE_SIZE as usize;

enum Phase {
    Pending,
    Alias(usize),
    Direct(usize),
    Retired,
}
impl Phase {
    fn target(&self) -> Option<usize> {
        match *self {
            Self::Alias(target) | Self::Direct(target) => Some(target),
            _ => None,
        }
    }
}

struct State {
    phase: Phase,
    slot: Option<Slot>,
    // Split only on the first individual page transfer or partial unmap.
    // Competing candidates pin the same slot through publication.
    pieces: Vec<Option<Arc<Slot>>>,
}

impl State {
    fn retire(&mut self, preserve: bool) {
        if let Some(target) = self.phase.target() {
            let slot = self.slot.as_mut().unwrap();
            let direct = matches!(self.phase, Phase::Direct(_));
            if direct && preserve {
                // The state lock excludes installers, not native workers.
                // Withdraw CPU writes and complete the host TLB shootdown
                // before copying. Faulting writers retry through this same
                // state. Readers may continue to see the frozen source.
                let source = target as *mut libc::c_void;
                assert_eq!(
                    unsafe { libc::mprotect(source, slot.len, libc::PROT_READ) },
                    0,
                    "failed to drain fastmem writers"
                );
                let destination = slot.slab.allocation.pointer + slot.offset;
                // SAFETY: no host pointer or page gate has escaped. The
                // disjoint reserved slot is writable and still unexposed.
                unsafe { crate::raw::copy(source.cast(), destination as *mut u8, slot.len) };
            }
            Alias::retire_range(target, slot.len);
            if direct && !preserve {
                // The whole anonymous mapping died without ever exporting
                // a subpage. The standby slot still contains only zeroes.
                slot.slab.unreserve(slot.offset, slot.len);
                slot.len = 0;
            }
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

pub(crate) enum Installation {
    Granted(FastmemBlock),
    // A subpage escaped or the target may already contain guest writes.
    Retained,
    // No guest bytes were ever exposed. An intact extent can be refunded.
    Refused,
}

impl RunStorage {
    pub(crate) fn new(
        allocator: &mut FastmemAllocator,
        base: u64,
        len: usize,
    ) -> Option<Arc<Self>> {
        // Reserve only virtual slab offsets. Even under pressure we must
        // be able to retire a direct interval without allocating a new VMA.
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
    pub(crate) unsafe fn bind(self: &Arc<Self>, target: usize) -> Installation {
        let mut state = self.state.lock().unwrap();
        if !matches!(state.phase, Phase::Pending) {
            return Installation::Retained; // a host access won the race with the installer
        }
        // A first short run uses the shared slab. After sustained scanning,
        // make the original anonymous, zero-filled reservation the primary
        // storage. No physical slab page is touched and no alias is cloned.
        if self.len >= 256 * 1024 {
            state.phase = Phase::Direct(target);
            if unsafe {
                libc::mprotect(
                    target as *mut _,
                    self.len,
                    libc::PROT_READ | libc::PROT_WRITE,
                )
            } != 0
            {
                // A partial protection change could have let another worker
                // write. Keep those bytes through the ordinary withdrawal.
                state.retire(true);
                return Installation::Retained;
            }
            // Only a sustained scan can earn a full aligned window. It is
            // already charged in full. Allow the host to satisfy its first
            // touch with a huge page, without touching or populating it here.
            if self.len == WINDOW && target.is_multiple_of(WINDOW) {
                // SAFETY: this grant still owns every byte of the window.
                // Unsupported advice leaves the ordinary mapping usable.
                unsafe { libc::madvise(target as *mut _, WINDOW, libc::MADV_HUGEPAGE) };
            }
            return Installation::Granted(FastmemBlock(self.clone()));
        }
        let slot = state.slot.as_ref().unwrap();
        let source = slot.slab.allocation.pointer + slot.offset;
        // SAFETY: one contiguous shared slot, paid before installation.
        if !unsafe { crate::mmu::host::clone_alias(source as *mut _, target as *mut _, self.len) } {
            // A failed mremap need not leave the reservation intact.
            Alias::retire_range(target, self.len);
            state.phase = Phase::Retired;
            return Installation::Refused;
        }
        state.phase = Phase::Alias(target);
        Installation::Granted(FastmemBlock(self.clone()))
    }

    // A short checked CPU operand has no need for a stable page identity.
    // The caller provides the mapping scope. The state lock prevents a
    // concurrent withdrawal until the last raw byte access has completed.
    pub(crate) fn operand<T>(
        &self,
        offset: usize,
        len: usize,
        access: impl FnOnce(*mut u8) -> T,
    ) -> Option<T> {
        if offset.checked_add(len)? > self.len {
            return None;
        }
        let state = self.state.try_lock().ok()?;
        let at = state.phase.target()?;
        Some(access((at + offset) as *mut u8))
    }

    pub(crate) fn page(&self, offset: usize) -> Option<Arc<dyn HardwareStorage>> {
        let mut state = self.state.lock().unwrap();
        // No raw pointer, COW source, exclusive or borrow can escape while
        // the coarse write grant is live. Retired runs never bind again.
        state.retire(true);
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
        state.retire(len != self.len);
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
    pub(crate) fn owns(&self, run: &Arc<RunStorage>) -> bool {
        Arc::ptr_eq(&self.0, run)
    }

    pub fn byte_len(&self) -> usize {
        self.0.len
    }

    pub fn active(&self) -> bool {
        self.0.state.lock().unwrap().phase.target().is_some()
    }
}

/// A checked store can straddle two different kinds of write grant.
#[derive(Clone, Copy)]
pub enum FastmemWrite<'a> {
    Page(&'a FastmemMapping),
    Block(&'a FastmemBlock),
}

impl FastmemWrite<'_> {
    // Never wait on one grant while holding another. If a borrow or
    // retirement wins, the caller retries the entire original instruction.
    fn pinned(self, apply: impl FnOnce(usize, usize) -> bool) -> bool {
        match self {
            Self::Block(block) => {
                let Ok(state) = block.0.state.try_lock() else {
                    return false;
                };
                state
                    .phase
                    .target()
                    .is_some_and(|at| apply(at, block.0.len))
            }
            Self::Page(mapping) => {
                let storage = mapping.owner.fastmem_storage().unwrap();
                let Ok(gate) = storage.gate.try_lock() else {
                    return false;
                };
                // An imported file could be truncated asynchronously.
                let alias = &mapping.alias;
                storage.slab.is_some()
                    && gate.borrows == 0
                    && gate.software_exclusive == 0
                    && alias.active.load(Ordering::Relaxed)
                    && alias.writable.load(Ordering::Relaxed)
                    && !alias.retired.load(Ordering::Relaxed)
                    && apply(alias.target, alias.len)
            }
        }
    }

    /// # Safety
    /// Both grants belong to the same reservation, under the original mm
    /// read scope and write round. The input bytes cannot alias either grant.
    pub unsafe fn try_write_split(self, last: Self, offset: usize, bytes: &[u8]) -> bool {
        if let (Self::Page(a), Self::Page(b)) = (self, last) {
            // This path also handles two aliases sharing one gate.
            return unsafe { a.try_write_split(b, offset, bytes) };
        }
        if bytes.is_empty() || bytes.len() > 64 {
            return false;
        }
        self.pinned(|at, len| {
            if offset >= len {
                return false;
            }
            let write = || {
                // SAFETY: the complete operand is pinned before either half
                // is written. No references to racing guest bytes escape.
                unsafe { crate::raw::copy(bytes.as_ptr(), (at + offset) as *mut u8, bytes.len()) };
                true
            };
            if matches!((self, last), (Self::Block(a), Self::Block(b)) if core::ptr::eq(a, b)) {
                return offset + bytes.len() <= len && write();
            }
            last.pinned(|next, room| {
                at + len == next
                    && offset + bytes.len() > len
                    && offset + bytes.len() <= len + room
                    && write()
            })
        })
    }
}

impl Drop for FastmemBlock {
    fn drop(&mut self) {
        // A live mm (or a concurrent consumer) still owns a strong reference.
        if let Some(run) = Arc::get_mut(&mut self.0) {
            run.state.get_mut().unwrap().retire(false);
        } else {
            self.0.state.lock().unwrap().retire(true);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_writes_do_not_touch_standby_storage_until_withdrawal() {
        if crate::host_mapping_granule() != PAGE {
            return;
        }
        let mut allocator = FastmemAllocator::default();
        let window = crate::FastmemReservation::new(33).unwrap();
        let target = window.base();
        let len = 64 * PAGE;
        for discard in [true, false] {
            let run = RunStorage::new(&mut allocator, 0, len).unwrap();
            let slab = allocator.next.slab.upgrade().unwrap();
            // SAFETY: a unique, blank reservation, retained across retirement.
            let Installation::Granted(handle) = (unsafe { run.bind(target) }) else {
                panic!("bind")
            };
            assert!(matches!(run.state.lock().unwrap().phase, Phase::Direct(_)));
            for i in 0..64 {
                let address = (target + i * PAGE) as *mut u8;
                assert_eq!(unsafe { address.read_volatile() }, 0);
                unsafe { address.write_volatile(1 + i as u8) };
            }
            let mut present = [0u8; 64];
            // SAFETY: the live, untouched slab is page aligned and the
            // resident vector has one byte per host page.
            assert_eq!(
                unsafe {
                    libc::mincore(
                        slab.allocation.pointer as *mut _,
                        len,
                        present.as_mut_ptr().cast(),
                    )
                },
                0
            );
            assert!(present.iter().all(|b| b & 1 == 0));
            if discard {
                run.release(0, len);
                assert!(!handle.active());
                assert!(slab.take_at(0, len).is_some());
                drop(handle);
            } else {
                // Idle arena eviction must hand back the entire contents.
                drop(handle);
                for i in 0..64 {
                    let owner = run.page(i * PAGE).unwrap();
                    assert_eq!(unsafe { owner.pointer().read_volatile() }, 1 + i as u8);
                }
            }
        }
    }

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
                if let Installation::Granted(h) = &stale {
                    assert!(!h.active());
                }
                assert!(matches!(
                    unsafe { run.bind(target) },
                    Installation::Retained
                ));
                let next = RunStorage::new(&mut allocator, 0, 16 * PAGE).unwrap();
                let Installation::Granted(live) = (unsafe { next.bind(target) }) else {
                    panic!("rebind")
                };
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
