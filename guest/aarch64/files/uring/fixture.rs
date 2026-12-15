// SPDX-License-Identifier: GPL-3.0-or-later
//! Exercise ordinary registration using the first process's live mappings
//! before handing the inherited ring, counter and descriptor pages to EL0.
use super::*;
use trames_kernel::files::uring::buffers::DescriptorMemory;

impl Files {
    pub(super) fn resource_fixtures(&mut self, fd: u32) {
        let event = self.event(19, [0, 0x800, 0, 0, 0, 0]).unwrap() as u32;
        assert_eq!(event, 12);
        let Object::Ring(ring) = &self.slot(fd).unwrap().open.object else {
            unreachable!()
        };
        let map = |at, len| {
            memory::mapping(
                222,
                [
                    at,
                    len,
                    3,
                    if at == 0 { 0x22 } else { 0x100022 },
                    u64::MAX,
                    0,
                ],
            )
            .unwrap()
        };
        let meta = map(0, 4096);
        let register = |op, n| {
            let arg = if n == 0 { 0 } else { meta };
            assert!(matches!(
                ring.register(self, [fd as u64, op, arg, n, 0, 0], 64 << 20),
                Ok(0)
            ));
        };
        register(8, 256);
        let mut probe = [0; 2];
        memory::read(meta, &mut probe).unwrap();
        assert_eq!(probe, [62, 63]);
        memory::store(meta, &event.to_le_bytes()).unwrap();
        register(4, 1);
        register(2, 1);
        let original = ring
            .state
            .borrow()
            .files
            .as_ref()
            .unwrap()
            .get(0)
            .unwrap()
            .clone();
        register(3, 0);
        assert!(Rc::ptr_eq(&original, &self.slot(event).unwrap().open));

        // One private range in each table format, plus a shared alias.
        let low = map(0, 8192);
        let high = map(5 << 30, 8192);
        assert!(low < 1 << 32 && high >= 1 << 32);
        let shared = memory::mapping(222, [0, 4096, 3, 0x21, u64::MAX, 0]).unwrap();
        for (i, addr) in [low + 4092, high + 4092, shared].into_iter().enumerate() {
            memory::store(meta + 16 * i as u64, &addr.to_le_bytes()).unwrap();
            memory::store(meta + 16 * i as u64 + 8, &8u64.to_le_bytes()).unwrap();
            memory::store(addr, &[1; 8]).unwrap();
        }
        // Fault on the second page of the last element. No partial table
        // or charge can survive the failed batch.
        let hole = map(0, 8192);
        memory::mapping(215, [hole + 4096, 4096, 0, 0, 0, 0]).unwrap();
        memory::store(meta + 32, &(hole + 4092).to_le_bytes()).unwrap();
        assert!(matches!(
            ring.register(self, [fd as u64, 0, meta, 3, 0, 0], 64 << 20),
            Err(trames_kernel::files::uring::resources::Failure::Error(
                trames_kernel::files::Errno(14)
            ))
        ));
        assert!(ring.state.borrow().buffers.is_none());
        memory::mapping(215, [hole, 4096, 0, 0, 0, 0]).unwrap();
        memory::store(meta + 32, &shared.to_le_bytes()).unwrap();
        register(0, 3);
        let pins = ring
            .state
            .borrow()
            .buffers
            .as_ref()
            .unwrap()
            .values()
            .cloned()
            .collect::<alloc::vec::Vec<_>>();
        register(1, 0);
        assert_eq!(pins.len(), 3);
        // A write lease must not break under a protect/restore or fork.
        for at in [low, high] {
            memory::mapping(226, [at, 8192, 0, 0, 0, 0]).unwrap();
        }
        memory::reserve_space(1, false).unwrap().commit();
        memory::fork(1);
        for pin in &pins {
            pin.write(0, &[2; 8]).unwrap();
        }
        for owner in [1, 0] {
            memory::activate(owner, owner);
            for at in [low, high] {
                memory::mapping(226, [at, 8192, 3, 0, 0, 0]).unwrap();
            }
            for addr in [low + 4092, high + 4092, shared] {
                let mut got = [0; 8];
                memory::read(addr, &mut got).unwrap();
                assert_eq!(got, [if owner == 1 && addr != shared { 1 } else { 2 }; 8]);
                memory::store(addr, &[3; 8]).unwrap();
            }
            if owner == 1 {
                memory::store(shared, &[2; 8]).unwrap();
                memory::retire_files();
            }
        }
        for (base, len) in [(low, 8192), (high, 8192), (shared, 4096)] {
            memory::mapping(215, [base, len, 0, 0, 0, 0]).unwrap();
        }
        for pin in &pins {
            let mut got = [0; 8];
            pin.read_into(0, &mut got).unwrap();
            assert_eq!(got, [3; 8]);
        }
        // Keep a selected descriptor live across unmap, unregister and
        // replacement by an mmap-backed ring using the same numeric id.
        let list = map(0, 4096);
        memory::store(list, &0x4321u64.to_le_bytes()).unwrap();
        memory::store(list + 8, &24u32.to_le_bytes()).unwrap();
        memory::store(list + 12, &0x10003u32.to_le_bytes()).unwrap();
        let mut reg = [0u8; 40];
        reg[..8].copy_from_slice(&list.to_le_bytes());
        reg[8..12].copy_from_slice(&256u32.to_le_bytes());
        reg[12..14].copy_from_slice(&11u16.to_le_bytes());
        reg[14..16].copy_from_slice(&2u16.to_le_bytes());
        memory::store(meta, &reg).unwrap();
        register(22, 1);
        memory::mapping(215, [list, 4096, 0, 0, 0, 0]).unwrap();
        let (old, buffer) = ring.state.borrow_mut().provided.select(11, 0).unwrap();
        assert_eq!((buffer.address, buffer.length, buffer.id), (0x4321, 24, 3));
        reg.fill(0);
        reg[12..14].copy_from_slice(&11u16.to_le_bytes());
        memory::store(meta, &reg).unwrap();
        register(23, 1);
        assert!(ring.state.borrow().provided.retired(old));
        reg[8..12].copy_from_slice(&32768u32.to_le_bytes());
        reg[12..14].copy_from_slice(&11u16.to_le_bytes());
        reg[14..16].copy_from_slice(&3u16.to_le_bytes());
        memory::store(meta, &reg).unwrap();
        register(22, 1);
        {
            let mut state = ring.state.borrow_mut();
            let pool = &mut state.provided;
            assert_eq!(pool.commit(11, old, buffer, Ok(2)), (3 << 16) | 17);
            assert!(pool.release(old).1.is_some());
            let descriptors = pool.descriptors(11).unwrap();
            let mut fresh = [0; 16];
            descriptors.load(0, &mut fresh);
            assert_eq!(fresh, [0; 16]);
            descriptors.store(0, &0x1230u64.to_le_bytes());
            descriptors.store(8, &64u32.to_le_bytes());
            descriptors.store(12, &0x10007u32.to_le_bytes());
            let (key, b) = pool.select(11, 0).unwrap();
            assert_eq!(pool.commit(11, key, b, Ok(8)), (7 << 16) | 17);
            pool.release(key);
        }
        let mut status = [0u8; 40];
        status[..4].copy_from_slice(&11u32.to_le_bytes());
        memory::store(meta, &status).unwrap();
        register(26, 1);
        memory::mapping(215, [meta, 4096, 0, 0, 0, 0]).unwrap();
    }
}
