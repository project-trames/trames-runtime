// SPDX-License-Identifier: GPL-3.0-or-later
//! Private mappings in the second 2 MiB of the boot address space. A read
//! may use a single immutable zero frame. Only first stores take pool frames.
use core::{
    arch::asm,
    cell::{RefCell, RefMut},
    ops::Range,
};
use trames_execution::{
    elf::PAGE_SIZE,
    memory::{
        mapping::{self, AnonymousEdit, MappingAbi, Request},
        residency::{Admission, Residency},
        Access, Permissions,
    },
    X86_64Abi,
};

const COUNT: usize = 512;
const BASE: u64 = 2 << 20;
const END: u64 = BASE + COUNT as u64 * PAGE_SIZE;
const TABLE: u64 = 0x7000;
const ZERO: u64 = 0x8000;
const NX: u64 = 1 << 63;

#[derive(Clone, Copy)]
struct Page {
    rights: Option<Permissions>,
    state: Residency,
    frame: u64,
}

impl Page {
    const EMPTY: Self = Self {
        rights: None,
        state: Residency::ABSENT,
        frame: 0,
    };

    fn leaf(self) -> u64 {
        let Some(rights) = self.rights else { return 0 };
        if !self.state.present() || !rights.read {
            return 0;
        }
        let rights = rights.admitted(self.state.write_ready());
        self.frame | 5 | if rights.write { 2 } else { 0 } | if rights.execute { 0 } else { NX }
    }
}

struct Space {
    pages: [Page; COUNT],
    fresh: usize,
    recycled: [u64; COUNT],
    available: usize,
    // The boot CPU owns the pool and all PTE writes. The peer can hold
    // translations only in the one explicitly lent contiguous interval.
    peer: Option<Range<usize>>,
    invalidate: bool,
    retiring: usize,
}
struct Local(RefCell<Space>);
// SAFETY: only the boot vCPU enters this object. The peer reads published
// user pages and invalidates its own TLB without entering the allocator.
unsafe impl Sync for Local {}
static SPACE: Local = Local(RefCell::new(Space {
    pages: [Page::EMPTY; COUNT],
    fresh: 0,
    recycled: [0; COUNT],
    available: 0,
    peer: None,
    invalidate: false,
    retiring: 0,
}));

pub fn init() {
    // SAFETY: boot owns the first directory. TABLE is a zeroed leaf table
    // mapped supervisor RW, ZERO is never writable, and the upper 2 MiB of
    // physical RAM are reachable through a supervisor-only direct map.
    unsafe {
        (0x3008 as *mut u64).write_volatile(TABLE | 7);
        (0x3010 as *mut u64).write_volatile(BASE | NX | 0x83);
        #[cfg(memory_probe)]
        prepare_pool();
    }
}

/// A controlled experiment only. Do not change ownership or publish user
/// leaves. The two halves of the workload consume frames in allocation order.
#[cfg(memory_probe)]
fn prepare_pool() {
    fn ticks() -> u64 {
        let (low, high): (u32, u32);
        // SAFETY: test launchers provide an amd64 TSC. Keep memory clobbers
        // so all stores stay between the measurements.
        unsafe {
            asm!("lfence", "rdtsc", "lfence", out("eax") low, out("edx") high, options(nostack, preserves_flags));
        }
        u64::from(low) | (u64::from(high) << 32)
    }
    // SAFETY: boot has just installed the supervisor-only direct map. The
    // probe owns an immutable request and a separate resident report page.
    unsafe {
        let count = (0x11f018 as *const u64).read();
        assert!(count <= COUNT as u64);
        let elapsed = if count == 0 {
            0
        } else {
            let start = ticks();
            for i in 0..count {
                ((END + i * PAGE_SIZE) as *mut u8).write_volatile(0);
            }
            ticks().wrapping_sub(start)
        };
        (0x9000 as *mut u64).write_volatile(count);
        (0x9008 as *mut u64).write_volatile(elapsed);
    }
}

fn publish(index: usize, leaf: u64) {
    let address = BASE + index as u64 * PAGE_SIZE;
    // SAFETY: the boot CPU is the only PTE writer. Local invalidation
    // precedes remote notification. Retired frames are still unavailable.
    unsafe {
        (TABLE as *mut u64).add(index).write_volatile(leaf);
        asm!("invlpg [{}]", in(reg) address, options(nostack, preserves_flags));
    }
}

fn start(address: u64, len: u64) -> Option<usize> {
    if address < BASE || address.checked_add(len)? > END {
        return None;
    }
    Some(((address - BASE) / PAGE_SIZE) as usize)
}

impl Space {
    fn take_frame(&mut self) -> u64 {
        if self.available == 0 {
            // At most one frame per slot. A full pool implies all slots
            // already have private storage, so a new claim cannot occur.
            assert!(self.fresh < COUNT);
            let frame = BASE + self.fresh as u64 * PAGE_SIZE;
            self.fresh += 1;
            return frame;
        }
        self.available -= 1;
        let frame = self.recycled[self.available];
        // SAFETY: the old leaf was invalidated before recycling. This
        // pinned supervisor alias is the sole access until publication.
        unsafe { ((END + frame - BASE) as *mut u8).write_bytes(0, PAGE_SIZE as usize) };
        frame
    }

    fn replace(&mut self, index: usize, page: Page) {
        let old = core::mem::replace(&mut self.pages[index], page);
        if old.leaf() != page.leaf() {
            if old.leaf() != 0 && self.peer.as_ref().is_some_and(|r| r.contains(&index)) {
                self.invalidate = true;
            }
            publish(index, page.leaf());
        }
        if old.state.owns_rss() && !page.state.owns_rss() {
            self.recycled[self.available + self.retiring] = old.frame;
            self.retiring += 1;
        }
    }

    fn map(&mut self, args: [u64; 6]) -> Result<u64, u32> {
        let req = Request::parse::<X86_64Abi>(args, END - BASE)?;
        req.validate_fixed::<X86_64Abi>(args[0])?;
        // No file owner, sharing across address spaces, MAP_32BIT window,
        // locked memory or population policy in this boot profile yet.
        if req.shared || req.flags & 0x20 == 0 || req.flags & (0x40 | 0x2000 | 0x8000) != 0 {
            return Err(38);
        }
        if req.len > END - BASE {
            return Err(12);
        }
        let count = (req.len / PAGE_SIZE) as usize;
        let free = |i: usize| self.pages[i..i + count].iter().all(|p| p.rights.is_none());
        let first = if req.fixed {
            let i = start(args[0], req.len).ok_or(12u32)?;
            if req.flags & 0x100000 != 0 && !free(i) {
                return Err(17);
            }
            i
        } else if let Some(i) = X86_64Abi::hint_address(args[0], req.flags)
            .and_then(|addr| start(addr, req.len))
            .filter(|&i| free(i))
        {
            i
        } else {
            let mut run = 0;
            let last = self
                .pages
                .iter()
                .position(|p| {
                    run = if p.rights.is_some() { 0 } else { run + 1 };
                    run == count
                })
                .ok_or(12u32)?;
            last + 1 - count
        };
        let rights = Some(X86_64Abi::permissions(args[2]));
        for i in first..first + count {
            self.replace(
                i,
                Page {
                    rights,
                    ..Page::EMPTY
                },
            );
        }
        Ok(BASE + first as u64 * PAGE_SIZE)
    }

    fn edit(&mut self, number: u32, args: [u64; 6]) -> Result<u64, u32> {
        let Some((addr, len, op)) = mapping::edit::<X86_64Abi>(number, args[0], args[1], args[2])?
        else {
            return Ok(0);
        };
        let first = start(addr, len).ok_or(12u32)?;
        let end = first + (len / PAGE_SIZE) as usize;
        if op != AnonymousEdit::Unmap && self.pages[first..end].iter().any(|p| p.rights.is_none()) {
            return Err(12);
        }
        for i in first..end {
            let old = self.pages[i];
            let page = match op {
                AnonymousEdit::Unmap => Page::EMPTY,
                AnonymousEdit::Protect(rights) => Page {
                    rights: Some(rights),
                    ..old
                },
                AnonymousEdit::Discard => Page {
                    rights: old.rights,
                    ..Page::EMPTY
                },
            };
            self.replace(i, page);
        }
        Ok(0)
    }
}

/// Complete a range edit before making its retired frames reusable. The
/// peer flushes the full lease, so partial overlap also ends the lease.
fn complete(mut space: RefMut<'static, Space>) {
    if space.invalidate {
        let range = space.peer.take().unwrap();
        space.invalidate = false;
        drop(space);
        super::smp::invalidate(BASE + range.start as u64 * PAGE_SIZE, range.len());
        space = SPACE.0.borrow_mut();
    }
    space.available += space.retiring;
    space.retiring = 0;
}

pub(super) fn lend(address: u64, count: usize) {
    let first = start(address, count as u64 * PAGE_SIZE).unwrap();
    let mut space = SPACE.0.borrow_mut();
    let range = first..first + count;
    assert!(space.peer.is_none() && space.pages[range.clone()].iter().all(|p| p.leaf() != 0));
    space.peer = Some(range);
}

pub fn syscall(number: u32, args: [u64; 6]) -> Result<u64, u32> {
    let mut space = SPACE.0.borrow_mut();
    let result = match number {
        9 => space.map(args),
        10 => space.edit(226, args),
        11 => space.edit(215, args),
        28 if args[2] == 4 => space.edit(233, args),
        _ => Err(38),
    };
    complete(space);
    result
}

pub fn contains(address: u64) -> bool {
    (BASE..END).contains(&address)
}

/// Both kernel user copies and hardware faults use this admission. Never
/// resolve protection faults except a store to the shared read-only zero page.
pub fn admit(address: u64, access: Access, fault: Option<bool>) -> bool {
    let Some(i) = start(address, 1) else {
        return false;
    };
    let mut space = SPACE.0.borrow_mut();
    let mut page = space.pages[i];
    if !page.rights.is_some_and(|p| p.allows(access)) {
        return false;
    }
    let write = access == Access::Write;
    if let Some(protection) = fault {
        // Never retry a fault on a leaf that is already admitted.
        if protection != page.state.present()
            || (protection && !(write && page.state == Residency::ZERO))
        {
            return false;
        }
    }
    if page.state == Residency::ZERO && !write {
        return true;
    }
    match page.state.admission(write) {
        Admission::Ready => return true,
        Admission::FirstTouch if write => {
            page.frame = space.take_frame();
            page.state = Residency::RESIDENT;
        }
        Admission::FirstTouch => {
            page.frame = ZERO;
            page.state = Residency::ZERO;
        }
        _ => return false,
    }
    space.replace(i, page);
    if space.invalidate {
        complete(space);
    }
    true
}
