// SPDX-License-Identifier: GPL-3.0-or-later
//! Embeddings must explicitly opt into side-effect-free instruction prefetch.
use std::cell::Cell;
use trames_memory::{CpuMemory, MemoryError};
struct FetchProbe(Cell<usize>);
impl CpuMemory for FetchProbe {
    fn mapped_at_or_after(&self, _: u64) -> bool {
        unreachable!("unexpected non-fetch operation")
    }
    fn read(&self, _: u64, _: &mut [u8]) -> Result<(), MemoryError> {
        unreachable!("unexpected non-fetch operation")
    }
    fn write(&mut self, _: u64, _: &[u8]) -> Result<(), MemoryError> {
        unreachable!("unexpected non-fetch operation")
    }
    fn check(&self, _: u64, _: usize, _: trames_memory::Access) -> Result<(), MemoryError> {
        unreachable!("unexpected non-fetch operation")
    }
    fn check_translation(&self, _: u64) -> Result<(), MemoryError> {
        unreachable!("unexpected non-fetch operation")
    }
    fn fetch_u32(&self, address: u64) -> Result<u32, MemoryError> {
        self.0.set(self.0.get() + 1);
        if address == 0x1000 {
            Ok(0xd503201f)
        } else {
            Err(MemoryError::Unmapped(address))
        }
    }
    fn instruction_identity(&self) -> (u64, u64, u64) {
        unreachable!("unexpected non-fetch operation")
    }
    fn instruction_page_identity(&self, _: u64) -> Result<(u64, u64, u64), MemoryError> {
        unreachable!("unexpected non-fetch operation")
    }
    fn atomic_update<T>(
        &mut self,
        _: u64,
        _: usize,
        _: impl FnOnce(&mut [u8]) -> (T, bool),
    ) -> Result<T, MemoryError> {
        unreachable!("unexpected non-fetch operation")
    }
    fn exclusive_read(&mut self, _: u64, _: &mut [u8]) -> Result<u128, MemoryError> {
        unreachable!("unexpected non-fetch operation")
    }
    fn exclusive_write(&mut self, _: u64, _: &[u8], _: Option<u128>) -> Result<bool, MemoryError> {
        unreachable!("unexpected non-fetch operation")
    }
}
#[test]
fn unknown_provider_fetches_only_the_reached_word() {
    let memory = FetchProbe(Cell::new(0));
    let mut words = [u32::MAX; 16];
    assert_eq!(
        memory.fetch_instruction_words(0x1000, &mut words).unwrap(),
        1
    );
    assert_eq!(memory.0.get(), 1);
    assert_eq!(words[0], 0xd503201f);
    assert!(words[1..].iter().all(|&word| word == u32::MAX));
    assert!(matches!(
        memory.fetch_instruction_words(0x1004, &mut words),
        Err(MemoryError::Unmapped(0x1004))
    ));
    assert_eq!(memory.0.get(), 2);
    assert_eq!(memory.fetch_instruction_words(0x1004, &mut []).unwrap(), 0);
    assert_eq!(memory.0.get(), 2);
}
