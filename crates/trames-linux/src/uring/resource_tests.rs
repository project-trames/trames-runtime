// SPDX-License-Identifier: GPL-3.0-or-later
use super::tests::{add, cq, enter, setup, sqe};
use super::*;
use trames_memory::{Permissions, PAGE_SIZE};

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
