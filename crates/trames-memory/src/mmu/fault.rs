// SPDX-License-Identifier: GPL-3.0-or-later
//! Recover only our exact scalar memory instructions inside a live arena.
use super::host::WINDOW;
use core::{sync::atomic::AtomicBool, sync::atomic::AtomicUsize, sync::atomic::Ordering};
use std::sync::OnceLock;

const MAX_WINDOWS: usize = 32768;
static WINDOWS: [AtomicUsize; MAX_WINDOWS] = [const { AtomicUsize::new(0) }; MAX_WINDOWS];
static LENGTHS: [AtomicUsize; MAX_WINDOWS] = [const { AtomicUsize::new(0) }; MAX_WINDOWS];
// Historical, no-delete filter: false positives only. Arbitrary native ranges
// may straddle 1 MiB buckets; publish every covered bucket before the base.
static FILTER: [AtomicUsize; 64] = [const { AtomicUsize::new(0) }; 64];
fn filter_bit(chunk: usize) -> (usize, usize) {
    let hash = chunk.wrapping_mul(0x9e3779b97f4a7c15usize);
    let bit = (hash ^ (hash >> 32)) & 4095;
    (bit / 64, 1usize << (bit % 64))
}
fn publish_filter(base: usize, length: usize) {
    let first = base >> 20;
    let last = (base + length - 1) >> 20;
    if last - first >= 4096 {
        for word in &FILTER {
            word.store(usize::MAX, Ordering::Release);
        }
    } else {
        for chunk in first..=last {
            let (word, bit) = filter_bit(chunk);
            FILTER[word].fetch_or(bit, Ordering::Release);
        }
    }
}
#[cfg(test)]
pub(super) static WATCH_ADDRESS: AtomicUsize = AtomicUsize::new(0);
#[cfg(test)]
pub(super) static WATCH_FAULTS: AtomicUsize = AtomicUsize::new(0);
static MAX_RANGE_PROBE: AtomicUsize = AtomicUsize::new(0);
static LONG_RANGES: AtomicUsize = AtomicUsize::new(0);
// Large ranges (including a 16 GiB Fastmem reservation) cannot use the two
// chunk probes below. Index only their occupied registry slots, densely; the
// normal hash table's high-water mark can be 32768 even with one live arena.
static LONG_SLOTS: [AtomicUsize; MAX_WINDOWS] = [const { AtomicUsize::new(0) }; MAX_WINDOWS];
static LONG_INDEX: [AtomicUsize; MAX_WINDOWS] = [const { AtomicUsize::new(0) }; MAX_WINDOWS];
static LONG_HIGH_WATER: AtomicUsize = AtomicUsize::new(0);
fn range_bucket(chunk: usize) -> usize {
    let mixed = chunk.wrapping_mul(0x9e3779b97f4a7c15usize);
    (mixed ^ (mixed >> 32)) & (MAX_WINDOWS - 1)
}
static SEGV_RESET: AtomicBool = AtomicBool::new(false);
static BUS_RESET: AtomicBool = AtomicBool::new(false);
static STARTED: OnceLock<bool> = OnceLock::new();
struct Previous {
    segv: libc::sigaction,
    bus: libc::sigaction,
}
static PREVIOUS: OnceLock<Previous> = OnceLock::new();

pub(super) fn register(base: usize) -> Option<usize> {
    register_range(base, WINDOW)
}
fn register_range(base: usize, length: usize) -> Option<usize> {
    if base <= 1 || length == 0 || base.checked_add(length).is_none() {
        return None;
    }
    let start = range_bucket(base >> 20);
    (0..MAX_WINDOWS)
        .map(|n| (start + n) % MAX_WINDOWS)
        .find(|&index| {
            if WINDOWS[index]
                .compare_exchange(0, 1, Ordering::Acquire, Ordering::Relaxed)
                .is_err()
            {
                return false;
            }
            MAX_RANGE_PROBE.fetch_max(
                (index + MAX_WINDOWS - start) % MAX_WINDOWS + 1,
                Ordering::Release,
            );
            publish_filter(base, length);
            if length > WINDOW {
                let position = LONG_SLOTS
                    .iter()
                    .position(|slot| {
                        slot.compare_exchange(0, index + 1, Ordering::AcqRel, Ordering::Relaxed)
                            .is_ok()
                    })
                    .expect("each long slot owns an occupied range registry slot");
                LONG_INDEX[index].store(position, Ordering::Relaxed);
                LONG_HIGH_WATER.fetch_max(position + 1, Ordering::Release);
                LONG_RANGES.fetch_add(1, Ordering::Release);
            }
            LENGTHS[index].store(length, Ordering::Relaxed);
            WINDOWS[index].store(base, Ordering::Release);
            true
        })
}
#[cfg(feature = "native-code")]
pub(crate) struct NativeDataRange(usize);
#[cfg(feature = "native-code")]
impl NativeDataRange {
    pub(crate) fn new(base: usize, length: usize) -> Option<Self> {
        install().then_some(())?;
        register_range(base, length).map(Self)
    }
}
#[cfg(feature = "native-code")]
impl Drop for NativeDataRange {
    fn drop(&mut self) {
        unregister(self.0);
    }
}
pub(super) fn unregister(slot: usize) {
    let length = LENGTHS[slot].load(Ordering::Relaxed);
    if length > WINDOW {
        let position = LONG_INDEX[slot].load(Ordering::Relaxed);
        LONG_SLOTS[position].store(0, Ordering::Release);
        LONG_RANGES.fetch_sub(1, Ordering::Release);
    }
    // Publish reuse only after removing the old long index. A new owner of this
    // hash slot cannot have its metadata cleared by the former owner's Drop.
    WINDOWS[slot].store(0, Ordering::Release);
}
pub(super) fn install() -> bool {
    *STARTED.get_or_init(|| {
        super::access::prepare_fixups();
        // SAFETY: zero initializes sigsets/unused union fields; sigaction fills
        // both saved dispositions before any arena or assembly access exists.
        unsafe {
            let (mut segv, mut bus): (libc::sigaction, libc::sigaction) = core::mem::zeroed();
            if libc::sigaction(libc::SIGSEGV, core::ptr::null(), &mut segv) != 0
                || libc::sigaction(libc::SIGBUS, core::ptr::null(), &mut bus) != 0
            {
                return false;
            }
            if PREVIOUS.set(Previous { segv, bus }).is_err() {
                return false;
            }
            let mut action: libc::sigaction = core::mem::zeroed();
            let previous = PREVIOUS.get().expect("saved signal dispositions");
            action.sa_flags = libc::SA_SIGINFO
                | libc::SA_ONSTACK
                | (previous.segv.sa_flags & (libc::SA_NODEFER | libc::SA_RESTART));
            action.sa_sigaction = handle as *const () as usize;
            action.sa_mask = previous.segv.sa_mask;
            if libc::sigaction(libc::SIGSEGV, &action, core::ptr::null_mut()) != 0 {
                return false;
            }
            action.sa_flags = libc::SA_SIGINFO
                | libc::SA_ONSTACK
                | (previous.bus.sa_flags & (libc::SA_NODEFER | libc::SA_RESTART));
            action.sa_mask = previous.bus.sa_mask;
            if libc::sigaction(libc::SIGBUS, &action, core::ptr::null_mut()) != 0 {
                libc::sigaction(
                    libc::SIGSEGV,
                    &PREVIOUS.get().unwrap().segv,
                    core::ptr::null_mut(),
                );
                return false;
            }
            true
        }
    })
}

// The signal handler and manual diagnostic use the same membership lookup.
#[inline(always)]
pub(super) fn contains(address: usize) -> bool {
    let (word, bit) = filter_bit(address >> 20);
    if FILTER[word].load(Ordering::Acquire) & bit == 0 {
        return false;
    }
    let bound = MAX_RANGE_PROBE.load(Ordering::Acquire).min(MAX_WINDOWS);
    // A <=1 MiB unaligned interval starts in this chunk or its predecessor.
    // Historical probe bounds preserve colliding owners behind retired holes.
    for chunk in [address >> 20, (address >> 20).wrapping_sub(1)] {
        let start = range_bucket(chunk);
        for offset in 0..bound {
            if range_contains((start + offset) & (MAX_WINDOWS - 1), address) {
                return true;
            }
        }
    }
    // Larger variable-length NativeOperand ranges are uncommon and can span
    // arbitrary chunks. Their old exact interval path stays available while
    // such an owner is live; ordinary CpuMapping hits never enter this scan.
    LONG_RANGES.load(Ordering::Acquire) != 0
        && LONG_SLOTS[..LONG_HIGH_WATER.load(Ordering::Acquire)]
            .iter()
            .any(|slot| {
                let owner = slot.load(Ordering::Acquire);
                owner != 0 && range_contains(owner - 1, address)
            })
}
#[inline(always)]
fn range_contains(i: usize, address: usize) -> bool {
    let base = WINDOWS[i].load(Ordering::Acquire);
    let length = LENGTHS[i].load(Ordering::Relaxed);
    base > 1 && WINDOWS[i].load(Ordering::Acquire) == base && address.wrapping_sub(base) < length
}

extern "C" fn handle(signal: i32, info: *mut libc::siginfo_t, context: *mut libc::c_void) {
    // SAFETY: the kernel supplies this context and siginfo for SA_SIGINFO. No
    // allocation, Rust panic, locks, TLS, longjmp or unwinding occurs here.
    unsafe {
        if !info.is_null() && !context.is_null() && (*info).si_code > 0 {
            let address = (*info).si_addr() as usize;
            #[cfg(test)]
            if WATCH_ADDRESS.load(Ordering::Relaxed) == address {
                WATCH_FAULTS.fetch_add(1, Ordering::Relaxed);
            }
            let pc = context_pc(context);
            if !pc.is_null() {
                #[cfg(all(
                    feature = "native-code",
                    target_arch = "aarch64",
                    any(target_os = "linux", target_os = "android")
                ))]
                if matches!(
                    (signal, (*info).si_code),
                    (libc::SIGSEGV, 1 | 2) | (libc::SIGBUS, 2)
                ) && contains(address)
                {
                    if let Some(recovery) = crate::fastmem::recovery(*pc) {
                        *context_register(context, 16) = address as u64;
                        *pc = recovery;
                        return;
                    }
                }
                let recovery = super::access::recovery(*pc);
                #[cfg(feature = "native-code")]
                let native = if recovery.is_none() {
                    crate::native_code::recovery(*pc)
                } else {
                    None
                };
                #[cfg(feature = "native-code")]
                let recovery = recovery.or_else(|| native.as_ref().map(|site| site.pc));
                if let Some(recovery) = recovery {
                    if contains(address) {
                        #[cfg(feature = "native-code")]
                        if let Some(site) = native {
                            if let Some(register) = site.address {
                                *context_register(context, register) = address as u64;
                            }
                            if let Some(register) = site.access {
                                *context_register(context, register) =
                                    context_memory_access(context);
                            }
                        }
                        *pc = recovery;
                        return;
                    }
                }
            }
        }
        let Some(previous) = PREVIOUS.get() else {
            libc::_exit(128 + signal);
        };
        let old = if signal == libc::SIGBUS {
            &previous.bus
        } else {
            &previous.segv
        };
        if old.sa_sigaction == libc::SIG_IGN {
            return;
        }
        let reset = if signal == libc::SIGBUS {
            &BUS_RESET
        } else {
            &SEGV_RESET
        };
        let already_reset =
            old.sa_flags & libc::SA_RESETHAND != 0 && reset.swap(true, Ordering::Relaxed);
        if old.sa_sigaction == libc::SIG_DFL || already_reset {
            let mut default: libc::sigaction = core::mem::zeroed();
            default.sa_sigaction = libc::SIG_DFL;
            libc::sigemptyset(&mut default.sa_mask);
            libc::sigaction(signal, &default, core::ptr::null_mut());
            // A forwarding dispatcher may have blocked this signal. Unblock
            // before redelivery so Darwin/Linux cannot return with it pending.
            libc::sigaddset(&mut default.sa_mask, signal);
            libc::sigprocmask(libc::SIG_UNBLOCK, &default.sa_mask, core::ptr::null_mut());
            libc::raise(signal);
        } else {
            // Interposed signal dispatchers (including TSan) may invoke us with
            // their own mask. Establish the previous handler's POSIX mask from
            // the interrupted context, then restore our caller's mask on return.
            let mut saved: libc::sigset_t = core::mem::zeroed();
            libc::sigprocmask(libc::SIG_SETMASK, core::ptr::null(), &mut saved);
            let original = if context.is_null() {
                &raw const saved
            } else {
                context_mask(context)
            };
            let mut mask: libc::sigset_t = core::mem::zeroed();
            libc::sigemptyset(&mut mask);
            let maximum = if cfg!(target_vendor = "apple") {
                31
            } else {
                64
            };
            for number in 1..=maximum {
                if libc::sigismember(original, number) == 1
                    || libc::sigismember(&old.sa_mask, number) == 1
                {
                    libc::sigaddset(&mut mask, number);
                }
            }
            if old.sa_flags & libc::SA_NODEFER == 0 {
                libc::sigaddset(&mut mask, signal);
            }
            libc::sigprocmask(libc::SIG_SETMASK, &mask, core::ptr::null_mut());
            if old.sa_flags & libc::SA_SIGINFO != 0 {
                let callback: extern "C" fn(i32, *mut libc::siginfo_t, *mut libc::c_void) =
                    core::mem::transmute(old.sa_sigaction);
                callback(signal, info, context);
            } else {
                let callback: extern "C" fn(i32) = core::mem::transmute(old.sa_sigaction);
                callback(signal);
            }
            libc::sigprocmask(libc::SIG_SETMASK, &saved, core::ptr::null_mut());
        }
    }
}

#[cfg(feature = "native-code")]
unsafe fn context_register(context: *mut libc::c_void, register: usize) -> *mut u64 {
    #[cfg(all(
        any(target_os = "linux", target_os = "android"),
        target_arch = "aarch64"
    ))]
    unsafe {
        (&raw mut (*context.cast::<libc::ucontext_t>()).uc_mcontext.regs[register]).cast()
    }
    #[cfg(all(target_vendor = "apple", target_arch = "aarch64"))]
    unsafe {
        let context = &mut *context.cast::<DarwinContext>();
        // context_pc already validated the same machine pointer and size.
        &raw mut (*context.machine).x[register]
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        let _ = (context, register);
        core::ptr::null_mut()
    }
}

// Optional kernel ESR metadata is consumed only after an exact registered
// native PC and owned fault VA match. No TLS, allocation or extension-state copy.
#[cfg(feature = "native-code")]
unsafe fn context_memory_access(context: *mut libc::c_void) -> u64 {
    #[cfg(all(
        any(target_os = "linux", target_os = "android"),
        target_arch = "aarch64"
    ))]
    unsafe {
        // Linux UAPI struct sigcontext: 35 u64 fields, then 16-byte alignment
        // and __reserved[4096]. ESR must be in this first reserved area, never
        // in an extra-context allocation. Bionic/glibc expose different names.
        let machine = &raw const (*context.cast::<libc::ucontext_t>()).uc_mcontext;
        let records = core::slice::from_raw_parts(machine.cast::<u8>().add(288), 4096);
        esr_access(records)
    }
    #[cfg(all(target_vendor = "apple", target_arch = "aarch64"))]
    unsafe {
        let machine = (*context.cast::<DarwinContext>()).machine;
        let esr = core::ptr::read_unaligned((*machine).exception.as_ptr().add(8).cast::<u32>());
        u64::from((esr >> 6) & 1)
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        let _ = context;
        2
    }
}
#[cfg(all(
    feature = "native-code",
    any(target_os = "linux", target_os = "android"),
    any(target_arch = "aarch64", test)
))]
fn esr_access(records: &[u8]) -> u64 {
    let mut offset = 0;
    while offset + 16 <= records.len() {
        let magic = u32::from_ne_bytes(records[offset..offset + 4].try_into().unwrap());
        let size = u32::from_ne_bytes(records[offset + 4..offset + 8].try_into().unwrap()) as usize;
        if size < 16 || !size.is_multiple_of(16) || size > records.len() - offset {
            break;
        }
        if magic == 0x45535201 {
            let esr = u64::from_ne_bytes(records[offset + 8..offset + 16].try_into().unwrap());
            return (esr >> 6) & 1;
        }
        offset += size;
    }
    2
}

unsafe fn context_mask(context: *mut libc::c_void) -> *const libc::sigset_t {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    // SAFETY: same kernel-provided ucontext as context_pc; passing its address
    // avoids reading unused platform sigset padding as initialized Rust values.
    unsafe {
        &raw const (*context.cast::<libc::ucontext_t>()).uc_sigmask
    }
    #[cfg(target_vendor = "apple")]
    unsafe {
        &raw const (*context.cast::<DarwinContext>()).mask
    }
}

unsafe fn context_pc(context: *mut libc::c_void) -> *mut usize {
    #[cfg(all(
        any(target_os = "linux", target_os = "android"),
        target_arch = "x86_64"
    ))]
    // SAFETY: Linux's SA_SIGINFO ucontext matches this target's libc ABI.
    unsafe {
        (&raw mut (*(context.cast::<libc::ucontext_t>())).uc_mcontext.gregs[libc::REG_RIP as usize])
            .cast()
    }
    #[cfg(all(
        any(target_os = "linux", target_os = "android"),
        target_arch = "aarch64"
    ))]
    unsafe {
        (&raw mut (*(context.cast::<libc::ucontext_t>())).uc_mcontext.pc).cast()
    }
    #[cfg(target_vendor = "apple")]
    // Public Darwin ucontext/mcontext prefixes. arm64e is not a build target;
    // the x86_64 layout permits native development/CI on Intel Macs.
    unsafe {
        let context = &mut *context.cast::<DarwinContext>();
        if context.machine.is_null() || context.size < core::mem::size_of::<DarwinMachine>() {
            return core::ptr::null_mut();
        }
        (&raw mut (*context.machine).pc).cast()
    }
}
#[cfg(target_vendor = "apple")]
#[repr(C)]
struct DarwinContext {
    onstack: i32,
    mask: libc::sigset_t,
    stack: libc::stack_t,
    link: *mut libc::c_void,
    size: usize,
    machine: *mut DarwinMachine,
}
#[cfg(all(target_vendor = "apple", target_arch = "aarch64"))]
#[repr(C)]
struct DarwinMachine {
    exception: [u8; 16],
    x: [u64; 29],
    fp: u64,
    lr: u64,
    sp: u64,
    pc: u64,
    cpsr: u32,
    padding: u32,
}

#[cfg(all(target_vendor = "apple", target_arch = "x86_64"))]
#[repr(C)]
struct DarwinMachine {
    exception: [u8; 16],
    registers: [u64; 16],
    pc: u64,
    flags: u64,
    cs: u64,
    fs: u64,
    gs: u64,
}

#[cfg(all(
    test,
    feature = "native-code",
    any(target_os = "linux", target_os = "android")
))]
mod esr_tests {
    use super::esr_access;
    #[test]
    fn optional_esr_metadata_accepts_real_record_order_and_bounds() {
        let mut records = [0u8; 64];
        records[..4].copy_from_slice(&0x46508001u32.to_ne_bytes());
        records[4..8].copy_from_slice(&32u32.to_ne_bytes());
        records[32..36].copy_from_slice(&0x45535201u32.to_ne_bytes());
        records[36..40].copy_from_slice(&16u32.to_ne_bytes());
        assert_eq!(esr_access(&records), 0);
        records[40..48].copy_from_slice(&64u64.to_ne_bytes());
        assert_eq!(esr_access(&records), 1);
        for size in [0u32, 8, 17, 80, u32::MAX] {
            records[4..8].copy_from_slice(&size.to_ne_bytes());
            assert_eq!(esr_access(&records), 2);
        }
        assert_eq!(esr_access(&[]), 2);
    }
}

#[cfg(test)]
mod registry_tests {
    use super::*;
    #[test]
    fn unaligned_range_filter_covers_both_ends_and_retirement() {
        let base = 0x1300_0800usize;
        let length = WINDOW * 3 + 8192;
        let slot = register_range(base, length).unwrap();
        for offset in [0, WINDOW - 1, WINDOW, WINDOW * 2, length - 1] {
            assert!(contains(base + offset));
        }
        unregister(slot);
        assert!(!contains(base));
        assert!(register_range(usize::MAX - 1, 8).is_none());
        assert!(register_range(base, 0).is_none());
    }
}

#[cfg(test)]
mod hash_tests {
    use super::*;
    #[test]
    fn small_ranges_cross_chunks_and_survive_collision_holes() {
        let base = 0x2700_0800usize;
        let first = register_range(base, WINDOW).unwrap();
        assert!(contains(base));
        assert!(contains(base + WINDOW - 1));
        let chunk = base >> 20;
        let collision = (chunk + 1..)
            .find(|&next| range_bucket(next) == range_bucket(chunk))
            .unwrap();
        let other = (collision << 20) + 0x800;
        let second = register_range(other, WINDOW).unwrap();
        assert!(contains(other + WINDOW - 1));
        unregister(first);
        assert!(contains(other));
        assert!(contains(other + WINDOW - 1));
        unregister(second);
        assert!(!contains(other));
    }
}

#[cfg(test)]
mod long_index_tests {
    use super::*;
    #[test]
    fn dense_long_ranges_survive_holes_and_hash_slot_reuse() {
        let first = register_range(0x3700_0000, WINDOW * 16).unwrap();
        let second = register_range(0x3900_0000, WINDOW * 16).unwrap();
        let position = LONG_INDEX[first].load(Ordering::Relaxed);
        assert_eq!(LONG_SLOTS[position].load(Ordering::Acquire), first + 1);
        assert!(contains(0x37ff_ffff));
        assert!(contains(0x39ff_ffff));
        unregister(first);
        assert!(!contains(0x37ff_ffff));
        assert!(contains(0x39ff_ffff));
        // Reuse this exact hash-table position as an ordinary short range. The
        // former long record must not include it, nor erase a new long owner.
        let short = register_range(0x3700_0000, WINDOW).unwrap();
        assert_eq!(short, first);
        assert!(contains(0x3700_0000));
        assert!(!contains(0x37ff_ffff));
        let third = register_range(0x3b00_0000, WINDOW * 16).unwrap();
        let third_position = LONG_INDEX[third].load(Ordering::Relaxed);
        assert_eq!(
            LONG_SLOTS[third_position].load(Ordering::Acquire),
            third + 1
        );
        unregister(short);
        assert!(contains(0x3bff_ffff));
        unregister(second);
        unregister(third);
        assert!(!contains(0x3bff_ffff));
    }
}
