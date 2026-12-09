// SPDX-License-Identifier: GPL-3.0-or-later
//! LP64 user context, independent of a backend's VM/control-register checkpoint.
use crate::X86_64Registers;

/// Architectural FXSAVE64 prefix, also retained by XSAVE-capable profiles.
#[repr(C, align(16))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct X86_64FpState(pub [u8; 512]);
impl X86_64FpState {
    /// This initial profile includes DAZ. A hardware backend must verify that
    /// its FXSAVE MXCSR mask supports all these bits before exposing this ABI.
    pub const MXCSR_MASK: u32 = 0xffff;
    pub fn valid(&self) -> bool {
        let mxcsr = u32::from_le_bytes(self.0[24..28].try_into().unwrap());
        mxcsr & !Self::MXCSR_MASK == 0
    }
    /// Reserved/software bytes must never carry host checkpoint contents.
    pub fn sanitize(&mut self) {
        self.0[5] = 0;
        for r in 0..8 {
            self.0[32 + r * 16 + 10..32 + (r + 1) * 16].fill(0);
        }
        self.0[28..32].copy_from_slice(&Self::MXCSR_MASK.to_le_bytes());
        self.0[416..].fill(0);
    }
}
impl Default for X86_64FpState {
    fn default() -> Self {
        let mut state = Self([0; 512]);
        state.0[..2].copy_from_slice(&0x37fu16.to_le_bytes());
        state.0[24..28].copy_from_slice(&0x1f80u32.to_le_bytes());
        state.sanitize();
        state
    }
}

/// Optional AVX process profile: upper 128 bits of YMM0..15. The FXSAVE prefix
/// remains a separate, unchanged 512-byte ABI. No supervisor/AMX/CET state or
/// backend-specific XSAVE padding can enter this movable task state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct X86_64AvxState(pub [u8; 256]);
impl Default for X86_64AvxState {
    fn default() -> Self {
        Self([0; 256])
    }
}
impl X86_64AvxState {
    pub const XSAVE_SIZE: usize = 832;
    pub const XFEATURES: u64 = 7;

    /// Standard, noncompacted user XSAVE wire image. Signal and ptrace callers
    /// supply their own distinct Linux software-reserved bytes at 464..512.
    pub fn to_xsave(&self, fp: &X86_64FpState) -> [u8; Self::XSAVE_SIZE] {
        let mut bytes = [0; Self::XSAVE_SIZE];
        let mut fp = fp.clone();
        fp.sanitize();
        bytes[..512].copy_from_slice(&fp.0);
        bytes[512..520].copy_from_slice(&Self::XFEATURES.to_le_bytes());
        bytes[576..].copy_from_slice(&self.0);
        bytes
    }

    /// Decode a complete standard user image before changing any task state.
    /// Missing/unrequested components become initial state. Standard XRSTOR
    /// loads MXCSR whenever SSE or AVX is requested, even with SSE's BV clear.
    pub fn from_xsave(
        bytes: &[u8; Self::XSAVE_SIZE],
        requested: u64,
    ) -> Option<(X86_64FpState, Self)> {
        let present = u64::from_le_bytes(bytes[512..520].try_into().unwrap());
        if (requested | present) & !Self::XFEATURES != 0 || bytes[520..576].iter().any(|&b| b != 0)
        {
            return None;
        }
        let mut fp = X86_64FpState::default();
        let restored = requested & present;
        if restored & 1 != 0 {
            fp.0[..24].copy_from_slice(&bytes[..24]);
            fp.0[32..160].copy_from_slice(&bytes[32..160]);
        }
        if restored & 2 != 0 {
            fp.0[160..416].copy_from_slice(&bytes[160..416]);
        }
        if requested & 6 != 0 {
            fp.0[24..28].copy_from_slice(&bytes[24..28]);
        }
        if !fp.valid() {
            return None;
        }
        fp.sanitize();
        let mut avx = Self::default();
        if restored & 4 != 0 {
            avx.0.copy_from_slice(&bytes[576..]);
        }
        Some((fp, avx))
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct X86_64UserState {
    pub regs: X86_64Registers,
    /// Linux task-entry identity, separate from RAX's eventual return value.
    /// A non-syscall exception/user interrupt and exec use -1.
    pub orig_rax: u64,
    pub fp: X86_64FpState,
    /// Some denotes an AVX-capable process even when every upper lane is zero.
    /// Legacy backends retain None and never silently discard an AVX context.
    pub avx: Option<X86_64AvxState>,
    /// Signal delivery and sigreturn preserve TLS bases, as Linux does.
    pub fs_base: u64,
    pub gs_base: u64,
    pub fs_selector: u16,
    pub gs_selector: u16,
    pub cs: u16,
    pub ss: u16,
    /// Last architectural exception, supplied by the future execution backend.
    pub trap: u64,
    pub error_code: u64,
    pub fault_address: u64,
}
impl Default for X86_64UserState {
    fn default() -> Self {
        Self {
            regs: X86_64Registers {
                rflags: 0x202,
                ..Default::default()
            },
            orig_rax: u64::MAX,
            fp: Default::default(),
            avx: None,
            fs_base: 0,
            gs_base: 0,
            fs_selector: 0,
            gs_selector: 0,
            cs: 0x33,
            ss: 0x2b,
            trap: 0,
            error_code: 0,
            fault_address: 0,
        }
    }
}

impl X86_64UserState {
    /// Fresh exec context: TLS and all optional user state return to baseline.
    /// The caller supplies the selected ELF entry (interpreter entry when used).
    pub fn for_exec(entry: u64, stack: u64) -> Self {
        Self {
            regs: X86_64Registers {
                rip: entry,
                rsp: stack,
                rflags: 0x202,
                ..Default::default()
            },
            ..Default::default()
        }
    }
}

#[cfg(test)]
mod xsave_tests {
    use super::*;
    #[test]
    fn standard_user_xsave_preserves_all_banks_and_rejects_bad_headers_and_mxcsr() {
        assert_eq!(core::mem::size_of::<X86_64FpState>(), 512);
        let mut fp = X86_64FpState::default();
        fp.0[4] = 0xff;
        fp.0[24..28].copy_from_slice(&0x3fc0u32.to_le_bytes());
        for (i, byte) in fp.0[32..416].iter_mut().enumerate() {
            *byte = i.wrapping_mul(13) as u8;
        }
        fp.sanitize();
        let avx = X86_64AvxState(core::array::from_fn(|i| i.wrapping_mul(7) as u8));
        let bytes = avx.to_xsave(&fp);
        assert_eq!(X86_64AvxState::from_xsave(&bytes, 7), Some((fp, avx)));
        for offset in [513, 527, 540, 575] {
            let mut bad = bytes;
            bad[offset] |= 0x80;
            assert!(X86_64AvxState::from_xsave(&bad, 7).is_none());
        }
        let mut bad = bytes;
        bad[27] |= 0x80;
        assert!(X86_64AvxState::from_xsave(&bad, 7).is_none());
        assert!(X86_64AvxState::from_xsave(&bytes, 8).is_none());
    }
    #[test]
    fn standard_init_and_requested_masks_restore_mxcsr_without_stale_vector_lanes() {
        let mut fp = X86_64FpState::default();
        fp.0[24..28].copy_from_slice(&0x3fc0u32.to_le_bytes());
        fp.0[160..416].fill(0x77);
        let mut bytes = X86_64AvxState([0x88; 256]).to_xsave(&fp);
        bytes[512..520].fill(0);
        let (initial, avx) = X86_64AvxState::from_xsave(&bytes, 7).unwrap();
        let mut expected = X86_64FpState::default();
        expected.0[24..28].copy_from_slice(&0x3fc0u32.to_le_bytes());
        assert_eq!(initial, expected);
        assert_eq!(avx, X86_64AvxState::default());
        // With neither SSE nor AVX requested, invalid input MXCSR is unread.
        bytes[27] |= 0x80;
        assert_eq!(
            X86_64AvxState::from_xsave(&bytes, 1),
            Some((X86_64FpState::default(), X86_64AvxState::default()))
        );
    }
}
