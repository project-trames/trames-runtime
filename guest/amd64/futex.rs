// SPDX-License-Identifier: GPL-3.0-or-later
//! Single-word waits in a shared VM. Neither registration nor delivery
//! needs a heap, a host lock or a live kernel stack while blocked.
use super::{
    anonymous,
    schedule::{self, Action, TASKS},
    smp, time, user, Frame,
};
use core::{
    arch::asm,
    convert::Infallible,
    sync::atomic::{
        AtomicU32, AtomicU64,
        Ordering::{Acquire, Relaxed, Release},
    },
};
use trames_kernel::{
    futex::{
        entry::{
            legacy::{self, Checked},
            Access,
        },
        queue::{bounded::Bucket, shard, Key, SHARDS},
        WaitRequest,
    },
    sync::guest::{Guard, SpinLock},
    user_access::Failure,
};

type Waiters = Bucket<schedule::Key, TASKS>;
static QUEUES: [SpinLock<Waiters>; SHARDS] = [const { SpinLock::new(Waiters::EMPTY) }; SHARDS];

fn lock(index: usize) -> Guard<'static, Waiters> {
    let pin = smp::pin();
    loop {
        if let Some(bucket) = QUEUES[index].try_lock(pin, 16) {
            #[cfg(pause_probe)]
            pause_owner();
            return bucket;
        }
        smp::wait_for_peer();
    }
}

// Only the separately compiled test image can exit while holding a
// lock. The runner delays exactly one processor without editing the lock.
#[cfg(pause_probe)]
fn pause_owner() {
    use core::sync::atomic::AtomicBool;
    static FIRED: AtomicBool = AtomicBool::new(false);
    let cpu = smp::secondary() as u64;
    // SAFETY: fixed boot selector, CPL0 only. OUT preserves the frame.
    unsafe {
        if (0x11f060 as *const u64).read() == cpu + 1 && !FIRED.load(Relaxed) {
            assert!(smp::pin().disabled());
            FIRED.store(true, Relaxed);
            asm!("out 0xf5, eax", in("eax") 0x4d355000u32 | cpu as u32,
                options(nostack, preserves_flags));
        }
    }
}

struct Words;
type Fault = Failure<Infallible>;
impl Checked for Words {
    fn check(&self, address: u64, write: bool) -> Result<(), Fault> {
        if address & 3 == 0 && super::user::span(address, write) >= 4 {
            Ok(())
        } else {
            Err(Failure::Error(14))
        }
    }
}
impl Access for Words {
    type Fault = Infallible;
    fn read(&self, address: u64, out: &mut [u8]) -> Result<(), Fault> {
        super::user::read(address, out)
    }
    fn shared_key(&self, _: u64) -> Result<Option<Key>, Fault> {
        // This single-VM anonymous mapping has no shared file identity.
        Ok(None)
    }
}

fn errno(failure: Fault) -> u32 {
    match failure {
        Failure::Error(code) => code,
        Failure::Page(never) => match never {},
    }
}

// The boot CPU still owns clocks and faultable timespec copies.
pub fn local(args: [u64; 6]) -> bool {
    matches!(args[1], 1 | 129 | 10 | 138)
        || (matches!(args[1], 0 | 128 | 9 | 137 | 265 | 393) && args[3] == 0)
}

pub fn dispatch(args: [u64; 6], frame: &mut Frame) -> Action {
    frame.rax = match execute(args) {
        Ok(Some(value)) => value,
        Ok(None) => return Action::Park,
        Err(code) => 0u64.wrapping_sub(u64::from(code)),
    };
    Action::Return
}

fn execute(args: [u64; 6]) -> Result<Option<u64>, u32> {
    match args[1] {
        0 | 128 | 9 | 137 | 265 | 393 => {
            let key = legacy::parameters(&Words, 1, args).map_err(errno)?;
            let request = WaitRequest::parse(args, |address| {
                let mut record = [0; 16];
                user::read(address, &mut record).map_err(errno)?;
                Ok(record)
            })?;
            let deadline = request.timeout.map(time::deadline).transpose()?;
            let task = schedule::key();
            let address = args[0];
            let index = shard(key);
            lock(index).register(key, &request, task, || {
                if anonymous::contains(address) {
                    return anonymous::resident_word(address);
                }
                // SAFETY: parameters checked alignment and the pinned ELF leaf.
                Ok(unsafe { user::load_word(address) })
            })?;
            record(0, 1);
            if let Some(at) = deadline {
                time::register(at, time::Kind::Futex(index));
            }
            Ok(None)
        }
        1 | 129 | 10 | 138 => {
            let key = legacy::parameters(&Words, 1, args).map_err(errno)?;
            let (count, bits) = legacy::wake_parameters(args)?;
            Ok(Some(wake(key, count, bits)))
        }
        _ => Err(38),
    }
}

pub fn timeout(index: usize, task: schedule::Key) -> bool {
    let won = lock(index).cancel(task);
    if won {
        record(2, 1);
    }
    won
}

// One producer on the secondary, one consumer on the boot CPU. A slot
// cannot register again until the boot CPU consumes its previous wake.
// Publish a whole selection before sending at most one reschedule IPI.
const _: () = assert!(TASKS <= u32::BITS as usize);
static TIDS: [AtomicU32; TASKS] = [const { AtomicU32::new(0) }; TASKS];
static PENDING: AtomicU32 = AtomicU32::new(0);

fn wake(key: Key, count: u32, bits: u32) -> u64 {
    let mut out = [schedule::key(); TASKS];
    let n = lock(shard(key)).wake(key, count, bits, &mut out);
    if n == 0 {
        return 0;
    }
    record(1, n as u64);
    if smp::secondary() {
        let mut mask = 0;
        for task in &out[..n] {
            TIDS[task.slot].store(task.tid, Relaxed);
            mask |= 1 << task.slot;
        }
        let previous = PENDING.fetch_or(mask, Release);
        assert!(previous & mask == 0);
        if previous == 0 {
            smp::reschedule_boot();
        }
    } else {
        for &task in &out[..n] {
            deliver(task);
        }
    }
    n as u64
}

fn deliver(task: schedule::Key) {
    time::cancel(task);
    schedule::wake_futex(task);
}

pub fn pending() -> bool {
    PENDING.load(Acquire) != 0
}

pub fn drain() {
    if !pending() {
        return;
    }
    let mut mask = PENDING.swap(0, Acquire);
    while mask != 0 {
        let slot = mask.trailing_zeros() as usize;
        mask &= mask - 1;
        deliver(schedule::Key {
            slot,
            tid: TIDS[slot].load(Relaxed),
        });
    }
}

pub fn store_tid(address: u64, tid: u32) -> bool {
    if Words.check(address, true).is_err() {
        return false;
    }
    // SAFETY: this CPU owns revocation of the aligned, writable word.
    unsafe {
        asm!("mov [{}], {:e}", in(reg) address, in(reg) tid, options(nostack, preserves_flags));
    }
    true
}

pub fn clear_tid(address: u64) {
    if !store_tid(address, 0) {
        return;
    }
    let key = trames_kernel::futex::resolve_key(1, address, false, |_| Ok(None), || 14u32).unwrap();
    wake(key, 1, u32::MAX);
}

pub fn idle() -> bool {
    !pending() && (0..SHARDS).all(|index| lock(index).is_empty())
}

// Separate single-writer counters avoid locked increments on the hot path.
// Boot waits, wakes, timeouts, wakes before collection, peer waits and wakes.
#[repr(align(64))]
struct Stats([AtomicU64; 4]);
static STATS: [Stats; 2] = [const { Stats([const { AtomicU64::new(0) }; 4]) }; 2];

fn record(field: usize, value: u64) {
    let counter = &STATS[smp::secondary() as usize].0[field];
    counter.store(counter.load(Relaxed) + value, Relaxed);
}

pub fn early() {
    record(3, 1);
}

pub fn shutdown() {
    let values: [u64; 6] = core::array::from_fn(|i| STATS[i / 4].0[i % 4].load(Relaxed));
    // SAFETY: supervisor results after the last secondary loan. Any
    // outstanding group-exit waits contain scalar keys only.
    unsafe { (0xa220 as *mut [u64; 6]).write_volatile(values) }
}
