use bomalloc_core::{Advice, SegmentSource};
use std::alloc::Layout;
use std::ptr::NonNull;

#[cfg(all(target_os = "linux", feature = "linux-thp", not(miri)))]
pub(super) use platform::{REGION_ADVISOR, advise_growth};

/// Virtual memory supplied directly by the OS. Never calls the Rust heap.
#[derive(Clone, Copy, Debug, Default)]
pub struct OsSource;

// SAFETY: each successful request owns a separate writable mapping. These
// APIs have no thread affinity. No pointer escapes a failed request.
unsafe impl SegmentSource for OsSource {
    const ADVISE: bool = true;

    unsafe fn advise(&self, ptr: NonNull<u8>, length: usize, advice: Advice) {
        // SAFETY: whole exclusive slices, bounded by a single segment.
        unsafe { platform::advise(ptr, length, advice) };
    }

    fn acquire(&self, layout: Layout) -> Option<NonNull<u8>> {
        if layout.size() == 0 {
            return None;
        }
        let base = platform::map(layout)?;
        // A global allocator can receive a pointer reborrowed for just
        // the user's object. Make the full mapping available for recovery
        // before any pointer to its payload escapes.
        base.as_ptr().expose_provenance();
        Some(base)
    }

    unsafe fn release(&self, ptr: NonNull<u8>, layout: Layout) {
        // SAFETY: the arena has given back the entire mapping.
        unsafe { platform::unmap(ptr, layout) }
    }
}

// Miri cannot call the host mapping APIs. Keep the same allocator,
// cache and TLS paths and give Miri precise provenance per acquisition.
#[cfg(miri)]
mod platform {
    use super::*;
    use std::alloc::{GlobalAlloc, System};

    pub(super) fn map(layout: Layout) -> Option<NonNull<u8>> {
        // SAFETY: the source has already rejected zero-sized allocations.
        NonNull::new(unsafe { System.alloc(layout) })
    }

    pub(super) unsafe fn advise(_: NonNull<u8>, _: usize, _: Advice) {}

    pub(super) unsafe fn unmap(ptr: NonNull<u8>, layout: Layout) {
        // SAFETY: original live allocation returned by System above.
        unsafe { System.dealloc(ptr.as_ptr(), layout) }
    }
}

#[cfg(all(not(miri), target_vendor = "apple"))]
mod platform {
    use super::*;

    // The 64-bit Darwin vm_map interface is shared by macOS and iOS.
    // vm_address_t is pointer-sized. Using the mask avoids a second
    // segment of transient address space for the alignment padding.
    unsafe extern "C" {
        static mach_task_self_: u32;
        fn vm_map(
            task: u32,
            addr: *mut usize,
            size: usize,
            mask: usize,
            flags: i32,
            object: u32,
            offset: usize,
            copy: u32,
            current: i32,
            maximum: i32,
            inherit: i32,
        ) -> i32;
        fn vm_deallocate(task: u32, addr: usize, size: usize) -> i32;
    }
    const ANYWHERE: i32 = 1;

    pub(super) fn map(layout: Layout) -> Option<NonNull<u8>> {
        let mut address = 0;
        let rw = libc::VM_PROT_READ | libc::VM_PROT_WRITE;
        // SAFETY: null backing object requests new anonymous memory.
        let code = unsafe {
            vm_map(
                mach_task_self_,
                &mut address,
                layout.size(),
                layout.align() - 1,
                ANYWHERE,
                0,
                0,
                0,
                rw,
                rw,
                libc::VM_INHERIT_COPY,
            )
        };
        if code != 0 {
            return None;
        }
        NonNull::new(std::ptr::with_exposed_provenance_mut(address))
    }

    pub(super) unsafe fn advise(ptr: NonNull<u8>, length: usize, advice: Advice) {
        // Both 4 KiB and 16 KiB Darwin pages divide a 32 KiB slice.
        let kind = match advice {
            Advice::Discard => libc::MADV_FREE_REUSABLE,
            Advice::Reuse => libc::MADV_FREE_REUSE,
        };
        unsafe { libc::madvise(ptr.as_ptr().cast(), length, kind) };
    }

    pub(super) unsafe fn unmap(ptr: NonNull<u8>, layout: Layout) {
        // SAFETY: vm_map and vm_deallocate round the same size to host pages.
        unsafe { vm_deallocate(mach_task_self_, ptr.as_ptr().addr(), layout.size()) };
    }
}

#[cfg(all(not(miri), unix, not(target_vendor = "apple")))]
mod platform {
    use super::*;
    use std::ptr::null_mut;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn page_size() -> Option<usize> {
        static PAGE: AtomicUsize = AtomicUsize::new(0);
        let cached = PAGE.load(Ordering::Relaxed);
        if cached != 0 {
            return Some(cached);
        }
        // SAFETY: sysconf takes a constant and retains no state from us.
        let value = usize::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).ok()?;
        if !value.is_power_of_two() {
            return None;
        }
        PAGE.store(value, Ordering::Relaxed);
        Some(value)
    }

    // SAFETY: start covers N mapped and aligned 4 KiB host pages. The
    // kernel writes the residency vector and never reads payload bytes.
    #[cfg(all(target_os = "linux", feature = "linux-thp"))]
    unsafe fn resident<const N: usize>(start: *mut u8) -> Option<bool> {
        let mut vec = [0u8; N];
        let result = unsafe { libc::mincore(start.cast(), N * 4096, vec.as_mut_ptr()) };
        (result == 0).then(|| vec.iter().all(|v| v & 1 != 0))
    }

    #[cfg(all(target_os = "linux", feature = "linux-thp"))]
    pub(crate) unsafe fn advise_growth(previous: NonNull<u8>, fresh: NonNull<u8>) -> bool {
        use bomalloc_core::{SEGMENT_SIZE, SLICE_SIZE};
        const PAGES: usize = (SEGMENT_SIZE - SLICE_SIZE) / 4096;
        // SAFETY: the lease pins this aligned segment for the call.
        if page_size() != Some(4096)
            || unsafe { resident::<PAGES>(previous.as_ptr().add(SLICE_SIZE)) } != Some(true)
        {
            return false;
        }
        // SAFETY: fresh is an untouched, exclusive 2 MiB anonymous map.
        unsafe { libc::madvise(fresh.as_ptr().cast(), SEGMENT_SIZE, libc::MADV_HUGEPAGE) == 0 }
    }

    #[cfg(all(target_os = "linux", feature = "linux-thp"))]
    pub(crate) const REGION_ADVISOR: bomalloc_core::RegionAdvisor = {
        unsafe fn dense(unit: NonNull<u8>) -> bool {
            // The allocator writes a prefix. Ignore its page and query
            // the remaining 15 pages of this pinned 64 KiB unit.
            page_size() == Some(4096)
                && unsafe { resident::<15>(unit.as_ptr().add(4096)) } == Some(true)
        }

        unsafe fn prepare(start: NonNull<u8>, len: usize) {
            if len >= 2 << 20 && page_size() == Some(4096) {
                // SAFETY: this untouched exclusive range is 64 KiB aligned.
                // A failed preference leaves ordinary pages available.
                unsafe { libc::madvise(start.as_ptr().cast(), len, libc::MADV_HUGEPAGE) };
            }
        }
        bomalloc_core::RegionAdvisor { dense, prepare }
    };

    pub(super) fn map(layout: Layout) -> Option<NonNull<u8>> {
        let page = page_size()?;
        let size = layout.size().checked_next_multiple_of(page)?;
        let total = size.checked_add(layout.align().saturating_sub(page))?;
        if total > isize::MAX as usize {
            return None;
        }
        // SAFETY: private anonymous map, requested at any available address.
        let raw = unsafe {
            libc::mmap(
                null_mut(),
                total,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        if raw == libc::MAP_FAILED {
            return None;
        }
        if raw.is_null() {
            unsafe { libc::munmap(raw, total) };
            return None;
        }
        let prefix = raw.addr().wrapping_neg() & (layout.align() - 1);
        let suffix = total - prefix - size;
        // SAFETY: both cuts are disjoint page multiples within this map.
        // Undo the remaining range on a failed cut.
        unsafe {
            let start = raw.cast::<u8>().add(prefix);
            if prefix > 0 && libc::munmap(raw, prefix) != 0 {
                libc::munmap(raw, total);
                return None;
            }
            if suffix > 0 && libc::munmap(start.add(size).cast(), suffix) != 0 {
                libc::munmap(start.cast(), total - prefix);
                return None;
            }
            NonNull::new(start)
        }
    }

    pub(super) unsafe fn advise(ptr: NonNull<u8>, length: usize, advice: Advice) {
        if advice == Advice::Discard && page_size().is_some_and(|p| p <= bomalloc_core::SLICE_SIZE)
        {
            unsafe { libc::madvise(ptr.as_ptr().cast(), length, libc::MADV_DONTNEED) };
        }
    }

    pub(super) unsafe fn unmap(ptr: NonNull<u8>, layout: Layout) {
        // SAFETY: munmap rounds the request back up to the same page count.
        unsafe { libc::munmap(ptr.as_ptr().cast(), layout.size()) };
    }
}

#[cfg(all(not(miri), windows))]
mod platform {
    use super::*;
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::System::Memory::*;
    use windows_sys::Win32::System::SystemInformation::{GetSystemInfo, SYSTEM_INFO};

    pub(super) fn map(layout: Layout) -> Option<NonNull<u8>> {
        let mut info = SYSTEM_INFO::default();
        // SAFETY: GetSystemInfo initializes the provided structure.
        unsafe { GetSystemInfo(&mut info) };
        let size = layout
            .size()
            .checked_next_multiple_of(info.dwPageSize as usize)?;
        let mut requirements = MEM_ADDRESS_REQUIREMENTS {
            Alignment: layout.align().max(info.dwAllocationGranularity as usize),
            ..Default::default()
        };
        let mut parameter = MEM_EXTENDED_PARAMETER {
            Anonymous1: MEM_EXTENDED_PARAMETER_0 {
                _bitfield: MemExtendedParameterAddressRequirements as u64,
            },
            Anonymous2: MEM_EXTENDED_PARAMETER_1 {
                Pointer: (&raw mut requirements).cast(),
            },
        };
        // SAFETY: both parameter structures remain live through this call.
        let raw = unsafe {
            VirtualAlloc2(
                null_mut(),
                null(),
                size,
                MEM_RESERVE | MEM_COMMIT,
                PAGE_READWRITE,
                &mut parameter,
                1,
            )
        };
        NonNull::new(raw.cast())
    }

    pub(super) unsafe fn advise(ptr: NonNull<u8>, length: usize, advice: Advice) {
        if advice == Advice::Discard {
            // MEM_RESET preserves access without a separate recommit step.
            unsafe { VirtualAlloc(ptr.as_ptr().cast(), length, MEM_RESET, PAGE_READWRITE) };
        }
    }

    pub(super) unsafe fn unmap(ptr: NonNull<u8>, _: Layout) {
        // SAFETY: MEM_RELEASE takes the original base and zero length.
        unsafe { VirtualFree(ptr.as_ptr().cast(), 0, MEM_RELEASE) };
    }
}
