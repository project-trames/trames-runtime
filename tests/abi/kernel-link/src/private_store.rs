// SPDX-License-Identifier: GPL-3.0-or-later
//! Exercise the actual storage cursor on both freestanding targets. No
//! filesystem or thread API is needed for an admitted journal write.
use crate::{resource_io::host_errno, Errno};
use alloc::{boxed::Box, sync::Arc};
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use trames_shared::io::{self, Seek, SeekFrom, Write};

#[path = "../../../../crates/trames-vfs/src/storage/log_file.rs"]
mod log_file;
use provider::{Key, Stage};
use trames_vfs::disk_provider as provider;

#[derive(Default)]
struct Device {
    size: AtomicU64,
    fail_seek: AtomicBool,
    fail_write: AtomicBool,
    fail_flush: AtomicBool,
}
struct File(Arc<Device>, u64);
impl Write for File {
    fn write(&mut self, input: &[u8]) -> io::Result<usize> {
        // Limit every transfer and fail the second write on demand.
        if self.1 == 5 && self.0.fail_write.swap(false, Relaxed) {
            return Err(io::ErrorKind::StorageFull.into());
        }
        let count = input.len().min(2);
        self.1 += count as u64;
        self.0.size.fetch_max(self.1, Relaxed);
        Ok(count)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
impl Seek for File {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.1 = match pos {
            SeekFrom::End(0) => self.0.size.load(Relaxed),
            SeekFrom::Start(n) if !self.0.fail_seek.swap(false, Relaxed) => n,
            _ => return Err(io::ErrorKind::InvalidInput.into()),
        };
        Ok(self.1)
    }
}
impl provider::RecordIo for File {
    fn set_len(&self, len: u64) -> io::Result<()> {
        self.0.size.store(len, Relaxed);
        Ok(())
    }
    fn sync_all(&self) -> io::Result<()> {
        if self.0.fail_flush.swap(false, Relaxed) {
            return Err(io::ErrorKind::StorageFull.into());
        }
        Ok(())
    }
}
pub fn check() {
    for key in [
        Key::Data(0),
        Key::Grant(u64::MAX),
        Key::PendingGrant(7),
        Key::Staged(1, 2, Stage::New),
        Key::Staged(3, 4, Stage::Old),
        Key::Staged(5, 6, Stage::Publish),
    ] {
        let name = key.object_name().unwrap();
        assert_eq!(Key::parse_object(name.as_bytes()), Ok(key));
    }
    for name in [
        b"../manifest".as_slice(),
        b"000000000000000A.cap",
        b"0000000000000000.0000000000000000.dat",
    ] {
        assert_eq!(Key::parse_object(name), Err(Errno(22)));
    }
    let device = Arc::new(Device::default());
    device.size.store(3, Relaxed);
    device.fail_write.store(true, Relaxed);
    let open = || {
        let mut file = File(device.clone(), 0);
        let end = file.seek(SeekFrom::End(0)).unwrap();
        let mut log = log_file::LogFile::new(Box::new(file));
        log.positioned(provider::Position::Ready(end), true)
            .unwrap();
        assert_eq!(log.flush(), Ok(false));
        log
    };
    let mut journal = open();
    let write = |f: &mut dyn provider::RecordIo| io::write_record(f, b"abcd").1.map_err(host_errno);
    assert_eq!(journal.append(4, write), Err(Errno(28)));
    assert_eq!(device.size.load(Relaxed), 3);
    assert_eq!(journal.append(4, write), Ok(7));
    assert_eq!(device.size.load(Relaxed), 7);
    device.fail_flush.store(true, Relaxed);
    assert_eq!(journal.flush(), Err(Errno(28)));
    assert_eq!(journal.flush(), Ok(true));
    assert_eq!(journal.flush(), Ok(false));
    device.fail_seek.store(true, Relaxed);
    assert!(journal.clear().is_err() && journal.failed());
    assert_eq!(
        journal.append(4, |_| panic!("unsafe cursor")),
        Err(Errno(5))
    );
    assert_eq!(journal.flush(), Err(Errno(5)));
    drop(journal);
    let mut fresh = open();
    assert_eq!(fresh.append(4, write), Ok(4));
    assert_eq!(fresh.clear(), Ok(()));
    assert_eq!(device.size.load(Relaxed), 0);
}
