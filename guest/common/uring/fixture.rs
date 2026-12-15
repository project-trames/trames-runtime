// SPDX-License-Identifier: GPL-3.0-or-later
//! Exercise ordinary registration using the first process's live mappings
//! before handing the inherited ring, counter and descriptor pages to EL0.
use super::*;
use trames_kernel::files::uring::buffers::DescriptorMemory;
use trames_kernel::files::Errno;

impl Files {
    // Test images alone drive the three existing entry points from EL0.
    // Limit the harness to resident parameters and unmasked basic enters.
    pub(in crate::files) fn probe_ring(&mut self, n: u32, args: [u64; 6]) -> Outcome {
        let call = match n {
            425 => {
                let mut params = [0; 120];
                if let Err(e) = memory::read(args[1], &mut params) {
                    return Outcome::Ready(Err(e));
                }
                return Outcome::Ready(
                    self.create_ring(args[0] as u32, params, |out| memory::store(args[1], out)),
                );
            }
            426 if args[4] == 0 && args[3] & !1 == 0 => self.ring_enter(
                args,
                trames_kernel::files::uring::enter::Wait {
                    minimum: None,
                    deadline: None,
                    timeouts: 0,
                },
            ),
            427 => self.begin_registration(args),
            _ => Err(22),
        };
        match call {
            Ok(c) => self.drive(c),
            Err(e) => Outcome::Ready(Err(e)),
        }
    }
    fn fixture_register(&mut self, fd: u32, op: u64, arg: u64, n: u64) -> ResultCode {
        let call = self.begin_registration([fd.into(), op, arg, n, 0, 0])?;
        let Outcome::Ready(result) = self.drive(call) else {
            panic!("resident fixture parked")
        };
        result
    }
    fn task_fixtures(&mut self, fd: u32, meta: u64, pins: &[Rc<memory::PinnedPages>]) {
        use trames_kernel::files::uring::registered::USE_REGISTERED;
        let indexed = u64::from(USE_REGISTERED);
        let temp = self.create_ring(2, [0; 120], |_| Ok(())).unwrap() as u32;
        let update = |at: u64, index: u32, fd: u32| {
            memory::store(at, &u64::from(index).to_le_bytes()).unwrap();
            memory::store(at + 8, &u64::from(fd).to_le_bytes()).unwrap();
        };
        // The second update can be read in full but cannot be written back.
        let boundary = meta + 4096;
        for i in 0..2 {
            update(boundary - 24 + 16 * i, u32::MAX, fd);
        }
        memory::mapping(226, [boundary, 4096, 1, 0, 0, 0]).unwrap();
        assert_eq!(self.fixture_register(fd, 20, boundary - 24, 2), Ok(1));
        assert!(matches!(
            self.ring_target([1, 0, 0, 16, 0, 0], false),
            Err(Errno(9))
        ));
        memory::mapping(226, [boundary, 4096, 3, 0, 0, 0]).unwrap();
        for i in 1..16 {
            update(meta + 16 * (i - 1), u32::MAX, temp);
        }
        assert_eq!(self.fixture_register(fd, 20, meta, 15), Ok(15));
        update(meta, u32::MAX, temp);
        assert_eq!(self.fixture_register(fd, 20, meta, 1), Err(16));
        self.close(temp).unwrap();
        assert_eq!(self.event(19, [0, 0x800, 0, 0, 0, 0]), Ok(temp.into()));
        assert_eq!(self.fixture_register(temp, 30, meta, 1), Err(95));

        // Clone from index zero into the closed ring. Replacing an
        // overlapping range must snapshot both pins before publication.
        let spec = |fields: [u32; 5]| {
            memory::store(meta, &[0; 32]).unwrap();
            for (i, n) in fields.into_iter().enumerate() {
                memory::store(meta + 4 * i as u64, &n.to_le_bytes()).unwrap();
            }
        };
        spec([0, 1, 0, 0, 0]);
        assert_eq!(self.fixture_register(15, indexed | 30, meta, 1), Ok(0));
        assert_eq!(self.fixture_register(15, indexed | 30, meta, 1), Err(16));
        spec([1, 3, 0, 1, 2]);
        assert_eq!(self.fixture_register(15, indexed | 30, meta, 1), Ok(0));
        let target = self.ring_target([1, 0, 0, 16, 0, 0], false).unwrap();
        let Object::Ring(ring) = &target.object else {
            unreachable!()
        };
        {
            let state = ring.state.borrow();
            let table = state.buffers.as_ref().unwrap();
            for (i, src) in [0, 0, 1].into_iter().enumerate() {
                assert!(Rc::ptr_eq(table.get(i).unwrap(), &pins[src]));
            }
        }
        for i in 0..16 {
            update(meta + 16 * i, i as u32, 0);
        }
        assert_eq!(self.fixture_register(15, indexed | 21, meta, 16), Ok(16));
        assert_eq!(self.fixture_register(15, indexed | 1, 0, 0), Err(9));
        self.close(temp).unwrap();

        // Model detachment while an accepted control still owns the
        // indexed target. Neither the operation nor its table may survive.
        let task = crate::schedule::slot();
        update(meta, 0, fd);
        let open = self.slot(fd).unwrap().open.clone();
        let refs = Rc::strong_count(&open);
        assert_eq!(self.fixture_register(fd, 20, meta, 1), Ok(1));
        let pending = self
            .begin_registration([0, indexed | 21, meta, 1, 0, 0])
            .unwrap();
        assert!(self.waiting[task].replace(pending).is_none());
        self.forget_rings(task);
        assert!(self.waiting[task].is_none());
        assert_eq!(Rc::strong_count(&open), refs);
        assert_eq!(self.fixture_register(0, indexed | 21, meta, 1), Err(22));
        assert_eq!(self.fixture_register(fd, 21, 1, 1), Ok(0));
    }
    pub(super) fn resource_fixtures(&mut self, fd: u32) {
        let event = self.event(19, [0, 0x800, 0, 0, 0, 0]).unwrap() as u32;
        assert_eq!(event, 12);
        let open = self.slot(fd).unwrap().open.clone();
        let Object::Ring(ring) = &open.object else {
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
        // Remap the first page between two acquisition steps. The lease
        // must still read the old prefix and the newly admitted suffix.
        {
            let area = map(0, 8192);
            memory::store(area + 4092, &[5; 8]).unwrap();
            let mut pending = memory::PinBuilder::new(area + 4092, 8, None).unwrap();
            pending.acquire().unwrap();
            assert_eq!(pending.next_page(), Some(area + 4096));
            memory::mapping(215, [area, 4096, 0, 0, 0, 0]).unwrap();
            assert_eq!(map(area, 4096), area);
            memory::store(area + 4092, &[9; 8]).unwrap();
            pending.acquire().unwrap();
            let mut observed = [0; 8];
            pending.finish().read_into(0, &mut observed).unwrap();
            assert_eq!(observed, [5, 5, 5, 5, 9, 9, 9, 9]);
            memory::mapping(215, [area, 8192, 0, 0, 0, 0]).unwrap();
        }
        let meta = map(0, 8192);
        self.execution_fixtures(meta, false);
        self.execution_fixtures(meta, true);
        let register = |this: &mut Files, op, n| {
            let arg = if n == 0 { 0 } else { meta };
            assert_eq!(this.fixture_register(fd, op, arg, n), Ok(0));
        };
        register(self, 8, 256);
        let mut probe = [0; 2];
        memory::read(meta, &mut probe).unwrap();
        assert_eq!(probe, [62, 63]);
        memory::store(meta, &event.to_le_bytes()).unwrap();
        register(self, 4, 1);
        register(self, 2, 1);
        let original = ring
            .state
            .borrow()
            .files
            .as_ref()
            .unwrap()
            .get(0)
            .unwrap()
            .clone();
        register(self, 3, 0);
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
        assert_eq!(self.fixture_register(fd, 0, meta, 3), Err(14));
        assert!(ring.state.borrow().buffers.is_none());
        memory::mapping(215, [hole, 4096, 0, 0, 0, 0]).unwrap();
        memory::store(meta + 32, &shared.to_le_bytes()).unwrap();
        register(self, 0, 3);
        let pins = ring
            .state
            .borrow()
            .buffers
            .as_ref()
            .unwrap()
            .values()
            .cloned()
            .collect::<alloc::vec::Vec<_>>();
        self.task_fixtures(fd, meta, &pins);
        assert_eq!(pins.len(), 3);
        // A write lease must not break under a protect/restore or fork.
        for at in [low, high] {
            memory::mapping(226, [at, 8192, 0, 0, 0, 0]).unwrap();
        }
        memory::reserve_space(1, false).unwrap().commit();
        memory::fork(1);
        memory::activate(1, 1);
        let child = self.create_ring(2, [0; 120], |_| Ok(())).unwrap() as u32;
        memory::store(meta, &[0; 32]).unwrap();
        memory::store(meta, &fd.to_le_bytes()).unwrap();
        assert_eq!(self.fixture_register(child, 30, meta, 1), Err(22));
        self.close(child).unwrap();
        memory::activate(0, 0);
        register(self, 1, 0);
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
        register(self, 22, 1);
        memory::mapping(215, [list, 4096, 0, 0, 0, 0]).unwrap();
        let (old, buffer) = ring
            .state
            .borrow_mut()
            .provided
            .select(11, memory::space_identity())
            .unwrap();
        assert_eq!((buffer.address, buffer.length, buffer.id), (0x4321, 24, 3));
        reg.fill(0);
        reg[12..14].copy_from_slice(&11u16.to_le_bytes());
        memory::store(meta, &reg).unwrap();
        register(self, 23, 1);
        assert!(ring.state.borrow().provided.retired(old));
        reg[8..12].copy_from_slice(&32768u32.to_le_bytes());
        reg[12..14].copy_from_slice(&11u16.to_le_bytes());
        reg[14..16].copy_from_slice(&3u16.to_le_bytes());
        memory::store(meta, &reg).unwrap();
        register(self, 22, 1);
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
            let (key, b) = pool.select(11, memory::space_identity()).unwrap();
            assert_eq!(pool.commit(11, key, b, Ok(8)), (7 << 16) | 17);
            pool.release(key);
        }
        let mut status = [0u8; 40];
        status[..4].copy_from_slice(&11u32.to_le_bytes());
        memory::store(meta, &status).unwrap();
        register(self, 26, 1);
        memory::mapping(215, [meta, 8192, 0, 0, 0, 0]).unwrap();
    }
}

impl Files {
    fn execution_fixtures(&mut self, meta: u64, bytes: bool) {
        use trames_kernel::files::uring::{enter::Wait, RingMemory, NO_SQARRAY};
        use wait::Progress;
        let mut params = [0; 120];
        params[8..12].copy_from_slice(&NO_SQARRAY.to_le_bytes());
        let fd = self
            .create_ring(if bytes { 32 } else { 16 }, params, |_| Ok(()))
            .unwrap() as u32;
        let open = self.slot(fd).unwrap().open.clone();
        let Object::Ring(ring) = &open.object else {
            unreachable!()
        };
        let pages = &ring.pages;
        let sq = |i: u32, op: u32, file: u32, off: u64, addr: u64, len: u32, flags: u32| {
            let base = pages.layout.ring_bytes() as usize + i as usize * 64;
            for (j, n) in [
                op,
                file,
                off as u32,
                (off >> 32) as u32,
                addr as u32,
                (addr >> 32) as u32,
                len,
                flags,
                100 + i,
            ]
            .into_iter()
            .enumerate()
            {
                pages.store_word(base + 4 * j, n);
            }
            pages.store_word(4, i + 1);
        };
        let cq = |n: usize, tag: u32, value: i32, flags: u32| {
            assert!(pages.load_word(68) > n as u32);
            let base = pages.layout.cqes() + 16 * n;
            assert_eq!(pages.load_word(base), tag);
            assert_eq!(pages.load_word(base + 8) as i32, value);
            assert_eq!(pages.load_word(base + 12), flags);
            pages.store_word(64, n as u32 + 1);
        };
        let begin = |this: &mut Files, count: u64, min: u64| {
            let wait::Call::RingEnter(enter) = this
                .ring_enter(
                    [fd.into(), count, min, 1, 0, 0],
                    Wait {
                        minimum: None,
                        deadline: None,
                        timeouts: 0,
                    },
                )
                .unwrap()
            else {
                unreachable!()
            };
            enter
        };
        let run = |this: &mut Files, count: u64| {
            assert!(matches!(begin(this,count,0).run(this),Progress::Ready(Ok(n)) if n==count));
        };
        if bytes {
            let put = |at: u64, n: u64| memory::store(at, &n.to_le_bytes()).unwrap();
            let get = |at| {
                let mut b = [0; 8];
                memory::read(at, &mut b).unwrap();
                u64::from_le_bytes(b)
            };
            let group =
                |i: usize| pages.store_word(pages.layout.ring_bytes() as usize + i * 64 + 40, 7);
            let src = meta + 128;
            let out = meta + 160;
            let value = 0x8070605040302010;
            put(src, value);
            memory::store(meta, b"ring-io\0").unwrap();
            let file = self.memfd_create(meta, 0).unwrap() as u32;
            for (i, n) in [src, 3, 0, 0, src + 3, 5, out, 7, out + 7, 1]
                .into_iter()
                .enumerate()
            {
                put(meta + i as u64 * 8, n);
            }
            sq(0, 2 | (4 << 8), file, u64::MAX, meta, 3, 0);
            sq(1, 1, file, 0, meta + 48, 2, 0);
            let mut entered = begin(self, 2, 0);
            memory::store(meta, &[0; 80]).unwrap();
            assert!(matches!(entered.run(self), Progress::Ready(Ok(2))));
            cq(0, 100, 8, 0);
            cq(1, 101, 8, 0);
            assert_eq!(get(out), value);
            assert_eq!(self.slot(file).unwrap().open.pos.borrow().value, 8);

            // Pin an unaligned two-page span, then replace both mappings
            // and the numerical file after submission, before first issue.
            let area = memory::mapping(222, [0, 8192, 3, 0x22, u64::MAX, 0]).unwrap();
            let base = area + 4092;
            put(base, value);
            put(meta, base);
            put(meta + 8, 8);
            assert_eq!(self.fixture_register(fd, 0, meta, 1), Ok(0));
            let pin = ring
                .state
                .borrow()
                .buffers
                .as_ref()
                .unwrap()
                .get(0)
                .unwrap()
                .clone();
            put(meta, file.into());
            assert_eq!(self.fixture_register(fd, 2, meta, 1), Ok(0));
            // Both independent fixed sources retain the accepted description.
            sq(2, 5 | (1 << 8), 0, 8, base + 1, 7, 0);
            sq(3, 4 | (1 << 8), 0, 8, base, 7, 0);
            sq(4, 4, file, 0, base + 1, 8, 0);
            let mut entered = begin(self, 3, 0);
            assert_eq!(self.fixture_register(fd, 1, 0, 0), Ok(0));
            assert_eq!(self.fixture_register(fd, 3, 0, 0), Ok(0));
            self.close(file).unwrap();
            assert_eq!(self.event(19, [0, 0, 0, 0, 0, 0]), Ok(file.into()));
            memory::mapping(215, [area, 8192, 0, 0, 0, 0]).unwrap();
            assert_eq!(
                memory::mapping(222, [area, 8192, 3, 0x100022, u64::MAX, 0]),
                Ok(area)
            );
            put(base, 42);
            assert!(matches!(entered.run(self), Progress::Ready(Ok(3))));
            cq(2, 102, 7, 0);
            cq(3, 103, 7, 0);
            cq(4, 104, -14, 0);
            let mut observed = [0; 8];
            pin.read_into(0, &mut observed).unwrap();
            assert_eq!(u64::from_le_bytes(observed), 0x8080706050403020);
            assert_eq!(get(base), 42);
            memory::mapping(215, [area, 8192, 0, 0, 0, 0]).unwrap();

            self.pipe(meta, 0).unwrap();
            let rd = get(meta) as u32;
            let wr = (get(meta) >> 32) as u32;
            put(out, 0);
            sq(5, 23 | (4 << 8), wr, 0, src, 8, 0);
            sq(6, 22 | (4 << 8), rd, 0, out, 12, 0);
            sq(7, 0, 0, 0, 0, 0, 0);
            run(self, 3);
            cq(5, 105, 8, 0);
            cq(6, 106, 8, 0);
            cq(7, 107, -125, 0);
            assert_eq!(get(out), value);
            // The empty pipe releases its selection. The following write
            // wakes the read in the same pass, consuming exactly one bid.
            put(out, 0);
            sq(8, 31 | (4 << 8), 1, 19, out, 8, 0);
            group(8);
            sq(9, 22 | (32 << 8), rd, 0, 0, 8, 0);
            group(9);
            run(self, 2);
            cq(8, 108, 0, 0);
            assert_eq!(pages.load_word(68), 9);
            assert!(ring.state.borrow().provided.idle());
            sq(10, 23, wr, 0, src, 8, 0);
            run(self, 1);
            cq(9, 110, 8, 0);
            cq(10, 109, 8, 1 | (19 << 16));
            assert_eq!(get(out), value);
            sq(11, 22 | (32 << 8), rd, 0, 0, 8, 0);
            group(11);
            sq(12, 22, rd, 0, out, 8, 8);
            sq(13, 22, rd, 0, out, 8, 0x80000000);
            run(self, 3);
            cq(11, 111, -105, 0);
            cq(12, 112, -11, 0);
            cq(13, 113, -95, 0);
            self.close(rd).unwrap();
            self.close(wr).unwrap();

            put(src, 17);
            sq(14, 22, file, 0, out, 8, 0);
            sq(15, 23, file, 0, src, 8, 0);
            run(self, 2);
            cq(14, 115, 8, 0);
            cq(15, 114, 8, 0);
            assert_eq!(get(out), 17);
            self.socket_create(199, [1, 1, 0, meta, 0, 0]).unwrap();
            let a = get(meta) as u32;
            let b = (get(meta) >> 32) as u32;
            put(out, 0);
            sq(16, 22, a, 0, out, 8, 0);
            sq(17, 23, b, 0, src, 8, 0);
            run(self, 2);
            cq(16, 117, 8, 0);
            cq(17, 116, 8, 0);
            assert_eq!(get(out), 17);
            assert!(self.ring_work.is_empty());
            // A linked source is looked up after its predecessor, even
            // when unregister races the gap between submission and issue.
            put(meta, file.into());
            assert_eq!(self.fixture_register(fd, 2, meta, 1), Ok(0));
            sq(18, 4 << 8, 0, 0, 0, 0, 0);
            sq(19, 54 | (1 << 8), 0, 0, 0, 0, 0);
            let mut entered = begin(self, 2, 0);
            assert_eq!(self.fixture_register(fd, 3, 0, 0), Ok(0));
            assert!(matches!(entered.run(self), Progress::Ready(Ok(2))));
            cq(18, 118, 0, 0);
            cq(19, 119, -9, 0);
            assert!(self.ring_work.is_empty());
            // The accepted IN_ROOT directory, name and open_how survive
            // close, numeric reuse and mutation of both user buffers.
            memory::store(meta, b"/usr\0").unwrap();
            let Ok(Outcome::Ready(Ok(dir))) =
                self.open(false, [CWD.into(), meta, O_PATH.into(), 0, 0, 0])
            else {
                panic!()
            };
            memory::store(meta, b"/bin/probe\0").unwrap();
            memory::store(meta + 32, &[0; 24]).unwrap();
            put(meta + 48, 16);
            sq(20, 28, dir as u32, meta + 32, meta, 24, 0);
            sq(21, 21, dir as u32, meta + 256, meta + 1, 0x7ff, 0);
            let mut entered = begin(self, 2, 0);
            self.close(dir as u32).unwrap();
            assert_eq!(self.event(19, [0; 6]), Ok(dir));
            memory::store(meta, &[0xff; 64]).unwrap();
            assert!(matches!(entered.run(self), Progress::Ready(Ok(2))));
            let opened = pages.load_word(pages.layout.cqes() + 16 * 20 + 8);
            let Object::Node(id) = self.slot(opened).unwrap().open.object else {
                panic!()
            };
            cq(20, 120, opened as i32, 0);
            cq(21, 121, 0, 0);
            assert_eq!(get(meta + 256 + 32), self.root.number(id));
            self.close(opened).unwrap();
            self.close(dir as u32).unwrap();
            memory::store(meta + 256, &[0; 256]).unwrap();
            for n in [file, a, b, fd] {
                self.close(n).unwrap();
            }
            memory::store(meta, &[0; 192]).unwrap();
            return;
        }
        let zero = meta + 4096 - 8;
        memory::store(zero, &[0; 16]).unwrap();
        sq(0, 11 | (4 << 8), 0, 0, zero, 1, 32);
        sq(1, 0, 0, 0, 0, 0, 0);
        run(self, 2);
        cq(0, 100, -62, 0);
        cq(1, 101, 0, 0);

        let ev = self.event(19, [0, 0x800, 0, 0, 0, 0]).unwrap() as u32;
        let original = self.slot(ev).unwrap().open.clone();
        let Object::Event(counter) = &original.object else {
            unreachable!()
        };
        sq(2, 6, ev, 0, 0, 1, 1);
        // A different ring can own an otherwise identical poll record.
        // Cancelling the first ring cannot complete this peer.
        let peer_fd = self.create_ring(2, params, |_| Ok(())).unwrap() as u32;
        let peer_open = self.slot(peer_fd).unwrap().open.clone();
        let Object::Ring(peer) = &peer_open.object else {
            unreachable!()
        };
        let base = peer.pages.layout.ring_bytes() as usize;
        for (at, n) in [(0, 6), (4, ev), (28, 1), (32, 102)] {
            peer.pages.store_word(base + at, n);
        }
        peer.pages.store_word(4, 1);
        let peer_enter = self
            .ring_enter(
                [peer_fd.into(), 1, 0, 0, 0, 0],
                Wait {
                    minimum: None,
                    deadline: None,
                    timeouts: 0,
                },
            )
            .unwrap();
        assert!(matches!(self.drive(peer_enter), Outcome::Ready(Ok(1))));
        self.close(peer_fd).unwrap();
        let mut waiting = begin(self, 1, 1);
        assert!(matches!(waiting.run(self), Progress::Wait));
        self.close(ev).unwrap();
        assert_eq!(self.event(19, [0, 0x800, 0, 0, 0, 0]), Ok(ev.into()));
        // A later producer advances SQ tail while this wait owns no SQEs.
        sq(3, 14, ev, 0, 102, 6, 2 | 16 | 32);
        counter.completion();
        assert!(matches!(waiting.run(self), Progress::Ready(Ok(1))));
        assert_eq!(pages.load_word(0), 3);
        cq(2, 102, 1, 2);
        run(self, 1);
        cq(3, 103, -2, 0);
        sq(4, 14, 0, 0, 102, 6, 16 | 32);
        run(self, 1);
        cq(4, 102, -125, 0);
        cq(5, 104, 0, 0);

        sq(5, 6 | (4 << 8), ev, 0, 0, 0, 1);
        sq(6, 15, 0, 0, zero, 1, 0);
        run(self, 2);
        cq(6, 105, -125, 0);
        cq(7, 106, -62, 0);
        sq(7, 11, 0, 2, zero, 1, 64);
        run(self, 1);
        cq(8, 107, -62, 2);
        cq(9, 107, -62, 0);

        // The task owns outstanding work even after both numbers close.
        sq(8, 6, ev, 0, 0, 0, 1);
        run(self, 1);
        assert_eq!(self.ring_work.len(), 2);
        assert_eq!(peer.pages.load_word(68), 0);
        self.close(ev).unwrap();
        self.close(fd).unwrap();
        self.cancel_ring_work(crate::schedule::slot());
        assert!(self.ring_work.is_empty());
        cq(10, 108, -125, 0);
        assert_eq!(peer.pages.load_word(68), 1);
        assert_eq!(
            peer.pages.load_word(peer.pages.layout.cqes() + 8),
            (-125i32) as u32
        );
        assert!(ring.state.borrow().queue.active.is_empty());
    }
}
