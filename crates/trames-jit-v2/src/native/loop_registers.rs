// SPDX-License-Identifier: GPL-3.0-or-later
//! Bounded self-loop register promotion. Borrow only resident registers unused
//! by the entire loop, save them once, and restore on every outgoing edge.
//! No memory, FP, helper, optional instruction, or faulting operation is admitted.
use super::{
    abi::{Context, CTX, MAP},
    asm::{reg, Assembler},
};
use std::mem::offset_of;
pub struct Plan {
    pairs: Vec<(u8, u8)>,
    pub words: Vec<u32>,
}
fn fields(word: u32) -> Option<&'static [u32]> {
    if word & 0x1f800000 == 0x11000000 {
        Some(&[0, 5])
    } else if word & 0x1f800000 == 0x12800000 {
        Some(&[0])
    } else if word & 0x1f200000 == 0x0b000000 || word & 0x1f000000 == 0x0a000000 {
        Some(&[0, 5, 16])
    } else {
        None
    }
}
impl Plan {
    pub fn new(pc: u64, source: &[u32]) -> Option<Self> {
        let (&branch, body) = source.split_last()?;
        let here = pc.wrapping_add(body.len() as u64 * 4);
        // A conditional integer self-loop; all other control flow stays with
        // the ordinary fixed ABI. The transformation never spans a code page.
        if branch & 0xff000010 != 0x54000000
            || here.wrapping_add((super::emit::sign((branch >> 5) & 0x7ffff, 19) * 4) as u64) != pc
            || pc / 4096 != here / 4096
        {
            return None;
        }
        let mut used = [false; 32];
        for &word in body {
            let operands = fields(word)?;
            if !super::emit::plain(&mut Assembler::new(), word, pc) {
                return None;
            }
            for &shift in operands {
                used[((word >> shift) & 31) as usize] = true;
            }
        }
        let cold: Vec<_> = (12..=18u8).filter(|&r| used[r as usize]).collect();
        if cold.is_empty() {
            return None;
        }
        let spare: Vec<_> = (0..=30u8)
            .filter(|&r| !used[r as usize] && MAP[r as usize].is_some())
            .take(cold.len())
            .collect();
        if spare.len() != cold.len() {
            return None;
        }
        let pairs: Vec<_> = cold.into_iter().zip(spare).collect();
        let mut words = source.to_vec();
        for word in &mut words[..body.len()] {
            let original = *word;
            for &shift in fields(original).unwrap() {
                let guest = ((original >> shift) & 31) as u8;
                if let Some(&(_, temporary)) = pairs.iter().find(|&&(cold, _)| cold == guest) {
                    *word = (*word & !(31 << shift)) | ((temporary as u32) << shift);
                }
            }
        }
        Some(Self { pairs, words })
    }
    pub fn enter(&self, a: &mut Assembler) {
        for (index, &(cold, temporary)) in self.pairs.iter().enumerate() {
            let host = reg(MAP[temporary as usize].unwrap());
            a.store(host, reg(CTX), offset_of!(Context, loop_saved) + index * 8);
            a.load(host, reg(CTX), (cold as usize - 12) * 8);
        }
    }
    pub fn leave(&self, a: &mut Assembler) {
        for (index, &(cold, temporary)) in self.pairs.iter().enumerate() {
            let host = reg(MAP[temporary as usize].unwrap());
            a.store(host, reg(CTX), (cold as usize - 12) * 8);
            a.load(host, reg(CTX), offset_of!(Context, loop_saved) + index * 8);
        }
    }
}
