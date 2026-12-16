// SPDX-License-Identifier: GPL-3.0-or-later
//! Profile identities must remain recognizable when opening a previously
//! accelerated image without its optional C providers.
pub mod allocator {
    pub const AUXV_KEY: u64 = 0x5452_0007;
    pub const PROFILE: u64 = 0x0001_0005;
    /// Original source/layout identity, shared with the checked guest adapter.
    pub const COOKIE: u64 = 0x1250_0040_03a0_0012;
}
pub mod compute {
    pub const PROFILE: u64 = 0x0001_000b;
    pub const AUXV_KEY: u64 = 0x5452_000c;
    pub const FUNCTION_COUNT: u64 = 30;
}
pub mod glibc {
    pub const PROFILE: u64 = 0x0001_000a;
    pub const FUNCTION_COUNT: u64 = 2;
}
pub mod integer {
    pub const AUXV_KEY: u64 = 0x5452_0006;
    pub const PROFILE: u64 = 0x0001_0004;
}
pub mod numeric {
    pub const AUXV_KEY: u64 = 0x5452_0005;
    pub const PROFILE: u64 = 0x0001_0003;
}
pub mod streams {
    pub const PROFILE: u64 = 0x0001_000c;
    pub const AUXV_KEY: u64 = 0x5452_000d;
    pub const FUNCTION: u64 = 1;
    pub const ENABLED: bool = cfg!(all(target_arch = "aarch64", unix));
    /// With no cache provider the second call is an acknowledgement of
    /// the completed guest operation. Requesting another fallback would
    /// repeat its effects. The first call still runs the original library.
    pub(crate) fn uncached(args: [u64; 3]) -> crate::native::Return {
        if args[1] == 1 {
            crate::native::Return {
                value: args[2],
                fallback: false,
            }
        } else {
            crate::native::Return {
                value: 0,
                fallback: true,
            }
        }
    }
    pub const NAMES: &[(&[u8], u32)] = &[
        (b"deflateInit2_", 1),
        (b"inflateInit2_", 2),
        (b"deflate", 3),
        (b"inflate", 4),
        (b"deflateReset", 5),
        (b"inflateReset", 6),
        (b"inflateReset2", 7),
        (b"deflateEnd", 8),
        (b"inflateEnd", 9),
        (b"deflateSetDictionary", 10),
        (b"inflateSetDictionary", 11),
        (b"lzma_easy_encoder", 12),
        (b"lzma_stream_decoder", 14),
        (b"lzma_auto_decoder", 15),
        (b"lzma_alone_decoder", 16),
        (b"lzma_code", 17),
        (b"lzma_end", 18),
        (b"ZSTD_createCCtx", 19),
        (b"ZSTD_createCStream", 19),
        (b"ZSTD_createDCtx", 20),
        (b"ZSTD_createDStream", 20),
        (b"ZSTD_compressStream2", 21),
        (b"ZSTD_decompressStream", 22),
        (b"ZSTD_initCStream", 23),
        (b"ZSTD_initDStream", 24),
        (b"ZSTD_CCtx_reset", 25),
        (b"ZSTD_DCtx_reset", 26),
        (b"ZSTD_freeCCtx", 27),
        (b"ZSTD_freeCStream", 27),
        (b"ZSTD_freeDCtx", 28),
        (b"ZSTD_freeDStream", 28),
        (b"ZSTD_CCtx_setParameter", 29),
        (b"ZSTD_DCtx_setParameter", 30),
        (b"ZSTD_flushStream", 31),
        (b"ZSTD_endStream", 32),
        (b"ZSTD_compressStream", 33),
    ];
}
