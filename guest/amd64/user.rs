// SPDX-License-Identifier: GPL-3.0-or-later
//! Only the boot CPU can revoke mappings. The other CPU can modify user
//! bytes concurrently, so never lend Rust references to the user window.

/// # Safety
/// Both spans must be resident, disjoint and accessible for the duration.
/// Use ordinary machine accesses even when another user task races a copy.
pub unsafe fn copy(dst: *mut u8, src: *const u8, count: usize) {
    // SAFETY: caller has admitted the spans. Kernel entries clear DF.
    unsafe {
        core::arch::asm!("rep movsb", inout("rdi") dst => _, inout("rsi") src => _,
            inout("rcx") count => _, options(nostack, preserves_flags));
    }
}

/// Return the accessible prefix up to the next page boundary. Anonymous user
/// copies can resolve first touch before dereferencing the address.
pub fn span(address: u64, write: bool) -> usize {
    const PAGE: usize = 4096;
    if super::anonymous::contains(address) {
        use trames_execution::memory::Access;
        let access = if write { Access::Write } else { Access::Read };
        return if super::anonymous::admit(address, access, None) {
            PAGE - address as usize % PAGE
        } else {
            0
        };
    }
    let page = address / PAGE as u64;
    if page >= 512 {
        return 0;
    }
    // SAFETY: pinned supervisor-only leaf table with 512 entries.
    let leaf = unsafe { (0x4000 as *const u64).add(page as usize).read_volatile() };
    let required = if write { 7 } else { 5 };
    if leaf & required != required {
        return 0;
    }
    PAGE - address as usize % PAGE
}

// No concurrent revocation. Only the admitted prefix is
// dereferenced. A timespec can straddle two independently protected pages.
pub fn read(
    mut address: u64,
    mut out: &mut [u8],
) -> Result<(), trames_kernel::user_access::Failure<core::convert::Infallible>> {
    while !out.is_empty() {
        let n = span(address, false).min(out.len());
        if n == 0 {
            return Err(trames_kernel::user_access::Failure::Error(14));
        }
        // SAFETY: resident user source and a disjoint kernel buffer.
        unsafe { copy(out.as_mut_ptr(), address as *const u8, n) }
        address += n as u64;
        out = &mut out[n..];
    }
    Ok(())
}

pub fn write(mut address: u64, mut data: &[u8]) -> Result<(), u32> {
    while !data.is_empty() {
        let n = span(address, true).min(data.len());
        if n == 0 {
            return Err(14);
        }
        // SAFETY: resident user destination and a disjoint kernel buffer.
        unsafe { copy(address as *mut u8, data.as_ptr(), n) }
        address += n as u64;
        data = &data[n..];
    }
    Ok(())
}

/// # Safety
/// Aligned resident word pinned until the load completes.
pub unsafe fn load_word(address: u64) -> u32 {
    let word: u32;
    unsafe {
        core::arch::asm!("mov {:e}, [{}]", out(reg) word, in(reg) address, options(nostack, preserves_flags));
    }
    word
}
