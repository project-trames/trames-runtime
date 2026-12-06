// SPDX-License-Identifier: GPL-3.0-or-later
//! Process capabilities, shared by cold translation and the guest CPU profile.
use std::sync::OnceLock;
use trames_execution::Features;

pub(super) fn host() -> Features {
    static HOST: OnceLock<Features> = OnceLock::new();
    *HOST.get_or_init(|| Features {
        // The OS ABI accounts for heterogeneous cores and enabled user state.
        hwcap: unsafe { libc::getauxval(libc::AT_HWCAP) } as u64,
        hwcap2: unsafe { libc::getauxval(libc::AT_HWCAP2) } as u64,
    })
}

pub(crate) struct Profile {
    pub allowed: Features,
    pub names: String,
}
const NAMES: &[(usize, u8, &str)] = &[
    (0, 0, "fp"),
    (0, 1, "asimd"),
    (0, 3, "aes"),
    (0, 4, "pmull"),
    (0, 5, "sha1"),
    (0, 6, "sha2"),
    (0, 7, "crc32"),
    (0, 8, "atomics"),
    (0, 9, "fphp"),
    (0, 10, "asimdhp"),
    (0, 12, "asimdrdm"),
    (0, 13, "jscvt"),
    (0, 14, "fcma"),
    (0, 15, "lrcpc"),
    (0, 17, "sha3"),
    (0, 18, "sm3"),
    (0, 19, "sm4"),
    (0, 20, "asimddp"),
    (0, 21, "sha512"),
    (0, 23, "asimdfhm"),
    (0, 26, "ilrcpc"),
    (0, 27, "flagm"),
    (0, 29, "sb"),
    (0, 33, "cmpbr"),
    (1, 7, "flagm2"),
    (1, 8, "frint"),
    (1, 13, "i8mm"),
    (1, 14, "bf16"),
    (1, 15, "dgh"),
    (1, 16, "rng"),
    (1, 34, "cssc"),
    (1, 43, "mops"),
    (1, 44, "hbc"),
    (1, 47, "lse128"),
    (1, 49, "lut"),
];

pub(crate) fn profile() -> &'static Profile {
    static PROFILE: OnceLock<Profile> = OnceLock::new();
    PROFILE.get_or_init(|| from_host(host()))
}
fn from_host(raw: Features) -> Profile {
    // Keep the existing virtual CPU ceiling, but never steer libc toward an
    // extension implemented only in software on this native host.
    let allowed = Features {
        hwcap: raw.hwcap & trames_interpreter::HWCAP & !(1 << 33),
        // Multi-instruction MOPS and newer memory/control extensions have
        // checked semantics but no complete native lowering yet.
        hwcap2: raw.hwcap2 & trames_interpreter::HWCAP2 & !((1 << 43) | (1 << 44) | (1 << 47)),
    };
    let words = [allowed.hwcap, allowed.hwcap2];
    let names = NAMES
        .iter()
        .filter(|&&(word, bit, _)| words[word] & (1 << bit) != 0)
        .map(|&(_, _, name)| name)
        .collect::<Vec<_>>()
        .join(" ");
    Profile { allowed, names }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn native_profile_uses_only_host_features_and_keeps_auxv_names_consistent() {
        for raw in [
            host(),
            Features::default(),
            Features {
                hwcap: u64::MAX,
                hwcap2: u64::MAX,
            },
        ] {
            let p = from_host(raw);
            assert_eq!(p.allowed.hwcap & !raw.hwcap, 0);
            assert_eq!(p.allowed.hwcap2 & !raw.hwcap2, 0);
            assert_eq!(p.allowed.hwcap & !trames_interpreter::HWCAP, 0);
            assert_eq!(p.allowed.hwcap2 & !trames_interpreter::HWCAP2, 0);
            assert_eq!(p.allowed.hwcap & (1 << 33), 0);
            assert_eq!(p.allowed.hwcap2 & ((1 << 43) | (1 << 44) | (1 << 47)), 0);
            for &(index, bit, name) in NAMES {
                assert_eq!(
                    p.names.split_whitespace().any(|n| n == name),
                    [p.allowed.hwcap, p.allowed.hwcap2][index] & (1 << bit) != 0
                );
            }
        }
        let without_mops = from_host(Features {
            hwcap: 3,
            hwcap2: 0,
        });
        assert_eq!(without_mops.allowed.hwcap2 & (1 << 43), 0);
        assert!(!without_mops.names.split_whitespace().any(|n| n == "mops"));
        use trames_engine::Cpu;
        assert_eq!(crate::Cpu::features(), profile().allowed);
        assert_eq!(crate::Cpu::feature_names(), profile().names);
    }
}
