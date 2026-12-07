// SPDX-License-Identifier: GPL-3.0-or-later
//! Win32 KMT discovery on the calling guest worker, with owned adapter lifetimes.
use super::*;
use std::{ffi::c_void, sync::OnceLock};
use windows_sys::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};

type Call<T> = unsafe extern "system" fn(*mut T) -> i32;
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Info {
    handle: u32,
    low: u32,
    high: u32,
    sources: u32,
    preferred: u32,
}
#[repr(C)]
struct Enumeration {
    filter: u64,
    count: u32,
    adapters: *mut Info,
}
#[repr(C)]
struct Open {
    low: u32,
    high: u32,
    handle: u32,
}
#[repr(C)]
struct Close {
    handle: u32,
}
#[repr(C)]
struct Query {
    handle: u32,
    kind: u32,
    data: *mut c_void,
    size: u32,
}
struct Api {
    enumerate: Call<Enumeration>,
    open: Call<Open>,
    close: Call<Close>,
    query: Call<Query>,
}
impl Api {
    fn load() -> Option<Self> {
        // The system DLL remains loaded for the process lifetime, retaining the
        // typed function pointers. Never search the guest, cwd or PATH for it.
        let path: Vec<u16> = "gdi32.dll\0".encode_utf16().collect();
        let module = unsafe {
            LoadLibraryExW(
                path.as_ptr(),
                std::ptr::null_mut(),
                LOAD_LIBRARY_SEARCH_SYSTEM32,
            )
        };
        if module.is_null() {
            return None;
        }
        macro_rules! symbol {
            ($name:literal, $ty:ty) => {{
                let function = unsafe { GetProcAddress(module, concat!($name, "\0").as_ptr()) }?;
                // These exact SDK exports have the corresponding C ABI.
                unsafe {
                    std::mem::transmute::<unsafe extern "system" fn() -> isize, Call<$ty>>(function)
                }
            }};
        }
        Some(Self {
            enumerate: symbol!("D3DKMTEnumAdapters3", Enumeration),
            open: symbol!("D3DKMTOpenAdapterFromLuid", Open),
            close: symbol!("D3DKMTCloseAdapter", Close),
            query: symbol!("D3DKMTQueryAdapterInfo", Query),
        })
    }
}
struct Native;
static API: OnceLock<Option<Api>> = OnceLock::new();
fn api() -> &'static Api {
    API.get().unwrap().as_ref().unwrap()
}
pub(super) fn backend() -> Option<Arc<dyn Backend>> {
    API.get_or_init(Api::load).as_ref()?;
    Some(Arc::new(Native))
}
struct NativeAdapter(u32);
impl Drop for NativeAdapter {
    fn drop(&mut self) {
        let _ = unsafe { (api().close)(&mut Close { handle: self.0 }) };
    }
}
impl Adapter for NativeAdapter {
    fn query(&self, kind: u32, data: &mut [u8]) -> Result<u32> {
        // Public, pointer-free SDK discovery structures. The Linux DXCore
        // thunk already converts its wchar_t fields to the 16-bit KMT ABI.
        // Vendor-private queries and arbitrary nested pointers are not admitted.
        let admitted = matches!((kind, data.len()),
            (1, 524) | (3, 24) | (31, 28) | (4 | 52, 16) | (6 | 53, 12)
            | (8 | 54, 2080) | (12 | 13 | 15 | 30 | 55 | 56 | 57, 4)
            | (18 | 49, 8) | (65 | 66, 8192))
            // QUERYREGISTRY has a fixed 544-byte header followed by an inline
            // union, not a pointer. Its caller-supplied output capacity follows.
            || (kind == 48 && (552..=128 * 1024).contains(&data.len()));
        if !admitted {
            return Err(1);
        }
        let mut args = Query {
            handle: self.0,
            kind,
            data: data.as_mut_ptr().cast(),
            size: data.len() as u32,
        };
        status(unsafe { (api().query)(&mut args) })
    }
}
fn own(info: Info) -> AdapterInfo {
    AdapterInfo {
        adapter: Arc::new(NativeAdapter(info.handle)),
        luid: u64::from(info.low) | (u64::from(info.high) << 32),
        sources: info.sources,
        present_move_regions: info.preferred != 0,
    }
}
impl Backend for Native {
    fn enumerate(&self, filter: u64) -> Result<Vec<AdapterInfo>> {
        let mut entries = [Info::default(); 64];
        let mut args = Enumeration {
            filter,
            count: entries.len() as u32,
            adapters: entries.as_mut_ptr(),
        };
        status(unsafe { (api().enumerate)(&mut args) })?;
        let count = args.count as usize;
        if count > entries.len() {
            return Err(75);
        }
        Ok(entries[..count].iter().copied().map(own).collect())
    }
    fn open(&self, luid: u64) -> Result<AdapterInfo> {
        let mut args = Open {
            low: luid as u32,
            high: (luid >> 32) as u32,
            handle: 0,
        };
        status(unsafe { (api().open)(&mut args) })?;
        Ok(own(Info {
            handle: args.handle,
            low: luid as u32,
            high: (luid >> 32) as u32,
            ..Info::default()
        }))
    }
}
/// WSL dxgkrnl's NTSTATUS to Linux errno mapping, preserving nonnegative status.
fn status(value: i32) -> Result<u32> {
    if value >= 0 {
        return Ok(value as u32);
    }
    Err(match value as u32 {
        0xc0000035 => 17,
        0xc0000017 => 12,
        0xc000000d => 22,
        0xc0000033 | 0xc0000034 => 2,
        0xc0000023 => 75,
        0xc00002b6 => 19,
        0xc0000022 => 13,
        0xc00000bb | 0xc0000002 => 1,
        0xc000001d => 95,
        0xc0000008 => 9,
        0xc01e0102 => 115,
        0xc0000024 => 91,
        _ => 22,
    })
}
