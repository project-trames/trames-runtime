// SPDX-License-Identifier: GPL-3.0-or-later
//! Cold vCPU feature discovery. Never infer guest features from host auxv.
use crate::Features;

#[derive(Clone, Copy, Debug, Default)]
pub struct Registers {
    pub pfr0: u64,
    pub isar0: u64,
    pub isar1: u64,
    pub isar2: u64,
    pub mmfr1: u64,
    pub mmfr2: u64,
}
// These instructions use only the existing GPR/FPSIMD/NZCV/FPCR/FPSR state.
// Stateful SVE/SME/PAuth/MTE/BTI/DIT/SSBS require their complete Linux ABI first.
// Register fields and ELF bit assignments follow Linux arm64 UAPI/cpufeature.
type Selector = fn(Registers) -> u64;
type Rule = (&'static str, usize, u8, Selector, u8, u8);
const RULES: &[Rule] = &[
    ("aes", 0, 3, |r| r.isar0, 4, 1),
    ("pmull", 0, 4, |r| r.isar0, 4, 2),
    ("sha1", 0, 5, |r| r.isar0, 8, 1),
    ("sha2", 0, 6, |r| r.isar0, 12, 1),
    ("crc32", 0, 7, |r| r.isar0, 16, 1),
    ("atomics", 0, 8, |r| r.isar0, 20, 2),
    ("fphp", 0, 9, |r| r.pfr0, 16, 1),
    ("asimdhp", 0, 10, |r| r.pfr0, 20, 1),
    ("asimdrdm", 0, 12, |r| r.isar0, 28, 1),
    ("jscvt", 0, 13, |r| r.isar1, 12, 1),
    ("fcma", 0, 14, |r| r.isar1, 16, 1),
    ("lrcpc", 0, 15, |r| r.isar1, 20, 1),
    ("dcpop", 0, 16, |r| r.isar1, 0, 1),
    ("sha3", 0, 17, |r| r.isar0, 32, 1),
    ("sm3", 0, 18, |r| r.isar0, 36, 1),
    ("sm4", 0, 19, |r| r.isar0, 40, 1),
    ("asimddp", 0, 20, |r| r.isar0, 44, 1),
    ("sha512", 0, 21, |r| r.isar0, 12, 2),
    ("asimdfhm", 0, 23, |r| r.isar0, 48, 1),
    ("uscat", 0, 25, |r| r.mmfr2, 32, 1),
    ("ilrcpc", 0, 26, |r| r.isar1, 20, 2),
    ("flagm", 0, 27, |r| r.isar0, 52, 1),
    ("sb", 0, 29, |r| r.isar1, 36, 1),
    ("dcpodp", 1, 0, |r| r.isar1, 0, 2),
    ("flagm2", 1, 7, |r| r.isar0, 52, 2),
    ("frint", 1, 8, |r| r.isar1, 32, 1),
    ("i8mm", 1, 13, |r| r.isar1, 52, 1),
    ("bf16", 1, 14, |r| r.isar1, 44, 1),
    ("dgh", 1, 15, |r| r.isar1, 48, 1),
    ("rng", 1, 16, |r| r.isar0, 60, 1),
    ("afp", 1, 20, |r| r.mmfr1, 44, 1),
    ("rpres", 1, 21, |r| r.isar2, 4, 1),
    ("ebf16", 1, 32, |r| r.isar1, 44, 2),
    ("cssc", 1, 34, |r| r.isar2, 52, 1),
    ("rprfm", 1, 35, |r| r.isar2, 48, 1),
    ("lse128", 1, 47, |r| r.isar0, 20, 3),
    ("lut", 1, 49, |r| r.isar2, 56, 1),
];
/// Decode locally before intersecting CPUs. ID fields are version numbers,
/// so a bitwise intersection of the raw registers would lose common features.
pub fn decode(r: Registers) -> Features {
    let mut masks = [0; 2];
    if (r.pfr0 >> 16) & 15 != 15 {
        masks[0] |= 1;
    }
    if (r.pfr0 >> 20) & 15 != 15 {
        masks[0] |= 2;
    }
    for &(_, word, bit, register, shift, minimum) in RULES {
        let field = (register(r) >> shift) & 15;
        if field >= minimum as u64 && field != 15 {
            masks[word] |= 1 << bit;
        }
    }
    Features {
        hwcap: masks[0],
        hwcap2: masks[1],
    }
}

/// Additional features for a verified 64-byte streaming context. The
/// ordinary decoder intentionally never advertises this stateful profile.
pub fn streaming(smfr: u64) -> u64 {
    if smfr == 0 {
        return 0;
    }
    let mut caps = 1 << 23;
    for (bit, shift, mask) in [
        (24, 52, 15),
        (25, 48, 1),
        (26, 36, 15),
        (27, 35, 1),
        (28, 34, 1),
        (29, 32, 1),
    ] {
        if smfr >> shift & mask == mask {
            caps |= 1 << bit;
        }
    }
    if (smfr >> 56) & 15 >= 1 {
        caps |= 1 << 37;
    }
    caps
}
const STREAMING: &[(u8, &str)] = &[
    (23, "sme"),
    (24, "smei16i64"),
    (25, "smef64f64"),
    (26, "smei8i32"),
    (27, "smef16f32"),
    (28, "smeb16f32"),
    (29, "smef32f32"),
    (37, "sme2"),
];

/// /proc/cpuinfo must describe the same mask as AT_HWCAP and AT_HWCAP2.
pub fn names(f: Features) -> impl Iterator<Item = &'static str> {
    let masks = [f.hwcap, f.hwcap2];
    [(0, "fp"), (1, "asimd")]
        .into_iter()
        .filter_map(move |(bit, name)| (masks[0] & (1 << bit) != 0).then_some(name))
        .chain(RULES.iter().filter_map(move |&(name, word, bit, _, _, _)| {
            (masks[word] & (1 << bit) != 0).then_some(name)
        }))
        .chain(
            STREAMING
                .iter()
                .filter_map(move |&(bit, name)| (masks[1] & (1 << bit) != 0).then_some(name)),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::{string::String, vec::Vec};

    fn profile(r: Registers) -> (Features, String) {
        let f = decode(r);
        (f, names(f).collect::<Vec<_>>().join(" "))
    }

    #[test]
    fn streaming_requires_explicit_context_support() {
        assert_eq!(streaming(0), 0);
        let hwcap2 = streaming((1 << 56) | (15 << 36) | (1 << 32));
        assert_eq!(
            names(Features { hwcap: 0, hwcap2 }).collect::<Vec<_>>(),
            ["sme", "smei8i32", "smef32f32", "sme2"]
        );
        assert_eq!(hwcap2 & (1 << 30), 0);
    }
    #[test]
    fn asymmetric_vcpus_expose_only_common_instruction_levels() {
        let a = decode(Registers {
            pfr0: 0x11 << 16,
            isar0: (2 << 4) | (3 << 20) | (1 << 44),
            isar1: (1 << 52) | (2 << 44),
            ..Registers::default()
        });
        let b = decode(Registers {
            pfr0: 0x11 << 16,
            isar0: (1 << 4) | (2 << 20),
            isar1: 1 << 44,
            ..Registers::default()
        });
        let common = Features {
            hwcap: a.hwcap & b.hwcap,
            hwcap2: a.hwcap2 & b.hwcap2,
        };
        assert_eq!(common, b);
        assert_eq!(
            names(common).collect::<Vec<_>>().join(" "),
            "fp asimd aes atomics fphp asimdhp bf16"
        );
        assert_eq!(common.hwcap2, 1 << 14);
    }

    #[test]
    fn id_fields_never_turn_reserved_or_stateful_extensions_into_guest_promises() {
        let (minimum, names) = profile(Registers::default());
        assert_eq!(
            minimum,
            Features {
                hwcap: 3,
                hwcap2: 0
            }
        );
        assert_eq!(names, "fp asimd");
        let (reserved, names) = profile(Registers {
            pfr0: u64::MAX,
            isar0: u64::MAX,
            isar1: u64::MAX,
            isar2: u64::MAX,
            mmfr1: u64::MAX,
            mmfr2: u64::MAX,
        });
        assert_eq!(reserved, Features::default());
        assert!(names.is_empty());
        let (all, _) = profile(Registers {
            pfr0: 0x1111111111111111,
            isar0: 0x3333333333333333,
            isar1: 0x3333333333333333,
            isar2: 0x3333333333333333,
            mmfr1: 0x3333333333333333,
            mmfr2: 0x3333333333333333,
        });
        assert_eq!(
            all.hwcap
                & ((1 << 2)
                    | (1 << 11)
                    | (1 << 22)
                    | (1 << 24)
                    | (1 << 28)
                    | (1 << 30)
                    | (1 << 31)),
            0
        );
        assert_eq!(
            all.hwcap2 & ((1 << 1) | (1 << 17) | (1 << 18) | (1 << 23)),
            0
        );
    }
    #[test]
    fn real_nested_kvm_ids_expose_native_instruction_families() {
        let (f, names) = profile(Registers {
            pfr0: 0x1101000031110111,
            isar0: 0x0221100110212120,
            isar1: 0x0010221100211002,
            isar2: 0x0100000000000010,
            mmfr1: 0x0000100011312020,
            mmfr2: 0x1001001100000011,
        });
        for name in [
            "aes", "pmull", "sha1", "sha512", "crc32", "atomics", "fphp", "asimdhp", "i8mm",
            "bf16", "lut",
        ] {
            assert!(names.split_whitespace().any(|n| n == name), "{name}");
        }
        assert_ne!(f.hwcap2 & (1 << 32), 0);
        assert_eq!(f.hwcap & (1 << 22), 0);
    }
}
