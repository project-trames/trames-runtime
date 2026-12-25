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
    /// Acquire a nonblocking byte-range loan. Dropping it without calling it
    /// leaves the original bytes intact if a later page is busy.
    fn prepare_clear(&self, at: usize, len: usize) -> io::Result<Box<dyn FnOnce() + '_>>;
}
type Factory = fn(Arc<ResidentStorage>) -> Arc<dyn ResidentPage>;
type Allocation = SharedAllocation<Mutex<Charges>>;

mod frames;
pub use frames::{ResidentFrame, ResidentFrames};

pub struct ResidentStorage(ResidentFrame);
impl ResidentStorage {
    pub const SIZE: usize = WINDOW;
    pub fn pointer(&self) -> *mut u8 {
        self.0.pointer()
    }
    #[cfg(target_os = "none")]
    pub fn physical_address(&self) -> u64 {
        self.0.physical_address()
    }
}

// The byte provider is cold on a hardware fault. A mapping, ordinary file
// IO or a software CPU publishes it once, on the original frame. Snapshots
// copy the strong byte owner, never a second mutex or byte allocation.
#[derive(Clone)]
struct Page {
    frame: ResidentFrame,
    bytes: Option<Arc<dyn ResidentPage>>,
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

    fn bytes(&self, index: u64, page: &Page) -> Arc<dyn ResidentPage> {
        if let Some(bytes) = &page.bytes {
            return bytes.clone();
        }
        let candidate = (self.create)(Arc::new(ResidentStorage(page.frame.clone())));
        self.pages.edit(|pages| {
            if let Some(current) = pages.get(index).filter(|p| p.frame.same(&page.frame)) {
                if let Some(winner) = &current.bytes {
                    return winner.clone();
                }
                pages.insert(
                    index,
                    Page {
                        frame: page.frame.clone(),
                        bytes: Some(candidate.clone()),
                    },
                );
            }
            candidate.clone()
        })
    }

    fn frames(&self, first: usize, last: usize) -> io::Result<ResidentFrames> {
        self.admit_frames(first, last, None)
    }

    // Batch full-page writes only across a vacant prefix. Never replace a
    // byte owner or replay its callbacks if a writer wins before admission.
    pub(super) fn fresh_write(&self, offset: usize, bytes: usize) -> usize {
        if bytes < 2 * WINDOW || !offset.is_multiple_of(WINDOW) {
            return 0;
        }
        let first = (offset / WINDOW) as u64;
        // A complete aligned write is proof of demand for an entire
        // 2 MiB run. Fault-around and shorter writes stay in 64-page units.
        let end = if first.is_multiple_of(512) && bytes >= 512 * WINDOW {
            first + 512
        } else {
            (first + (bytes / WINDOW) as u64).min((first | 63) + 1)
        };
        self.pages.inspect(|pages| {
            let stop = pages.range(first..end).next().map_or(end, |(at, _)| at);
            (stop - first) as usize * WINDOW
        })
    }
    fn admit_frames(
        &self,
        first: usize,
        last: usize,
        initial: Option<&[u8]>,
    ) -> io::Result<ResidentFrames> {
        let mut result = ResidentFrames::default();
        result.reserve(last - first)?;
        let mut new = false;
        self.pages.with_snapshot(|pages| -> io::Result<()> {
            let mut cursor = first;
            for (index, page) in pages.range(first as u64..last as u64) {
                if initial.is_some() {
                    return Err(io::ErrorKind::AlreadyExists.into());
                }
                let index = index as usize;
                if cursor < index {
                    result.append(&self.allocation, index - cursor, None)?;
                    new = true;
                }
                result.0.push(page.frame.clone());
                cursor = index + 1;
            }
            if cursor < last {
                result.append(&self.allocation, last - cursor, initial)?;
                new = true;
            }
            Ok(())
        })?;
        if !new {
            return Ok(result);
        }
        // Structural admission includes prepaid holes. Every allocation
        // above succeeded before any frame or resource became observable.
        for frame in &result.0 {
            frame.publish(&self.allocation);
        }
        if self
            .pages
            .try_edit_unique(|pages| {
                pages.insert_spares(first as u64, result.0.len(), |i| Page {
                    frame: result.0[i].clone(),
                    bytes: None,
                })
            })
            .is_some()
        {
            return Ok(result);
        }
        self.pages.edit(|pages| {
            pages.fill_vacant(first as u64, result.0.len(), |i| Page {
                frame: result.0[i].clone(),
                bytes: None,
            });
        });
        Ok(result)
    }

    fn pages_for(&self, first: usize, last: usize) -> io::Result<Pages> {
        if last == first + 1 {
            return Ok(Pages::One(self.get(first, None)?.0));
        }
        let mut pages = Vec::new();
        pages
            .try_reserve_exact(last - first)
            .map_err(|_| io::ErrorKind::OutOfMemory)?;
        let frames = self.frames(first, last)?;
        self.pages.with_snapshot(|snapshot| -> io::Result<()> {
            for (i, frame) in frames.0.into_iter().enumerate() {
                let index = (first + i) as u64;
                let page = snapshot
                    .get(index)
                    .filter(|p| p.frame.same(&frame))
                    .ok_or_else(invalid)?;
                pages.push(Page {
                    frame,
                    bytes: Some(self.bytes(index, page)),
                });
            }
            Ok(())
        })?;
        Ok(Pages::Many(pages.into()))
    }

    fn get(&self, index: usize, initial: Option<(usize, &[u8])>) -> io::Result<(Page, bool)> {
        let index = index as u64;
        if let Some(mut page) = self.pages.inspect(|pages| pages.get(index).cloned()) {
            if page.bytes.is_none() {
                page.bytes = Some(self.bytes(index, &page));
            }
            return Ok((page, false));
        }
        let full = initial.and_then(|(_, bytes)| <&[u8; WINDOW]>::try_from(bytes).ok());
        let frame = ResidentFrame::single(&self.allocation, full)?;
        let page = Page {
            bytes: full
                .is_none()
                .then(|| (self.create)(Arc::new(ResidentStorage(frame.clone())))),
            frame,
        };
        if let Some((at, bytes)) = initial.filter(|_| full.is_none()) {
            // A failed first write leaves no uncharged page in the catalog.
            page.bytes.as_ref().unwrap().write(at, bytes)?;
        }
        page.frame.publish(&self.allocation);
        if self
            .pages
            .try_edit_unique(|pages| pages.insert_spare(index, || page.clone()))
            .is_none()
        {
            self.pages.edit(|pages| pages.insert(index, page.clone()));
        }
        Ok((page, true))
    }
    pub(super) fn write(
        &self,
        offset: usize,
        bytes: &[u8],
        gate: Option<ChargeGuard<'_>>,
    ) -> io::Result<usize> {
        if bytes.len() > WINDOW {
            debug_assert!(offset.is_multiple_of(WINDOW) && bytes.len().is_multiple_of(WINDOW));
            self.admit_frames(
                offset / WINDOW,
                (offset + bytes.len()) / WINDOW,
                Some(bytes),
            )?;
            return Ok(bytes.len());
        }
        let at = offset % WINDOW;
        let (page, installed) = self.get(offset / WINDOW, Some((at, bytes)))?;
        drop(gate);
        if !installed {
            page.bytes.as_ref().unwrap().write(at, bytes)?;
        }
        Ok(bytes.len())
    }
    pub(super) fn clear(&self, start: usize, end: usize) -> io::Result<usize> {
        let whole = start.div_ceil(WINDOW) as u64..(end / WINDOW) as u64;
        self.pages.with_snapshot(|snapshot| {
            // Stage both partial edges and any escaped physical pages before
            // changing bytes or ownership. A busy provider leaves no hole.
            let mut targets = Vec::new();
            for (index, page) in
                snapshot.range((start / WINDOW) as u64..end.div_ceil(WINDOW) as u64)
            {
                let base = index as usize * WINDOW;
                let at = start.saturating_sub(base);
                let len = (end - base).min(WINDOW) - at;
                if len < WINDOW
                    || page.frame.aliased(page.bytes.is_some())
                    || page
                        .bytes
                        .as_ref()
                        .is_some_and(|p| Arc::strong_count(p) > 1)
                {
                    targets
                        .try_reserve(1)
                        .map_err(|_| io::ErrorKind::OutOfMemory)?;
                    targets.push((self.bytes(index, page), at, len));
                }
            }
            let mut loans = Vec::new();
            loans
                .try_reserve_exact(targets.len())
                .map_err(|_| io::ErrorKind::OutOfMemory)?;
            for (page, at, len) in &targets {
                loans.push(page.prepare_clear(*at, *len)?);
            }
            let mut retained = 0;
            if !whole.is_empty() {
                retained = snapshot.range(whole.clone()).count() * WINDOW;
                self.pages.edit(|pages| pages.remove_range(whole.clone()));
            }
            for clear in loans {
                clear();
            }
            Ok(retained)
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
    /// Pin an aligned mapped range under the inode's original admission.
    /// Holds no byte borrow and does not allocate software page wrappers.
    pub fn fault_frames(&self, first: usize, count: usize) -> io::Result<ResidentFrames> {
        let offset = first.checked_mul(WINDOW).ok_or_else(invalid)?;
        let length = count.checked_mul(WINDOW).ok_or_else(invalid)?;
        let last = first.checked_add(count).ok_or_else(invalid)?;
        if count == 0 || last > self.len().div_ceil(WINDOW) {
            return Err(invalid());
        }
        let (frames, shared) = self.with_admission(
            offset,
            length,
            SharedFileAccess::Map,
            |frames: &ResidentFrames, charge| {
                if let Some(FileCharge::Reserved(loan)) = charge {
                    loan.pin_frames(first as u64, frames.as_slice());
                }
                length
            },
            |_pin_admission| {
                if last > self.len().div_ceil(WINDOW) {
                    return Err(invalid());
                }
                self.0.physical.frames(first, last)
            },
        )?;
        if let Some(pin) = shared {
            for frame in frames.as_slice() {
                frame.retain(pin.clone());
            }
        }
        Ok(frames)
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
                self.0
                    .physical
                    .bytes(index, page)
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
        Some(self.pages.slice().get(index)?.frame.pointer())
    }
    pub fn page(&self, index: usize) -> Option<&dyn ResidentPage> {
        self.pages
            .slice()
            .get(index)
            .and_then(|p| p.bytes.as_deref())
    }
    /// An escaping CPU page retains only its own accounting loan. A scatter
    /// mapping keeps its range loan on the mapping itself.
    pub fn into_page(self) -> Option<Arc<dyn ResidentPage>> {
        let Pages::One(page) = self.pages else {
            return None;
        };
        if let Some(pin) = self._pin {
            page.frame.retain(pin);
        }
        page.bytes
    }
    pub fn allocation_pointer(&self) -> *mut u8 {
        assert_eq!(
            self.page_count(),
            1,
            "contiguous access requires one physical page"
        );
        self.pages.slice()[0].frame.pointer()
    }
    pub fn pointer(&self) -> *mut u8 {
        self.allocation_pointer().wrapping_add(self.offset)
    }
}

#[cfg(test)]
#[path = "resident_tests.rs"]
mod resident_tests;
