// SPDX-License-Identifier: GPL-3.0-or-later
//! Sparse resident storage. The memory provider supplies the original CPU
//! byte domain for each physical page. No second cache of file contents.
use super::*;
use crate::{collections::PageSlots, state::Catalog, sync};
use alloc::alloc::{alloc, alloc_zeroed, dealloc, Layout};
use core::{any::Any, ptr::NonNull};

pub(super) const WINDOW: usize = 4096;
pub(super) fn host_page() -> usize {
    WINDOW
}

// Only the admission word uses a short gate. A miss releases all borrows,
// then the caller subscribes and checks this same object before parking.
#[derive(Default)]
pub(super) struct Mutex<T>(Arc<sync::Mutex<T>>);
impl<T> From<T> for Mutex<T> {
    fn from(value: T) -> Self {
        Self(Arc::new(sync::Mutex::new(value)))
    }
}
impl<T: Send + 'static> Mutex<T> {
    pub(super) fn lock(&self) -> Result<sync::MutexGuard<'_, T>, Arc<dyn ResourceWait>> {
        self.0
            .try_lock()
            .map_err(|_| self.0.clone() as Arc<dyn ResourceWait>)
    }
}
pub(super) fn lock_error(wait: Arc<dyn ResourceWait>) -> io::Error {
    ResourcePending::io_error(wait)
}

pub trait ResidentPage: Any + Send + Sync {
    fn read(&self, at: usize, out: &mut [u8]) -> io::Result<()>;
    fn write(&self, at: usize, bytes: &[u8]) -> io::Result<()>;
    /// Acquire a nonblocking tail loan. Dropping it without calling it
    /// leaves the original bytes intact if a later page is busy.
    fn prepare_clear(&self, at: usize) -> io::Result<Box<dyn FnOnce() + '_>>;
}
type Factory = fn(Arc<ResidentStorage>) -> Arc<dyn ResidentPage>;
type Allocation = SharedAllocation<Mutex<Charges>>;

/// Retained by both the file and its original CPU page. Keep accounting
/// independent of the inode so escaped pages cannot form a cycle.
pub struct ResidentStorage {
    pointer: NonNull<u8>,
    _allocation: Arc<Allocation>,
    pin: Published<Arc<dyn Send + Sync>>,
}
// SAFETY: no references into the allocation are exposed here. All CPU
// borrows use the single ResidentPage installed by the original provider.
unsafe impl Send for ResidentStorage {}
unsafe impl Sync for ResidentStorage {}
impl ResidentStorage {
    pub const SIZE: usize = WINDOW;
    fn layout() -> Layout {
        Layout::from_size_align(WINDOW, WINDOW).unwrap()
    }
    fn new(allocation: Arc<Allocation>, initial: Option<&[u8; WINDOW]>) -> io::Result<Arc<Self>> {
        // SAFETY: positive page size and alignment, deallocated in Drop.
        // Initialize the whole frame before exposing it to the factory.
        let pointer = unsafe {
            if let Some(bytes) = initial {
                let p = NonNull::new(alloc(Self::layout())).ok_or(io::ErrorKind::OutOfMemory)?;
                p.as_ptr().copy_from_nonoverlapping(bytes.as_ptr(), WINDOW);
                p
            } else {
                NonNull::new(alloc_zeroed(Self::layout())).ok_or(io::ErrorKind::OutOfMemory)?
            }
        };
        Ok(Arc::new(Self {
            pointer,
            _allocation: allocation,
            pin: Published::new(),
        }))
    }
    pub fn pointer(&self) -> *mut u8 {
        self.pointer.as_ptr()
    }
    #[cfg(target_os = "none")]
    pub fn physical_address(&self) -> u64 {
        unsafe extern "Rust" {
            fn trames_guest_frame_address(frame: *mut u8) -> u64;
        }
        // SAFETY: new() uses the board's single-frame allocation layout.
        // This loan prevents deallocation until address resolution finishes.
        unsafe { trames_guest_frame_address(self.pointer()) }
    }
}
impl Drop for ResidentStorage {
    fn drop(&mut self) {
        // SAFETY: final owner of this exact allocation and layout.
        unsafe { dealloc(self.pointer.as_ptr(), Self::layout()) };
    }
}

// The descriptor lives in the catalog. A scatter list or single-page
// mapping clones the same two owners, so truncation observes every alias
// through the canonical byte domain.
#[derive(Clone)]
struct Page {
    storage: Arc<ResidentStorage>,
    bytes: Arc<dyn ResidentPage>,
}
pub(super) struct Physical {
    pages: Catalog<PageSlots<Page>>,
    create: Factory,
    pub(super) allocation: Arc<Allocation>,
}
impl Physical {
    pub(super) fn grow(&self, _: usize, _: usize) -> io::Result<()> {
        Ok(())
    }
    fn allocate(&self, initial: Option<&[u8; WINDOW]>) -> io::Result<Page> {
        let storage = ResidentStorage::new(self.allocation.clone(), initial)?;
        let bytes = (self.create)(storage.clone());
        Ok(Page { storage, bytes })
    }
    fn pages_for(&self, first: usize, last: usize) -> io::Result<Pages> {
        if last == first + 1 {
            return Ok(Pages::One(self.get(first, None)?.0));
        }
        // Stage a complete range outside the catalog. A failed allocation
        // must leave no uncharged prefix. Recheck winners on publication so
        // two concurrent faults cannot install independent byte domains.
        let mut staged = Vec::new();
        staged
            .try_reserve_exact(last - first)
            .map_err(|_| io::ErrorKind::OutOfMemory)?;
        self.pages.with_snapshot(|pages| -> io::Result<()> {
            for index in first..last {
                staged.push(match pages.get(index as u64) {
                    Some(page) => page.clone(),
                    None => self.allocate(None)?,
                });
            }
            Ok(())
        })?;
        let pages = self.pages.edit(|pages| {
            staged
                .iter()
                .enumerate()
                .map(|(i, page)| {
                    let index = first + i;
                    if let Some(winner) = pages.get(index as u64) {
                        return winner.clone();
                    }
                    pages.insert(index as u64, page.clone());
                    page.clone()
                })
                .collect()
        });
        Ok(Pages::Many(pages))
    }
    // The flag denotes winning publication, not just staging a candidate.
    fn get(&self, index: usize, initial: Option<&[u8; WINDOW]>) -> io::Result<(Page, bool)> {
        if let Some(page) = self.pages.inspect(|pages| pages.get(index as u64).cloned()) {
            return Ok((page, false));
        }
        let candidate = self.allocate(initial)?;
        if self
            .pages
            .try_edit_unique(|pages| pages.insert_spare(index as u64, || candidate.clone()))
            .is_some()
        {
            return Ok((candidate, true));
        }
        Ok(self.pages.edit(|pages| {
            if let Some(page) = pages.get(index as u64) {
                return (page.clone(), false);
            }
            pages.insert(index as u64, candidate.clone());
            (candidate.clone(), true)
        }))
    }
    pub(super) fn write(&self, offset: usize, bytes: &[u8]) -> io::Result<usize> {
        // SharedFile splits writes at backing boundaries before the charge.
        let initial = <&[u8; WINDOW]>::try_from(bytes).ok();
        let (page, installed) = self.get(offset / WINDOW, initial)?;
        // Existing pages (including a racing winner) already have aliases:
        // always use their canonical byte domain and write notification.
        if !installed || initial.is_none() {
            page.bytes.write(offset % WINDOW, bytes)?;
        }
        Ok(bytes.len())
    }
    pub(super) fn clear(&self, length: usize, _old: usize) -> io::Result<()> {
        let first = length.div_ceil(WINDOW);
        let index = length / WINDOW;
        self.pages.with_snapshot(|snapshot| {
            // Reserve only the visible tail and escaped pages. An unaliased
            // whole page can be retired without reading or zeroing it.
            // Never call a byte provider inside a replayable catalog edit.
            let mut loans = Vec::new();
            for (i, page) in snapshot.range(index as u64..u64::MAX) {
                let i = i as usize;
                let at = if i == index { length % WINDOW } else { 0 };
                if at != 0 || Arc::strong_count(&page.bytes) > 1 {
                    loans
                        .try_reserve(1)
                        .map_err(|_| io::ErrorKind::OutOfMemory)?;
                    loans.push(page.bytes.prepare_clear(at)?);
                }
            }
            self.pages.edit(|pages| pages.truncate(first as u64));
            for clear in loans {
                clear();
            }
            Ok(())
        })
    }
}

impl SharedFile {
    /// The factory receives fully initialized storage, either a zero page
    /// or the complete first write. Later writes go through ResidentPage.
    pub fn resident_in(budget: SharedBudget, create: Factory) -> io::Result<Self> {
        let serial = NEXT_FILE.fetch_add(1, Ordering::Relaxed);
        let physical = Physical {
            pages: Default::default(),
            create,
            allocation: Arc::new(SharedAllocation::new(budget)),
        };
        Ok(Self::new(physical, (0, serial), 0, true))
    }
    pub(super) fn read_bytes(&self, offset: usize, out: &mut [u8]) -> io::Result<()> {
        let end = offset + out.len();
        // read_buffer has already zeroed the holes. Pin a single persistent
        // root and never replay a byte callback under metadata contention.
        self.0.physical.pages.with_snapshot(|pages| {
            for (index, page) in pages.range((offset / WINDOW) as u64..end.div_ceil(WINDOW) as u64)
            {
                let base = index as usize * WINDOW;
                let start = base.max(offset);
                let limit = end.min(base + WINDOW);
                page.bytes
                    .read(start - base, &mut out[start - offset..limit - offset])?;
            }
            Ok(())
        })
    }
    pub(super) fn map_physical(
        &self,
        offset: usize,
        length: usize,
        end: usize,
    ) -> io::Result<Mapping> {
        let first = offset / WINDOW;
        let last = end.div_ceil(WINDOW);
        let (pages, pin) = self.with_charge_and_pin(
            offset,
            length,
            SharedFileAccess::Map,
            |_| length,
            || self.0.physical.pages_for(first, last),
        )?;
        Ok(Mapping {
            pages,
            offset: offset % WINDOW,
            length,
            _pin: pin,
        })
    }
}

#[derive(Clone)]
enum Pages {
    One(Page),
    Many(Arc<[Page]>),
}
impl Pages {
    fn slice(&self) -> &[Page] {
        match self {
            Self::One(page) => core::slice::from_ref(page),
            Self::Many(pages) => pages,
        }
    }
}
/// A guest mapping is a sequence of original physical pages. Only within
/// each page is there a contiguous kernel address.
#[derive(Clone)]
pub struct Mapping {
    pages: Pages,
    offset: usize,
    length: usize,
    _pin: ChargePin,
}
impl Mapping {
    pub fn len(&self) -> usize {
        self.length
    }
    pub fn is_empty(&self) -> bool {
        self.length == 0
    }
    pub fn allocation_offset(&self) -> usize {
        self.offset
    }
    pub fn page_count(&self) -> usize {
        self.pages.slice().len()
    }
    /// Borrow a physical page for a device scatter list. The caller must
    /// keep this mapping and the original accounting loan until retirement.
    pub fn page_pointer(&self, index: usize) -> Option<*mut u8> {
        Some(self.pages.slice().get(index)?.storage.pointer())
    }
    pub fn page(&self, index: usize) -> Option<&dyn ResidentPage> {
        self.pages.slice().get(index).map(|p| p.bytes.as_ref())
    }
    /// An escaping CPU page retains only its own accounting loan. A scatter
    /// mapping keeps its range loan on the mapping itself.
    pub fn into_page(self) -> Option<Arc<dyn ResidentPage>> {
        let Pages::One(page) = self.pages else {
            return None;
        };
        if let Some(pin) = self._pin {
            let _ = page.storage.pin.set(pin);
        }
        Some(page.bytes)
    }
    pub fn allocation_pointer(&self) -> *mut u8 {
        assert_eq!(
            self.page_count(),
            1,
            "contiguous access requires one physical page"
        );
        self.pages.slice()[0].storage.pointer()
    }
    pub fn pointer(&self) -> *mut u8 {
        self.allocation_pointer().wrapping_add(self.offset)
    }
}
