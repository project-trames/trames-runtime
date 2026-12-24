//! Fast access for x86-64 MinGW toolchains where Rust TLS calls TlsGetValue.
//! Our PE TLS slot holds one pointer per image and thread. Rust owns the
//! lease, initializes it on first use and runs its destructor as usual.
use super::ThreadCache;
use core::arch::asm;
use core::ptr;
use std::thread::AccessError;

// SAFETY: this is an all-zero pointer in the PE loader's TLS *template*.
// The linker orders .tls$ contributions between the CRT start/end markers.
// Rust never reads or modifies the template itself.
#[unsafe(link_section = ".tls$BOM")]
static mut TEMPLATE: *const ThreadCache = ptr::null();

unsafe extern "C" {
    // The CRT's IMAGE_TLS_DIRECTORY.AddressOfIndex for this image.
    static _tls_index: u32;
}

#[inline(always)]
fn slot() -> *mut *const ThreadCache {
    let address: *mut *const ThreadCache;
    // SAFETY: this is the x64 Windows static TLS sequence emitted by LLVM.
    // GS:0x58 addresses the loader's vector, _tls_index selects this PE
    // image and the COFF SECREL relocation is the within-image TLS offset.
    // Use the loader's data only while executing on the calling thread.
    unsafe {
        asm!(
            "movl {index}(%rip), {idx:e}",
            "movq %gs:88, {address}",
            "movq ({address},{idx},8), {address}",
            "leaq {template}@SECREL32({address}), {address}",
            index = sym _tls_index, template = sym TEMPLATE,
            idx = out(reg) _, address = out(reg) address,
            options(att_syntax, nostack, readonly, preserves_flags)
        );
    }
    address
}

struct Owner(ThreadCache);

impl Drop for Owner {
    fn drop(&mut self) {
        // SAFETY: only this thread reads or writes its slot. Clear the
        // borrowed pointer before Rust drops the lease. A late request
        // must ask OWNER again so destruction and reentry still work.
        unsafe { slot().write_unaligned(ptr::null()) };
    }
}

thread_local! {
    static OWNER: Owner = const { Owner(super::new_cache()) };
}

#[cold]
fn bind() -> Result<*const ThreadCache, AccessError> {
    OWNER.try_with(|owner| {
        let cache = ptr::from_ref(&owner.0);
        // SAFETY: the TLS value has a stable address until Owner::drop,
        // which nulls the slot before the inner RefCell can be destroyed.
        unsafe { slot().write_unaligned(cache) };
        cache
    })
}

#[inline(always)]
pub(super) fn with<R>(f: impl FnOnce(&ThreadCache) -> R) -> Option<R> {
    // SAFETY: a fresh TLS block is zeroed and bind is the only writer
    // of a non-null value. The pointer is never sent to another thread.
    let mut cache = unsafe { slot().read_unaligned() };
    if cache.is_null() {
        cache = bind().ok()?;
    }
    // SAFETY: the current thread owns a live lease through the callback.
    // Borrow checking still happens at the same RefCell as on other hosts.
    Some(f(unsafe { &*cache }))
}
