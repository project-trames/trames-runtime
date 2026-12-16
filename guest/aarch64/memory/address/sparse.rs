// SPDX-License-Identifier: GPL-3.0-or-later
//! Sparse anonymous and file mappings. Ranges own permissions. A missing
//! L2 entry costs no L3 initialization. Invalid L3 entries may retain a
//! private frame while PROT_NONE hides it. Page-table accesses are volatile.
use super::*;
mod files;
mod tables;
use crate::files::Description;
use crate::memory::{publish, FRAME, USER, ZERO};
use alloc::vec::Vec;
use backing::Frame;
pub(super) use files::{Files, Region};
use trames_execution::{
    memory::{
        mapping::{AnonymousEdit, MappingAbi, Request},
        Access,
    },
    Aarch64Abi,
};
use trames_kernel::regions::{initial_stack, Change, MemoryPolicy, RegionLayout, GUARD};

pub(super) const GRANT: u64 = 20 << 30;
pub(super) const STRIDE: u64 = 512 << 20;
pub(super) const BYTES: u64 = STRIDE * SEGMENTS as u64;
// Permanent supervisor roots. All sparse descendants use the frame pool.
const ROOT: u64 = 3 << 20;
// Bank zero reserves two MiB for optional EL1 stream rings.
pub(crate) const STREAMS: u64 = GRANT + (4 << 20);
// The dense map fits in each bank's supervisor gap, beyond all stream rings.
const METADATA: u64 = 6 << 20;
pub(super) fn metadata(id: usize) -> *mut pages::Map {
    (if id == 0 {
        GRANT + METADATA
    } else {
        spaces::base(id) + spaces::MAP
    }) as *mut pages::Map
}
pub(super) const ROOT_ROOM: u64 = STREAMS - GRANT - ROOT;
pub(super) fn root(id: usize) -> u64 {
    if id == 0 {
        GRANT + ROOT
    } else {
        spaces::base(id)
    }
}
pub(super) const DATA: u64 = 16 << 20;
pub(super) const CAPACITY: usize = (STRIDE - DATA) as usize;
pub(super) const CONTROL: u64 = 12 << 20;
const START: u64 = 4 << 30;
// Keep explicit low mappings compatible. Skip every direct alias and
// the largest possible archive window, regardless of the current grant.
const HIGH: u64 = 1 << 36;
const END: u64 = 1 << 48;
const WINDOWS: [core::ops::Range<u64>; 2] = [START..FIRST, HIGH..END];
pub(crate) const STACK_TOP: u64 = END;
pub(super) struct Space {
    layout: RegionLayout,
    files: Files,
    // Shared volume translations retain their clean frame in the file interval.
    count: usize,
    // Dense and sparse mappings share one high-water mark. Shadow zero
    // translations are not resident, private and file mappings both count.
    dense: usize,
    high: usize,
    tables: usize,
    volume: usize,
    limits: MemoryPolicy,
}

const _: () = assert!(
    START < FIRST
        && HIGH >= (ARCHIVE + ARCHIVE_MAX) as u64
        && BYTES.is_multiple_of(1 << 30)
        && GRANT + BYTES <= 1 << 36
        && size_of::<Space>() <= ROOT as usize
        && STREAMS + (2 << 20) <= GRANT + METADATA
        && METADATA + size_of::<pages::Map>() as u64 <= CONTROL
);

// Store the requested VMA permissions, including PROT_WRITE without
// PROT_READ. ARM data accesses still use the effective hardware rights.
fn effective(p: Permissions) -> Permissions {
    Permissions {
        read: p.read || p.write,
        ..p
    }
}

pub(super) fn dense_placement(args: [u64; 6], req: Request) -> Result<u64, u32> {
    if req.len > super::SIZE {
        return Err(12);
    }
    let window = BASE..BASE + super::SIZE;
    let hint = args[0] & !(PAGE_SIZE - 1);
    let fits = hint >= BASE && hint <= window.end - req.len;
    active(|s| {
        let regions = s.layout.regions();
        if req.fixed {
            if !fits {
                return Err(12);
            }
            if req.flags & 0x100000 != 0 && !regions.vacant(hint..hint + req.len) {
                return Err(17);
            }
            return Ok(hint);
        }
        if fits && regions.vacant(hint..hint + req.len) {
            return Ok(hint);
        }
        regions.top_down(window, req.len).ok_or(12)
    })
}

pub(super) fn vacant(area: core::ops::Range<u64>) -> bool {
    active(|s| s.layout.regions().vacant(area))
}
pub(super) fn covered(area: core::ops::Range<u64>) -> bool {
    active(|s| s.layout.regions().covers(area))
}
pub(super) fn edit_dense(area: core::ops::Range<u64>, change: Change) -> Result<(), u32> {
    active(|s| s.change(area, change))
}
pub(super) fn image(area: core::ops::Range<u64>, change: Change) {
    // The ELF image has already been admitted. A later reduction of
    // max_map_count restricts new VMAs, not publication of existing ones.
    active(|s| s.layout.change(area, change, usize::MAX).unwrap());
}

pub(super) fn anonymous(range: core::ops::Range<u64>) -> bool {
    active(|s| s.layout.regions().covers(range.clone()) && s.files.overlaps(range).is_empty())
}

pub(super) fn visit(
    id: usize,
    mut f: impl FnMut(core::ops::Range<u64>, Permissions, Option<&Region>, bool) -> Result<(), u32>,
) -> Result<(), u32> {
    // SAFETY: single dynamic CPU, no map edits during procfs formatting.
    let s = unsafe { &*state(id) };
    for (start, end, rights) in s.layout.regions().overlapping(START, END) {
        let range = start..end;
        let mut at = range.start;
        for file in s.files.overlaps(range.clone()) {
            if at < file.range.start {
                f(at..file.range.start, rights, None, false)?;
                at = file.range.start;
            }
            let end = file.range.end.min(range.end);
            f(at..end, rights, Some(file), false)?;
            at = end;
        }
        if at < range.end {
            let stack = s
                .layout
                .stack_at(STACK_TOP - 1)
                .filter(|stack| stack.start < range.end && stack.end > at);
            if let Some(stack) = &stack {
                if at < stack.start {
                    f(at..stack.start, rights, None, false)?;
                    at = stack.start;
                }
            }
            f(at..range.end, rights, None, stack.is_some())?;
        }
    }
    Ok(())
}

pub(crate) fn peak(id: usize) -> usize {
    // SAFETY: sampled outside the owner’s page edits on the dynamic CPU.
    unsafe { (*state(id)).high * PAGE_SIZE as usize }
}

// Dense metadata and Space are disjoint, and only the dynamic CPU
// edits either. Never called during a sparse map transaction.
pub(super) fn dense_change(id: usize, was: bool, now: bool) {
    if was != now {
        let space = unsafe { &mut *state(id) };
        space.dense = space.dense + usize::from(now) - usize::from(was);
        space.observe();
    }
}

pub(super) fn footprint(id: usize) -> (u64, usize) {
    // SAFETY: single dynamic CPU, outside a mapping operation.
    let space = unsafe { &*state(id) };
    (
        space.layout.regions().bytes(),
        space.count + space.volume + space.dense,
    )
}

pub(super) fn contains(va: u64) -> bool {
    (START..FIRST).contains(&va) || (HIGH..END).contains(&va)
}

fn window_end(va: u64) -> u64 {
    if va < FIRST {
        FIRST
    } else {
        END
    }
}

// Four permanent translation tables plus one L3 per dense block.
pub(super) const PERMANENT: usize = 4 + ENTRIES / 512;
pub(super) fn table_pages(id: usize) -> usize {
    // SAFETY: procfs runs outside any map edit on the only dynamic CPU.
    unsafe { (*state(id)).tables }
}

pub(crate) fn page_table_kb(id: usize) -> usize {
    (PERMANENT + table_pages(id)) * (PAGE_SIZE as usize / 1024)
}

fn state(id: usize) -> *mut Space {
    (if id == 0 {
        GRANT
    } else {
        spaces::base(id) + spaces::SPARSE
    }) as *mut Space
}

pub(crate) const fn initial_policy() -> MemoryPolicy {
    MemoryPolicy::new(super::STACK_SIZE as u64, 0, 0)
}
pub(super) fn initialize(id: usize) {
    // A vfork child borrows translations, never the parent's limits.
    // SAFETY: the issuing bank is live and distinct from the new one.
    let limits = if id == 0 {
        initial_policy()
    } else {
        unsafe { (*state(super::bank())).limits.fork() }
    };
    // SAFETY: a fresh, aligned supervisor record, before its first use.
    // Recycled records drop both indexes and backing handles in reset.
    unsafe {
        state(id).write(Space {
            layout: RegionLayout::default(),
            files: Files::default(),
            count: 0,
            dense: 0,
            high: 0,
            tables: 0,
            volume: 0,
            limits,
        });
    }
}

fn active<T>(f: impl FnOnce(&mut Space) -> T) -> T {
    // SAFETY: EL1 runs on one CPU with interrupts masked. No callback
    // schedules or reenters the map. Each record is initialized before use.
    unsafe { f(&mut *state(owner_id())) }
}

pub(super) fn entry(va: u64) -> *mut u64 {
    tables::find(owner_id(), va).expect("unadmitted sparse page")
}

pub(super) fn reset(id: usize) {
    // SAFETY: the owner is detached and its ASID has been invalidated.
    let s = unsafe { &mut *state(id) };
    s.dense = 0;
    s.high = 0;
    s.layout = RegionLayout::default();
    if s.tables != 0 {
        for window in WINDOWS {
            let released = tables::walk(id, window, true, |_, ptr, pte| {
                let pa = pte & FRAME;
                unsafe { ptr.write_volatile(0) };
                if pa != ZERO {
                    s.retire(pa);
                }
            });
            s.tables -= released;
        }
    }
    assert_eq!((s.count, s.volume, s.tables), (0, 0, 0));
    s.files = Files::default();
}

pub(super) fn file_pin(va: u64) -> Option<Frame> {
    active(|s| s.files.get(va)?.frame(va).cloned())
}
fn fork_copy(pte: u64) -> bool {
    let frame = pte & FRAME;
    pte & SHMEM == 0 && frame != ZERO && !volume(frame) && frames::pinned(frame)
}
pub(super) fn fork_copies() -> usize {
    let mut count = 0;
    for window in WINDOWS {
        tables::walk(owner_id(), window, false, |_, _, pte| {
            count += usize::from(fork_copy(pte))
        });
    }
    count
}

pub(super) fn fork(child: usize) {
    let parent = owner_id();
    // SAFETY: the inactive child has a separate root and no live
    // references. Only the boot CPU can modify its parent's translations.
    unsafe {
        let src = &*state(parent);
        let dst = &mut *state(child);
        dst.layout = src.layout.clone();
        assert_eq!((dst.count, dst.volume, dst.tables), (0, 0, 0));
        dst.files = src.files.clone();
        dst.count = src.count;
        dst.volume = src.volume;
        dst.dense = src.dense;
        // A fork starts with the inherited resident set, never the
        // parent's historical maximum.
        dst.high = dst.count + dst.volume + dst.dense;
        for window in WINDOWS {
            tables::walk(parent, window, false, |va, ptr, mut pte| {
                let frame = pte & FRAME;
                if fork_copy(pte) {
                    // Preserve software flags and protection on hidden leaves.
                    pte = (pte & !FRAME) | frames::duplicate(frame);
                } else if frame != ZERO && !volume(frame) {
                    frames::retain(frame);
                    if pte & 1 != 0 && pte & crate::memory::RO == 0 && pte & SHMEM == 0 {
                        pte |= crate::memory::RO;
                        ptr.write_volatile(pte);
                    }
                }
                // Same path as the parent, charged against the child's
                // independent allowance. No allocation for vacant spans.
                tables::ensure(child, va, &mut dst.tables, 0)
                    .unwrap()
                    .write_volatile(pte);
            });
        }
    }
}

// EL1 stage-1 leaf bit 55 is software-defined. Preserve the distinction
// between a shared data pin and a private COW pin without a VMA search
// for each resident page at fork or mprotect (also across PROT_NONE).
const SHMEM: u64 = 1 << 55;
fn volume(pa: u64) -> bool {
    backing::contains(pa)
}
fn translation(frame: u64, mut rights: Permissions, shared_write: bool) -> u64 {
    if rights.write && frame != ZERO && !shared_write && (volume(frame) || frames::protected(frame))
    {
        rights.write = false;
    }
    let desc = if rights.execute && !rights.read {
        user_page(
            frame,
            Permissions {
                read: true,
                ..rights
            },
        ) & !USER
    } else if !rights.read && frame != ZERO {
        // An invalid descriptor cannot be accessed even from EL1 via EL0 VA.
        frame | UXN | PXN
    } else {
        user_page(frame, rights)
    };
    if shared_write && !volume(frame) {
        desc | SHMEM
    } else {
        desc
    }
}

impl Space {
    fn observe(&mut self) {
        self.high = self.high.max(self.count + self.volume + self.dense);
    }
    fn retire(&mut self, pa: u64) {
        if volume(pa) {
            self.volume -= 1;
        } else {
            frames::release(pa);
            self.count -= 1;
        }
    }

    fn update(&mut self, start: u64, end: u64, rights: Option<Permissions>) {
        let released = tables::walk(owner_id(), start..end, rights.is_none(), |va, ptr, pte| {
            let frame = pte & FRAME;
            if let Some(p) = rights {
                let writable = if volume(frame) {
                    let r = self.files.get(va).unwrap();
                    if p.execute {
                        r.frame(va).unwrap().address(true);
                    }
                    r.writable()
                } else {
                    pte & SHMEM != 0
                };
                crate::memory::publish_at(va, translation(frame, p, writable), ptr);
            } else {
                crate::memory::publish_at(va, 0, ptr);
                if frame != ZERO {
                    self.retire(frame);
                }
            }
        });
        self.tables -= released;
    }
}

// Read the live mirror without borrowing the task or its resource gate.
pub(crate) fn address_limit() -> u64 {
    active(|s| s.policy().address_space())
}

pub(crate) fn set_memory_limit(bank: usize, resource: u64, soft: u64) {
    // SAFETY: the target is live on this single-CPU profile. Limit exchange
    // runs outside map edits, and cannot schedule or call an external service.
    unsafe {
        (*state(bank)).limits.set(resource, soft);
    }
}

// Exec has committed a fresh address space. Only pages containing the
// initial argument vector need to be present for the EL1 copies. All
// subsequent growth and COW go through normal sparse faults.
pub(crate) fn prepare_stack(sp: u64, soft: u64) {
    active(|s| {
        // Exec snapshots the stack budget before reading the vectors.
        // Keep any later prlimit change live for subsequent growth.
        let range = initial_stack(STACK_TOP, sp, soft);
        assert!(s.layout.regions().vacant(range.clone()));
        s.layout.install_stack(range);
    });
    for va in (sp & !(PAGE_SIZE - 1)..STACK_TOP).step_by(PAGE_SIZE as usize) {
        assert!(admit(va, Access::Write, false));
    }
}
impl Space {
    fn policy(&self) -> &MemoryPolicy {
        let bank = super::bank();
        if bank == owner_id() {
            &self.limits
        } else {
            // SAFETY: vfork keeps the borrower's own bank alive and
            // distinct from the owner until exec or exit.
            unsafe { &(*state(bank)).limits }
        }
    }
    fn change(&mut self, range: core::ops::Range<u64>, change: Change) -> Result<(), u32> {
        if matches!(change, Change::Anonymous(_) | Change::Backed(_))
            && !self.layout.admits_growth(
                self.policy().address_space(),
                range.end - range.start,
                Some(range.start),
            )
        {
            return Err(12);
        }
        // Fork shares the persistent index. Leave space for split nodes
        // and copied paths in the permissions and origins trees.
        if crate::arena::metadata_room() < 32768 {
            return Err(12);
        }
        self.layout
            .change(range, change, crate::files::sysctl::max_map_count())
    }
    fn grow_stack(&mut self, va: u64) -> Option<Permissions> {
        if va < HIGH || crate::arena::metadata_room() < 32768 {
            return None;
        }
        let (soft, space) = self.policy().bounds();
        self.layout.grow_stack(va, soft, space)
    }
}

pub(super) fn admit(va: u64, access: Access, major: bool) -> bool {
    active(|s| {
        let Some(rights) = s
            .layout
            .regions()
            .at(va)
            .or_else(|| s.grow_stack(va))
            .map(effective)
            .filter(|p| p.allows(access))
        else {
            return false;
        };
        let id = owner_id();
        // SAFETY: no map edit or task switch can race this admission.
        let pte = tables::find(id, va).map_or(0, |ptr| unsafe { ptr.read_volatile() });
        let old = pte & FRAME;
        let aligned = va & !(PAGE_SIZE - 1);
        let write = access == Access::Write;
        if old != 0 && (!write || pte & crate::memory::RO == 0) {
            return true;
        }
        if old != 0 && old != ZERO && !volume(old) {
            if pte & SHMEM != 0 {
                publish(aligned, translation(old, rights, true));
                return true;
            }
            if frames::shared(old) {
                if !frames::room(1) {
                    return false;
                }
                let copy = frames::duplicate(old);
                publish(aligned, translation(copy, rights, false));
                frames::release(old);
            } else {
                frames::forget(old);
                publish(aligned, translation(old, rights, false));
            }
            crate::interval::fault(major);
            return true;
        }
        let file = s.files.get(aligned);
        if file.is_some_and(|f| f.beyond(aligned)) {
            return false;
        }
        let clean = file.and_then(|f| f.frame(aligned));
        if clean.is_some_and(|f| f.cold()) {
            return false;
        }
        let writable = file.is_some_and(|f| f.writable());
        let object = file.and_then(Region::object);
        let private = if object.is_some() {
            write && !writable
        } else if clean.is_some() {
            write && !writable
        } else {
            file.is_some() || write
        };
        let data = usize::from(private);
        if !frames::room(data) {
            return false;
        }
        let Some(ptr) = tables::ensure(id, va, &mut s.tables, data) else {
            return false;
        };
        let frame = if let Some(object) = object {
            let Some(pin) = object.pin(file.unwrap().shared_offset(aligned)) else {
                return false;
            };
            if private {
                frames::duplicate(pin.address())
            } else {
                pin.into_leaf()
            }
        } else if let Some(clean) = clean {
            if private {
                frames::duplicate(clean.address(false))
            } else {
                clean.address(rights.execute)
            }
        } else if let Some(file) = file {
            let bytes = file.archive_page(aligned);
            if write {
                frames::allocate(bytes)
            } else {
                frames::Private::archive(bytes).into_leaf()
            }
        } else if write {
            frames::allocate(&[])
        } else {
            ZERO
        };
        if volume(old) {
            s.volume -= 1;
        }
        if volume(frame) {
            s.volume += 1;
        } else if frame != ZERO {
            s.count += 1;
        }
        s.observe();
        crate::interval::fault(major);
        crate::memory::publish_at(aligned, translation(frame, rights, writable), ptr);
        true
    })
}

pub(super) fn shared_word(va: u64) -> Option<(u64, u64, u64)> {
    active(|s| {
        let r = s.files.get(va)?;
        if r.sharing == pages::Sharing::Private || r.beyond(va) {
            return None;
        }
        let offset = r.offset(va);
        if let Some(frame) = r.frame(va) {
            Some((1, frame.inode(), offset))
        } else if let Some(obj) = r.object() {
            Some((3, obj.inode, r.shared_offset(va)))
        } else if !r.beyond(va) {
            Some((4, r.archive_page(va).as_ptr() as u64 - offset, offset))
        } else {
            None
        }
    })
}

pub(super) fn has_volume(id: usize) -> bool {
    // SAFETY: no active interval edit on this CPU.
    unsafe { &*state(id) }
        .files
        .all()
        .iter()
        .any(|r| r.frame(r.range.start).is_some())
}
pub(super) fn has_writer(id: usize, includes: &impl Fn(&Description) -> bool) -> bool {
    unsafe { &*state(id) }
        .files
        .all()
        .iter()
        .any(|r| r.writable() && r.open.as_deref().is_some_and(includes))
}

pub(super) fn missing(at: u64, len: u64, access: Access) -> Option<(u64, Frame)> {
    active(|s| {
        let end = at.saturating_add(len).min(window_end(at));
        let mut from = at;
        for file in s.files.overlaps(at..end) {
            let base = from.max(file.range.start);
            let stop = end.min(file.range.end);
            if from < base
                && !s
                    .layout
                    .regions()
                    .covers_with(from..base, |p| effective(p).allows(access))
            {
                return None;
            }
            if file.object().is_some() {
                if file.beyond(stop - 1)
                    || !s
                        .layout
                        .regions()
                        .covers_with(base..stop, |p| effective(p).allows(access))
                {
                    return None;
                }
                from = stop;
                continue;
            }
            let mut va = base;
            while va < stop {
                if !effective(s.layout.regions().at(va)?).allows(access)
                    || file.beyond(va & !(PAGE_SIZE - 1))
                {
                    return None;
                }
                if let Some(frame) = file.frame(va) {
                    if frame.cold() {
                        return Some((va, frame.clone()));
                    }
                }
                va = (va + 1).next_multiple_of(PAGE_SIZE);
            }
            from = stop;
        }
        None
    })
}

pub(super) fn revoke_eof(id: usize) {
    // SAFETY: file mutation has finished. All tasks are stopped on the
    // single dynamic CPU. Ignore old L3 contents behind absent directories.
    let s = unsafe { &mut *state(id) };
    if s.volume == 0 && s.count == 0 {
        return;
    }
    for file in s.files.all() {
        if file.frame(file.range.start).is_none() {
            continue;
        }
        let released = tables::walk(id, file.range.clone(), true, |va, slot, pte| {
            if !file.beyond(va) {
                return;
            }
            let pa = pte & FRAME;
            unsafe { slot.write_volatile(0) };
            invalidate(id, va);
            if volume(pa) {
                s.volume -= 1;
            } else {
                frames::release(pa);
                s.count -= 1;
            }
        });
        s.tables -= released;
    }
}

pub(super) fn fault_signal(va: u64, access: Access) -> (u32, i32) {
    active(|s| match s.layout.regions().at(va).map(effective) {
        None => (11, 1),
        Some(p) if !p.allows(access) => (11, 2),
        Some(_) => (7, 2),
    })
}

pub(super) fn placement(args: [u64; 6], req: Request) -> Result<u64, u32> {
    active(|s| {
        let hint = args[0] & !(PAGE_SIZE - 1);
        let fits = contains(hint) && req.len <= window_end(hint) - hint;
        let start = if req.fixed {
            if !fits {
                return Err(12);
            }
            if req.flags & 0x100000 != 0 && !s.layout.regions().vacant(hint..hint + req.len) {
                return Err(17);
            }
            hint
        } else if fits && s.layout.regions().vacant(hint..hint + req.len) {
            hint
        } else {
            let ceiling = s.layout.stack_at(STACK_TOP - 1).map_or(END, |stack| {
                let gap = s
                    .policy()
                    .stack()
                    .saturating_add(GUARD)
                    .clamp(128 << 20, (END - HIGH) / 6 * 5);
                stack
                    .start
                    .saturating_sub(GUARD)
                    .min(END - (gap & !(PAGE_SIZE - 1)))
            });
            s.layout
                .regions()
                .top_down(HIGH..ceiling, req.len)
                .or_else(|| s.layout.regions().top_down(START..FIRST, req.len))
                .ok_or(12u32)?
        };
        Ok(start)
    })
}

pub(super) fn map(
    start: u64,
    args: [u64; 6],
    req: Request,
    source: &pages::Source,
    frames: &mut Vec<Frame>,
) -> Result<u64, u32> {
    active(|s| {
        let end = start + req.len;
        let next = Region::new(start..end, args[5], source, req.shared, frames);
        let backed = next.is_some();
        let change = s.files.prepare(start..end, next)?;
        let rights = Permissions {
            read: args[2] & 1 != 0,
            ..Aarch64Abi::permissions(args[2])
        };
        let edit = if backed {
            Change::Backed(rights)
        } else {
            Change::Anonymous(rights)
        };
        if req.fixed {
            pages::names::changing(start..end, || s.change(start..end, edit))?;
            s.update(start, end, None);
        } else {
            s.change(start..end, edit)?;
        }
        s.files.apply(change);
        Ok(start)
    })
}

pub(super) fn edit(
    start: u64,
    len: u64,
    op: AnonymousEdit,
    prot: u64,
    advice: bool,
) -> Result<u64, u32> {
    if len > window_end(start) - start {
        return Err(12);
    }
    active(|s| {
        let end = start + len;
        if op != AnonymousEdit::Unmap && !s.layout.regions().covers(start..end) {
            return Err(12);
        }
        if advice {
            return Ok(0);
        }
        let mut change = None;
        let rights = match op {
            AnonymousEdit::Discard => {
                s.files.discard_rings(start..end)?;
                None
            }
            AnonymousEdit::Unmap => {
                change = s.files.prepare(start..end, None)?;
                pages::names::changing(start..end, || s.change(start..end, Change::Unmap))?;
                None
            }
            AnonymousEdit::Protect(p) => {
                if s.files.overlaps(start..end).iter().any(|r| !r.allows(p)) {
                    return Err(13);
                }
                let gate = pages::policy();
                if gate.restricted()
                    && p.execute
                    && !s
                        .layout
                        .regions()
                        .covers_with(start..end, |old| gate.allows_change(effective(old), p))
                {
                    return Err(13);
                }
                s.change(
                    start..end,
                    Change::Protect(Permissions {
                        read: prot & 1 != 0,
                        ..p
                    }),
                )?;
                Some(p)
            }
        };
        s.update(start, end, rights);
        s.files.apply(change);
        Ok(0)
    })
}
