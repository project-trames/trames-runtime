// SPDX-License-Identifier: GPL-3.0-or-later
//! Encoding is centralized here. Displacements are signed byte offsets;
//! registers and context offsets are checked before executable publication.
#[derive(Clone, Copy)]
pub struct Reg(u32);
impl Reg {
    pub fn new(number: u8) -> Self {
        assert!(number < 32);
        Self(number as u32)
    }
}
/// One cold suffix per trace. Only local branches crossing the
/// boundary need another displacement when the suffix is moved.
#[derive(Default)]
pub struct ColdSection {
    pub start: Option<usize>,
    crossings: Vec<(usize, usize, u32)>,
}
impl ColdSection {
    /// The gap and the branch locations are in instruction words.
    pub fn relocate(&self, words: &mut [u32], gap: usize) {
        if gap == 0 {
            return;
        }
        let Some(start) = self.start else { return };
        for &(at, target, bits) in &self.crossings {
            let shift = if bits == 26 { 0 } else { 5 };
            let mask = ((1 << bits) - 1) << shift;
            let pos = |word| if word >= start { word + gap } else { word };
            let delta = (pos(target) as i64 - pos(at) as i64) * 4;
            words[at] = (words[at] & !mask) | (signed(delta, bits) << shift);
        }
    }
}
pub struct Assembler {
    pub cold: ColdSection,
    pub counted: bool,
    last_join: usize,
    pub words: Vec<u32>,
}
impl Assembler {
    pub fn new() -> Self {
        Self {
            words: Vec::new(),
            counted: true,
            last_join: 0,
            cold: ColdSection::default(),
        }
    }
    pub fn join(&mut self) {
        self.last_join = self.position();
    }
    /// The preceding host instruction must be STR x16/x17,[CTX,#cold].
    /// Do not infer a value across a label, including a loop backedge.
    pub fn cold_store(&self, guest: usize) -> Option<u8> {
        if self.last_join >= self.position() {
            return None;
        }
        let last = *self.words.last()?;
        let register = (last & 31) as u8;
        let store = 0xf9000000 | (((guest - 12) as u32) << 10) | ((super::abi::CTX as u32) << 5);
        (matches!(register, 16 | 17) && last & !31 == store).then_some(register)
    }
    pub fn emit(&mut self, word: u32) {
        self.words.push(word);
    }
    pub fn position(&self) -> usize {
        self.words.len()
    }
    pub fn landing(&mut self) {
        self.emit(0xd50324df); // BTI jc: both BR dispatch and future BLR links.
    }
    pub fn constant(&mut self, rd: Reg, value: u64) {
        self.emit(0xd2800000 | ((value as u32 & 0xffff) << 5) | rd.0);
        for half in 1..4 {
            let imm = ((value >> (16 * half)) & 0xffff) as u32;
            if imm != 0 {
                self.emit(0xf2800000 | (half << 21) | (imm << 5) | rd.0);
            }
        }
    }
    pub fn load(&mut self, rt: Reg, rn: Reg, offset: usize) {
        assert!(offset.is_multiple_of(8) && offset / 8 < 4096);
        self.emit(0xf9400000 | ((offset as u32 / 8) << 10) | (rn.0 << 5) | rt.0);
    }
    pub fn store(&mut self, rt: Reg, rn: Reg, offset: usize) {
        assert!(offset.is_multiple_of(8) && offset / 8 < 4096);
        self.emit(0xf9000000 | ((offset as u32 / 8) << 10) | (rn.0 << 5) | rt.0);
    }
    pub fn extract(&mut self, rd: Reg, rn: Reg, start: u32, width: u32) {
        assert!(width != 0 && start + width <= 64);
        self.emit(0xd3400000 | (start << 16) | ((start + width - 1) << 10) | (rn.0 << 5) | rd.0);
    }
    pub fn add(&mut self, rd: Reg, rn: Reg, rm: Reg) {
        self.emit(0x8b000000 | (rm.0 << 16) | (rn.0 << 5) | rd.0);
    }
    pub fn add_immediate(&mut self, rd: Reg, rn: Reg, value: u32) {
        assert!(value < 4096);
        self.emit(0x91000000 | (value << 10) | (rn.0 << 5) | rd.0);
    }
    pub fn mov(&mut self, rd: Reg, rn: Reg) {
        self.emit(0xaa0003e0 | (rn.0 << 16) | rd.0);
    }
    pub fn sub(&mut self, rd: Reg, rn: Reg, rm: Reg) {
        self.emit(0xcb000000 | (rm.0 << 16) | (rn.0 << 5) | rd.0);
    }
    pub fn xor(&mut self, rd: Reg, rn: Reg, rm: Reg) {
        self.emit(0xca000000 | (rm.0 << 16) | (rn.0 << 5) | rd.0);
    }
    pub fn br(&mut self, rn: Reg) {
        self.emit(0xd61f0000 | (rn.0 << 5));
    }
    pub fn blr(&mut self, rn: Reg) {
        self.emit(0xd63f0000 | (rn.0 << 5));
    }
    pub fn literal(&mut self, rt: Reg, delta: i64) {
        self.emit(0x58000000 | (signed(delta, 19) << 5) | rt.0);
    }
    pub fn patch_branch(&mut self, at: usize, target: usize, template: u32, bits: u32, shift: u32) {
        if self
            .cold
            .start
            .is_some_and(|start| (at < start) != (target < start))
        {
            debug_assert_eq!(shift, if bits == 26 { 0 } else { 5 });
            self.cold.crossings.push((at, target, bits));
        }
        let delta = (target as i64 - at as i64) * 4;
        self.words[at] = template | (signed(delta, bits) << shift);
    }
}
pub fn reg(number: u8) -> Reg {
    Reg::new(number)
}
fn signed(delta: i64, bits: u32) -> u32 {
    assert!(delta % 4 == 0);
    let words = delta / 4;
    assert!(words >= -(1 << (bits - 1)) && words < (1 << (bits - 1)));
    (words as u32) & ((1 << bits) - 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn literal_accepts_full_chunk_geometry_and_signed_lower_bound() {
        let mut a = Assembler::new();
        a.literal(reg(16), 1024 * 1024 - 8);
        a.literal(reg(16), -1024 * 1024);
        assert_eq!(a.words, [0x587fffd0, 0x58800010]);
    }
    #[test]
    #[should_panic]
    fn literal_rejects_positive_boundary() {
        Assembler::new().literal(reg(16), 1024 * 1024);
    }
}
