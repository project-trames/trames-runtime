// SPDX-License-Identifier: GPL-3.0-or-later
//! File frames are obtained in runs. A frame, including its original charge,
//! belongs to its own last file, device or PFN reference. Neither a surviving
//! prefix nor a stale translation can hold the other frames in the run.
use super::*;
use crate::state::Slot;
use core::sync::atomic::AtomicBool;
use smallvec::SmallVec;

struct Lane {
    ptr: NonNull<u8>,
    users: AtomicUsize,
}

struct Run {
    budget: SharedBudget,
    published: AtomicBool,
    // Most runs are root-owned. Allocate pin slots only when a controlled
    // extent actually hands its page leases to physical owners.
    pins: Published<Box<[Slot<ChargePin>]>>,
    lanes: SmallVec<[Lane; 1]>,
    #[cfg(target_os = "none")]
    direct: bool,
}

/// Strong ownership of exactly one page of the shared inode. Ordinary byte
/// access continues to use the file's one canonical ResidentPage.
pub struct ResidentFrame {
    run: Arc<Run>,
    index: usize,
}

// SAFETY: the run owns initialized, disjoint frames. Only the byte provider
// and the hardware mapping protocol access their contents. The last owner
// releases the frame before releasing the run's metadata.
unsafe impl Send for Run {}
unsafe impl Sync for Run {}

impl ResidentFrame {
    fn lane(&self) -> &Lane {
        &self.run.lanes[self.index]
    }
    pub fn pointer(&self) -> *mut u8 {
        self.lane().ptr.as_ptr()
    }
    #[cfg(target_os = "none")]
    pub fn physical_address(&self) -> u64 {
        unsafe extern "Rust" {
            fn trames_guest_frame_address(frame: *mut u8) -> u64;
        }
        // SAFETY: both routes below return direct-map frames.
        unsafe { trames_guest_frame_address(self.pointer()) }
    }
    pub fn retain(&self, pin: Arc<dyn Send + Sync>) {
        let mut pending = Some(pin);
        let pins = self
            .run
            .pins
            .get_or_publish(|| (0..self.run.lanes.len()).map(|_| Slot::default()).collect());
        pins[self.index].with(|slot| {
            if slot.is_none() {
                *slot = pending.take();
            }
        });
    }
    pub(super) fn publish(&self, allocation: &Allocation) {
        // Every new run starts at lane zero. Reused frames have already
        // inherited their budget, even when another alias starts mid-run.
        if self.index == 0 && !self.run.published.load(Ordering::Relaxed) {
            allocation.lease_frames(self.run.lanes.len() * WINDOW);
            self.run.published.store(true, Ordering::Release);
        }
    }
    pub(super) fn aliased(&self, has_bytes: bool) -> bool {
        // The catalog and its optional canonical byte provider are local.
        // A hardware pin may outlive both, including after byte access.
        self.lane().users.load(Ordering::Acquire) > 1 + usize::from(has_bytes)
    }
    pub(super) fn same(&self, other: &Self) -> bool {
        self.index == other.index && self.same_run(other)
    }
    pub(super) fn same_run(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.run, &other.run)
    }
    pub(super) fn single(
        allocation: &Arc<Allocation>,
        initial: Option<&[u8; WINDOW]>,
    ) -> io::Result<Self> {
        let mut frames = ResidentFrames::default();
        frames.append(allocation, 1, initial.map(|b| b.as_slice()))?;
        Ok(frames.0.pop().unwrap())
    }
}
impl Clone for ResidentFrame {
    fn clone(&self) -> Self {
        let run = self.run.clone();
        self.lane().users.fetch_add(1, Ordering::Relaxed);
        Self {
            run,
            index: self.index,
        }
    }
}
impl Drop for ResidentFrame {
    fn drop(&mut self) {
        let lane = self.lane();
        if lane.users.fetch_sub(1, Ordering::AcqRel) == 1 {
            // SAFETY: no pin or byte domain can now access this lane.
            unsafe { self.run.release(lane.ptr) };
            if self.run.published.load(Ordering::Acquire) {
                self.run.budget.release(WINDOW);
            }
            if let Some(pins) = self.run.pins.get() {
                drop(pins[self.index].replace(None));
            }
        }
    }
}

#[derive(Default)]
pub struct ResidentFrames(pub(super) SmallVec<[ResidentFrame; 1]>);
impl ResidentFrames {
    pub fn as_slice(&self) -> &[ResidentFrame] {
        &self.0
    }
    pub(super) fn reserve(&mut self, count: usize) -> io::Result<()> {
        self.0
            .try_reserve_exact(count)
            .map_err(|_| io::ErrorKind::OutOfMemory.into())
    }
    // Build a complete, unpublished range. Allocation failure cannot expose
    // a prefix. A fragmented guest still has the ordinary frame route.
    pub(super) fn append(
        &mut self,
        allocation: &Arc<Allocation>,
        count: usize,
        initial: Option<&[u8]>,
    ) -> io::Result<()> {
        debug_assert!(count > 0);
        if initial.is_some_and(|b| b.len() != count * WINDOW) {
            return Err(invalid());
        }
        self.reserve(count)?;
        let mut lanes = SmallVec::<[Lane; 1]>::new();
        lanes
            .try_reserve_exact(count)
            .map_err(|_| io::ErrorKind::OutOfMemory)?;
        #[cfg(target_os = "none")]
        let direct = if count > 1 {
            unsafe extern "Rust" {
                fn trames_guest_claim_frames(pages: usize, zero: bool) -> *mut u8;
            }
            // SAFETY: an uninitialized claim is used only for a complete
            // overwrite below, before the first frame can escape.
            NonNull::new(unsafe { trames_guest_claim_frames(count, initial.is_none()) })
        } else {
            None
        };
        #[cfg(not(target_os = "none"))]
        let direct: Option<NonNull<u8>> = None;
        let mut run = Run {
            budget: allocation.frame_budget(),
            published: AtomicBool::new(false),
            pins: Published::new(),
            lanes,
            #[cfg(target_os = "none")]
            direct: direct.is_some(),
        };
        if let (Some(start), Some(data)) = (direct, initial) {
            // SAFETY: a fresh disjoint run exactly matching the whole input.
            unsafe {
                start
                    .as_ptr()
                    .copy_from_nonoverlapping(data.as_ptr(), data.len())
            };
        }
        for index in 0..count {
            // SAFETY: initialize the entire page before publishing it. A
            // complete overwrite never needs a preceding clear.
            let ptr = unsafe {
                if let Some(start) = direct {
                    start.add(index * WINDOW)
                } else if let Some(data) = initial {
                    let ptr = NonNull::new(alloc(layout())).ok_or(io::ErrorKind::OutOfMemory)?;
                    ptr.as_ptr()
                        .copy_from_nonoverlapping(data.as_ptr().add(index * WINDOW), WINDOW);
                    ptr
                } else {
                    NonNull::new(alloc_zeroed(layout())).ok_or(io::ErrorKind::OutOfMemory)?
                }
            };
            run.lanes.push(Lane {
                ptr,
                users: AtomicUsize::new(1),
            });
        }
        let run = Arc::new(run);
        self.0.extend((0..count).map(|index| ResidentFrame {
            run: run.clone(),
            index,
        }));
        Ok(())
    }
}
fn layout() -> Layout {
    Layout::from_size_align(WINDOW, WINDOW).unwrap()
}
impl Run {
    unsafe fn release(&self, ptr: NonNull<u8>) {
        #[cfg(target_os = "none")]
        if self.direct {
            unsafe extern "Rust" {
                fn trames_guest_return_frame(frame: *mut u8);
            }
            // SAFETY: each bit of the original arena claim is independent.
            return unsafe { trames_guest_return_frame(ptr.as_ptr()) };
        }
        // SAFETY: the single-frame route used this exact allocation layout.
        unsafe { dealloc(ptr.as_ptr(), layout()) };
    }
}
impl Drop for Run {
    fn drop(&mut self) {
        // Only an unpublished, partially allocated run can still own pages.
        for lane in &self.lanes {
            if lane.users.load(Ordering::Relaxed) != 0 {
                unsafe { self.release(lane.ptr) };
            }
        }
    }
}
