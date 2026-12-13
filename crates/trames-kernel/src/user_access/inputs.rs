// SPDX-License-Identifier: GPL-3.0-or-later
//! Inputs of one accepted operation. Cache complete page fragments and
//! permanent errors across suspension. Never retain a memory view or guard.
use super::{Failure, PAGE_SIZE};
use alloc::{collections::BTreeMap, vec::Vec};
use core::cell::RefCell;

pub trait InputError: Clone {
    fn invalid() -> Self;
    fn pending(&self) -> bool;
}
impl<F: Clone> InputError for Failure<F> {
    fn invalid() -> Self {
        Self::Error(14)
    }
    fn pending(&self) -> bool {
        matches!(self, Self::Page(_))
    }
}
#[cfg(feature = "hosted")]
impl InputError for trames_memory::MemoryError {
    fn invalid() -> Self {
        Self::InvalidRange
    }
    fn pending(&self) -> bool {
        matches!(self, Self::Pending(_))
    }
}

pub(crate) struct Inputs<E> {
    reads: RefCell<BTreeMap<(u64, usize), Vec<u8>>>,
    errors: RefCell<BTreeMap<(u64, usize), E>>,
}
impl<E> Default for Inputs<E> {
    fn default() -> Self {
        Self {
            reads: Default::default(),
            errors: Default::default(),
        }
    }
}
pub(crate) struct Source<F> {
    pub(crate) retain: bool,
    pub(crate) read: F,
}
impl<E: InputError> Inputs<E> {
    pub(crate) fn read_array<const N: usize>(
        &self,
        memory: &mut Source<impl FnMut(u64, &mut [u8]) -> Result<(), E>>,
        address: u64,
    ) -> Result<[u8; N], E> {
        let mut bytes = [0; N];
        self.read(memory, address, &mut bytes)?;
        Ok(bytes)
    }
    pub(crate) fn read(
        &self,
        memory: &mut Source<impl FnMut(u64, &mut [u8]) -> Result<(), E>>,
        address: u64,
        output: &mut [u8],
    ) -> Result<(), E> {
        // A resumed operation can see a different memory view. Losing the
        // last asynchronous source must not invalidate accepted fragments.
        if !memory.retain && self.reads.borrow().is_empty() && self.errors.borrow().is_empty() {
            return (memory.read)(address, output);
        }
        let mut copied = 0;
        while copied < output.len() {
            let at = address.checked_add(copied as u64).ok_or_else(E::invalid)?;
            let count = (output.len() - copied).min((PAGE_SIZE - at % PAGE_SIZE) as usize);
            let key = (at, count);
            if let Some(error) = self.errors.borrow().get(&key) {
                return Err(error.clone());
            }
            let part = &mut output[copied..copied + count];
            {
                let reads = self.reads.borrow();
                if let Some(bytes) = reads.get(&key) {
                    part.copy_from_slice(bytes);
                    copied += count;
                    continue;
                }
            }
            if let Err(error) = (memory.read)(at, part) {
                if !error.pending() {
                    self.errors.borrow_mut().insert(key, error.clone());
                }
                return Err(error);
            }
            self.reads.borrow_mut().insert(key, part.to_vec());
            copied += count;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn retry_reads_only_the_missing_fragment_and_remembers_a_permanent_failure() {
        let inputs = Inputs::<Failure<u32>>::default();
        let mut attempts = 0;
        let mut source = Source {
            retain: true,
            read: |at: u64, data: &mut [u8]| {
                attempts += 1;
                match attempts {
                    1 => {
                        assert_eq!(at, PAGE_SIZE - 2);
                        data.fill(7);
                        Ok(())
                    }
                    2 => {
                        assert_eq!(at, PAGE_SIZE);
                        Err(Failure::Page(5))
                    }
                    3 => {
                        assert_eq!(at, PAGE_SIZE);
                        data.fill(9);
                        Ok(())
                    }
                    4 => Err(Failure::Error(5)),
                    _ => panic!("replayed a completed fragment"),
                }
            },
        };
        assert_eq!(
            inputs.read_array::<4>(&mut source, PAGE_SIZE - 2),
            Err(Failure::Page(5))
        );
        // The new view may no longer be under memory pressure.
        source.retain = false;
        assert_eq!(
            inputs.read_array::<4>(&mut source, PAGE_SIZE - 2),
            Ok([7, 7, 9, 9])
        );
        for _ in 0..2 {
            assert_eq!(
                inputs.read_array::<4>(&mut source, PAGE_SIZE * 2),
                Err(Failure::Error(5))
            );
            assert_eq!(
                inputs.read_array::<4>(&mut source, PAGE_SIZE - 2),
                Ok([7, 7, 9, 9])
            );
        }
        assert_eq!(attempts, 4);
    }
}
