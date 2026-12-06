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
    LoadPair,
    StorePair,
    CasPair,
}
#[derive(Clone, Copy)]
pub struct AtomicOp {
    word: u32,
    kind: Kind,
    offset: i64,
}
impl AtomicOp {
    pub(crate) fn load_exclusive(self) -> bool {
        matches!(self.kind, Kind::LoadExclusive | Kind::LoadPair)
    }
    pub(crate) fn store_exclusive(self) -> bool {
        matches!(self.kind, Kind::StoreExclusive | Kind::StorePair)
    }
    pub fn decode(word: u32) -> Option<Self> {
        let mut offset = 0;
        let kind = match word & 0x3ffffc00 {
            0x38bfc000 if super::super::features::host().hwcap & (1 << 15) != 0 => Kind::Load,
            _ if word & 0x3f200c00 == 0x19000000
                && super::super::features::host().hwcap & (1 << 26) != 0 =>
            {
                let size = word >> 30;
                let opc = (word >> 22) & 3;
                if opc == 2 && size == 3 || opc == 3 && size >= 2 {
                    return None;
                }
                offset = sign((word >> 12) & 511, 9);
                if opc == 0 {
                    Kind::Store
                } else {
                    Kind::Load
                }
            }
            _ if word & 0xbfa07c00 == 0x08207c00
                && super::super::features::host().hwcap & (1 << 8) != 0 =>
            {
                if word & 1 != 0 || (word >> 16) & 1 != 0 {
                    return None;
                }
                Kind::CasPair
            }
            _ if word >> 31 != 0
                && word & (1 << 23) == 0
                && matches!(word & 0x3f600000, 0x08600000 | 0x08200000) =>
            {
                let load = word & (1 << 22) != 0;
                let rt = word & 31;
                let rn = (word >> 5) & 31;
                let rt2 = (word >> 10) & 31;
                let rs = (word >> 16) & 31;
                if load && (rt == rt2 || rs != 31)
                    || !load && rs != 31 && (rs == rn || rs == rt || rs == rt2)
                {
                    return None;
                }
                if load {
                    Kind::LoadPair
                } else {
                    Kind::StorePair
                }
            }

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
        Some(Self { word, kind, offset })
    }
    pub fn write(self) -> bool {
        !matches!(self.kind, Kind::Load | Kind::LoadExclusive | Kind::LoadPair)
    }
    pub(super) fn emit(self, a: &mut Assembler, pc: u64, retired: u64) -> MemorySite {
        let mut rn = read(a, ((self.word >> 5) & 31) as u8, true, 30);
        if self.offset != 0 {
            a.constant(reg(16), self.offset as u64);
            a.add(reg(30), reg(rn), reg(16));
            rn = 30;
        }
        a.extract(
            reg(16),
            reg(rn),
            super::super::fastmem::ARENA_BITS,
            56 - super::super::fastmem::ARENA_BITS,
        );
        // Misalignment must reach the guest fault path even on hosts that allow
        // unaligned acquire/release. These ORR/UBFX operations preserve NZCV.
        let pair = matches!(self.kind, Kind::LoadPair | Kind::StorePair | Kind::CasPair);
        let size = if pair {
            3 + ((self.word >> 30) & 1)
        } else {
            self.word >> 30
        };
        if size != 0 {
            a.extract(reg(17), reg(rn), 0, size);
            a.emit(0xaa110210); // ORR x16,x16,x17
        }
        let bounds = a.position();
        a.emit(0);
        a.extract(reg(16), reg(rn), 0, super::super::fastmem::ARENA_BITS);
        a.add(reg(30), reg(27), reg(16));
        if pair {
            return self.emit_pair(a, pc, retired, bounds);
        }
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
        let template = if self.word & 0x3f200c00 == 0x19000000 {
            self.word & !0x001ff000
        } else {
            self.word
        };
        let mut word = (template & !0x3ff) | (30 << 5) | host_rt as u32;
        if matches!(self.kind, Kind::Cas | Kind::Rmw | Kind::StoreExclusive) {
            word = (word & !0x1f0000) | ((host_rs as u32) << 16);
        }
        let instruction = a.position();
        a.emit(word);
        let result = match self.kind {
            Kind::Load | Kind::LoadExclusive | Kind::Rmw => Some((rt, host_rt)),
            Kind::Cas | Kind::StoreExclusive => Some((rs, host_rs)),
            Kind::Store => None,
            _ => unreachable!(),
        };
        if let Some((guest, host)) = result {
            if (12..=18).contains(&guest) {
                a.store(reg(host), reg(CTX), (guest as usize - 12) * 8);
            }
        }
        MemorySite {
            instruction,
            instruction_count: 1,
            restore_atomic_frame: false,
            cross: None,
            bounds: Some((bounds, 16)),
            split: None,
            pc,
            retired,
        }
    }
    fn emit_pair(self, a: &mut Assembler, pc: u64, retired: u64, bounds: usize) -> MemorySite {
        let rt = (self.word & 31) as u8;
        let rt2 = ((self.word >> 10) & 31) as u8;
        let rs = ((self.word >> 16) & 31) as u8;
        let output = |guest: u8, scratch| {
            if guest == 31 {
                31
            } else {
                MAP[guest as usize].unwrap_or(scratch)
            }
        };
        let direct = match self.kind {
            Kind::LoadPair => {
                let first = output(rt, 16);
                let second = output(rt2, 17);
                Some((
                    (self.word & !0x7fff) | (30 << 5) | first as u32 | ((second as u32) << 10),
                    vec![(rt, first), (rt2, second)],
                ))
            }
            Kind::StorePair => {
                let first = output(rt, 16);
                let second = output(rt2, 17);
                let status = if (12..=18).contains(&rs) {
                    [16, 17].into_iter().find(|&r| r != first && r != second)
                } else {
                    Some(output(rs, 16))
                };
                status.map(|status| {
                    let source1 = read(a, rt, false, first);
                    let source2 = read(a, rt2, false, second);
                    (
                        (self.word & !0x1f7fff)
                            | (30 << 5)
                            | source1 as u32
                            | ((source2 as u32) << 10)
                            | ((status as u32) << 16),
                        vec![(rs, status)],
                    )
                })
            }
            Kind::CasPair => {
                let pair = |guest: u8| {
                    let first = MAP[guest as usize]?;
                    let second = MAP[guest as usize + 1]?;
                    (first & 1 == 0 && second == first + 1).then_some(first)
                };
                let expected = pair(rs);
                let replacement = pair(rt);
                if expected.is_some() || replacement.is_some() || rs == rt {
                    let expected_host = expected.unwrap_or(16);
                    let replacement_host = if rs == rt {
                        expected_host
                    } else {
                        replacement.unwrap_or(16)
                    };
                    for (guest, host) in [(rs, expected_host), (rt, replacement_host)] {
                        if host == 16 {
                            let first = read(a, guest, false, 16);
                            a.mov(reg(16), reg(first));
                            let second = read(a, guest + 1, false, 17);
                            a.mov(reg(17), reg(second));
                        }
                    }
                    Some((
                        (self.word & !0x1f03ff)
                            | (30 << 5)
                            | replacement_host as u32
                            | ((expected_host as u32) << 16),
                        vec![(rs, expected_host), (rs + 1, expected_host + 1)],
                    ))
                } else {
                    None
                }
            }
            _ => unreachable!(),
        };
        if let Some((word, outputs)) = direct {
            let instruction = a.position();
            a.emit(word);
            for (guest, host) in outputs {
                destination(a, guest, host);
            }
            return MemorySite {
                instruction,
                instruction_count: 1,
                restore_atomic_frame: false,
                cross: None,
                bounds: Some((bounds, 16)),
                split: None,
                pc,
                retired,
            };
        }
        // Four fixed operands cover every cold GPR and noncontiguous resident
        // mapping. The bounded frame is restored on both success and fault;
        // x18 and all other guest registers are untouched.
        a.emit(0xd10103ff); // SUB sp,sp,#64
        a.emit(0xa90007e0); // STP x0,x1,[sp]
        a.emit(0xa9010fe2); // STP x2,x3,[sp,#16]
        let rt = (self.word & 31) as u8;
        let rt2 = ((self.word >> 10) & 31) as u8;
        let rs = ((self.word >> 16) & 31) as u8;
        let inputs: Vec<u8> = match self.kind {
            Kind::StorePair => vec![rt, rt2],
            Kind::CasPair => vec![rs, rs + 1, rt, rt + 1],
            _ => vec![],
        };
        for (index, guest) in inputs.into_iter().enumerate() {
            let host = read(a, guest, false, 16);
            a.store(reg(host), reg(31), 32 + index * 8);
        }
        if matches!(self.kind, Kind::StorePair | Kind::CasPair) {
            a.emit(0xa94207e0);
        }
        if matches!(self.kind, Kind::CasPair) {
            a.emit(0xa9430fe2);
        }
        let mut word = (self.word & !0x3ff) | (30 << 5);
        match self.kind {
            Kind::LoadPair => word = (word & !0x7c00) | (1 << 10),
            Kind::StorePair => word = (word & !0x1f7c00) | (2 << 16) | (1 << 10),
            Kind::CasPair => word = (word & !0x1f0000) | 2,
            _ => unreachable!(),
        }
        let instruction = a.position();
        a.emit(word);
        let outputs: Vec<(u8, u8)> = match self.kind {
            Kind::LoadPair => vec![(rt, 0), (rt2, 1)],
            Kind::StorePair => vec![(rs, 2)],
            Kind::CasPair => vec![(rs, 0), (rs + 1, 1)],
            _ => unreachable!(),
        };
        for (index, &(_, host)) in outputs.iter().enumerate() {
            a.store(reg(host), reg(31), 32 + index * 8);
        }
        a.emit(0xa94007e0);
        a.emit(0xa9410fe2);
        for (index, &(guest, _)) in outputs.iter().enumerate() {
            a.load(reg(16), reg(31), 32 + index * 8);
            destination(a, guest, 16);
        }
        a.emit(0x910103ff);
        MemorySite {
            instruction,
            instruction_count: 1,
            restore_atomic_frame: true,
            cross: None,
            bounds: Some((bounds, 16)),
            split: None,
            pc,
            retired,
        }
    }
}
