// SPDX-License-Identifier: GPL-3.0-or-later
//! Concurrent guest bytes, never LLVM/Rust references. These copies use ordinary
//! machine instructions without speculative overread or added ordering. Explicit
//! protocol-word helpers retain only their required acquire/release order.
//! The caller retains allocations and the original byte-ownership protocol.
//! Read-only pinned observations have the narrow guarded-writer exception in
//! docs/architecture/ordinary-reads.md; destinations retain their original guard.

/// Copy exactly `len` bytes. Either endpoint may be guest RAM.
/// For overlapping ranges use [move_bytes].
///
/// # Safety
/// Both ranges are live, the source is initialized and the destination
/// is writable. The ranges must be disjoint. AArch64 and x86_64 also
/// support forward overlaps with destination <= source, as used by
/// [move_bytes]. No Rust reference to concurrently modified guest bytes
/// may exist. Host buffers
/// retain their usual Rust ownership. On other architectures the caller must
/// exclude concurrent byte actors (the page guard keeps its hardware gate).
/// An AArch64 guest source may instead use the documented pinned read protocol;
/// this never relaxes destination ownership or permits raw guest writes.
#[inline]
pub unsafe fn copy(mut source: *const u8, mut destination: *mut u8, len: usize) {
    #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
    {
        use core::arch::asm;
        // Entry code and the target specification agree on vector ownership.
        // Soft-float images must not touch any user SIMD register, even in asm.
        #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
        let remaining = {
            let blocks = len / 64;
            if blocks != 0 {
                // SAFETY: each iteration touches exactly 64 live bytes. SIMD
                // operands stay inside asm, without references/LLVM race UB.
                // Bulk copies have no atomicity promise; scalar CPU accesses
                // below 64 bytes retain their existing instruction widths.
                unsafe {
                    asm!("2:",
                        "ldp q0, q1, [{source}], #32", "ldp q2, q3, [{source}], #32",
                        "stp q0, q1, [{destination}], #32", "stp q2, q3, [{destination}], #32",
                        "subs {blocks}, {blocks}, #1", "b.ne 2b",
                        source=inout(reg) source, destination=inout(reg) destination,
                        blocks=inout(reg) blocks => _,
                        out("v0") _, out("v1") _, out("v2") _, out("v3") _, options(nostack));
                }
            }
            len % 64
        };
        #[cfg(all(target_arch = "aarch64", not(target_feature = "neon")))]
        let remaining = {
            let blocks = len / 32;
            if blocks != 0 {
                // SAFETY: each pair stays within the pinned span. As in
                // the vector path, read the whole block before its stores.
                unsafe {
                    asm!("2:",
                        "ldp {a}, {b}, [{source}], #16", "ldp {c}, {d}, [{source}], #16",
                        "stp {a}, {b}, [{destination}], #16", "stp {c}, {d}, [{destination}], #16",
                        "subs {blocks}, {blocks}, #1", "b.ne 2b",
                        source=inout(reg) source, destination=inout(reg) destination,
                        blocks=inout(reg) blocks => _, a=out(reg) _, b=out(reg) _,
                        c=out(reg) _, d=out(reg) _, options(nostack));
                }
            }
            len % 32
        };
        #[cfg(all(target_arch = "x86_64", not(target_feature = "sse2")))]
        let remaining = {
            if len >= 64 {
                // SAFETY: kernel entry and the Rust ABI require DF clear.
                // The hardware string operation uses only integer state.
                unsafe {
                    asm!("rep movsb", inout("rdi") destination => _,
                        inout("rsi") source => _, inout("rcx") len => _,
                        options(nostack, preserves_flags));
                }
                return;
            }
            len
        };
        #[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
        let remaining = {
            let blocks = len / 64;
            if blocks != 0 {
                // SSE2 is baseline amd64. Unaligned moves touch exactly these
                // 64 bytes, without references, speculative tails or AVX state.
                unsafe {
                    asm!("2:",
                        "movdqu xmm0, [{source}]", "movdqu xmm1, [{source} + 16]",
                        "movdqu xmm2, [{source} + 32]", "movdqu xmm3, [{source} + 48]",
                        "movdqu [{destination}], xmm0", "movdqu [{destination} + 16], xmm1",
                        "movdqu [{destination} + 32], xmm2", "movdqu [{destination} + 48], xmm3",
                        "add {source}, 64", "add {destination}, 64", "dec {blocks}", "jnz 2b",
                        source=inout(reg) source, destination=inout(reg) destination,
                        blocks=inout(reg) blocks => _,
                        out("xmm0") _, out("xmm1") _, out("xmm2") _, out("xmm3") _, options(nostack));
                }
            }
            len % 64
        };
        let words = remaining / 8;
        if words != 0 {
            #[cfg(target_arch = "aarch64")]
            unsafe {
                asm!("2:", "ldr {value:x}, [{source}], #8",
                    "str {value:x}, [{destination}], #8", "subs {words}, {words}, #1", "b.ne 2b",
                    source=inout(reg) source, destination=inout(reg) destination,
                    words=inout(reg) words => _, value=out(reg) _, options(nostack));
            }
            #[cfg(target_arch = "x86_64")]
            unsafe {
                asm!("2:", "mov {value}, qword ptr [{source}]", "mov qword ptr [{destination}], {value}",
                    "add {source}, 8", "add {destination}, 8", "dec {words}", "jnz 2b",
                    source=inout(reg) source, destination=inout(reg) destination,
                    words=inout(reg) words => _, value=out(reg) _, options(nostack));
            }
        }
        macro_rules! tail {
            ($width:literal, $arm_load:literal, $arm_store:literal, $x86_load:literal, $x86_store:literal) => {
                if len & $width != 0 {
                    // SAFETY: tails fit exactly; asm has memory effects, no
                    // guest reference, and no assumption about racy values.
                    #[cfg(target_arch = "aarch64")]
                    unsafe { asm!($arm_load, $arm_store,
                        source=in(reg) source, destination=in(reg) destination,
                        value=out(reg) _, options(nostack)); }
                    #[cfg(target_arch = "x86_64")]
                    unsafe { asm!($x86_load, $x86_store,
                        source=in(reg) source, destination=in(reg) destination,
                        value=out(reg) _, options(nostack)); }
                    source=source.wrapping_add($width);
                    destination=destination.wrapping_add($width);
                }
            };
        }
        tail!(
            4,
            "ldr {value:w}, [{source}]",
            "str {value:w}, [{destination}]",
            "mov {value:e}, dword ptr [{source}]",
            "mov dword ptr [{destination}], {value:e}"
        );
        tail!(
            2,
            "ldrh {value:w}, [{source}]",
            "strh {value:w}, [{destination}]",
            "movzx {value:e}, word ptr [{source}]",
            "mov word ptr [{destination}], {value:x}"
        );
        tail!(
            1,
            "ldrb {value:w}, [{source}]",
            "strb {value:w}, [{destination}]",
            "movzx {value:e}, byte ptr [{source}]",
            "mov byte ptr [{destination}], {value:l}"
        );
        let _ = (source, destination);
    }
    #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
    unsafe {
        core::ptr::copy_nonoverlapping(source, destination, len);
    }
}

/// Exact-width ordinary scalar read without a Rust guest-memory reference.
/// No acquire/release or memory fence is added.
///
/// # Safety
/// The full source range is live/initialized. Retain its range/hardware guard,
/// admitted epoch, or AArch64 pinned ordinary-read observation. Outside that
/// documented observation protocol no overlapping Rust mutable borrow may exist.
#[inline(always)]
pub unsafe fn read_array<const N: usize>(source: *const u8) -> [u8; N] {
    let mut output = core::mem::MaybeUninit::<[u8; N]>::uninit();
    #[cfg(target_arch = "aarch64")]
    {
        use core::arch::asm;
        macro_rules! scalar {
            ($width:literal, $value:ty, $stored:ty, $load:literal $(, $cast:ty)?) => {
                if N == $width {
                    let value: $value;
                    // SAFETY: precisely N source bytes; output is private stack
                    // storage and the branch proves its complete initialized size.
                    unsafe {
                        asm!($load, source=in(reg) source, value=out(reg) value,
                            options(nostack, readonly, preserves_flags));
                        output.as_mut_ptr().cast::<$stored>().write_unaligned(value $(as $cast)?);
                        return output.assume_init();
                    }
                }
            };
        }
        scalar!(1, u32, u8, "ldrb {value:w}, [{source}]", u8);
        scalar!(2, u32, u16, "ldrh {value:w}, [{source}]", u16);
        scalar!(4, u32, u32, "ldr {value:w}, [{source}]");
        scalar!(8, u64, u64, "ldr {value:x}, [{source}]");
        #[cfg(target_feature = "neon")]
        if N == 16 {
            #[cfg(target_endian = "little")]
            {
                let low: u64;
                let high: u64;
                // Keep the original exact-width LDR Q and its atomicity. Return
                // register values so scalar consumers can eliminate the private
                // array; no pointer to that temporary escapes into opaque asm.
                unsafe {
                    asm!("ldr q0, [{source}]", "fmov {low:x}, d0", "umov {high:x}, v0.d[1]",
                        source=in(reg) source, low=lateout(reg) low, high=lateout(reg) high,
                        out("v0") _, options(nostack, readonly, preserves_flags));
                    output.as_mut_ptr().cast::<u64>().write_unaligned(low);
                    output
                        .as_mut_ptr()
                        .cast::<u64>()
                        .add(1)
                        .write_unaligned(high);
                    return output.assume_init();
                }
            }
            #[cfg(not(target_endian = "little"))]
            // SAFETY: one exact-width source load and a full stack output; the
            // temporary vector exists only inside asm, as in the bulk copier.
            unsafe {
                asm!("ldr q0, [{source}]", "str q0, [{destination}]",
                    source=in(reg) source, destination=in(reg) output.as_mut_ptr(),
                    out("v0") _, options(nostack, preserves_flags));
                return output.assume_init();
            }
        }
    }
    // SAFETY: copy initializes the entire N-byte output; other architectures
    // retain copy's original concurrency/platform contract.
    unsafe {
        copy(source, output.as_mut_ptr().cast(), N);
        output.assume_init()
    }
}

/// Exact-width ordinary store; initialized private host input, no guest slice.
/// # Safety
/// The complete destination is live/writable under the original region/epoch
/// ownership. No overlapping Rust byte borrow or hardware relocation may run.
#[inline(always)]
pub unsafe fn write_array<const N: usize>(destination: *mut u8, bytes: [u8; N]) {
    #[cfg(target_arch = "aarch64")]
    {
        use core::arch::asm;
        macro_rules! scalar {
            ($width:literal, $input:ty, $store:literal $(, $cast:ty)?) => {
                if N == $width {
                    // SAFETY: exactly N initialized host bytes, then exactly
                    // N guest bytes. No release/acquire or fence is introduced.
                    unsafe {
                        let value = bytes.as_ptr().cast::<$input>().read_unaligned() $(as $cast)?;
                        asm!($store, destination=in(reg) destination, value=in(reg) value,
                            options(nostack, preserves_flags));
                    }
                    return;
                }
            };
        }
        scalar!(1, u8, "strb {value:w}, [{destination}]", u32);
        scalar!(2, u16, "strh {value:w}, [{destination}]", u32);
        scalar!(4, u32, "str {value:w}, [{destination}]");
        scalar!(8, u64, "str {value:x}, [{destination}]");
        #[cfg(target_feature = "neon")]
        if N == 16 {
            unsafe {
                asm!("ldr q0, [{source}]", "str q0, [{destination}]",
                source=in(reg) bytes.as_ptr(), destination=in(reg) destination,
                out("v0") _, options(nostack, preserves_flags));
            }
            return;
        }
    }
    // SAFETY: exact live input/output. Other architectures keep raw::copy's
    // original platform and concurrency contract, under the same guard.
    unsafe { copy(bytes.as_ptr(), destination, N) };
}

macro_rules! publication_word {
    ($load:ident, $store:ident, $ty:ty, $atomic:ident, $arm_load:literal, $arm_store:literal, $x86_load:literal, $x86_store:literal) => {
        /// An aligned guest protocol word with its original acquire publication order.
        /// No Rust/LLVM reference aliases concurrent native guest accesses.
        ///
        /// # Safety
        /// `source` is naturally aligned, live and initialized. The caller retains its
        /// allocation and excludes overlapping Rust references. Unsupported hosts must
        /// exclude all concurrent byte actors, as for `copy`.
        #[inline]
        pub unsafe fn $load(source: *const u8) -> $ty {
            #[cfg(target_arch = "aarch64")]
            {
                let value: $ty;
                unsafe {
                    core::arch::asm!($arm_load, source=in(reg) source,
                    value=out(reg) value, options(nostack, preserves_flags));
                }
                value
            }
            #[cfg(target_arch = "x86_64")]
            {
                let value: $ty;
                unsafe {
                    core::arch::asm!($x86_load, source=in(reg) source,
                    value=out(reg) value, options(nostack, preserves_flags));
                }
                value
            }
            #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
            unsafe {
                (&*source.cast::<core::sync::atomic::$atomic>()).load(core::sync::atomic::Ordering::Acquire)
            }
        }

        /// Release publication paired with a guest protocol's acquire load.
        ///
        /// # Safety
        /// The aligned destination is live, initialized and writable, with the same
        /// allocation/reference/exclusion conditions as the corresponding acquire load.
        #[inline]
        pub unsafe fn $store(destination: *mut u8, value: $ty) {
            #[cfg(target_arch = "aarch64")]
            unsafe {
                core::arch::asm!($arm_store, destination=in(reg) destination,
                value=in(reg) value, options(nostack, preserves_flags));
            }
            #[cfg(target_arch = "x86_64")]
            unsafe {
                core::arch::asm!($x86_store, destination=in(reg) destination,
                value=in(reg) value, options(nostack, preserves_flags));
            }
            #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
            unsafe {
                (&*destination.cast::<core::sync::atomic::$atomic>())
                    .store(value, core::sync::atomic::Ordering::Release);
            }
        }
    };
}
publication_word!(
    load_acquire_u16,
    store_release_u16,
    u16,
    AtomicU16,
    "ldarh {value:w}, [{source}]",
    "stlrh {value:w}, [{destination}]",
    "mov {value:x}, word ptr [{source}]",
    "mov word ptr [{destination}], {value:x}"
);
publication_word!(
    load_acquire_u32,
    store_release_u32,
    u32,
    AtomicU32,
    "ldar {value:w}, [{source}]",
    "stlr {value:w}, [{destination}]",
    "mov {value:e}, dword ptr [{source}]",
    "mov dword ptr [{destination}], {value:e}"
);
publication_word!(
    load_acquire_u64,
    store_release_u64,
    u64,
    AtomicU64,
    "ldar {value}, [{source}]",
    "stlr {value}, [{destination}]",
    "mov {value}, qword ptr [{source}]",
    "mov qword ptr [{destination}], {value}"
);

/// Overlapping raw guest transfer. Load each complete chunk before its stores;
/// reverse chunks when the destination follows the source. No guest reference.
/// # Safety
/// Both complete extents are retained, writable/readable under the CPU loan.
/// The same reference and concurrency rules apply as for [copy].
#[inline]
pub unsafe fn move_bytes(source: *const u8, destination: *mut u8, len: usize) {
    #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
    {
        if destination.addr() <= source.addr() {
            unsafe {
                copy(source, destination, len);
            }
            return;
        }
        let mut left = len;
        #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
        while left >= 64 {
            left -= 64;
            unsafe {
                core::arch::asm!(
                "ldp q0, q1, [{src}]", "ldp q2, q3, [{src}, #32]",
                "stp q0, q1, [{dst}]", "stp q2, q3, [{dst}, #32]",
                src=in(reg) source.add(left), dst=in(reg) destination.add(left),
                out("v0") _, out("v1") _, out("v2") _, out("v3") _, options(nostack, preserves_flags));
            }
        }
        while left >= 8 {
            left -= 8;
            unsafe {
                write_array(destination.add(left), read_array::<8>(source.add(left)));
            }
        }
        while left != 0 {
            left -= 1;
            unsafe {
                write_array(destination.add(left), read_array::<1>(source.add(left)));
            }
        }
    }
    #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
    unsafe {
        core::ptr::copy(source, destination, len);
    }
}
