// SPDX-License-Identifier: GPL-3.0-or-later
use super::tests::{add, cq, enter, setup, sqe};
use super::*;
use trames_memory::{CpuMemory, Permissions, PAGE_SIZE};

fn header(m: &mut Memory, words: [u64; 4]) {
    for (i, v) in words.into_iter().enumerate() {
        m.write_array(0x1000 + 8 * i as u64, v.to_le_bytes())
            .unwrap();
    }
}
fn call(l: &mut Linux, m: &mut Memory, fd: u32, op: u64) -> Result<u64> {
    l.uring_register([fd as u64, op, 0x1000, 32, 0, 0], m)
}

#[test]
fn sparse_last_slots_and_failed_fget_retire_only_detached_files() {
    let (mut l, mut m, fd, r) = setup(4);
    l.vfs.set_descriptor_limit(1 << 20);
    let event = l.vfs.eventfd(1, 0).unwrap();
    let last = (1 << 20) - 1;
    header(&mut m, [1 << 32 | 1 << 20, 0, 0, 0]);
    assert_eq!(call(&mut l, &mut m, fd, 13), Ok(0));
    m.write_array(0x2000, event.to_le_bytes()).unwrap();
    m.write_array(0x2004, event.to_le_bytes()).unwrap();
    m.write_array(0x2100, 30u64.to_le_bytes()).unwrap();
    m.write_array(0x2108, 31u64.to_le_bytes()).unwrap();
    header(&mut m, [last - 1, 0x2000, 0x2100, 2]);
    assert_eq!(call(&mut l, &mut m, fd, 14), Ok(2));
    l.vfs.close(event).unwrap();
    // A bad pointer after an accepted prefix must not discard that prefix.
    m.write_array(0x4ffc, (-1i32).to_le_bytes()).unwrap();
    header(&mut m, [last - 1, 0x4ffc, 0, 2]);
    assert_eq!(call(&mut l, &mut m, fd, 14), Ok(1));
    assert_eq!(cq(&mut m, &r), (30, 0));
    assert_eq!(
        r.state
            .lock()
            .unwrap()
            .files
            .as_ref()
            .unwrap()
            .values()
            .count(),
        1
    );
    header(&mut m, [last, 0x2000, 0, 1]);
    assert_eq!(call(&mut l, &mut m, fd, 14), Err(Errno(9)));
    assert_eq!(cq(&mut m, &r), (31, 0));
    assert_eq!(
        r.state
            .lock()
            .unwrap()
            .files
            .as_ref()
            .unwrap()
            .values()
            .count(),
        0
    );
    header(&mut m, [u32::MAX as u64, 0, 0, 1]);
    assert_eq!(call(&mut l, &mut m, fd, 14), Err(Errno(75)));
}

#[test]
fn resource_tags_follow_last_accepted_io_on_completion_or_task_cancel() {
    for cancel in [false, true] {
        let (mut l, mut m, fd, r) = setup(8);
        let [reader, writer] = l.vfs.pipe(0).unwrap();
        m.write_array(0x2000, reader.to_le_bytes()).unwrap();
        m.write_array(0x2100, 41u64.to_le_bytes()).unwrap();
        header(&mut m, [1, 0, 0x2000, 0x2100]);
        assert_eq!(call(&mut l, &mut m, fd, 13), Ok(0));
        m.write_array(0x2000, 0x4000u64.to_le_bytes()).unwrap();
        m.write_array(0x2008, 2u64.to_le_bytes()).unwrap();
        m.write_array(0x2100, 42u64.to_le_bytes()).unwrap();
        assert_eq!(call(&mut l, &mut m, fd, 15), Ok(0));
        for i in 0..2u64 {
            let mut read = sqe(4, 0, i + 1);
            read[1] = 1;
            read[16..24].copy_from_slice(&(0x4000 + i).to_le_bytes());
            put(&mut read, 24, 1);
            add(&mut m, &r, read);
        }
        enter(&mut l, &mut m, fd, 2);
        assert_eq!(r.state.lock().unwrap().pending.len(), 2);
        for op in [1, 3] {
            assert_eq!(l.uring_register([fd as u64, op, 0, 0, 0, 0], &mut m), Ok(0));
        }
        l.vfs.close(reader).unwrap();
        assert_eq!(r.cq_ready(), 0);
        if cancel {
            l.cancel_uring(&mut m, 7);
        } else {
            for byte in [b'a', b'b'] {
                l.vfs.write(writer, &[byte]).unwrap();
                l.progress_uring(&mut m, 7);
                if byte == b'a' {
                    assert_eq!(r.cq_ready(), 1);
                }
            }
            assert_eq!(m.read_array::<2>(0x4000).unwrap(), *b"ab");
        }
        let result = if cancel { -125 } else { 1 };
        assert_eq!(r.cq_ready(), 4);
        assert_eq!(cq(&mut m, &r), (1, result));
        assert_eq!(cq(&mut m, &r), (2, result));
        assert_eq!(cq(&mut m, &r), (41, 0));
        assert_eq!(cq(&mut m, &r), (42, 0));
        assert_eq!(r.cq_ready(), 0);
    }
}

#[test]
fn memlock_charges_user_across_rings_and_returns_pages_on_last_pin() {
    let mut l = Linux::new(0x100000);
    l.vfs.credentials.caps.effective &= !(1 << trames_vfs::capabilities::IPC_LOCK);
    l.vfs.memory_resource_limits().set(8, 2 * PAGE_SIZE);
    let (a, ring) = l.vfs.uring_create(2, 4).unwrap();
    let (b, _) = l.vfs.uring_create(2, 4).unwrap();
    let mut m = Memory::default();
    m.map(0x1000, 4 * PAGE_SIZE, Permissions::RW).unwrap();
    m.write_array(0x1000, 0x2fffu64.to_le_bytes()).unwrap();
    m.write_array(0x1008, 2u64.to_le_bytes()).unwrap();
    let reg = |fd: u32| [fd as u64, 0, 0x1000, 1, 0, 0];
    assert_eq!(l.uring_register(reg(a), &mut m), Ok(0));
    let pin = ring
        .state
        .lock()
        .unwrap()
        .buffers
        .as_ref()
        .unwrap()
        .get(0)
        .unwrap()
        .clone();
    assert_eq!(l.uring_register(reg(b), &mut m), Err(Errno(12)));
    assert_eq!(l.uring_register([a as u64, 1, 0, 0, 0, 0], &mut m), Ok(0));
    assert_eq!(l.uring_register(reg(b), &mut m), Err(Errno(12)));
    drop(pin);
    assert_eq!(l.uring_register(reg(b), &mut m), Ok(0));
    assert_eq!(l.uring_register([b as u64, 1, 0, 0, 0, 0], &mut m), Ok(0));
    l.vfs.memory_resource_limits().set(8, PAGE_SIZE);
    assert_eq!(l.uring_register(reg(b), &mut m), Err(Errno(12)));
}

#[test]
fn tag_notifications_share_cq_overflow_and_eventfd_without_partial_registration() {
    let (mut l, mut m, fd, r) = setup(1);
    let event = l.vfs.eventfd(0, 0).unwrap();
    m.write_array(0x2000, event.to_le_bytes()).unwrap();
    assert_eq!(
        l.uring_register([fd as u64, 4, 0x2000, 1, 0, 0], &mut m),
        Ok(0)
    );
    for i in 0..4u64 {
        m.write_array(0x2000 + 4 * i, event.to_le_bytes()).unwrap();
        m.write_array(0x2100 + 8 * i, (50 + i).to_le_bytes())
            .unwrap();
    }
    header(&mut m, [4, 0, 0x2000, 0x2100]);
    m.write_array(0x200c, (-1i32).to_le_bytes()).unwrap();
    assert_eq!(call(&mut l, &mut m, fd, 13), Err(Errno(22)));
    assert_eq!(r.cq_ready(), 0);
    assert!(r.state.lock().unwrap().files.is_none());
    m.write_array(0x200c, event.to_le_bytes()).unwrap();
    assert_eq!(call(&mut l, &mut m, fd, 13), Ok(0));
    assert_eq!(l.uring_register([fd as u64, 3, 0, 0, 0, 0], &mut m), Ok(0));
    for i in 0..2 {
        if i != 0 {
            enter(&mut l, &mut m, fd, 0);
        }
        assert_eq!(r.cq_ready(), 2);
        assert_eq!(l.vfs.read(event, 8).unwrap(), 2u64.to_le_bytes());
        assert_eq!(cq(&mut m, &r), (53 - 2 * i, 0));
        assert_eq!(cq(&mut m, &r), (52 - 2 * i, 0));
    }
    assert_eq!(r.load_queue(16), 0);
}

#[test]
fn descriptor_regions_and_fixed_pins_share_user_budget_and_retain_mapped_aliases() {
    let mut l = Linux::new(0x100000);
    l.vfs.credentials.caps.effective &= !(1 << trames_vfs::capabilities::IPC_LOCK);
    l.vfs.memory_resource_limits().set(8, 2 * PAGE_SIZE);
    let (a, r) = l.vfs.uring_create(2, 4).unwrap();
    let (b, _) = l.vfs.uring_create(2, 4).unwrap();
    let mut m = Memory::default();
    m.map(0x1000, 4 * PAGE_SIZE, Permissions::RW).unwrap();
    let reg = |fd: u32, op| [u64::from(fd), op, 0x1000, 1, 0, 0];
    header(&mut m, [0x2000, 1, 0, 0]);
    assert_eq!(l.uring_register(reg(a, 22), &mut m), Ok(0));
    assert!(l
        .vfs
        .mapping_pages(a, 0x8000_0000, PAGE_SIZE, true, true)
        .is_err());
    header(&mut m, [0, 1 << 48 | 1 << 32 | 512, 0, 0]);
    assert_eq!(l.uring_register(reg(b, 22), &mut m), Err(Errno(12)));
    assert_eq!(l.uring_register(reg(a, 0), &mut m), Err(Errno(14)));
    header(&mut m, [0x2000, 1, 0, 0]);
    assert_eq!(l.uring_register(reg(a, 23), &mut m), Ok(0));
    assert!(r.state.lock().unwrap().provided.is_empty());
    header(&mut m, [0, 1 << 48 | 1 << 32 | 512, 0, 0]);
    assert_eq!(l.uring_register(reg(b, 22), &mut m), Ok(0));
    let off = 0x8001_0000;
    assert!(matches!(
        l.vfs.mapping_pages(b, off, PAGE_SIZE, true, true),
        Err(Errno(14))
    ));
    assert!(matches!(
        l.vfs
            .mapping_pages(b, off + (1 << 32), 2 * PAGE_SIZE, true, true),
        Err(Errno(12))
    ));
    let longer = l
        .vfs
        .mapping_pages(b, off, 3 * PAGE_SIZE, true, true)
        .unwrap();
    m.map_backed(0x6000, longer, true, Permissions::RW, false)
        .unwrap();
    assert!(matches!(
        m.read_array::<1>(0x8000),
        Err(trames_memory::MemoryError::Bus(_))
    ));
    let private = l
        .vfs
        .mapping_pages(b, off, 2 * PAGE_SIZE, false, true)
        .unwrap();
    m.map_backed(0x9000, private, false, Permissions::RW, false)
        .unwrap();
    {
        let mut view = m.parallel_view(&mut Default::default()).unwrap();
        view.write(0x6000, b"one").unwrap();
        assert_eq!(view.read_array::<3>(0x9000).unwrap(), *b"one");
        view.write(0x9000, b"two").unwrap();
        assert_eq!(view.read_array::<3>(0x6000).unwrap(), *b"one");
    }
    m.commit_parallel().unwrap();
    assert_eq!(m.read_array::<3>(0x6000).unwrap(), *b"one");
    assert_eq!(m.read_array::<3>(0x9000).unwrap(), *b"two");
    let pages = l
        .vfs
        .mapping_pages(b, off, 2 * PAGE_SIZE, true, true)
        .unwrap();
    let alias = l
        .vfs
        .mapping_pages(b, off, 2 * PAGE_SIZE, true, true)
        .unwrap();
    pages[1].write(0, b"old").unwrap();
    let mut bytes = [0; 3];
    alias[1].read(0, &mut bytes).unwrap();
    assert_eq!(bytes, *b"old");
    header(&mut m, [0x3000, 1, 0, 0]);
    assert_eq!(l.uring_register(reg(a, 0), &mut m), Err(Errno(12)));
    header(&mut m, [0, 1 << 32, 0, 0]);
    assert_eq!(l.uring_register(reg(b, 23), &mut m), Ok(0));
    assert!(l
        .vfs
        .mapping_pages(b, off, 2 * PAGE_SIZE, true, true)
        .is_err());
    header(&mut m, [0x3000, 1, 0, 0]);
    assert_eq!(l.uring_register(reg(a, 0), &mut m), Ok(0));
    alias[1].read(0, &mut bytes).unwrap();
    assert_eq!(bytes, *b"old");
}

#[test]
fn cloned_buffers_share_one_charge_and_retire_only_the_replaced_tag() {
    let mut l = Linux::new(0x100000);
    l.vfs.credentials.caps.effective &= !(1 << trames_vfs::capabilities::IPC_LOCK);
    l.vfs.memory_resource_limits().set(8, 2 * PAGE_SIZE);
    let mut m = Memory::default();
    m.map(0x1000, 4 * PAGE_SIZE, Permissions::RW).unwrap();
    let (a, src) = l.vfs.uring_create(2, 4).unwrap();
    let (b, dst) = l.vfs.uring_create(2, 4).unwrap();
    for (fd, base, tag) in [(a, 0x3000u64, 41u64), (b, 0x4000, 42)] {
        header(&mut m, [1, 0, 0x2000, 0x2100]);
        m.write_array(0x2000, base.to_le_bytes()).unwrap();
        m.write_array(0x2008, 4u64.to_le_bytes()).unwrap();
        m.write_array(0x2100, tag.to_le_bytes()).unwrap();
        call(&mut l, &mut m, fd, 15).unwrap();
    }
    let reg = |fd: u32, op| [fd as u64, op, 0x1000, 1, 0, 0];
    header(&mut m, [u64::from(a) | (2 << 32), 0, 0, 0]);
    assert_eq!(l.uring_register(reg(b, 30), &mut m), Ok(0));
    assert_eq!(dst.cq_ready(), 1);
    assert_eq!(u64::from_le_bytes(dst.read_queue(dst.layout.cqes())), 42);
    assert_eq!(src.cq_ready(), 0);
    assert_eq!(l.uring_register([a as u64, 1, 0, 0, 0, 0], &mut m), Ok(0));
    assert_eq!(src.cq_ready(), 1);
    assert_eq!(u64::from_le_bytes(src.read_queue(src.layout.cqes())), 41);
    let pin = dst
        .state
        .lock()
        .unwrap()
        .buffers
        .as_ref()
        .unwrap()
        .get(0)
        .unwrap()
        .clone();
    m.unmap(0x3000, PAGE_SIZE).unwrap();
    m.map(0x3000, PAGE_SIZE, Permissions::RW).unwrap();
    pin.write(0, b"keep").unwrap();
    assert_eq!(m.read_array::<4>(0x3000).unwrap(), [0; 4]);
    assert_eq!(pin.read_array::<4>(0).unwrap(), *b"keep");
    assert_eq!(l.uring_register([b as u64, 1, 0, 0, 0, 0], &mut m), Ok(0));
    assert_eq!(dst.cq_ready(), 1);
    l.vfs.memory_resource_limits().set(8, PAGE_SIZE);
    header(&mut m, [0x4000, 4, 0, 0]);
    assert_eq!(l.uring_register(reg(a, 0), &mut m), Err(Errno(12)));
    drop(pin);
    assert_eq!(l.uring_register(reg(a, 0), &mut m), Ok(0));
}
#[test]
fn buffer_clone_rejects_another_mm_or_user_and_opposite_lock_orders_make_progress() {
    use trames_kernel::files::uring::registered::CloneBuffers;
    let (mut l, mut m, a, src) = setup(4);
    header(&mut m, [0x4000, 16, 0, 0]);
    l.uring_register([a as u64, 0, 0x1000, 1, 0, 0], &mut m)
        .unwrap();
    let create = |l: &mut Linux, m: &mut Memory| {
        m.write(0x1000, &[0; 120]).unwrap();
        l.uring_setup([4, 0x1000, 0, 0, 0, 0], m).unwrap()
    };
    let b = create(&mut l, &mut m);
    let dst = l.vfs.uring(b as u32).unwrap();
    let mut child = m.try_fork().unwrap();
    let c = create(&mut l, &mut child);
    header(&mut child, [a as u64, 0, 0, 0]);
    assert_eq!(
        l.uring_register([c, 30, 0x1000, 1, 0, 0], &mut child),
        Err(Errno(22))
    );
    l.vfs.credentials.caps.effective &= !(1 << trames_vfs::capabilities::IPC_LOCK);
    l.vfs.credentials.uid = 1001;
    let other = create(&mut l, &mut m);
    header(&mut m, [a as u64, 0, 0, 0]);
    assert_eq!(
        l.uring_register([other, 30, 0x1000, 1, 0, 0], &mut m),
        Err(Errno(22))
    );
    assert_eq!(l.uring_register([b, 30, 0x1000, 1, 0, 0], &mut m), Ok(0));
    let mut bytes = [0; 32];
    bytes[4] = 2;
    let spec = CloneBuffers::decode(&bytes, true).unwrap();
    let start = std::sync::Barrier::new(2);
    let copy = |dst: &Arc<Uring>, src: &Arc<Uring>| {
        start.wait();
        for _ in 0..500 {
            assert_eq!(dst.clone_buffers(src, &spec), Ok(0));
        }
    };
    std::thread::scope(|scope| {
        scope.spawn(|| copy(&dst, &src));
        copy(&src, &dst);
    });
}
#[test]
fn ring_handles_are_task_local_released_on_exit_and_rollback_failed_copyout() {
    let (mut l, mut m, fd, ring) = setup(4);
    let weak = Arc::downgrade(&ring);
    m.unmap(0x10000, ring.ring_bytes).unwrap();
    m.unmap(0x20000, ring.sqe_bytes).unwrap();
    drop(ring);
    let args = [fd as u64, 20, 0x2ff0, 2, 0, 0];
    for at in [0x2ff0, 0x3000] {
        m.write_array(at, u32::MAX.to_le_bytes()).unwrap();
        m.write_array(at + 8, u64::from(fd).to_le_bytes()).unwrap();
    }
    m.protect(0x3000, PAGE_SIZE, Permissions::R).unwrap();
    assert_eq!(l.uring_register_for(args, &mut m, 7), Ok(1));
    assert_eq!(m.read_u64(0x2ff0).unwrap(), 0);
    let actor = l.uring_actor_root().get().unwrap().clone();
    assert!(matches!(actor.registered_ring(7, 1), Err(Errno(9))));
    assert!(matches!(actor.registered_ring(8, 0), Err(Errno(22))));
    l.vfs.close(fd).unwrap();
    let replacement = l.vfs.eventfd(0, 0).unwrap();
    assert_eq!(replacement, fd);
    assert!(weak.upgrade().is_some());
    assert_eq!(
        l.uring_enter([0, 0, 0, 16, 0, 0], &mut m, None, 7),
        Ok((0, true))
    );
    l.cancel_uring(&mut m, 7);
    assert!(matches!(actor.registered_ring(7, 0), Err(Errno(22))));
    assert!(weak.upgrade().is_none());
}
