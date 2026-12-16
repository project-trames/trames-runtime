// SPDX-License-Identifier: GPL-3.0-or-later
//! Read only this process's already-loaded native codec image metadata.
#[cfg(target_vendor = "apple")]
use alloc::vec::Vec;
use core::ffi::c_void;
#[cfg(not(windows))]
use core::ffi::{c_char, c_int};
#[cfg(not(windows))]
#[repr(C)]
struct DlInfo {
    name: *const c_char,
    base: *mut c_void,
    symbol: *const c_char,
    address: *mut c_void,
}
#[cfg(not(windows))]
#[cfg_attr(target_os = "linux", link(name = "dl"))]
unsafe extern "C" {
    fn dladdr(symbol: *const c_void, info: *mut DlInfo) -> c_int;
}
#[cfg(not(windows))]
pub(super) fn bounds(symbol: *const c_void) -> Option<(u64, u64)> {
    let mut info = core::mem::MaybeUninit::<DlInfo>::uninit();
    // dladdr does not dereference `symbol`. The returned image belongs to the
    // running host binary, never to guest memory or a guest-provided ELF.
    if unsafe { dladdr(symbol, info.as_mut_ptr()) } == 0 {
        #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
        return loaded_elf_bounds(symbol);
        #[cfg(not(all(target_os = "linux", target_pointer_width = "64")))]
        return None;
    }
    let base = unsafe { info.assume_init().base.cast::<u8>() };
    if base.is_null() {
        #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
        return loaded_elf_bounds(symbol);
        #[cfg(not(all(target_os = "linux", target_pointer_width = "64")))]
        return None;
    }
    let read32 =
        |offset| unsafe { u32::from_le(core::ptr::read_unaligned(base.add(offset).cast::<u32>())) };
    let read64 =
        |offset| unsafe { u64::from_le(core::ptr::read_unaligned(base.add(offset).cast::<u64>())) };
    #[cfg(target_vendor = "apple")]
    {
        if read32(0) != 0xfeedfacf {
            return None;
        }
        let commands = read32(16) as usize;
        let size = read32(20) as usize;
        if commands > 4096 || size > 16 * 1024 * 1024 {
            return None;
        }
        let mut at = 32;
        let mut segments = Vec::new();
        let mut anchor = None;
        for _ in 0..commands {
            if at + 8 > 32 + size {
                return None;
            }
            let command = read32(at);
            let length = read32(at + 4) as usize;
            if length < 8 || at + length > 32 + size {
                return None;
            }
            if command == 0x19 && length >= 72 && read32(at + 60) & 1 != 0 {
                let address = read64(at + 24);
                let bytes = read64(at + 32);
                if read64(at + 40) == 0 && read64(at + 48) > 0 {
                    anchor = Some(address);
                }
                segments.push((address, address.checked_add(bytes)?));
            }
            at += length;
        }
        let slide = base as u64 as i128 - anchor? as i128;
        let low = segments.iter().map(|p| p.0).min()? as i128 + slide;
        let high = segments.iter().map(|p| p.1).max()? as i128 + slide;
        Some((u64::try_from(low).ok()?, u64::try_from(high).ok()?))
    }
    #[cfg(not(target_vendor = "apple"))]
    {
        if read32(0) != 0x464c457f || unsafe { *base.add(4) } != 2 {
            return None;
        }
        let u16at = |offset| unsafe {
            u16::from_le(core::ptr::read_unaligned(base.add(offset).cast::<u16>()))
        };
        let offset = usize::try_from(read64(32)).ok()?;
        let count = u16at(56) as usize;
        if u16at(54) != 56 || count > 1024 || offset.checked_add(count * 56)? > 16 * 1024 * 1024 {
            return None;
        }
        let bias = if u16at(16) == 3 { base as u64 } else { 0 };
        let mut low = u64::MAX;
        let mut high = 0;
        for i in 0..count {
            let at = offset + i * 56;
            if read32(at) == 1 && read32(at + 4) & 4 != 0 {
                let address = bias.checked_add(read64(at + 16))?;
                low = low.min(address);
                high = high.max(address.checked_add(read64(at + 40))?);
            }
        }
        (low < high).then_some((low, high))
    }
}

#[cfg(windows)]
pub(super) fn bounds(symbol: *const c_void) -> Option<(u64, u64)> {
    use windows_sys::Win32::{
        Foundation::FreeLibrary,
        System::{
            LibraryLoader::{GetModuleHandleExW, GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS},
            ProcessStatus::{K32GetModuleInformation, MODULEINFO},
            Threading::GetCurrentProcess,
        },
    };
    if symbol.is_null() {
        return None;
    }
    let mut module = core::ptr::null_mut();
    // Ask the native loader about an address; never parse a guest PE or
    // dereference an untrusted address. Retain the module during the query.
    if unsafe {
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS,
            symbol.cast(),
            &mut module,
        )
    } == 0
    {
        return None;
    }
    let mut info = core::mem::MaybeUninit::<MODULEINFO>::uninit();
    let ok = unsafe {
        K32GetModuleInformation(
            GetCurrentProcess(),
            module,
            info.as_mut_ptr(),
            core::mem::size_of::<MODULEINFO>() as u32,
        )
    };
    unsafe { FreeLibrary(module) };
    if ok == 0 {
        return None;
    }
    let info = unsafe { info.assume_init() };
    let low = info.lpBaseOfDll as u64;
    let high = low.checked_add(u64::from(info.SizeOfImage))?;
    (low <= symbol as u64 && (symbol as u64) < high).then_some((low, high))
}

#[cfg(all(target_os = "linux", target_pointer_width = "64"))]
fn loaded_elf_bounds(symbol: *const c_void) -> Option<(u64, u64)> {
    // Static musl has no dladdr result. Use the loader's native ELF64 program
    // headers, whose dlpi_addr is a relocation bias (zero for static ET_EXEC).
    // These are link.h's stable prefixes; later loader fields are not read.
    #[repr(C)]
    struct Header {
        kind: u32,
        flags: u32,
        offset: u64,
        address: u64,
        physical: u64,
        file_size: u64,
        memory_size: u64,
        alignment: u64,
    }
    #[repr(C)]
    struct Info {
        bias: u64,
        name: *const c_char,
        headers: *const Header,
        count: u16,
    }
    struct Search {
        address: u64,
        bounds: Option<(u64, u64)>,
    }
    unsafe extern "C" fn visit(info: *mut Info, size: usize, data: *mut c_void) -> c_int {
        if info.is_null() || size < core::mem::size_of::<Info>() {
            return 0;
        }
        // The loader owns these headers throughout this synchronous callback.
        let info = unsafe { &*info };
        if info.headers.is_null() || info.count > 1024 {
            return 0;
        }
        let search = unsafe { &mut *data.cast::<Search>() };
        let headers = unsafe { core::slice::from_raw_parts(info.headers, info.count as usize) };
        let (mut low, mut high, mut contains) = (u64::MAX, 0, false);
        for header in headers {
            if header.kind != 1 || header.flags & 4 == 0 {
                continue;
            }
            let Some(start) = info.bias.checked_add(header.address) else {
                return 0;
            };
            let Some(end) = start.checked_add(header.memory_size) else {
                return 0;
            };
            contains |= start <= search.address && search.address < end;
            low = low.min(start);
            high = high.max(end);
        }
        if contains && low < high {
            search.bounds = Some((low, high));
            return 1;
        }
        0
    }
    unsafe extern "C" {
        fn dl_iterate_phdr(
            callback: unsafe extern "C" fn(*mut Info, usize, *mut c_void) -> c_int,
            data: *mut c_void,
        ) -> c_int;
    }
    let mut search = Search {
        address: symbol as u64,
        bounds: None,
    };
    unsafe { dl_iterate_phdr(visit, (&mut search as *mut Search).cast()) };
    search.bounds
}

#[cfg(all(test, target_os = "linux", target_pointer_width = "64"))]
mod tests {
    use super::*;
    #[test]
    fn loader_headers_identify_own_static_or_dynamic_code_and_reject_foreign_addresses() {
        let address = bounds as *const () as *const c_void;
        let (low, high) = loaded_elf_bounds(address).unwrap();
        assert!(low <= address as u64 && (address as u64) < high);
        assert!(loaded_elf_bounds(core::ptr::null()).is_none());
        assert!(loaded_elf_bounds(usize::MAX as *const c_void).is_none());
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;
    use alloc::boxed::Box;

    #[test]
    fn native_loader_identifies_own_image_and_rejects_foreign_addresses() {
        let symbol = bounds as *const () as *const c_void;
        let (low, high) = bounds(symbol).unwrap();
        assert!(low <= symbol as u64 && (symbol as u64) < high);
        assert!(bounds(core::ptr::null()).is_none());
        assert!(bounds(usize::MAX as *const c_void).is_none());
        let allocation = Box::new(0u64);
        assert!(bounds((&*allocation as *const u64).cast()).is_none());
    }
}
