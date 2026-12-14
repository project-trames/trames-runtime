// SPDX-License-Identifier: GPL-3.0-or-later
//! Private mappings in the second 2 MiB of the boot address space. A read
//! may use a single immutable zero frame. Only first stores take pool frames.
use core::{
    arch::asm,
    cell::{RefCell, RefMut},
    ops::Range,
    sync::atomic::{
        AtomicU16, AtomicU64,
        Ordering::{AcqRel, Acquire, Relaxed, Release},
    },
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

// A leaf, including a non-present one, carries the software rights in
// bits 9..11. A single CAS therefore validates permission and residency
// together. A PROT_NONE leaf retains its frame but is not accessible.
const FRAME: u64 = 0x3ff000;

fn leaf(index: usize) -> &'static AtomicU64 {
    // SAFETY: aligned, resident supervisor RW table. Hardware sets A/D
    // concurrently. All software transitions compare the full old word.
    unsafe { AtomicU64::from_ptr((TABLE as *mut u64).add(index)) }
}

fn permissions(word: u64) -> Permissions {
    Permissions {
        read: word & 512 != 0,
        write: word & 1024 != 0,
        execute: word & 2048 != 0,
    }
}

fn residency(frame: u64) -> Residency {
    match frame {
        0 => Residency::ABSENT,
        ZERO => Residency::ZERO,
        _ => Residency::RESIDENT,
    }
}

fn encode(rights: Permissions, frame: u64) -> u64 {
    let state = residency(frame);
    let word = (rights.bits() << 9) | frame;
    if !state.present() || !rights.read {
        return word;
    }
    let rights = rights.admitted(state.write_ready());
    word | 5 | if rights.write { 2 } else { 0 } | if rights.execute { 0 } else { NX }
}

#[cfg(elastic)]
pub(crate) mod extent;

// A tagged free list retains LIFO reuse and avoids holding a lock during
// page zeroing. Links live outside the frames and can safely be observed
// by a contender even after another CPU popped the same index.
const EMPTY: u16 = COUNT as u16;
const FRESH: u16 = 1 << 15;
static HEAD: AtomicU64 = AtomicU64::new(FRESH as u64);
static LINKS: [AtomicU16; COUNT] = [const { AtomicU16::new(EMPTY) }; COUNT];

fn advance(head: u64, next: u16) -> u64 {
    (head & !0xffff).wrapping_add(1 << 16) | u64::from(next)
}

fn take_frame() -> Option<u64> {
    let mut head = HEAD.load(Acquire);
    loop {
        let token = head as u16;
        let index = token & !FRESH;
        if index == EMPTY {
            #[cfg(elastic)]
            return extent::take();
            #[cfg(not(elastic))]
            return None;
        }
        let next = if token & FRESH != 0 {
            let next = index + 1;
            #[cfg(elastic)]
            let next = if next as usize == extent::first() {
                EMPTY
            } else {
                next
            };
            FRESH | next
        } else {
            LINKS[index as usize].load(Relaxed)
        };
        match HEAD.compare_exchange(head, advance(head, next), AcqRel, Acquire) {
            Ok(_) => {
                let frame = BASE + u64::from(index) * PAGE_SIZE;
                if token & FRESH == 0 {
                    // SAFETY: exclusively claimed and no stale translation
                    // survives publication to HEAD. Only use the direct map.
                    unsafe { ((END + frame - BASE) as *mut u8).write_bytes(0, PAGE_SIZE as usize) };
                }
                return Some(frame);
            }
            Err(actual) => head = actual,
        }
    }
}

fn release(frame: u64) {
    let index = ((frame - BASE) / PAGE_SIZE) as usize;
    #[cfg(elastic)]
    if index >= extent::first() {
        extent::release(index);
        return;
    }
    let mut head = HEAD.load(Relaxed);
    loop {
        LINKS[index].store(head as u16, Relaxed);
        match HEAD.compare_exchange(head, advance(head, index as u16), Release, Relaxed) {
            Ok(_) => return,
            Err(actual) => head = actual,
        }
    }
}

struct Space {
    mapped: [bool; COUNT],
    retired: [u64; COUNT],
    retiring: usize,
    // Boot-only translation exercise, before any user thread runs.
    peer: Option<Range<usize>>,
    invalidate: Option<Range<usize>>,
}
struct Local(RefCell<Space>);
// SAFETY: the boot vCPU alone edits VMAs and retires frames. First touch
// on either CPU uses only the atomic leaf and free list.
unsafe impl Sync for Local {}
static SPACE: Local = Local(RefCell::new(Space {
    mapped: [false; COUNT],
    retired: [0; COUNT],
    retiring: 0,
    peer: None,
    invalidate: None,
}));

pub fn init() {
    // SAFETY: boot owns the first directory. TABLE is a zeroed leaf table
    // mapped supervisor RW, ZERO is never writable, and the upper 2 MiB of
    // physical RAM are reachable through a supervisor-only direct map.
    unsafe {
        (0x3008 as *mut u64).write_volatile(TABLE | 7);
        #[cfg(elastic)]
        extent::init();
        #[cfg(not(elastic))]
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

fn flush(index: usize) {
    let address = BASE + index as u64 * PAGE_SIZE;
    // SAFETY: CPL0, no PCID. Each caller invalidates its own translation.
    unsafe {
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
    fn changed(&mut self, index: usize, old: u64, next: u64) {
        if old & 1 != 0 {
            flush(index);
            self.invalidate.get_or_insert(index..index + 1).end = index + 1;
        }
        let frame = old & FRAME;
        if residency(frame).owns_rss() && next & FRAME != frame {
            self.retired[self.retiring] = frame;
            self.retiring += 1;
        }
    }

    fn replace(&mut self, index: usize, edit: AnonymousEdit) {
        let slot = leaf(index);
        let mut old = slot.load(Acquire);
        loop {
            let frame = old & FRAME;
            let next = match edit {
                AnonymousEdit::Unmap => 0,
                AnonymousEdit::Protect(rights) => encode(rights, frame),
                AnonymousEdit::Discard => encode(permissions(old), 0),
            };
            // Ignore hardware A/D only when deciding if anything changed.
            if old & !0x60 == next {
                return;
            }
            match slot.compare_exchange(old, next, AcqRel, Acquire) {
                Ok(_) => {
                    self.changed(index, old, next);
                    return;
                }
                Err(actual) => old = actual,
            }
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
        let free = |i: usize| self.mapped[i..i + count].iter().all(|p| !p);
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
                .mapped
                .iter()
                .position(|p| {
                    run = if *p { 0 } else { run + 1 };
                    run == count
                })
                .ok_or(12u32)?;
            last + 1 - count
        };
        let rights = X86_64Abi::permissions(args[2]);
        for i in first..first + count {
            // Replace in one atomic step, including MAP_FIXED.
            let next = encode(rights, 0);
            let old = leaf(i).swap(next, AcqRel);
            self.changed(i, old, next);
            self.mapped[i] = true;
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
        if op != AnonymousEdit::Unmap && self.mapped[first..end].iter().any(|p| !p) {
            return Err(12);
        }
        for i in first..end {
            self.replace(i, op);
            if op == AnonymousEdit::Unmap {
                self.mapped[i] = false;
            }
        }
        Ok(0)
    }
}

// All changes in one edit are ascending. Flush their bounding interval
// once. Neither the VMA borrow nor a lock survives the remote rendezvous.
fn complete(mut space: RefMut<'static, Space>) {
    if let Some(range) = space.invalidate.take() {
        let test = space.peer.take();
        drop(space);
        if let Some(lease) = test {
            super::smp::invalidate(BASE + lease.start as u64 * PAGE_SIZE, lease.len());
        } else {
            super::smp::shootdown(BASE + range.start as u64 * PAGE_SIZE, range.len());
        }
        space = SPACE.0.borrow_mut();
    }
    for &frame in &space.retired[..space.retiring] {
        release(frame);
    }
    space.retiring = 0;
    #[cfg(elastic)]
    {
        drop(space);
        extent::trim();
    }
}

pub(super) fn lend(address: u64, count: usize) {
    let first = start(address, count as u64 * PAGE_SIZE).unwrap();
    let mut space = SPACE.0.borrow_mut();
    let range = first..first + count;
    assert!(space.peer.is_none() && range.clone().all(|i| leaf(i).load(Acquire) & 1 != 0));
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

/// Revalidate a preflighted single-page span with IF clear. A concurrent
/// revoke cannot finish the shootdown and recycle the frame until we
/// next enable interrupts. None denotes the immutable zero frame.
/// Never keep this alias across a rendezvous or the next page admission.
pub(super) fn resident_alias(address: u64, len: usize, write: bool) -> Result<Option<u64>, u32> {
    let offset = address % PAGE_SIZE;
    assert!(len as u64 <= PAGE_SIZE - offset);
    let word = leaf(start(address, len as u64).ok_or(14u32)?).load(Acquire);
    let required = if write { 7 } else { 5 };
    if word & required != required {
        return Err(14);
    }
    let frame = word & FRAME;
    if frame == ZERO {
        return Ok(None);
    }
    Ok(Some(END + frame - BASE + offset))
}

/// The caller holds the futex bucket with IF clear.
pub fn resident_word(address: u64) -> Result<u32, u32> {
    match resident_alias(address, 4, false)? {
        None => Ok(0),
        // SAFETY: present pool frame, resident alias, ordinary aligned load.
        Some(alias) => Ok(unsafe { super::user::load_word(alias) }),
    }
}

/// Kernel copies and hardware faults share admission. Both processors
/// can fill an absent leaf or promote a shared read-only zero mapping.
pub fn admit(address: u64, access: Access, fault: Option<bool>) -> bool {
    let Some(i) = start(address, 1) else {
        return false;
    };
    let write = access == Access::Write;
    let slot = leaf(i);
    let mut old = slot.load(Acquire);
    loop {
        let rights = permissions(old);
        if !rights.allows(access) {
            return false;
        }
        let state = residency(old & FRAME);
        if state.admission(write) == Admission::Ready || (state == Residency::ZERO && !write) {
            if fault.is_some() {
                // A racing fill or permission change completed between
                // hardware observation and entry. Retry the updated leaf.
                if !super::smp::enabled() {
                    return false;
                }
                flush(i);
            } else if write && super::smp::sharing() {
                // The peer can be waiting for us to invalidate a cached
                // zero translation. A CPL0 store must not fault on that alias.
                flush(i);
            }
            return true;
        }
        let frame = if write {
            let Some(frame) = take_frame() else {
                // The peer may have claimed the last frame for this very
                // leaf. Its fill runs with IF clear through publication
                // (or release of the losing candidate). One rendezvous
                // observes that decision without spinning on a paused CPU.
                if slot.load(Acquire) == old {
                    super::smp::retry_fill(BASE + i as u64 * PAGE_SIZE);
                }
                let actual = slot.load(Acquire);
                if actual == old && HEAD.load(Acquire) as u16 & !FRESH == EMPTY {
                    // The owner may still be retiring a whole range.
                    // Its scheduler can retry after completing the edit.
                    #[cfg(elastic)]
                    if extent::retry() {
                        continue;
                    }
                    #[cfg(not(elastic))]
                    assert!(super::smp::secondary());
                    return false;
                }
                old = actual;
                continue;
            };
            frame
        } else {
            ZERO
        };
        match slot.compare_exchange(old, encode(rights, frame), AcqRel, Acquire) {
            Ok(_) => {
                flush(i);
                if state == Residency::ZERO {
                    super::smp::shootdown(BASE + i as u64 * PAGE_SIZE, 1);
                }
                return true;
            }
            Err(actual) => {
                // The candidate was never published, so no TLB can name it.
                if write {
                    release(frame);
                }
                old = actual;
            }
        }
    }
}

#[no_mangle]
extern "C" fn remote_admit(address: u64, error: u64) -> u32 {
    let access = match error {
        4 => Access::Read,
        6 | 7 => Access::Write,
        20 => Access::Execute,
        _ => return 0,
    };
    if admit(address, access, Some(error & 1 != 0)) {
        super::smp::local_fault();
        1
    } else {
        0
    }
}
