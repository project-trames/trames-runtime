// SPDX-License-Identifier: GPL-3.0-or-later
//! Dynamic address space. Archive references live for the entire boot.
//! Writable-volume mappings own their clean frames through close, fork
//! and discard. No translation holds a pointer into the eviction cache.
use super::*;
use crate::exec::PageData;
use crate::{
    files::Description,
    memory::{publish, USER, ZERO},
    root::Root,
    window,
};
use trames_execution::{
    memory::{
        mapping::{self, AnonymousEdit, Request},
        Access,
    },
    Aarch64Abi,
};

use alloc::{rc::Rc, vec::Vec};
use backing::Frame;

// Zero-filled map metadata represents private, empty pages.
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum Sharing {
    Private = 0,
    ReadOnly,
    Writable,
}
#[derive(Clone)]
struct Page {
    // A mapping keeps the originating open description, distinct from
    // the clean frame shared by different opens of the same inode.
    open: Option<Rc<Description>>,
    file: Option<Frame>,
    cow: bool,
    source: u32, // immutable archive address, zero otherwise
    length: u16, // zero with a nonzero source denotes a full page beyond EOF
    rights: Permissions,
    resident: bool,
    zero: bool,
    sharing: Sharing,
    noexec: bool,
}
const EMPTY: Page = Page {
    open: None,
    file: None,
    cow: false,
    source: 0,
    length: 0,
    rights: Permissions::NONE,
    resident: false,
    zero: false,
    sharing: Sharing::Private,
    noexec: false,
};

// One bit per L3 ever touched since the last exec. A stale bit costs
// one extra leaf scan. An untouched block has zero metadata and PTEs.
const LEAVES: usize = (BLOCK / PAGE_SIZE) as usize;
const _: () = assert!(ENTRIES == LEAVES * 128);
#[derive(Clone, Copy, Default)]
struct Touched([u64; 2]);
impl Touched {
    fn ranges(self) -> impl Iterator<Item = core::ops::Range<usize>> {
        self.0.into_iter().enumerate().flat_map(|(word, mut bits)| {
            core::iter::from_fn(move || {
                if bits == 0 {
                    return None;
                }
                let first = (word * 64 + bits.trailing_zeros() as usize) * LEAVES;
                bits &= bits - 1;
                Some(first..first + LEAVES)
            })
        })
    }
    fn indices(self) -> impl Iterator<Item = usize> {
        self.ranges().flatten()
    }
}

pub(super) struct Map {
    touched: Touched,
    // Private resident frames only. A fork copies them, vfork borrows
    // the parent's map. Shared file frames are charged once by the pool.
    private_pages: usize,
    files: usize,
    volume: usize,
    heap: u64,
    current: u64,
    mapped: [bool; ENTRIES],
    pages: [Page; ENTRIES],
}
fn metadata(id: usize) -> *mut Map {
    (METADATA as *mut Map).wrapping_add(id)
}
fn with_map<T>(f: impl FnOnce(&mut Map) -> T) -> T {
    // SAFETY: the dynamic profile is single-CPU with IRQ masked for the
    // entire operation. No callback can schedule, reenter or retain a
    // reference. All-zero metadata is valid, in particular for bool fields.
    unsafe { f(&mut *metadata(owner_id())) }
}
fn index(addr: u64) -> usize {
    ((addr - BASE) / PAGE_SIZE) as usize
}
fn address(i: usize) -> u64 {
    BASE + i as u64 * PAGE_SIZE
}
impl Page {
    fn frame(&self, id: usize, i: usize) -> u64 {
        if !self.resident {
            0
        } else if self.zero {
            ZERO
        } else if let Some(file) = self.file.as_ref().filter(|_| !self.cow) {
            file.address(self.rights.execute)
        } else {
            private(id, i)
        }
    }
    fn translation(&self, id: usize, i: usize) -> u64 {
        let frame = self.frame(id, i);
        let mut rights = self.rights;
        if self.file.is_some() && !self.cow && self.sharing != Sharing::Writable {
            rights.write = false;
        }
        if rights.execute && !rights.read {
            // AP=10 denies EL0 data accesses. UXN stays clear for
            // instruction fetch and PXN prevents privileged execution.
            user_page(
                frame,
                Permissions {
                    read: true,
                    ..rights
                },
            ) & !USER
        } else {
            user_page(frame, rights)
        }
    }
    fn beyond(&self) -> bool {
        self.source != 0 && self.length == 0 || self.file.as_ref().is_some_and(Frame::beyond)
    }
    fn update(&self, i: usize) {
        publish(address(i), self.translation(owner_id(), i));
    }
    fn private_frame(&self) -> bool {
        self.resident && !self.zero && (self.file.is_none() || self.cow)
    }
    fn discard(&mut self, private_pages: &mut usize) {
        *private_pages -= usize::from(self.private_frame());
        self.resident = false;
        self.zero = false;
        self.cow = false;
    }
}
impl Map {
    fn mark(&mut self, i: usize) {
        let block = i / LEAVES;
        self.touched.0[block / 64] |= 1 << (block % 64);
        self.mapped[i] = true;
    }
    // Owner is detached. Drop live descriptions and file frames before
    // restoring the zero-filled representation of each used block.
    fn clear(&mut self, id: usize) {
        for range in self.touched.ranges() {
            self.mapped[range.clone()].fill(false);
            let pages = &mut self.pages[range.clone()];
            // SAFETY: table and metadata belong exclusively to this
            // inactive bank. No other fields in Page own resources.
            unsafe {
                let ptr = pages.as_mut_ptr();
                if self.files != 0 {
                    core::ptr::drop_in_place(core::ptr::slice_from_raw_parts_mut(ptr, LEAVES));
                }
                ptr.write_bytes(0, LEAVES);
                table(id).add(range.start).write_bytes(0, LEAVES);
            }
        }
        self.touched = Touched::default();
        self.files = 0;
        self.volume = 0;
        self.private_pages = 0;
    }
    fn set(&mut self, i: usize, next: Page) {
        self.private_pages -= usize::from(self.pages[i].private_frame());
        self.private_pages += usize::from(next.private_frame());
        self.files += usize::from(next.open.is_some());
        self.files -= usize::from(self.pages[i].open.is_some());
        self.volume += usize::from(next.file.is_some());
        self.volume -= usize::from(self.pages[i].file.is_some());
        publish(address(i), next.translation(owner_id(), i));
        self.pages[i] = next;
    }
}
pub(super) fn private_bytes() -> usize {
    (0..BANKS)
        .map(|id| {
            // SAFETY: dynamic launches have one vCPU. This runs outside
            // map edits and only reads one scalar per address space.
            (unsafe { (*metadata(id)).private_pages }) * PAGE_SIZE as usize
        })
        .sum()
}

pub(super) fn init_heap(heap: u64) {
    with_map(|m| {
        m.heap = heap;
        m.current = heap;
    })
}
/// Include mappings that can regain write access with mprotect, even
/// after close or fork. The open description pins the mount.
pub(crate) fn has_shared_writer(includes: impl Fn(&Description) -> bool) -> bool {
    (0..BANKS).any(|id| {
        // SAFETY: remount runs with IRQs masked on the sole dynamic
        // vCPU and holds no map borrow. No callback can schedule.
        let m = unsafe { &*metadata(id) };
        m.volume != 0
            && m.touched
                .indices()
                .map(|i| &m.pages[i])
                .any(|p| p.sharing == Sharing::Writable && p.open.as_deref().is_some_and(&includes))
    })
}
pub(super) fn revoke_eof() {
    for id in 0..BANKS {
        // SAFETY: no map borrow during completion. Inactive owners
        // can still have cached translations under their own ASIDs.
        let m = unsafe { &mut *metadata(id) };
        if m.volume == 0 {
            continue;
        }
        for i in m.touched.indices() {
            let p = &mut m.pages[i];
            if p.resident && p.file.as_ref().is_some_and(Frame::beyond) {
                p.discard(&mut m.private_pages);
                if id == owner_id() {
                    p.update(i);
                } else {
                    unsafe {
                        table(id).add(i).write_volatile(0);
                    }
                    invalidate(id, address(i));
                }
            }
        }
    }
}

pub(crate) fn retire_files() {
    // A vfork child may only retire its own translations after exec.
    if owner_id() != bank() {
        return;
    }
    sparse::retire();
    with_map(|m| {
        if m.files == 0 {
            m.private_pages = 0;
            return;
        }
        for i in m.touched.indices() {
            if m.pages[i].open.is_some() {
                m.set(i, EMPTY);
                m.mapped[i] = false;
            }
        }
        m.private_pages = 0;
    });
}
pub(crate) fn release_files() {
    // SAFETY: terminal VM exit, no further translations or frame reuse.
    for id in 0..BANKS {
        let m = unsafe { &mut *metadata(id) };
        if m.files != 0 {
            for i in m.touched.indices() {
                let p = &mut m.pages[i];
                p.file = None;
                p.open = None;
            }
            m.files = 0;
            m.volume = 0;
        }
    }
}

pub(super) fn reset(heap: u64) {
    with_map(|m| m.clear(owner_id()));
    init_heap(heap);
}
pub(super) fn fork(id: usize) {
    let parent = owner_id();
    // SAFETY: active and inactive metadata and tables are disjoint.
    // Never read from user VA, which may be PROT_NONE.
    unsafe {
        let src = &*metadata(parent);
        let child = &mut *metadata(id);
        assert_eq!(child.files, 0);
        child.clear(id);
        child.touched = src.touched;
        child.heap = src.heap;
        child.current = src.current;
        child.private_pages = src.private_pages;
        for range in src.touched.ranges() {
            child.mapped[range.clone()].copy_from_slice(&src.mapped[range]);
        }
        child.files = src.files;
        child.volume = src.volume;
        for i in src.touched.indices() {
            let p = &mut child.pages[i];
            *p = src.pages[i].clone();
            if p.private_frame() {
                (private(id, i) as *mut u8)
                    .copy_from_nonoverlapping(private(parent, i) as *const u8, PAGE_SIZE as usize);
                if p.rights.execute {
                    clean_code(private(id, i));
                }
            }
            table(id).add(i).write_volatile(p.translation(id, i));
        }
    }
}

fn fill(i: usize, data: &[u8]) {
    let dst = private(owner_id(), i) as *mut u8;
    // SAFETY: the private frame is unpublished. Source is pinned file
    // data in a separate region, and at most one page can be copied.
    unsafe {
        dst.copy_from_nonoverlapping(data.as_ptr(), data.len());
        dst.add(data.len())
            .write_bytes(0, PAGE_SIZE as usize - data.len());
    }
}

pub fn install(va: u64, rights: Permissions, data: PageData<'_>) {
    assert!(low(va) && va.is_multiple_of(PAGE_SIZE));
    let i = index(va);
    with_map(|m| {
        assert!(!m.mapped[i]);
        m.mark(i);
        let bytes = match data {
            PageData::Archive(bytes) => {
                // The detached L3 is empty. First access uses the same
                // EL1 fault path as a private archive mmap. An empty
                // ELF tail denotes zero-filled BSS, never a SIGBUS page.
                m.pages[i] = Page {
                    rights,
                    source: if bytes.is_empty() {
                        0
                    } else {
                        bytes.as_ptr() as u32
                    },
                    length: bytes.len() as u16,
                    ..EMPTY
                };
                return;
            }
            PageData::Staged(bytes) => bytes,
        };
        assert!(bytes.len() <= PAGE_SIZE as usize);
        fill(i, bytes);
        let frame = private(owner_id(), i);
        if rights.execute {
            clean_code(frame);
        }
        m.private_pages += 1;
        m.pages[i] = Page {
            rights,
            resident: true,
            ..EMPTY
        };
        // SAFETY: first installation after preflight. No EL0 entry
        // until the complete image has been synchronized.
        unsafe {
            entry(va).write_volatile(user_page(frame, rights));
        }
    })
}

pub(crate) fn has_cold() -> bool {
    with_map(|m| m.volume != 0) && backing::cold()
}

// Inspect metadata only. Ordinary validation and COW promotion still
// happen at the actual access, after any wait and bank switch.
pub(crate) fn missing(at: u64, len: u64, access: Access) -> Option<(u64, Frame)> {
    if len == 0 || !low(at) {
        return None;
    }
    let last = at.saturating_add(len - 1).min(BASE + SIZE - 1);
    with_map(|m| {
        for i in index(at)..=index(last) {
            let page = &m.pages[i];
            if !page.rights.allows(access) || page.beyond() {
                break;
            }
            if let Some(file) = &page.file {
                if file.cold() {
                    return Some((address(i).max(at), file.clone()));
                }
            }
        }
        None
    })
}

pub(crate) fn fault_signal(va: u64, access: Access) -> (u32, i32) {
    if sparse::contains(va) {
        return sparse::fault_signal(va, access);
    }
    if !low(va) {
        // Stack and signal trampoline are mapped outside the arena.
        return (
            11,
            if (STACK..STACK + STACK_SIZE as u64).contains(&va)
                || (0x1d0000..0x1d1000).contains(&va)
            {
                2
            } else {
                1
            },
        );
    }
    with_map(|m| {
        let i = index(va);
        let page = &m.pages[i];
        if !m.mapped[i] {
            (11, 1)
        } else if page.rights.allows(access) && page.beyond() {
            (7, 2)
        } else {
            (11, 2)
        }
    })
}
pub(in crate::memory) fn admit(va: u64, access: Access) -> bool {
    if sparse::contains(va) {
        return sparse::admit(va, access);
    }
    let i = index(va);
    with_map(|m| {
        let page = &mut m.pages[i];
        if !page.rights.allows(access) || page.beyond() {
            return false;
        }
        if let Some(file) = &page.file {
            if file.cold() {
                return false;
            }
            if access == Access::Write && !page.cow && page.sharing != Sharing::Writable {
                // SAFETY: distinct, pinned frames and no EL0 writer. Use
                // the supervisor alias even for execute-only mappings.
                unsafe {
                    (private(owner_id(), i) as *mut u8).copy_from_nonoverlapping(
                        file.address(false) as *const u8,
                        PAGE_SIZE as usize,
                    );
                }
                page.cow = true;
                m.private_pages += 1;
            } else if page.resident {
                return true;
            }
            page.resident = true;
            page.update(i);
            return true;
        }
        if page.resident && (!page.zero || access != Access::Write) {
            return true;
        }
        let zero = page.source == 0 && access != Access::Write;
        if !zero {
            let data = if page.source == 0 {
                &[][..]
            } else {
                // SAFETY: only immutable root files can set source. The
                // entire archive stays mapped and immutable across exec.
                unsafe {
                    core::slice::from_raw_parts(page.source as *const u8, page.length as usize)
                }
            };
            fill(i, data);
            m.private_pages += 1;
        }
        page.resident = true;
        page.zero = zero;
        page.update(i);
        true
    })
}

pub fn brk(addr: u64) -> Result<u64, u32> {
    with_map(|m| {
        if !(m.heap..=BASE + SIZE).contains(&addr) {
            return Ok(m.current);
        }
        let old = index(m.current.next_multiple_of(PAGE_SIZE));
        let new = index(addr.next_multiple_of(PAGE_SIZE));
        if old < new && m.mapped[old..new].contains(&true) {
            return Ok(m.current);
        }
        for i in old..new {
            m.mark(i);
            m.set(
                i,
                Page {
                    rights: Permissions::RW,
                    ..EMPTY
                },
            );
        }
        for i in new..old {
            m.mapped[i] = false;
            m.set(i, EMPTY);
        }
        m.current = addr;
        Ok(addr)
    })
}

pub(crate) enum Source {
    Anonymous,
    Archive(&'static [u8], Rc<Description>),
    Volume(usize, Rc<Description>, bool, bool),
}
pub(crate) struct Mapping {
    args: [u64; 6],
    req: Request,
    source: Source,
    frames: Vec<Frame>,
}

impl Mapping {
    pub(crate) fn new(
        a: [u64; 6],
        resolve: impl FnOnce(bool) -> Result<Source, u32>,
    ) -> Result<Self, u32> {
        let req = Request::parse::<Aarch64Abi>(a, SIZE)?;
        req.validate_fixed::<Aarch64Abi>(a[0])?;
        if req.flags & 0x2000 != 0 {
            return Err(95);
        }
        let source = if req.flags & 0x20 != 0 {
            if req.shared {
                return Err(95);
            }
            Source::Anonymous
        } else {
            if a[5]
                .checked_add(req.len)
                .is_none_or(|n| n > i64::MAX as u64)
            {
                return Err(75);
            }
            resolve(req.shared)?
        };
        let mut frames = Vec::new();
        if matches!(source, Source::Volume(..)) {
            with_map(|m| window::placement::<Aarch64Abi>(&m.mapped, BASE, a, req, true))?;
            frames
                .try_reserve_exact((req.len / PAGE_SIZE) as usize)
                .map_err(|_| 12u32)?;
        }
        Ok(Self {
            args: a,
            req,
            source,
            frames,
        })
    }

    // Reserve all sources before replacing even one MAP_FIXED page.
    // A miss parks only the calling task. The mapping is placed again
    // after resumption in case another thread edited the address space.
    pub(crate) fn advance(&mut self, root: &mut Root) -> Result<Option<(usize, usize)>, u32> {
        if let Source::Volume(id, _pin, shared_write, _) = &self.source {
            while self.frames.len() < (self.req.len / PAGE_SIZE) as usize {
                let pos = self.args[5] as usize + self.frames.len() * PAGE_SIZE as usize;
                let populate = self.req.flags & 0xc000 == 0x4000;
                let frame = match Frame::get(root, *id, pos, populate) {
                    Err(12) => {
                        root.reclaim_frames();
                        Frame::get(root, *id, pos, populate)?
                    }
                    other => other?,
                };
                let Some(frame) = frame else {
                    return Ok(Some((*id, pos)));
                };
                self.frames.push(frame);
            }
            if *shared_write {
                root.ram_mut(*id)?
                    .share(*id, self.args[5] as usize, &self.frames)?;
            }
        }
        Ok(None)
    }

    pub(crate) fn commit(&mut self) -> Result<u64, u32> {
        if matches!(self.source, Source::Volume(..)) {
            assert_eq!(self.frames.len(), (self.req.len / PAGE_SIZE) as usize);
        }
        let a = self.args;
        let req = self.req;
        let anonymous = matches!(self.source, Source::Anonymous);
        // Keep ordinary library alignment reservations near the low
        // file window. ld.so overlays them with fixed PT_LOAD mappings.
        let alignment = req.reservation && req.flags & 0x800 != 0;
        if anonymous
            && (sparse::contains(a[0]) || (!req.fixed && !alignment && req.len >= SIZE / 8))
        {
            return sparse::map(a, req);
        }
        with_map(|m| {
            let (range, rights) =
                match window::placement::<Aarch64Abi>(&m.mapped, BASE, a, req, true) {
                    Err(12) if anonymous && !req.fixed && !alignment => return sparse::map(a, req),
                    other => other?,
                };
            let first = range.start;
            let open = match &self.source {
                Source::Volume(_, file, ..) | Source::Archive(_, file) => Some(file),
                Source::Anonymous => None,
            };
            let mut frames = self.frames.drain(..);
            for i in range {
                let mut p = Page {
                    rights,
                    sharing: if !req.shared {
                        Sharing::Private
                    } else if matches!(self.source, Source::Volume(_, _, true, _)) {
                        Sharing::Writable
                    } else {
                        Sharing::ReadOnly
                    },
                    noexec: matches!(self.source, Source::Volume(_, _, _, true)),
                    file: frames.next(),
                    open: open.cloned(),
                    ..EMPTY
                };
                if let Source::Archive(bytes, _) = self.source {
                    let offset = a[5] as usize + (i - first) * PAGE_SIZE as usize;
                    let part = bytes.get(offset..).unwrap_or(&bytes[..0]);
                    p.source = part.as_ptr() as u32;
                    p.length = part.len().min(PAGE_SIZE as usize) as u16;
                }
                m.mark(i);
                m.set(i, p);
            }
            Ok(address(first))
        })
    }
}

pub fn mapping(number: u32, a: [u64; 6]) -> Result<u64, u32> {
    if number == 222 {
        // Anonymous mappings never borrow the file owner or park.
        return Mapping::new(a, |_| Err(9))?.commit();
    }
    if number == 233 && !matches!(a[2],0..=4|14..=15) {
        return Err(22);
    }
    let Some((addr, len, edit)) = mapping::edit::<Aarch64Abi>(number, a[0], a[1], a[2])? else {
        return Ok(0);
    };
    if sparse::contains(addr) {
        return sparse::edit(addr, len, edit, number == 233 && a[2] != 4);
    }
    if !low(addr) || addr.checked_add(len).is_none_or(|end| end > BASE + SIZE) {
        return Err(if number == 233 { 12 } else { 22 });
    }
    let range = index(addr)..index(addr + len);
    with_map(|m| {
        if edit != AnonymousEdit::Unmap && m.mapped[range.clone()].contains(&false) {
            return Err(12);
        }
        if let AnonymousEdit::Protect(p) = edit {
            if m.pages[range.clone()].iter().any(|page| {
                p.write && page.sharing == Sharing::ReadOnly || p.execute && page.noexec
            }) {
                return Err(13);
            }
        }
        if number == 233 && a[2] != 4 {
            return Ok(0);
        }
        for i in range {
            if edit == AnonymousEdit::Unmap {
                m.mapped[i] = false;
                m.set(i, EMPTY);
            } else {
                let p = &mut m.pages[i];
                match edit {
                    AnonymousEdit::Protect(rights) => p.rights = rights,
                    AnonymousEdit::Discard => p.discard(&mut m.private_pages),
                    AnonymousEdit::Unmap => unreachable!(),
                }
                p.update(i);
            }
        }
        Ok(0)
    })
}
