// SPDX-License-Identifier: GPL-3.0-or-later
//! Baseline scalar LL/SC, acquire/release and host-supported LSE. Address
//! translation uses only ALU instructions; resident LL/SC operands never spill.
use super::*;
#[derive(Clone, Copy)]
enum Kind {
    Load,
    Store,
    LoadExclusive,
    StoreExclusive,
    Cas,
    Rmw,
}
#[derive(Clone, Copy)]
pub struct AtomicOp {
    word: u32,
    kind: Kind,
}
impl AtomicOp {
    pub(super) fn load_exclusive(self) -> bool {
        matches!(self.kind, Kind::LoadExclusive)
    }
    pub(super) fn store_exclusive(self) -> bool {
        matches!(self.kind, Kind::StoreExclusive)
    }
    pub fn decode(word: u32) -> Option<Self> {
        let kind = match word & 0x3ffffc00 {
            0x085f7c00 | 0x085ffc00 => Kind::LoadExclusive,
            0x08dffc00 => Kind::Load,
            0x089ffc00 => Kind::Store,
            _ if matches!(word & 0x3fe0fc00, 0x08007c00 | 0x0800fc00) => {
                let status = (word >> 16) & 31;
                if status != 31 && (status == word & 31 || status == (word >> 5) & 31) {
                    return None;
                }
                Kind::StoreExclusive
            }
            _ if word & 0x3fa07c00 == 0x08a07c00
                && std::arch::is_aarch64_feature_detected!("lse") =>
            {
                Kind::Cas
            }
            _ if word & 0x3f200c00 == 0x38200000
                && (word >> 12) & 15 <= 8
                && std::arch::is_aarch64_feature_detected!("lse") =>
            {
                Kind::Rmw
            }
            _ => return None,
        };
        Some(Self { word, kind })
    }
    pub fn address(self, cpu: &trames_interpreter::Cpu) -> u64 {
        let rn = ((self.word >> 5) & 31) as usize;
        (if rn == 31 { cpu.sp() } else { cpu.x(rn) }) & 0x00ff_ffff_ffff_ffff
    }
    pub fn write(self) -> bool {
        !matches!(self.kind, Kind::Load | Kind::LoadExclusive)
    }
    pub(super) fn emit(self, a: &mut Assembler, pc: u64, retired: u64) -> MemorySite {
        let rn = read(a, ((self.word >> 5) & 31) as u8, true, 30);
        a.extract(
            reg(16),
            reg(rn),
            super::super::fastmem::ARENA_BITS,
            56 - super::super::fastmem::ARENA_BITS,
        );
        // Misalignment must reach the guest fault path even on hosts that allow
        // unaligned acquire/release. These ORR/UBFX operations preserve NZCV.
        let size = self.word >> 30;
        if size != 0 {
            a.extract(reg(17), reg(rn), 0, size);
            a.emit(0xaa110210); // ORR x16,x16,x17
        }
        let bounds = a.position();
        a.emit(0);
        a.extract(reg(16), reg(rn), 0, super::super::fastmem::ARENA_BITS);
        a.add(reg(30), reg(27), reg(16));
        let rt = (self.word & 31) as u8;
        let rs = ((self.word >> 16) & 31) as u8;
        let output = |guest: u8, scratch| {
            if guest == 31 {
                31
            } else {
                MAP[guest as usize].unwrap_or(scratch)
            }
        };
        let host_rt = if matches!(self.kind, Kind::Store | Kind::StoreExclusive | Kind::Cas) {
            read(a, rt, false, 17)
        } else {
            output(rt, 17)
        };
        let host_rs = if matches!(self.kind, Kind::Cas | Kind::Rmw) {
            read(a, rs, false, 16)
        } else {
            output(rs, 16)
        };
        let mut word = (self.word & !0x3ff) | (30 << 5) | host_rt as u32;
        if matches!(self.kind, Kind::Cas | Kind::Rmw | Kind::StoreExclusive) {
            word = (word & !0x1f0000) | ((host_rs as u32) << 16);
        }
        let instruction = a.position();
        a.emit(word);
        let result = match self.kind {
            Kind::Load | Kind::LoadExclusive | Kind::Rmw => Some((rt, host_rt)),
            Kind::Cas | Kind::StoreExclusive => Some((rs, host_rs)),
            Kind::Store => None,
        };
        if let Some((guest, host)) = result {
            if (12..=18).contains(&guest) {
                a.store(reg(host), reg(CTX), (guest as usize - 12) * 8);
            }
        }
        MemorySite {
            instruction,
            instruction_count: 1,
            bounds: Some((bounds, 16)),
            split: None,
            pc,
            retired,
        }
    }
}
