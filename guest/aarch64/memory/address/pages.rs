// SPDX-License-Identifier: GPL-3.0-or-later
//! Dynamic address space. Archive references live for the entire boot.
//! Writable-volume mappings own their clean frames through close, fork
//! and discard. No translation holds a pointer into the eviction cache.
use super::*;
use crate::exec::{ImagePage, PageData};
use trames_kernel::regions::Change;

mod maps;
pub(super) mod names;
pub(crate) use names::name_area;
pub(crate) const AUX_BYTES: usize = 54 * 8;

pub(crate) fn save_auxv(aux: &[u8]) {
    with_map(|m| {
        m.aux.fill(0);
        m.aux[..aux.len()].copy_from_slice(aux);
        m.aux_len = aux.len();
    })
}

pub(crate) fn get_auxv(at: u64, length: u64) -> Result<u64, u32> {
    let size = length.min(AUX_BYTES as u64) as usize;
    if size != 0 {
        // A user write may fault and reborrow the map.
        let saved = with_map(|m| m.aux);
        crate::memory::store(at, &saved[..size])?;
    }
    Ok(AUX_BYTES as u64)
}

pub(crate) fn thp(op: u64, value: u64, flags: u64) -> Result<u64, u32> {
    with_map(|m| match op {
        41 if flags == 0 || (value != 0 && flags == 2) => {
            m.thp = (value != 0) as u8 | flags as u8;
            Ok(0)
        }
        42 if value | flags == 0 => Ok(m.thp.into()),
        _ => Err(22),
    })
}
use crate::{
    files::Description,
    memory::{publish, USER, ZERO},
    root::Root,
};
pub(crate) use maps::{bind_image, Maps};
use trames_execution::{
    memory::{
        mapping::{self, mdwe::Mdwe, AnonymousEdit, MappingAbi, Request},
        Access,
    },
    Aarch64Abi,
};

use alloc::{rc::Rc, vec::Vec};
use backing::Frame;
use frames::Private;

// Zero-filled map metadata represents private, empty pages.
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(super) enum Sharing {
    Private = 0,
    ReadOnly,
    Writable,
}
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum Origin {
    Vacant = 0,
    Anonymous,
    Heap,
    Program,
    Interpreter,
    Ring,
    File,
}

#[derive(Clone)]
struct Page {
    origin: Origin,
    offset: u64,
    write_only: bool,
    // A mapping keeps the originating open description, distinct from
    // the clean frame shared by different opens of the same inode.
    open: Option<Rc<Description>>,
    file: Option<Frame>,
    // A local-pool pin, either a private page or an anonymous shared leaf.
    private: Option<Private>,
    source: usize, // immutable archive address, zero otherwise
    length: u16,   // zero with a nonzero source denotes a full page beyond EOF
    rights: Permissions,
    resident: bool,
    zero: bool,
    sharing: Sharing,
    noexec: bool,
}
const EMPTY: Page = Page {
    origin: Origin::Vacant,
    offset: 0,
    write_only: false,
    open: None,
    file: None,
    private: None,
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
    generation: u64,
    barriers: trames_kernel::barrier::SingleCpu,
    image: Option<crate::files::ExecFiles>,
    mdwe: Mdwe,
    thp: u8,
    aux: [u8; AUX_BYTES],
    aux_len: usize,
    names: Option<alloc::boxed::Box<names::Names>>,
    shmem: sparse::Files,
    touched: Touched,
    files: usize,
    volume: usize,
    heap: u64,
    current: u64,
    pages: [Page; ENTRIES],
}
use super::sparse::metadata;
/// Stable across task switches, renewed when a bank acquires another mm.
pub(crate) fn space_identity() -> u64 {
    with_map(|m| m.generation)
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
    fn frame(&self) -> u64 {
        if !self.resident {
            0
        } else if self.zero {
            ZERO
        } else if let Some(private) = &self.private {
            private.address()
        } else {
            self.file.as_ref().unwrap().address(self.rights.execute)
        }
    }
    fn translation(&self) -> u64 {
        let frame = self.frame();
        let mut rights = self.rights;
        if rights.write
            && self.sharing != Sharing::Writable
            && self
                .private
                .as_ref()
                .map_or(self.file.is_some(), Private::protected)
        {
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
        publish(address(i), self.translation());
    }
    fn charged(&self) -> bool {
        self.resident && !self.zero
    }
    fn discard(&mut self) -> Option<Private> {
        self.resident = false;
        self.zero = false;
        self.private.take()
    }
}
impl Map {
    // Shared anonymous mappings keep one object per extent. Avoid
    // growing every dense Page and keep unpopulated pages cheap at fork.
    fn replace_shared(
        &mut self,
        area: core::ops::Range<u64>,
        next: Option<sparse::Region>,
        edit: Change,
    ) -> Result<(), u32> {
        let change = self.shmem.prepare(area.clone(), next)?;
        if let Some(names) = &mut self.names {
            names.reserve(1)?;
        }
        sparse::edit_dense(area.clone(), edit)?;
        if let Some(names) = &mut self.names {
            names.replace(area, None);
        }
        self.shmem.apply(change);
        Ok(())
    }

    fn mark(&mut self, i: usize) {
        let block = i / LEAVES;
        self.touched.0[block / 64] |= 1 << (block % 64);
    }
    // Owner is detached. Drop live descriptions and file frames before
    // restoring the zero-filled representation of each used block.
    fn clear(&mut self, id: usize) {
        // Record placement is independent of PID and slot reuse. Old
        // proc maps descriptors must never match a different mm at this id.
        static SERIAL: AtomicUsize = AtomicUsize::new(1);
        let generation = SERIAL.load(Relaxed);
        SERIAL.store(generation.wrapping_add(1), Relaxed);
        self.generation = generation as u64;
        self.image = None;
        self.names = None;
        self.shmem = sparse::Files::default();
        self.aux_len = 0;
        self.barriers = Default::default();
        for range in self.touched.ranges() {
            let pages = &mut self.pages[range.clone()];
            // SAFETY: detached bank. Release frame references and file
            // descriptions before restoring the all-zero page metadata.
            unsafe {
                let ptr = pages.as_mut_ptr();
                core::ptr::drop_in_place(core::ptr::slice_from_raw_parts_mut(ptr, LEAVES));
                ptr.write_bytes(0, LEAVES);
                table(id).add(range.start).write_bytes(0, LEAVES);
            }
        }
        self.touched = Touched::default();
        self.files = 0;
        self.volume = 0;
    }
    fn set(&mut self, i: usize, next: Page) {
        sparse::dense_change(owner_id(), self.pages[i].charged(), next.charged());
        self.files += usize::from(next.open.is_some());
        self.files -= usize::from(self.pages[i].open.is_some());
        self.volume += usize::from(next.file.is_some());
        self.volume -= usize::from(self.pages[i].file.is_some());
        publish(address(i), next.translation());
        self.pages[i] = next;
    }
}
// The original VMA index counts reservations and inaccessible areas
// in both windows, independent of which translations are resident.
pub(crate) fn footprint(id: usize) -> (u64, usize) {
    sparse::footprint(id)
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
    spaces::live().any(|id| {
        // SAFETY: remount runs with IRQs masked on the sole dynamic
        // vCPU and holds no map borrow. No callback can schedule.
        let m = unsafe { &*metadata(id) };
        sparse::has_writer(id, &includes)
            || m.volume != 0
                && m.touched.indices().map(|i| &m.pages[i]).any(|p| {
                    p.sharing == Sharing::Writable && p.open.as_deref().is_some_and(&includes)
                })
    })
}
pub(super) fn revoke_eof() {
    for id in spaces::live() {
        // SAFETY: no map borrow during completion. Inactive owners
        // can still have cached translations under their own ASIDs.
        sparse::revoke_eof(id);
        let m = unsafe { &mut *metadata(id) };
        if m.volume == 0 {
            continue;
        }
        for i in m.touched.indices() {
            let p = &mut m.pages[i];
            if p.resident && p.file.as_ref().is_some_and(Frame::beyond) {
                sparse::dense_change(id, p.charged(), false);
                let _old = p.discard();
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
        spaces::release(bank());
        return;
    }
    let id = owner_id();
    context::detach();
    context::recycle(id);
    with_map(|m| m.clear(id));
    sparse::reset(id);
    context::select(0);
    OWNER.store(0, Relaxed);
    spaces::release(id);
}
pub(crate) fn release_files() {
    // Terminal VM exit can leave several address spaces alive. Unpin
    // archive buckets as well as file descriptions before the heap audit.
    context::detach();
    for id in spaces::live() {
        context::recycle(id);
        // SAFETY: no further translations or frame reuse in any bank.
        unsafe { (&mut *metadata(id)).clear(id) };
        sparse::reset(id);
        spaces::release(id);
    }
    spaces::shutdown();
}

pub(crate) fn membarrier(args: [u64; 6]) -> Result<u64, u32> {
    // with_map follows the translation owner, including a vfork borrower.
    with_map(|m| {
        m.barriers.call(args, || {
            // SAFETY: the only executing CPU is here in EL1. Complete prior
            // accesses and synchronize the local instruction stream before
            // returning to EL0. The writer owns any required cache maintenance.
            unsafe { asm!("dsb ish", "isb", options(nostack)) }
        })
    })
}

pub fn mdwe(a: [u64; 6]) -> Result<u64, u32> {
    with_map(|m| m.mdwe.control(a))
}

pub(super) fn policy() -> Mdwe {
    with_map(|m| m.mdwe)
}

pub(super) fn inherit() -> (Mdwe, u8) {
    with_map(|m| (m.mdwe.inherited(), m.thp))
}

pub(super) fn reset(heap: u64, inherited: (Mdwe, u8)) {
    with_map(|m| {
        m.clear(owner_id());
        (m.mdwe, m.thp) = inherited;
    });
    init_heap(heap);
}
pub(super) fn file_pin(va: u64) -> Option<Frame> {
    with_map(|m| m.pages[index(va)].file.clone())
}
fn fork_copy(page: &Page) -> bool {
    page.sharing != Sharing::Writable
        && page
            .private
            .as_ref()
            .is_some_and(|p| frames::pinned(p.address()))
}
pub(super) fn fork_copies() -> usize {
    with_map(|m| {
        m.touched
            .indices()
            .filter(|&i| fork_copy(&m.pages[i]))
            .count()
    })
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
        child.image = src.image.clone();
        child.barriers = src.barriers.fork();
        child.mdwe = src.mdwe.inherited();
        child.thp = src.thp;
        child.aux = src.aux;
        child.aux_len = src.aux_len;
        child.names = src.names.clone();
        child.shmem = src.shmem.clone();
        child.touched = src.touched;
        child.heap = src.heap;
        child.current = src.current;
        child.files = src.files;
        child.volume = src.volume;
        for i in src.touched.indices() {
            let p = &mut child.pages[i];
            *p = src.pages[i].clone();
            let slot = table(parent).add(i);
            let mut pte = slot.read_volatile();
            if fork_copy(p) {
                // Long-term writers retain the parent's physical page.
                // Install a snapshot in the child even under PROT_NONE.
                let old = p.private.as_ref().unwrap().address();
                p.private = Some(Private::owned(frames::duplicate(old)));
                pte = p.translation();
            } else if p.private.is_some()
                && p.sharing != Sharing::Writable
                && pte & 1 != 0
                && pte & crate::memory::RO == 0
            {
                pte |= crate::memory::RO;
                slot.write_volatile(pte);
            }
            table(id).add(i).write_volatile(pte);
        }
    }
}

pub fn install(va: u64, rights: Permissions, page: ImagePage) {
    assert!(low(va) && va.is_multiple_of(PAGE_SIZE));
    let i = index(va);
    with_map(|m| {
        assert!(m.pages[i].origin == Origin::Vacant);
        m.mark(i);
        let (origin, offset) = match page.file {
            Some((false, offset)) => (Origin::Program, offset),
            Some((true, offset)) => (Origin::Interpreter, offset),
            None => (Origin::Anonymous, 0),
        };
        let private = match page.data {
            PageData::Archive(bytes) => {
                // The detached L3 is empty. First access uses the same
                // EL1 fault path as a private archive mmap. An empty
                // ELF tail denotes zero-filled BSS, never a SIGBUS page.
                m.pages[i] = Page {
                    origin,
                    offset,
                    rights,
                    write_only: page.implicit_read,
                    source: if bytes.is_empty() {
                        0
                    } else {
                        bytes.as_ptr() as usize
                    },
                    length: bytes.len() as u16,
                    ..EMPTY
                };
                return;
            }
            PageData::Staged(frame) => frame.install(),
        };
        let frame = private.address();
        if rights.execute {
            clean_code(frame);
        }
        sparse::dense_change(owner_id(), false, true);
        m.pages[i] = Page {
            origin,
            offset,
            private: Some(private),
            rights,
            write_only: page.implicit_read,
            resident: true,
            ..EMPTY
        };
        // SAFETY: first installation after preflight. No EL0 entry
        // until the complete image has been synchronized.
        unsafe {
            entry(va).write_volatile(m.pages[i].translation());
        }
    })
}

// Futex namespaces 0 and 2 are reserved for address-space keys. Use
// the object identity and byte offset even before the first page fault,
// and across descriptor close, VMA splits and MADV_DONTNEED.
pub(crate) fn shared_word(va: u64) -> Option<(u64, u64, u64)> {
    if !crate::exec::enabled() {
        return None;
    }
    if sparse::contains(va) {
        return sparse::shared_word(va);
    }
    if !low(va) {
        return None;
    }
    with_map(|m| {
        let page = &m.pages[index(va)];
        if page.sharing == Sharing::Private || page.beyond() {
            return None;
        }
        let offset = page.offset + (va & (PAGE_SIZE - 1));
        if let Some(frame) = &page.file {
            Some((1, frame.inode(), offset))
        } else if matches!(page.origin, Origin::Anonymous | Origin::Ring) {
            let region = m.shmem.get(va)?;
            Some((3, region.object()?.inode, region.shared_offset(va)))
        } else if !page.beyond() {
            Some((4, page.source as u64 - page.offset, offset))
        } else {
            None
        }
    })
}

pub(crate) fn has_cold() -> bool {
    backing::cold() && (with_map(|m| m.volume != 0) || sparse::has_volume(owner_id()))
}

// Inspect metadata only. Ordinary validation and COW promotion still
// happen at the actual access, after any wait and bank switch.
pub(crate) fn missing(at: u64, len: u64, access: Access) -> Option<(u64, Frame)> {
    if len != 0 && sparse::contains(at) {
        return sparse::missing(at, len, access);
    }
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
        // The signal trampoline is mapped outside the arena.
        return (
            11,
            if (0x1d0000..0x1d1000).contains(&va) {
                2
            } else {
                1
            },
        );
    }
    with_map(|m| {
        let i = index(va);
        let page = &m.pages[i];
        if page.origin == Origin::Vacant {
            (11, 1)
        } else if page.rights.allows(access) && page.beyond() {
            (7, 2)
        } else {
            (11, 2)
        }
    })
}
pub(in crate::memory) fn admit(va: u64, access: Access) -> bool {
    resolve(va, access, false)
}

// Charge only the successful transition, whether the first access came
// from an EL0 exception or an EL1 user copy. A repeated pin is a hit.
pub(in crate::memory) fn resolve(va: u64, access: Access, major: bool) -> bool {
    if sparse::contains(va) {
        return sparse::admit(va, access, major);
    }
    let i = index(va);
    with_map(|m| {
        let page = &mut m.pages[i];
        if !page.rights.allows(access) || page.beyond() {
            return false;
        }
        if (page.sharing == Sharing::Writable && page.origin == Origin::Anonymous)
            || (page.origin == Origin::Ring
                && (!page.resident || page.sharing == Sharing::Writable))
        {
            if !page.resident {
                let region = m.shmem.get(va).unwrap();
                let object = region.object().unwrap();
                let Some(pin) = object.pin(region.shared_offset(address(i))) else {
                    return false;
                };
                let mut pin = pin;
                if page.sharing == Sharing::Private && access == Access::Write {
                    if !frames::room(1) {
                        return false;
                    }
                    pin.promote();
                }
                page.private = Some(pin);
                page.resident = true;
                sparse::dense_change(owner_id(), false, true);
                crate::interval::fault(major);
                page.update(i);
            }
            return true;
        }
        if let Some(private) = &mut page.private {
            // This path is shared by EL0 faults and EL1 copyout, futex
            // and clear_tid stores. A former sharer may now own it alone.
            if access == Access::Write
                && unsafe { entry(va).read_volatile() } & crate::memory::RO != 0
            {
                if frames::shared(private.address()) && !frames::room(1) {
                    return false;
                }
                private.promote();
                crate::interval::fault(major);
                page.update(i);
            }
            return true;
        }
        if let Some(file) = &page.file {
            if file.cold() {
                return false;
            }
            if access == Access::Write && page.sharing != Sharing::Writable {
                if !frames::room(1) {
                    return false;
                }
                page.private = Some(Private::owned(frames::duplicate(file.address(false))));
            } else if page.resident {
                return true;
            }
            crate::interval::fault(major);
            sparse::dense_change(owner_id(), page.charged(), true);
            page.resident = true;
            page.update(i);
            return true;
        }
        if page.resident && access != Access::Write {
            return true;
        }
        let zero = page.source == 0 && access != Access::Write;
        if !zero {
            if !frames::room(1) {
                return false;
            }
            let data = if page.source == 0 {
                &[][..]
            } else {
                // SAFETY: source names immutable bytes inside the boot archive.
                unsafe {
                    core::slice::from_raw_parts(page.source as *const u8, page.length as usize)
                }
            };
            page.private = Some(
                if page.source != 0 && access != Access::Write && !page.rights.write {
                    Private::archive(data)
                } else {
                    Private::new(data)
                },
            );
        }
        crate::interval::fault(major);
        sparse::dense_change(owner_id(), page.charged(), !zero);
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
        if old < new
            && (!sparse::vacant(address(old)..address(new))
                || sparse::edit_dense(
                    address(old)..address(new),
                    Change::Anonymous(Permissions::RW),
                )
                .is_err())
        {
            return Ok(m.current);
        }
        for i in old..new {
            m.mark(i);
            m.set(
                i,
                Page {
                    origin: Origin::Heap,
                    rights: Permissions::RW,
                    ..EMPTY
                },
            );
        }
        if new < old
            && m.replace_shared(address(new)..address(old), None, Change::Unmap)
                .is_err()
        {
            return Ok(m.current);
        }
        for i in new..old {
            m.set(i, EMPTY);
        }
        m.current = addr;
        Ok(addr)
    })
}

pub(crate) enum Source {
    Anonymous,
    Archive(&'static [u8], Rc<Description>, bool),
    Volume(usize, Rc<Description>, bool, bool),
    Ring(Rc<Description>, Rc<shmem::Object>),
}
impl Source {
    pub(super) fn sharing(&self, shared: bool) -> Sharing {
        if !shared {
            Sharing::Private
        } else if matches!(
            self,
            Self::Anonymous | Self::Ring(..) | Self::Volume(_, _, true, _)
        ) {
            Sharing::Writable
        } else {
            Sharing::ReadOnly
        }
    }
    pub(super) fn noexec(&self) -> bool {
        matches!(
            self,
            Self::Ring(..) | Self::Volume(_, _, _, true) | Self::Archive(_, _, true)
        )
    }
}

enum Location {
    Dense(core::ops::Range<usize>, Permissions),
    Sparse(u64),
}

// Use the same placement policy before a provider import and after a
// parked task resumes. Never redirect fixed mappings between windows.
fn placement(a: [u64; 6], req: Request) -> Result<Location, u32> {
    let high = || sparse::placement(a, req).map(Location::Sparse);
    let dense = || {
        sparse::dense_placement(a, req).map(|base| {
            Location::Dense(
                index(base)..index(base + req.len),
                Aarch64Abi::permissions(a[2]),
            )
        })
    };
    let prefer_high = sparse::contains(a[0]) || (!req.fixed && !low(a[0]) && req.len >= SIZE / 8);
    let first = if prefer_high { high() } else { dense() };
    match first {
        Err(12) if !req.fixed => {
            if prefer_high {
                dense()
            } else {
                high()
            }
        }
        result => result,
    }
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
        let req = Request::parse::<Aarch64Abi>(a)?;
        req.validate_fixed::<Aarch64Abi>(a[0])?;
        policy().check_mapping(Aarch64Abi::permissions(a[2]))?;
        if req.flags & 0x2000 != 0 {
            return Err(95);
        }
        let source = if req.flags & 0x20 != 0 {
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
            placement(a, req)?;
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

    fn populate(&self) -> bool {
        const MAP_POPULATE: u64 = 0x8000;
        const MAP_NONBLOCK: u64 = 0x10000;
        self.req.flags & (MAP_POPULATE | MAP_NONBLOCK) == MAP_POPULATE
    }

    // Reserve all sources before replacing even one MAP_FIXED page.
    // A miss parks only the calling task. The mapping is placed again
    // after resumption in case another thread edited the address space.
    pub(crate) fn advance(&mut self, root: &mut Root) -> Result<Option<(usize, usize)>, u32> {
        if let Source::Volume(id, _pin, shared_write, _) = &self.source {
            while self.frames.len() < (self.req.len / PAGE_SIZE) as usize {
                let pos = self.args[5] as usize + self.frames.len() * PAGE_SIZE as usize;
                let populate = self.populate();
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
        let start = self.install()?;
        // MAP_POPULATE is best effort. Resolve only after all metadata
        // borrows have ended. MAP_NONBLOCK suppresses prefaulting.
        if self.populate() {
            let access = match self.args[2] & 7 {
                0 => return Ok(start),
                4 => Access::Execute,
                p if p & 2 != 0 && !self.req.shared => Access::Write,
                _ => Access::Read,
            };
            for at in (start..start + self.req.len).step_by(PAGE_SIZE as usize) {
                if !admit(at, access) {
                    break;
                }
            }
        }
        Ok(start)
    }

    fn install(&mut self) -> Result<u64, u32> {
        if matches!(self.source, Source::Volume(..)) {
            assert_eq!(self.frames.len(), (self.req.len / PAGE_SIZE) as usize);
        }
        let a = self.args;
        let req = self.req;
        // File mappings can park during import. A sibling sharing this
        // address space may have tightened the policy before publication.
        if matches!(self.source, Source::Volume(..)) {
            policy().check_mapping(Aarch64Abi::permissions(a[2]))?;
        }
        let anonymous = matches!(self.source, Source::Anonymous);
        let (range, rights) = match placement(a, req)? {
            Location::Sparse(start) => {
                return sparse::map(start, a, req, &self.source, &mut self.frames)
            }
            Location::Dense(range, rights) => (range, rights),
        };
        with_map(|m| {
            let ring = matches!(self.source, Source::Ring(..));
            let area = address(range.start)..address(range.end);
            let requested = Permissions {
                read: a[2] & 1 != 0,
                ..rights
            };
            let change = if anonymous && !req.shared {
                Change::Anonymous(requested)
            } else {
                Change::Backed(requested)
            };
            if req.fixed || (anonymous && req.shared) || ring {
                let next = if ring || anonymous {
                    sparse::Region::new(
                        area.clone(),
                        a[5],
                        &self.source,
                        req.shared,
                        &mut self.frames,
                    )
                } else {
                    None
                };
                m.replace_shared(area, next, change)?;
            } else {
                sparse::edit_dense(area, change)?;
            }
            let first = range.start;
            let open = match &self.source {
                Source::Volume(_, file, ..) | Source::Archive(_, file, _) => Some(file),
                Source::Anonymous | Source::Ring(..) => None,
            };
            let mut frames = self.frames.drain(..);
            for i in range {
                let mut p = Page {
                    origin: if anonymous {
                        Origin::Anonymous
                    } else if ring {
                        Origin::Ring
                    } else {
                        Origin::File
                    },
                    offset: if anonymous {
                        if req.shared {
                            (i - first) as u64 * PAGE_SIZE
                        } else {
                            0
                        }
                    } else {
                        a[5] + (i - first) as u64 * PAGE_SIZE
                    },
                    write_only: a[2] & 3 == 2,
                    rights,
                    sharing: self.source.sharing(req.shared),
                    noexec: self.source.noexec(),
                    file: frames.next(),
                    open: open.cloned(),
                    ..EMPTY
                };
                if let Source::Ring(_, object) = &self.source {
                    if (i - first) as u64 * PAGE_SIZE >= object.len {
                        p.source = 1; // beyond the inserted pages
                    }
                }
                if let Source::Archive(bytes, _, _) = self.source {
                    let offset = p.offset as usize;
                    let part = bytes.get(offset..).unwrap_or(&bytes[..0]);
                    p.source = part.as_ptr() as usize;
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
        return sparse::edit(addr, len, edit, a[2], number == 233 && a[2] != 4);
    }
    if !low(addr) || addr.checked_add(len).is_none_or(|end| end > BASE + SIZE) {
        return Err(if number == 233 { 12 } else { 22 });
    }
    let range = index(addr)..index(addr + len);
    with_map(|m| {
        if edit != AnonymousEdit::Unmap && !sparse::covered(addr..addr + len) {
            return Err(12);
        }
        if let AnonymousEdit::Protect(p) = edit {
            if m.pages[range.clone()].iter().any(|page| {
                p.write && page.sharing == Sharing::ReadOnly
                    || p.execute && page.noexec
                    || !m.mdwe.allows_change(page.rights, p)
            }) {
                return Err(13);
            }
        }
        if number == 233 && a[2] != 4 {
            return Ok(0);
        }
        if edit == AnonymousEdit::Unmap {
            m.replace_shared(addr..addr + len, None, Change::Unmap)?;
        } else if let AnonymousEdit::Protect(p) = edit {
            sparse::edit_dense(
                addr..addr + len,
                Change::Protect(Permissions {
                    read: a[2] & 1 != 0,
                    ..p
                }),
            )?;
        }
        for i in range {
            if edit == AnonymousEdit::Unmap {
                m.set(i, EMPTY);
            } else {
                let p = &mut m.pages[i];
                let _old = match edit {
                    AnonymousEdit::Protect(rights) => {
                        p.write_only = a[2] & 3 == 2;
                        p.rights = rights;
                        None
                    }
                    AnonymousEdit::Discard => {
                        sparse::dense_change(owner_id(), p.charged(), false);
                        if p.origin == Origin::Ring {
                            p.source = 1;
                        }
                        p.discard()
                    }
                    AnonymousEdit::Unmap => unreachable!(),
                };
                p.update(i);
            }
        }
        Ok(0)
    })
}
