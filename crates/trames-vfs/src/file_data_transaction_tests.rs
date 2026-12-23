// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;

#[test]
fn suspended_plain_file_transaction_declines_direct_writes_and_retains_its_actual_wait() {
    let file = PlainFile::new(Bytes::Memory(b"base".to_vec(), None));
    let lease = file.begin_transaction().unwrap().unwrap();
    let scope = crate::resource_io::Scope::enter();
    assert_eq!(file.write_at(0, b"late"), Err(Errno(11)));
    let pending = scope.finish().unwrap();
    assert_eq!(pending.progress, 0);
    assert!(!pending.wait.ready());
    let mut cache = DiskReadCache::default();
    assert!(file.write_local(0, b"late", false, &mut cache).is_none());
    assert_eq!(
        file.epoch_read_at(0, 4, &mut cache).unwrap().unwrap(),
        b"base"
    );
    let scope = crate::resource_io::Scope::enter();
    assert_eq!(file.truncate(0), Err(Errno(11)));
    assert!(scope.finish().is_some());
    {
        let _owner = lease.enter();
        assert_eq!(file.write_at(0, b"part"), Ok(4));
        assert_eq!(file.read_at(0, 4, None).unwrap(), b"part");
    }
    let other = PlainFile::new(Bytes::Memory(Vec::new(), None));
    assert_eq!(other.write_at(0, b"independent"), Ok(11));
    {
        let _writeback = trames_shared::FileTransactionScope::writeback();
        assert_eq!(file.write_at(0, b"page"), Ok(4));
    }
    assert!(!pending.wait.ready());
    drop(lease);
    assert!(pending.wait.ready());
    assert_eq!(file.read_at(0, 4, None).unwrap(), b"page");
}

#[test]
fn group_lookup_can_reenter_metadata_and_must_use_the_final_gid() {
    let file = PlainFile::new(Bytes::Memory(Vec::new(), None));
    let before = FileMeta {
        mode: 0o2640,
        gid: 1,
        times: Default::default(),
    };
    file.activate(before);
    let calls = core::cell::Cell::new(0);
    let result = file
        .modified(false, |gid| {
            calls.set(calls.get() + 1);
            assert_eq!(file.metadata().unwrap().gid, gid);
            if gid == 1 {
                file.patch_metadata(before, FileMeta { gid: 2, ..before });
            }
            gid == 1
        })
        .unwrap();
    assert_eq!(calls.get(), 2);
    assert_eq!((result.gid, result.mode), (2, 0o640));
}

#[test]
fn speculative_read_declines_a_writer_without_taking_the_file_position() {
    let file = PlainFile::new(Bytes::Memory(b"abc".to_vec(), None));
    let borrowed = file.bytes.write().unwrap();
    assert!(file.register_read().is_none());
    assert!(file
        .epoch_read_at(0, 1, &mut DiskReadCache::default())
        .is_none());
    let length = file.logical_size();
    assert_eq!(length.load(Ordering::Relaxed), 3);
    drop(borrowed);
    let lease = file.register_read().unwrap();
    file.write_at(3, b"d").unwrap();
    assert_eq!(length.load(Ordering::Relaxed), 4);
    file.truncate(1).unwrap();
    assert_eq!(length.load(Ordering::Relaxed), 1);
    drop(lease);
}
