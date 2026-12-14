// SPDX-License-Identifier: GPL-3.0-or-later
//! Dynamic address space. An immutable archive remains pinned for the
//! entire boot. A file page survives fd reuse and can be faulted again
//! after discard. Writable overlay files require a separate backing owner.
use super::*;
use crate::{
    files,
    memory::{publish, USER, ZERO},
    window,
};
use trames_execution::{
    memory::{
        mapping::{self, AnonymousEdit, Request},
        Access,
    },
    Aarch64Abi,
};

#[derive(Clone, Copy)]
struct Page {
    source: u32, // immutable archive address, zero for anonymous
    length: u16, // zero with a nonzero source denotes a full page beyond EOF
    rights: Permissions,
    resident: bool,
    zero: bool,
    shared: bool,
}
const EMPTY: Page = Page {
    source: 0,
    length: 0,
    rights: Permissions::NONE,
    resident: false,
    zero: false,
    shared: false,
};

pub(super) struct Map {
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
    fn frame(self, id: usize, i: usize) -> u64 {
        if !self.resident {
            0
        } else if self.zero {
            ZERO
        } else {
            private(id, i)
        }
    }
    fn translation(self, id: usize, i: usize) -> u64 {
        let frame = self.frame(id, i);
        if self.rights.execute && !self.rights.read {
            // AP=10 denies EL0 data accesses. UXN stays clear for
            // instruction fetch and PXN prevents privileged execution.
            user_page(
                frame,
                Permissions {
                    read: true,
                    ..self.rights
                },
            ) & !USER
        } else {
            user_page(frame, self.rights)
        }
    }
    fn beyond(self) -> bool {
        self.source != 0 && self.length == 0
    }
    fn set(&mut self, i: usize, next: Self) {
        publish(address(i), next.translation(owner_id(), i));
        *self = next;
    }
}
pub(super) fn init_heap(heap: u64) {
    with_map(|m| {
        m.heap = heap;
        m.current = heap;
    })
}
pub(super) fn reset(heap: u64) {
    // SAFETY: detached, no outstanding map borrow, all-zero is empty.
    unsafe {
        metadata(owner_id()).write_bytes(0, 1);
        table(owner_id()).write_bytes(0, ENTRIES);
    }
    init_heap(heap);
}
pub(super) fn fork(id: usize) {
    let parent = owner_id();
    // SAFETY: active and inactive metadata and tables are disjoint.
    // Never read from user VA, which may be PROT_NONE.
    unsafe {
        metadata(id).copy_from_nonoverlapping(metadata(parent), 1);
        let child = &mut *metadata(id);
        for (i, p) in child.pages.iter().enumerate() {
            if p.resident && !p.zero {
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

pub fn install(va: u64, rights: Permissions, bytes: &[u8]) {
    assert!(contains(va) && va.is_multiple_of(PAGE_SIZE) && bytes.len() <= PAGE_SIZE as usize);
    let i = index(va);
    with_map(|m| {
        assert!(!m.mapped[i]);
        fill(i, bytes);
        let frame = private(owner_id(), i);
        if rights.execute {
            clean_code(frame);
        }
        m.mapped[i] = true;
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

pub(crate) fn fault_signal(va: u64, access: Access) -> (u32, i32) {
    if !contains(va) {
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
        let page = m.pages[i];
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
    let i = index(va);
    with_map(|m| {
        let page = &mut m.pages[i];
        if !page.rights.allows(access) || page.beyond() {
            return false;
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
        }
        page.set(
            i,
            Page {
                resident: true,
                zero,
                ..*page
            },
        );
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
            m.mapped[i] = true;
            m.pages[i].set(
                i,
                Page {
                    rights: Permissions::RW,
                    ..EMPTY
                },
            );
        }
        for i in new..old {
            m.mapped[i] = false;
            m.pages[i].set(i, EMPTY);
        }
        m.current = addr;
        Ok(addr)
    })
}

pub fn mapping(number: u32, a: [u64; 6]) -> Result<u64, u32> {
    if number == 222 {
        let req = Request::parse::<Aarch64Abi>(a, SIZE)?;
        req.validate_fixed::<Aarch64Abi>(a[0])?;
        if req.flags & 0x2000 != 0 {
            return Err(95);
        }
        let file = if req.flags & 0x20 != 0 {
            if req.shared {
                return Err(95);
            }
            None
        } else {
            if a[5]
                .checked_add(req.len)
                .is_none_or(|n| n > i64::MAX as u64)
            {
                return Err(75);
            }
            Some(files::mapping(a[4] as u32, req.shared && a[2] & 2 != 0)?)
        };
        return with_map(|m| {
            let (range, rights) = window::placement::<Aarch64Abi>(&m.mapped, BASE, a, req, true)?;
            let first = range.start;
            for i in range {
                let mut p = Page {
                    rights,
                    shared: req.shared,
                    ..EMPTY
                };
                if let Some(bytes) = file {
                    let offset = a[5] as usize + (i - first) * PAGE_SIZE as usize;
                    let part = bytes.get(offset..).unwrap_or(&bytes[..0]);
                    p.source = part.as_ptr() as u32;
                    p.length = part.len().min(PAGE_SIZE as usize) as u16;
                }
                m.mapped[i] = true;
                m.pages[i].set(i, p);
            }
            Ok(address(first))
        });
    }
    if number == 233 && !matches!(a[2],0..=4|14..=15) {
        return Err(22);
    }
    let Some((addr, len, edit)) = mapping::edit::<Aarch64Abi>(number, a[0], a[1], a[2])? else {
        return Ok(0);
    };
    if !contains(addr) || addr.checked_add(len).is_none_or(|end| end > BASE + SIZE) {
        return Err(if number == 233 { 12 } else { 22 });
    }
    let range = index(addr)..index(addr + len);
    with_map(|m| {
        if edit != AnonymousEdit::Unmap && m.mapped[range.clone()].contains(&false) {
            return Err(12);
        }
        if let AnonymousEdit::Protect(p) = edit {
            if p.write && m.pages[range.clone()].iter().any(|p| p.shared) {
                return Err(13);
            }
        }
        if number == 233 && a[2] != 4 {
            return Ok(0);
        }
        for i in range {
            let p = &mut m.pages[i];
            let next = match edit {
                AnonymousEdit::Unmap => {
                    m.mapped[i] = false;
                    EMPTY
                }
                AnonymousEdit::Protect(rights) => Page { rights, ..*p },
                AnonymousEdit::Discard => Page {
                    resident: false,
                    zero: false,
                    ..*p
                },
            };
            p.set(i, next);
        }
        Ok(0)
    })
}
