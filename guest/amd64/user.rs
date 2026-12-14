// SPDX-License-Identifier: GPL-3.0-or-later
//! Single-CPU boot address space. The current user is
//! stopped throughout a syscall and no interrupt can revoke a translation.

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

// Single CPU, no concurrent revocation. Only the admitted prefix is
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
        unsafe { core::ptr::copy_nonoverlapping(address as *const u8, out.as_mut_ptr(), n) }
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
        unsafe { core::ptr::copy_nonoverlapping(data.as_ptr(), address as *mut u8, n) }
        address += n as u64;
        data = &data[n..];
    }
    Ok(())
}
