// SPDX-License-Identifier: GPL-3.0-or-later
//! Compile-time region-local residency, restored at every original ABI boundary.
use super::{cold_offset, get, hot, load, put, Frame, COLD};
#[derive(Clone, Copy)]
pub(super) struct RegMap([u8; 8]);
impl Default for RegMap {
    fn default() -> Self {
        Self([u8::MAX; 8])
    }
}
impl RegMap {
    pub(super) fn choose(frequency: [usize; 8], used: u64) -> Self {
        let mut ranked: Vec<_> = frequency
            .into_iter()
            .enumerate()
            .filter(|(_, n)| *n != 0)
            .collect();
        ranked.sort_by_key(|&(i, n)| (std::cmp::Reverse(n), i));
        let free = (0..13).filter(|r| used & (1u64 << r) == 0);
        let mut result = Self::default();
        for ((index, _), slot) in ranked.into_iter().zip(free) {
            result.0[index] = slot;
        }
        result
    }
    pub(super) fn assignments(self) -> impl Iterator<Item = (u32, u32)> {
        COLD.into_iter()
            .zip(self.0)
            .filter_map(|(guest, slot)| (slot != u8::MAX).then_some((guest, slot as u32)))
    }
    pub(super) fn is_empty(self) -> bool {
        self.0.iter().all(|&r| r == u8::MAX)
    }
    pub(super) fn hot(self, guest: u32) -> Option<u32> {
        hot(guest).or_else(|| {
            COLD.iter()
                .position(|&r| r == guest)
                .and_then(|i| (self.0[i] != u8::MAX).then_some(self.0[i] as u32))
        })
    }
    pub(super) fn guest(self, words: &mut Vec<u32>, reg: u32, temp: u32) -> u32 {
        self.hot(reg).unwrap_or_else(|| {
            get(words, temp, cold_offset(reg));
            temp
        })
    }
    pub(super) fn output(self, words: &mut Vec<u32>, reg: u32, value: u32) {
        if self.hot(reg).is_none() {
            put(words, value, 25, cold_offset(reg));
        }
    }
    pub(super) fn enter(self, words: &mut Vec<u32>) {
        if self.is_empty() {
            return;
        }
        get(words, 16, std::mem::offset_of!(Frame<()>, registers) as u32);
        for (guest, slot) in self.assignments() {
            // Save the live incoming resident value, which need not yet have
            // reached the CPU bank. The region never reads/writes that guest.
            put(words, slot, 16, slot * 8);
            get(words, slot, cold_offset(guest));
        }
    }
    pub(super) fn leave(self, words: &mut Vec<u32>) {
        if self.is_empty() {
            return;
        }
        get(words, 16, std::mem::offset_of!(Frame<()>, registers) as u32);
        for (guest, slot) in self.assignments() {
            put(words, slot, 25, cold_offset(guest));
            load(words, slot, 16, slot * 8);
        }
    }
}
