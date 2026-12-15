// SPDX-License-Identifier: GPL-3.0-or-later
pub use trames_shared::fault_accounting::*;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Memory, Permissions, PAGE_SIZE};
    use alloc::sync::Arc;

    #[test]
    fn first_write_and_child_cow_count_but_resident_accesses_do_not() {
        let mut memory = Memory::default();
        memory.map(0x10000, PAGE_SIZE, Permissions::RW).unwrap();
        let counts = Arc::new(FaultCounts::default());
        let _scope = FaultScope::enter(Some(counts.clone()));
        memory.write(0x10000, &[1]).unwrap();
        assert_eq!(counts.take(), [1, 0, 0, 0]);
        memory.write(0x10000, &[2]).unwrap();
        assert_eq!(memory.read_array::<1>(0x10000).unwrap(), [2]);
        assert_eq!(counts.take(), [0; 4]);
        let mut child = memory.try_fork().unwrap();
        counts.kernel(true);
        child.write(0x10000, &[3]).unwrap();
        assert_eq!(counts.take(), [0, 0, 1, 0]);
        assert_eq!(memory.read_array::<1>(0x10000).unwrap(), [2]);
        assert_eq!(child.read_array::<1>(0x10000).unwrap(), [3]);
        assert_eq!(counts.take(), [0; 4]);
    }
}
