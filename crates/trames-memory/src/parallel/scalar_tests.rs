// SPDX-License-Identifier: GPL-3.0-or-later
//! Observable version consumers and the first-monitor handoff.
use super::*;
use std::sync::mpsc;
const BASE: u64 = 0x40000;
fn memory() -> Memory {
    let mut m = Memory::default();
    m.map(BASE, 32 * PAGE_SIZE, Permissions::RW).unwrap();
    m
}
#[test]
fn unmonitored_data_writes_keep_dirty_bytes_without_a_version_rmw() {
    let mut m = memory();
    let mut v = m.parallel_view(&mut Registry::default()).unwrap();
    v.write_array(BASE, 1u64.to_le_bytes()).unwrap();
    let before = v
        .frame(BASE, Access::Read)
        .unwrap()
        .bytes
        .instruction_revision();
    for i in 2u64..128 {
        v.write_array(BASE, i.to_le_bytes()).unwrap();
    }
    let frame = v.frame(BASE, Access::Read).unwrap();
    let after = frame.bytes.instruction_revision();
    if crate::acceleration::lazy_versions() {
        assert_eq!(after, before);
    } else {
        assert_ne!(after, before);
    }
    assert_eq!(v.read_array::<8>(BASE), Ok(127u64.to_le_bytes()));
    assert_ne!(frame.bytes.dirty.load(Ordering::Relaxed), 0);
    // Public native slice writes retain the existing SharedPage version API.
    frame
        .bytes
        .mutable()
        .unwrap()
        .with_write(0, 8, |bytes| bytes.copy_from_slice(&128u64.to_le_bytes()));
    assert_ne!(frame.bytes.instruction_revision(), after);
    drop(v);
    m.commit_parallel().unwrap();
    assert_eq!(m.read_u64(BASE).unwrap(), 128);
}
#[test]
fn backed_data_keeps_its_actual_byte_version_consumer() {
    let backing = SharedAnonymousPages::default().mapping(1).pop().unwrap();
    let mut m = Memory::default();
    m.map_backed(BASE, vec![backing.clone()], true, Permissions::RW, false)
        .unwrap();
    let mut v = m.parallel_view(&mut Registry::default()).unwrap();
    let before = backing.version();
    v.write_array(BASE, 41u64.to_le_bytes()).unwrap();
    assert_ne!(
        backing.version(),
        before,
        "non-executable backing still observes byte changes"
    );
    assert_eq!(v.read_array::<8>(BASE), Ok(41u64.to_le_bytes()));
}
#[test]
fn first_monitor_waits_for_the_writer_and_later_aba_invalidates_it() {
    let mut m = memory();
    let mut writer = m.parallel_view(&mut Registry::default()).unwrap();
    writer.write_array(BASE, 0u64.to_le_bytes()).unwrap();
    let mut reader = writer.clone();
    let frame = writer.frame(BASE, Access::Write).unwrap();
    let mut held = writer.frame_guard(frame, 0, 8);
    let (started_tx, started_rx) = mpsc::channel();
    let (token_tx, token_rx) = mpsc::channel();
    let (finish_tx, finish_rx) = mpsc::channel();
    let reader = std::thread::spawn(move || {
        started_tx.send(()).unwrap();
        let mut value = [0; 8];
        let token = reader.exclusive_read(BASE, &mut value).unwrap();
        assert_eq!(value, 42u64.to_le_bytes());
        token_tx.send(token).unwrap();
        finish_rx.recv().unwrap();
        assert!(
            !reader
                .exclusive_write(BASE, &43u64.to_le_bytes(), Some(token))
                .unwrap()
        );
    });
    started_rx.recv().unwrap();
    assert!(!held.has_reservations_in(1));
    held.write(0, 8).copy_from_slice(&42u64.to_le_bytes());
    writer.changed(frame, &mut held, 0, 8);
    drop(held);
    token_rx.recv().unwrap();
    writer.write_array(BASE, 43u64.to_le_bytes()).unwrap();
    writer.write_array(BASE, 42u64.to_le_bytes()).unwrap();
    finish_tx.send(()).unwrap();
    reader.join().unwrap();
    assert_eq!(writer.read_array::<8>(BASE), Ok(42u64.to_le_bytes()));
}
#[test]
fn access_facts_stay_in_the_first_frame_cache_line() {
    for offset in [
        std::mem::offset_of!(Frame, bytes),
        std::mem::offset_of!(Frame, charge),
        std::mem::offset_of!(Frame, base),
        std::mem::offset_of!(Frame, root_frame),
        std::mem::offset_of!(Frame, permissions),
        std::mem::offset_of!(Frame, private_access),
        std::mem::offset_of!(Frame, has_backing),
    ] {
        assert!(offset < 64);
    }
}

#[test]
fn a_monitor_does_not_add_version_rmw_to_unrelated_regions() {
    let mut m = memory();
    let mut v = m.parallel_view(&mut Registry::default()).unwrap();
    v.write_array(BASE, 7u64.to_le_bytes()).unwrap();
    let mut old = [0; 8];
    let token = v.exclusive_read(BASE, &mut old).unwrap();
    let before = v
        .frame(BASE, Access::Read)
        .unwrap()
        .bytes
        .instruction_revision();
    v.write_array(BASE + 64, 9u64.to_le_bytes()).unwrap();
    let after = v
        .frame(BASE, Access::Read)
        .unwrap()
        .bytes
        .instruction_revision();
    if crate::acceleration::lazy_versions() {
        assert_eq!(after, before);
    }
    assert!(
        v.exclusive_write(BASE, &8u64.to_le_bytes(), Some(token))
            .unwrap()
    );
    assert_eq!(v.read_array::<8>(BASE + 64), Ok(9u64.to_le_bytes()));
}
