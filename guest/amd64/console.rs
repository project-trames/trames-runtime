// SPDX-License-Identifier: GPL-3.0-or-later
//! A bounded boot console. The VM owner reads it after the final OUT.
//! All descriptor operations, access checks and writes run on the guest CPU.
use core::{cell::RefCell, ptr};
use trames_kernel::files::{CloseOnExec, FileSlot, Table};

struct Slot {
    flag: CloseOnExec,
    writable: bool,
}
impl FileSlot for Slot {
    fn flag(&self) -> &CloseOnExec {
        &self.flag
    }
    fn copy_with(&self, flag: CloseOnExec) -> Self {
        Self {
            flag,
            writable: self.writable,
        }
    }
}
struct Files(RefCell<Option<Table<Slot>>>);
// SAFETY: the boot profile is single-vCPU. Only synchronous syscall dispatch
// accesses FILES. An interrupt cannot switch tasks inside this borrow.
unsafe impl Sync for Files {}
static FILES: Files = Files(RefCell::new(None));

pub fn run(number: u32, args: [u64; 6]) -> Result<u64, u32> {
    let fd = args[0] as u32;
    let mut owner = FILES.0.borrow_mut();
    let files = owner.get_or_insert_with(|| {
        let mut files = Table::default();
        for fd in 0..3 {
            files.insert(
                fd,
                Slot {
                    flag: false.into(),
                    writable: fd != 0,
                },
            );
        }
        files
    });
    match number {
        3 => files.remove(&fd).map(|_| 0).ok_or(9),
        32 => files.duplicate(fd, 0, 64, false).map(u64::from),
        1 if files.get(&fd).is_some_and(|slot| slot.writable) => {
            drop(owner);
            write(args[1], args[2] as usize)
        }
        1 => Err(9),
        _ => Err(38),
    }
}

fn write(mut address: u64, count: usize) -> Result<u64, u32> {
    if count == 0 {
        return Ok(0);
    }
    const PAGE: usize = 4096;
    const BASE: usize = 0x6000;
    // SAFETY: a supervisor-only, resident page reserved for this channel.
    // The boot CPU is the sole writer and the host reads after it stops.
    let length = BASE as *mut u32;
    let used = unsafe { length.read() } as usize;
    let capacity = (PAGE - 4).saturating_sub(used);
    if capacity == 0 {
        return Err(28);
    }
    let limit = count.min(capacity);
    let mut copied = 0;
    while copied < limit {
        let n = super::user::span(address, false).min(limit - copied);
        if n == 0 {
            break;
        }
        // SAFETY: only validated user pages, no alias with the kernel
        // output page. The current user thread is stopped in this syscall.
        unsafe {
            ptr::copy_nonoverlapping(
                address as *const u8,
                (BASE + 4 + used + copied) as *mut u8,
                n,
            );
        }
        address += n as u64;
        copied += n;
    }
    if copied == 0 {
        return Err(14);
    }
    unsafe { length.write((used + copied) as u32) }
    Ok(copied as u64)
}
