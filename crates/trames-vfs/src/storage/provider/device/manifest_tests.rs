// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use crate::storage::resource_tests::{physical::Local, Store as Volume};
use crate::{Vfs, AT_FDCWD};
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
use std::fs;

fn volume() -> Volume {
    let dir = Volume::new();
    let mut v = Vfs::open_disk(&dir.0, Default::default()).unwrap();
    v.import_file(b"/data", b"ok".to_vec()).unwrap();
    v.sync().unwrap();
    dir
}
fn local(dir: &Volume) -> Local {
    Local(Device::open(&dir.0, None, false).unwrap())
}
fn packet(id: u64, total: u64, at: u64) -> Request {
    Request {
        handle: id,
        args: [total, at, 1],
        ..Request::new(REPLACE_MANIFEST)
    }
}

#[test]
fn exact_and_partial_windows_close_and_cancel_without_publishing_a_prefix() {
    let dir = volume();
    let io = Arc::new(local(&dir));
    let remote = Remote::attach(io.clone(), false).unwrap();
    let live = dir.0.join("manifest");
    let tmp = dir.0.join("manifest.new");
    let old = fs::read(&live).unwrap();
    fs::write(&tmp, b"foreign").unwrap();
    assert_eq!(
        remote.replace_manifest(b"blocked", true),
        Publication::NotStarted(Errno(17))
    );
    assert_eq!(fs::read(&tmp).unwrap(), b"foreign");
    fs::remove_file(&tmp).unwrap();
    for cancel in [true, false] {
        let [tag, n, id] = io
            .exchange(packet(0, 254, 0), Payload::Write(&[42; 127]))
            .unwrap();
        assert_eq!((tag, n), (MORE, 127));
        assert_ne!(id, 0);
        assert_eq!(io.0.open_handles(), 1);
        assert_eq!(fs::read(&live).unwrap(), old);
        if cancel {
            io.exchange(
                Request {
                    handle: id,
                    ..Request::new(CLOSE)
                },
                Payload::None,
            )
            .unwrap();
        } else {
            assert_eq!(
                io.exchange(packet(id, 254, 126), Payload::Write(&[42; 127])),
                Err(Errno(22))
            );
        }
        assert_eq!(io.0.open_handles(), 0);
        assert!(!tmp.exists());
        assert_eq!(fs::read(&live).unwrap(), old);
    }
    for n in [1, 126, 127, 128, 254, 255, 8581] {
        let bytes = (0..n).map(|i| i as u8).collect::<Vec<_>>();
        assert_eq!(
            remote.replace_manifest(&bytes, n % 2 == 0),
            Publication::Durable
        );
        assert_eq!(io.0.open_handles(), 0);
        assert!(!tmp.exists());
        assert_eq!(fs::read(&live).unwrap(), bytes);
    }
    fs::remove_file(&live).unwrap();
    fs::create_dir(&live).unwrap();
    assert!(matches!(
        remote.replace_manifest(&[1; 255], true),
        Publication::Rejected(255, _)
    ));
    assert!(!tmp.exists() && live.is_dir());
    assert_eq!(io.0.open_handles(), 0);
}

struct Interrupt {
    inner: Local,
    mode: usize,
    injected: AtomicBool,
    windows: AtomicUsize,
}
impl Channel for Interrupt {
    fn max_payload(&self) -> usize {
        self.inner.max_payload()
    }
    fn exchange(&self, r: Request, p: Payload<'_>) -> Result<[u64; 3]> {
        if r.op != REPLACE_MANIFEST {
            return self.inner.exchange(r, p);
        }
        let step = self.windows.fetch_add(1, Relaxed);
        if step == 1 && self.mode == 0 {
            return Err(Errno(5));
        }
        let result = self.inner.exchange(r, p)?;
        if step == 0 && self.mode == 4 {
            assert_eq!(result[0], MORE);
            return Err(Errno(5));
        }
        if result[0] == DURABLE && !self.injected.swap(true, Relaxed) {
            match self.mode {
                1 => return Err(Errno(5)),
                2 => return Ok([RENAMED, result[1], 28]),
                3 => return Ok([DURABLE, result[1] - 1, 0]),
                _ => {}
            }
        }
        Ok(result)
    }
}

#[test]
fn lost_reply_stops_reclamation_and_confirmed_rename_allows_directory_retry() {
    for mode in 0..=4 {
        let dir = volume();
        let io = Arc::new(Interrupt {
            inner: local(&dir),
            mode,
            injected: AtomicBool::new(false),
            windows: AtomicUsize::new(0),
        });
        let remote = Remote::attach(io.clone(), false).unwrap();
        let mut v = Vfs::open_store(Box::new(remote), Default::default()).unwrap();
        let fd = v.open_at(AT_FDCWD, b"/data", 2, 0).unwrap();
        v.chmod_fd(fd, 0o600).unwrap();
        v.sync_fd(fd, false).unwrap();
        let live = dir.0.join("manifest");
        let old = fs::read(&live).unwrap();
        let wal = dir.0.join("manifest.wal");
        let pending = fs::read(&wal).unwrap();
        assert!(!pending.is_empty());
        assert_eq!(v.sync(), Err(Errno(if mode == 2 { 28 } else { 5 })));
        assert_eq!(fs::read(&live).unwrap() == old, matches!(mode, 0 | 4));
        assert_eq!(fs::read(&wal).unwrap(), pending);
        // Losing the first reply also loses the only cursor ID. The device
        // owns it until detach. Mount recovery removes the partial file.
        assert_eq!(dir.0.join("manifest.new").exists(), mode == 4);
        let calls = io.windows.load(Relaxed);
        assert_eq!(calls == 1, mode == 4);
        if mode == 2 {
            v.sync_fd(fd, true).unwrap();
            assert_eq!(io.windows.load(Relaxed), calls);
            v.sync().unwrap();
            assert!(fs::read(&wal).unwrap().is_empty());
        } else {
            assert_eq!(v.sync(), Err(Errno(5)));
            assert_eq!(v.chmod_fd(fd, 0o644), Err(Errno(5)));
            assert_eq!(fs::read(&wal).unwrap(), pending);
            assert_eq!(io.windows.load(Relaxed), calls);
        }
        drop(v);
        assert_eq!(io.inner.0.open_handles(), usize::from(mode == 4));
        drop(io);
        let v = Vfs::open_disk(&dir.0, Default::default()).unwrap();
        assert!(!dir.0.join("manifest.new").exists());
        assert_eq!(v.node(b"/data").unwrap().borrow().mode & 0o777, 0o600);
    }
}

struct Prefix(AtomicUsize);
impl Channel for Prefix {
    fn max_payload(&self) -> usize {
        127
    }
    fn exchange(&self, r: Request, _: Payload<'_>) -> Result<[u64; 3]> {
        if r.op == FEATURES {
            return Ok([VERSION, OPTIONAL, 0]);
        }
        assert_eq!(r.op, REPLACE_MANIFEST);
        Ok(match self.0.fetch_add(1, Relaxed) {
            0 => [MORE, 127, 99],
            1 => [REJECTED, 130, 28],
            _ => panic!("replayed short manifest write"),
        })
    }
}
#[test]
fn reported_prefix_includes_completed_windows_on_short_write_failure() {
    let channel = Arc::new(Prefix(AtomicUsize::new(0)));
    let disk = Remote::attach(channel.clone(), false).unwrap();
    assert_eq!(
        disk.replace_manifest(&[0; 299], true),
        Publication::Rejected(130, Errno(28))
    );
    assert_eq!(channel.0.load(Relaxed), 2);
}
