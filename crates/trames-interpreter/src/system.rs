// SPDX-License-Identifier: GPL-3.0-or-later
//! Stateless system encoding boundaries over the existing CPU profile.
/// This entire byte contains system/register/hint instructions. Owning its
/// negative cache does not grant access to host or privileged system state.
pub fn owns_encoding(word: u32) -> bool {
    word >> 24 == 0xd5
}
/// All seven-bit HINT values have their backward-compatible NOP behavior in
/// the existing disabled authentication/BTI/GCS/profiling profile. WFx permits
/// spurious wakeups; execution budgets retain the normal scheduling boundary.
/// Never execute these guest words against host authentication or control state.
pub fn hint(word: u32) -> bool {
    word & 0xfffff01f == 0xd503201f || matches!(word & !31, 0xd5031000 | 0xd5031020)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Cpu, SliceOutcome};
    use trames_memory::{Memory, Permissions, PAGE_SIZE};
    #[test]
    fn every_hint_and_timed_wait_preserves_existing_cpu_state_in_both_engines() {
        let mut m = Memory::default();
        m.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        let mut c = Cpu::new(0x1000, 0x2000);
        let mut state = c.architectural_state();
        state.registers = std::array::from_fn(|r| (r as u64).wrapping_mul(0x123456789abcdef));
        state.vectors = std::array::from_fn(|r| (u128::MAX / 33).wrapping_mul(r as u128 + 1));
        state.tpidr_el0 = 123;
        state.tpidr2_el0 = 456;
        state.fpsr = 0x10;
        let words = (0..128)
            .map(|i| 0xd503201f | (i << 5))
            .chain((0..64).map(|i| 0xd5031000 | i));
        for word in words {
            assert!(owns_encoding(word) && hint(word));
            m.protect(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
            m.write_array(0x1000, word.to_le_bytes()).unwrap();
            m.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
            for flags in 0..16 {
                state.nzcv = flags << 28;
                let mut expected = state.clone();
                expected.pc += 4;
                for cached in [false, true] {
                    c.restore_architectural_state(&state);
                    if cached {
                        assert!(matches!(
                            c.run_slice(&mut m, 1),
                            SliceOutcome::Yield { instructions: 1 }
                        ));
                    } else {
                        c.step(&mut m).unwrap();
                    }
                    assert_eq!(c.architectural_state(), expected, "{word:x}/{cached}");
                    assert_eq!(m.fetch_u32(0x1000).unwrap(), word);
                }
            }
        }
    }
}
