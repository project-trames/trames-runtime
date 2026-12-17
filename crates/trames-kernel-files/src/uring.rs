// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux io_uring wire format and queue protocol. Each embedding owns
//! its pages and serializes its own kernel cursors. There is no global
//! ring lock, executor or dependency on host memory mappings.
use crate::Errno;
use alloc::collections::VecDeque;
type Result<T> = core::result::Result<T, Errno>;

pub const URING_MAX_ENTRIES: u32 = 32768;
pub const MAX_CQ: u32 = 2 * URING_MAX_ENTRIES;
pub const URING_SQ_ARRAY: usize = 128;
pub const CQSIZE: u32 = 1 << 3;
pub const CLAMP: u32 = 1 << 4;
pub const SUBMIT_ALL: u32 = 1 << 7;
pub const SQE128: u32 = 1 << 10;
pub const CQE32: u32 = 1 << 11;
pub const NO_SQARRAY: u32 = 1 << 16;

pub const URING_OPS: &[u8] = &[
    0, 1, 2, 3, 4, 5, 6, 7, 8, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 26, 27, 28, 29,
    31, 32, 34, 45, 54, 55, 56, 57, 62,
];
#[derive(Clone)]
pub struct UringSqe(pub [u8; 64]);
impl UringSqe {
    pub fn opcode(&self) -> u8 {
        self.0[0]
    }
    pub fn flags(&self) -> u8 {
        self.0[1]
    }
    pub fn ioprio(&self) -> u16 {
        u16::from_le_bytes(self.0[2..4].try_into().unwrap())
    }
    pub fn buffer_group(&self) -> u16 {
        u16::from_le_bytes(self.0[40..42].try_into().unwrap())
    }
    pub fn multishot(&self) -> bool {
        match self.opcode() {
            6 => self.length() & 1 != 0,
            11 => self.op_flags() & 64 != 0,
            13 => self.ioprio() & 1 != 0,
            27 => self.ioprio() & 2 != 0,
            _ => false,
        }
    }
    pub fn fd(&self) -> i32 {
        self.u32(4) as i32
    }
    pub fn offset(&self) -> u64 {
        self.u64(8)
    }
    pub fn address(&self) -> u64 {
        self.u64(16)
    }
    pub fn length(&self) -> u32 {
        self.u32(24)
    }
    pub fn op_flags(&self) -> u32 {
        self.u32(28)
    }
    pub fn user_data(&self) -> u64 {
        self.u64(32)
    }
    pub fn u32(&self, offset: usize) -> u32 {
        u32::from_le_bytes(self.0[offset..offset + 4].try_into().unwrap())
    }
    pub fn u64(&self, offset: usize) -> u64 {
        u64::from_le_bytes(self.0[offset..offset + 8].try_into().unwrap())
    }
}

impl UringSqe {
    /// Structural checks before capturing files or importing operands.
    pub fn validate(&self) -> Result<()> {
        let s = self;
        let ioprio_mask = match s.opcode() {
            13 => 1,
            27 => 3,
            _ => 0,
        };
        let file_index = matches!(s.opcode(), 13 | 18 | 19 | 28 | 45 | 62);
        let group_field = matches!(s.opcode(), 4 | 5 | 31 | 32) || s.flags() & 32 != 0;
        if s.flags() & !63 != 0
            || s.ioprio() & !ioprio_mask != 0
            || s.flags() & 32 != 0 && !matches!(s.opcode(), 22 | 27)
            || s.0[40..64].iter().enumerate().any(|(i, b)| {
                *b != 0 && !(group_field && i < 2 || file_index && (4..8).contains(&i))
            })
            || s.opcode() == 27
                && s.multishot()
                && (s.flags() & 32 == 0
                    || s.length() != 0
                    || s.op_flags() & (2 | 0x40 | 0x100) != 0)
            || matches!(s.opcode(), 26 | 27) && s.offset() != 0
        {
            return Err(Errno(22));
        }
        // Preparation checks precede file lookup. Range flags and allocation
        // mode are instead checked by the file operation at issue time.
        let invalid = match s.opcode() {
            3 => s.address() != 0 || s.op_flags() & !1 != 0 || s.offset() > i64::MAX as u64,
            8 => s.address() != 0,
            17 => s.op_flags() != 0,
            55 => s.address() != 0 || s.length() != 0 || s.op_flags() != 0,
            _ => false,
        };
        if invalid {
            return Err(Errno(22));
        }
        s.validate_direct()?;
        if !URING_OPS.contains(&s.opcode()) {
            return Err(Errno(22));
        }

        Ok(())
    }
}

/// Keep the probe and structural decoder on the same opcode set.
pub fn probe_size(n: u32) -> usize {
    16 + (n as usize).min(usize::from(*URING_OPS.last().unwrap()) + 1) * 8
}

pub fn probe(n: u32, bytes: &mut [u8]) -> Result<()> {
    if bytes.len() != probe_size(n) || bytes.iter().any(|&b| b != 0) {
        return Err(Errno(22));
    }
    bytes[0] = *URING_OPS.last().unwrap();
    bytes[1] = ((bytes.len() - 16) / 8) as u8;
    for (i, op) in bytes[16..].chunks_exact_mut(8).enumerate() {
        op[0] = i as u8;
        op[2] = u8::from(URING_OPS.contains(&op[0]));
    }
    Ok(())
}

/// Immutable, validated geometry. The user-visible masks, sizes and
/// published kernel cursors are outputs, never trusted array bounds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Layout {
    entries: u32,
    cq_entries: u32,
    flags: u32,
}

fn rounded(n: u32, max: u32, flags: u32) -> Result<u32> {
    if n == 0 || n > max && flags & CLAMP == 0 {
        return Err(Errno(22));
    }
    Ok(n.min(max).next_power_of_two())
}

impl Layout {
    pub fn new(entries: u32, cq_entries: u32) -> Result<Self> {
        if !entries.is_power_of_two()
            || entries > URING_MAX_ENTRIES
            || !cq_entries.is_power_of_two()
            || cq_entries > MAX_CQ
            || cq_entries < entries
        {
            return Err(Errno(22));
        }
        Ok(Self {
            entries,
            cq_entries,
            flags: 0,
        })
    }

    pub fn setup(requested: u32, params: &mut [u8; 120]) -> Result<Self> {
        let flags = u32::from_le_bytes(params[8..12].try_into().unwrap());
        if flags & !(CQSIZE | CLAMP | SUBMIT_ALL | SQE128 | CQE32 | NO_SQARRAY) != 0
            || params[28..40].iter().any(|&v| v != 0)
        {
            return Err(Errno(22));
        }
        let entries = rounded(requested, URING_MAX_ENTRIES, flags)?;
        let cq_entries = if flags & CQSIZE != 0 {
            rounded(
                u32::from_le_bytes(params[4..8].try_into().unwrap()),
                MAX_CQ,
                flags,
            )?
        } else {
            entries * 2
        };
        let mut layout = Self::new(entries, cq_entries)?;
        layout.flags = flags;
        // Linux leaves unused input fields (sq_thread_cpu/idle and wq_fd)
        // intact. Clear the two offset structures, including user_addr.
        params[40..].fill(0);
        for (i, v) in [
            (0, entries),
            (4, cq_entries),
            (20, 1 | 2 | (1 << 8) | (1 << 10) | (1 << 13) | (1 << 15)),
            (40, 0),
            (44, 4),
            (48, 8),
            (52, 12),
            (56, 16),
            (60, 20),
            (
                64,
                if layout.has_array() {
                    URING_SQ_ARRAY as u32
                } else {
                    0
                },
            ),
            (80, 64),
            (84, 68),
            (88, 72),
            (92, 76),
            (96, 80),
            (100, layout.cqes() as u32),
            (104, 84),
        ] {
            params[i..i + 4].copy_from_slice(&v.to_le_bytes());
        }
        Ok(layout)
    }

    pub fn entries(self) -> u32 {
        self.entries
    }
    pub fn cq_entries(self) -> u32 {
        self.cq_entries
    }
    fn has_array(self) -> bool {
        self.flags & NO_SQARRAY == 0
    }
    fn sqe_size(self) -> usize {
        if self.flags & SQE128 != 0 {
            128
        } else {
            64
        }
    }
    fn cqe_size(self) -> usize {
        if self.flags & CQE32 != 0 {
            32
        } else {
            16
        }
    }

    pub fn cqes(self) -> usize {
        let array = if self.has_array() {
            self.entries as usize * 4
        } else {
            0
        };
        (URING_SQ_ARRAY + array).next_multiple_of(64)
    }
    pub fn ring_bytes(self) -> u64 {
        (self.cqes() + self.cq_entries as usize * self.cqe_size()).next_multiple_of(4096) as u64
    }
    pub fn sqe_bytes(self) -> u64 {
        (self.entries as usize * self.sqe_size()).next_multiple_of(4096) as u64
    }
    /// Linux decodes a region selector, not an offset into the region.
    /// A queue prefix is valid. SQEs require enough space to insert all
    /// their pages. Excess VMA pages are holes and must never reach SQEs.
    pub fn mapping_offset(self, offset: u64, len: u64, _shared: bool) -> Result<u64> {
        if len == 0 || !offset.is_multiple_of(4096) {
            return Err(Errno(22));
        }
        match offset & 0xf800_0000 {
            0 | 0x0800_0000 => Ok(0),
            0x1000_0000 if len.div_ceil(4096) < self.sqe_bytes() / 4096 => Err(Errno(14)),
            0x1000_0000 => Ok(self.ring_bytes()),
            _ => Err(Errno(12)),
        }
    }

    pub fn initialize(self, memory: &impl RingMemory) {
        for (offset, value) in [
            (8, self.entries - 1),
            (12, self.entries),
            (72, self.cq_entries - 1),
            (76, self.cq_entries),
        ] {
            memory.store_word(offset, value);
        }
    }

    pub fn sqe(self, memory: &impl RingMemory, head: u32) -> Option<UringSqe> {
        let slot = head & (self.entries - 1);
        let index = if self.has_array() {
            memory.load_word(URING_SQ_ARRAY + slot as usize * 4)
        } else {
            slot
        };
        if index >= self.entries {
            return None;
        }
        // None of the admitted opcodes use the command tail of an SQE128.
        let offset = self.ring_bytes() as usize + index as usize * self.sqe_size();
        Some(UringSqe(memory.read_submission(offset)))
    }
    pub fn publish(self, memory: &impl RingMemory, head: u32, dropped: u32) {
        memory.store_word(20, dropped);
        memory.store_word(0, head);
    }

    pub fn cq_head(self, memory: &impl RingMemory, tail: u32) -> Result<u32> {
        let head = memory.load_word(64);
        if tail.wrapping_sub(head) > self.cq_entries {
            return Err(Errno(22));
        }
        Ok(head)
    }
    pub fn ready(self, memory: &impl RingMemory, tail: u32) -> u32 {
        tail.wrapping_sub(memory.load_word(64)).min(self.cq_entries)
    }
    pub fn flush(
        self,
        memory: &impl RingMemory,
        tail: &mut u32,
        overflow: &mut VecDeque<(u64, i32, u32)>,
    ) -> Result<u64> {
        let head = self.cq_head(memory, *tail)?;
        let mut count = 0;
        while tail.wrapping_sub(head) < self.cq_entries {
            let Some((data, result, flags)) = overflow.pop_front() else {
                break;
            };
            let offset = self.cqes() + (*tail & (self.cq_entries - 1)) as usize * self.cqe_size();
            let mut bytes = [0; 32];
            bytes[..8].copy_from_slice(&data.to_le_bytes());
            bytes[8..12].copy_from_slice(&result.to_le_bytes());
            bytes[12..16].copy_from_slice(&flags.to_le_bytes());
            memory.write_completion(offset, &bytes[..self.cqe_size()]);
            *tail = tail.wrapping_add(1);
            count += 1;
        }
        memory.store_word(16, if overflow.is_empty() { 0 } else { 2 });
        memory.store_word(68, *tail);
        Ok(count)
    }
}

/// SQ tail and CQ head publish user writes to the kernel.
pub const fn acquire_word(offset: usize) -> bool {
    matches!(offset, 4 | 64)
}

/// SQ head and CQ tail publish kernel writes to userspace.
pub const fn release_word(offset: usize) -> bool {
    matches!(offset, 0 | 68)
}

/// Queue and SQEs form one logical byte range. Each transfer is naturally
/// aligned and fits in one 4 KiB page. Implementations acquire SQ tail and
/// CQ head (4, 64), release SQ head and CQ tail (0, 68), and use ordinary
/// guest accesses everywhere else.
pub trait RingMemory {
    fn load_word(&self, offset: usize) -> u32;
    fn store_word(&self, offset: usize, value: u32);
    fn read_submission(&self, offset: usize) -> [u8; 64];
    fn write_completion(&self, offset: usize, bytes: &[u8]);
}

/// Linux sizes the fixed file table independently of SQ and CQ dimensions.
pub fn file_count(n: u32, nofile: u32) -> Result<()> {
    if n == 0 {
        return Err(Errno(22));
    }
    if n > 1 << 20 || n > nofile {
        return Err(Errno(24));
    }
    Ok(())
}

mod submission;
pub use submission::{Batch, Submission};
pub mod enter;
pub mod execution;
#[cfg(test)]
mod execution_tests;
mod queue;
pub mod request;
pub use queue::{Cancel, Entry, Queue, UringRunning};

pub mod buffers;
pub mod control;
pub mod direct;
pub mod registered;
pub mod registration;
#[cfg(test)]
mod registration_tests;
pub mod replay;
pub mod resources;
pub mod socket;
#[cfg(test)]
mod tests;
