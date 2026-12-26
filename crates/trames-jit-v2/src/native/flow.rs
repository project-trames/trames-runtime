// SPDX-License-Identifier: GPL-3.0-or-later
//! Native control flow. RW slots are the only mutable branch targets; the
//! worker owns its IBTC and pins the complete code generation during entry.
use super::{
    abi::{self, Context, CTX},
    asm::{reg, Assembler},
    emit::{account, exit, finish, read, sign},
};
use std::mem::offset_of;

pub struct Link {
    pub load: usize,
    pub target: u64,
    pub call: bool,
    pub miss: usize,
    // Conditional instruction, template, displacement width. For a
    // stitched side exit the instruction precedes the cold link slot.
    pub condition: Option<(usize, u32, u32)>,
}
struct Cold {
    at: usize,
    template: u32,
    bits: u32,
    pc: Option<u64>,
    reason: u64,
    retired: u64,
    link: bool,
    poll: bool,
}
#[derive(Default)]
pub struct Flow {
    pub links: Vec<Link>,
    cold: Vec<Cold>,
    pub fast: bool,
}
impl Flow {
    pub fn new(fast: bool) -> Self {
        Self {
            fast,
            ..Default::default()
        }
    }
    fn branch(
        &mut self,
        a: &mut Assembler,
        template: u32,
        bits: u32,
        pc: Option<u64>,
        reason: u64,
    ) {
        self.cold.push(Cold {
            at: a.position(),
            template,
            bits,
            pc,
            reason,
            retired: 0,
            link: false,
            poll: false,
        });
        a.emit(0);
    }
    pub fn finish(&mut self, a: &mut Assembler) {
        // Backward side exits append their own yield stub. Drain those too;
        // every placeholder must be resolved before executable publication.
        while !self.cold.is_empty() {
            for cold in std::mem::take(&mut self.cold) {
                a.patch_branch(cold.at, a.position(), cold.template, cold.bits, 5);
                if let Some(pc) = cold.pc {
                    if cold.link {
                        account(a, cold.retired);
                        direct(a, self, pc, cold.poll);
                        if self.fast && !cold.poll && cold.retired == 0 {
                            // A resolved side exit can branch straight to its
                            // target. Never bypass a stop or retirement update.
                            self.links.last_mut().unwrap().condition =
                                Some((cold.at, cold.template, cold.bits));
                        }
                    } else {
                        exit(a, pc, cold.reason, cold.retired);
                    }
                } else {
                    a.store(reg(16), reg(CTX), offset_of!(Context, pc));
                    finish(a, cold.reason, 0);
                }
            }
        }
    }
}
fn safepoint(a: &mut Assembler, flow: &mut Flow, pc: Option<u64>) {
    if flow.fast {
        let stop = offset_of!(super::super::Stop, flag);
        assert!(stop.is_multiple_of(4) && stop / 4 < 4096);
        a.emit(0xb9400000 | ((stop as u32 / 4) << 10) | ((CTX as u32) << 5) | 17);
        flow.branch(a, 0x35000011, 19, pc, abi::YIELD);
        return;
    }
    a.load(reg(17), reg(CTX), offset_of!(Context, stop));
    a.emit(0xb9400231); // LDR w17,[x17]: assignment-owned atomic stop word.
    flow.branch(a, 0x35000011, 19, pc, abi::YIELD);
    a.load(reg(17), reg(CTX), offset_of!(Context, retired));
    a.load(reg(30), reg(CTX), offset_of!(Context, budget));
    a.sub(reg(30), reg(30), reg(17)); // budget is remaining credit minus one
    flow.branch(a, 0xb7f8001e, 14, pc, abi::YIELD); // TBNZ x30,#63
    a.load(reg(30), reg(CTX), offset_of!(Context, deadline));
    let skip = a.position();
    a.emit(0);
    a.emit(0xd53be051); // MRS x17,CNTVCT_EL0
    a.sub(reg(30), reg(30), reg(17));
    flow.branch(a, 0xb7f8001e, 14, pc, abi::YIELD);
    a.patch_branch(skip, a.position(), 0xb400001e, 19, 5);
}

/// x16 is the guest target on every indirect path, including RET mismatch.
fn lookup(a: &mut Assembler, flow: &mut Flow) {
    // Invalid tag u64::MAX must never masquerade as a dynamic call entry.
    a.extract(reg(30), reg(16), 0, 2);
    flow.branch(a, 0xb500001e, 19, None, abi::NEXT);
    a.load(reg(17), reg(CTX), offset_of!(Context, ibtc));
    a.emit(0xca50321e); // EOR x30,x16,x16,LSR #12
    a.extract(reg(30), reg(30), 2, 12);
    a.emit(0x8b1e1231); // ADD x17,x17,x30,LSL #4
    a.load(reg(30), reg(17), 0);
    a.xor(reg(30), reg(30), reg(16));
    let hit = a.position();
    a.emit(0);
    // Each bucket is 32-byte aligned. The neighbor is the only other
    // candidate and needs an independent full-width tag comparison.
    a.emit(0xd27c0231); // EOR x17,x17,#16
    a.load(reg(30), reg(17), 0);
    a.xor(reg(30), reg(30), reg(16));
    flow.branch(a, 0xb500001e, 19, None, abi::NEXT);
    a.patch_branch(hit, a.position(), 0xb400001e, 19, 5);
    a.load(reg(17), reg(17), 8);
    // x17 now names the normal body entry.
}
fn indirect(a: &mut Assembler, flow: &mut Flow) {
    safepoint(a, flow, None);
    lookup(a, flow);
    a.br(reg(17));
}
pub fn direct(a: &mut Assembler, flow: &mut Flow, target: u64, poll: bool) {
    if poll {
        safepoint(a, flow, Some(target));
    }
    slot(a, flow, target, false);
}
fn slot(a: &mut Assembler, flow: &mut Flow, target: u64, call: bool) {
    let load = a.position();
    a.emit(0); // LDR literal x17, adjacent RW slot; relocated at publication.
    if call {
        a.blr(reg(17));
    } else {
        a.br(reg(17));
    }
    // Miss stubs are appended later, so a BLR return lands on its verifier.
    flow.links.push(Link {
        load,
        target,
        call,
        miss: 0,
        condition: None,
    });
}
fn call(a: &mut Assembler, flow: &mut Flow, target: u64, next: u64) {
    safepoint(a, flow, Some(target));
    a.load(reg(17), reg(CTX), offset_of!(Context, sp_guard_min));
    a.emit(0xd10043fe); // SUB x30,sp,#16
    a.sub(reg(30), reg(30), reg(17));
    flow.branch(a, 0xb7f8001e, 14, Some(target), abi::NEXT);
    a.emit(0xd10043ff); // SUB sp,sp,#16
    slot(a, flow, target, true);
    return_landing(a, flow, next);
}
fn return_landing(a: &mut Assembler, flow: &mut Flow, next: u64) {
    a.constant(reg(17), next);
    a.xor(reg(17), reg(16), reg(17));
    flow.branch(a, 0xb5000011, 19, None, abi::NEXT);
    direct(a, flow, next, false);
}
fn dynamic_call(a: &mut Assembler, flow: &mut Flow, next: u64) {
    safepoint(a, flow, None);
    a.load(reg(17), reg(CTX), offset_of!(Context, sp_guard_min));
    a.emit(0xd10043fe); // SUB x30,sp,#16
    a.sub(reg(30), reg(30), reg(17));
    flow.branch(a, 0xb7f8001e, 14, None, abi::NEXT);
    lookup(a, flow);
    // All admitted IBTC code entries have the 12-byte call veneer. A tag miss
    // leaves before this subtraction; unaligned PCs also leave canonically.
    a.emit(0xd1003231); // SUB x17,x17,#12
    a.emit(0xd10043ff); // SUB sp,sp,#16
    a.blr(reg(17));
    return_landing(a, flow, next);
}
pub fn conditional_target(word: u32, pc: u64) -> Option<u64> {
    let bits = if word & 0xff000010 == 0x54000000 || word & 0x7e000000 == 0x34000000 {
        19
    } else if word & 0x7e000000 == 0x36000000 {
        14
    } else {
        return None;
    };
    Some(pc.wrapping_add((sign((word >> 5) & ((1 << bits) - 1), bits) * 4) as u64))
}
pub const MAX_BLOCKS: usize = 4;

/// A short B can skip a few words. For a forward conditional, keep the
/// fallthrough linear unless its taken arm immediately closes a loop back
/// to this entry. Only inspect the first split and at most eight target
/// words. Never follow the hint without retaining the entire source span.
pub fn forward_step(
    word: u32,
    pc: u64,
    head: u64,
    blocks: usize,
    mut read: impl FnMut(u64) -> Option<u32>,
) -> Option<usize> {
    if word & 0xfc00_0000 == 0x1400_0000 {
        let distance = (word & 0x03ff_ffff) as usize;
        return (1..=8).contains(&distance).then_some(distance);
    }
    if word & 0xff00_001e == 0x5400_000e {
        return None; // AL and NV are always taken.
    }
    let target = conditional_target(word, pc).filter(|&target| target > pc)?;
    let distance = ((target - pc) / 4) as usize;
    if blocks == 1 && distance > 8 && (head ^ target) < trames_memory::PAGE_SIZE {
        let mut parts = 2;
        for offset in 0..8 {
            let at = target.wrapping_add(offset * 4);
            if at.wrapping_sub(head) >= 64 * 4 || (head ^ at) >= trames_memory::PAGE_SIZE {
                break;
            }
            let Some(op) = read(at) else { break };
            if !super::emit::ends_block(op) {
                continue;
            }
            if loop_target(op, at) == Some(head) {
                return Some(distance);
            }
            if parts == MAX_BLOCKS || conditional_target(op, at).is_none_or(|t| t <= at) {
                break;
            }
            parts += 1;
        }
    }
    Some(1)
}

pub fn loop_target(word: u32, pc: u64) -> Option<u64> {
    let target = if word & 0xfc00_0000 == 0x1400_0000 {
        pc.wrapping_add((sign(word & 0x03ff_ffff, 26) * 4) as u64)
    } else {
        conditional_target(word, pc)?
    };
    (target <= pc).then_some(target)
}

fn condition(a: &mut Assembler, word: u32) -> (u32, u32) {
    if word & 0xff000010 == 0x54000000 {
        (word & !0x00ffffe0, 19)
    } else {
        let rt = read(a, (word & 31) as u8, false, 16);
        if word & 0x7e000000 == 0x34000000 {
            ((word & !0x00ffffff) | rt as u32, 19)
        } else {
            ((word & !0x0007ffff) | rt as u32, 14)
        }
    }
}

/// A single conditional relocation. Resolve directly only if the target
/// can inherit this edge's register state. Otherwise use an ordinary link
/// in a cold stub, with no placeholders left in the fallthrough path.
#[derive(Clone, Copy)]
pub struct Side {
    at: usize,
    template: u32,
    bits: u32,
    pub target: u64,
}
impl Side {
    pub fn emit(a: &mut Assembler, word: u32, target: u64) -> Self {
        let (template, bits) = condition(a, word);
        let at = a.position();
        a.emit(0);
        Self {
            at,
            template,
            bits,
            target,
        }
    }
    pub fn resolve(self, a: &mut Assembler) {
        a.patch_branch(self.at, a.position(), self.template, self.bits, 5);
    }
    pub fn defer(self, flow: &mut Flow, retired: u64, linked: bool, poll: bool) {
        flow.cold.push(Cold {
            at: self.at,
            template: self.template,
            bits: self.bits,
            pc: Some(self.target),
            reason: abi::NEXT,
            retired,
            link: linked,
            poll,
        });
    }
}

pub fn backedge(a: &mut Assembler, flow: &mut Flow, word: u32, pc: u64, label: usize) {
    debug_assert!(flow.fast);
    safepoint(a, flow, Some(pc));
    let conditional = word & 0xfc00_0000 != 0x1400_0000;
    let (template, bits, shift) = if conditional {
        let (template, bits) = condition(a, word);
        (template, bits, 5)
    } else {
        (0x1400_0000, 26, 0)
    };
    let at = a.position();
    a.emit(0);
    a.patch_branch(at, label, template, bits, shift);
    if conditional {
        direct(a, flow, pc.wrapping_add(4), false);
    }
}

pub fn append_misses(a: &mut Assembler, flow: &mut Flow) {
    flow.finish(a);
    for link in &mut flow.links {
        link.miss = a.position() * 4;
        a.landing();
        exit(a, link.target, abi::NEXT, 0);
    }
}
pub fn control(a: &mut Assembler, flow: &mut Flow, word: u32, pc: u64, retired: u64) -> bool {
    let next = pc.wrapping_add(4);
    if word == 0xd4000001 {
        exit(a, next, abi::SYSCALL, retired + 1);
    } else if word & 0x7c000000 == 0x14000000 {
        account(a, retired + 1);
        let target = pc.wrapping_add((sign(word & 0x03ffffff, 26) * 4) as u64);
        if word >> 31 != 0 {
            a.constant(reg(15), next);
            call(a, flow, target, next);
        } else {
            direct(a, flow, target, target <= pc);
        }
    } else if word & 0xff000010 == 0x54000000
        || word & 0x7e000000 == 0x34000000
        || word & 0x7e000000 == 0x36000000
    {
        // Account before loading a cold CBZ/TBZ operand into a scratch register.
        account(a, retired + 1);
        let (template, bits) = condition(a, word);
        let target = pc.wrapping_add((sign((word >> 5) & ((1 << bits) - 1), bits) * 4) as u64);
        if flow.fast {
            // Poll before the guest condition, preserving its NZCV and PC on
            // interruption. A local target becomes one native conditional jump.
            if target <= pc {
                safepoint(a, flow, Some(pc));
            }
            let load = a.position();
            a.emit(0);
            a.emit(0);
            a.emit(0);
            flow.links.push(Link {
                load,
                target,
                call: false,
                miss: 0,
                condition: Some((load, template, bits)),
            });
            direct(a, flow, next, false);
        } else {
            let branch = a.position();
            a.emit(0);
            direct(a, flow, next, false);
            a.patch_branch(branch, a.position(), template, bits, 5);
            direct(a, flow, target, target <= pc);
        }
    } else if matches!(word & 0xfffffc1f, 0xd61f0000 | 0xd63f0000 | 0xd65f0000) {
        account(a, retired + 1);
        let rn = read(a, ((word >> 5) & 31) as u8, false, 16);
        a.mov(reg(16), reg(rn));
        if word & 0xfffffc1f == 0xd63f0000 {
            // Preserve source before writing guest LR (BLR x30).
            a.constant(reg(15), next);
            dynamic_call(a, flow, next);
        } else if word & 0xfffffc1f == 0xd65f0000 {
            safepoint(a, flow, None);
            a.emit(0xf84107fe); // LDR x30,[sp],#16
            a.emit(0xd65f03c0); // RET using the real saved host LR.
        } else {
            indirect(a, flow);
        }
    } else {
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cooperative_safepoint_is_only_inline_stop_load_and_branch() {
        assert_eq!(offset_of!(super::super::super::Stop, context), 0);
        let mut a = Assembler::new();
        let mut flow = Flow::new(true);
        safepoint(&mut a, &mut flow, Some(0x1000));
        assert_eq!(a.position(), 2);
        assert_eq!(a.words[0] & 0xffc003ff, 0xb9400391);
        assert_eq!(flow.cold[0].template, 0x35000011);
    }
}
