// SPDX-License-Identifier: GPL-3.0-or-later
//! Physical steps for an admitted manifest. A successful rename is the
//! irreversible boundary. Only the common VFS interprets its sequence.
use super::*;
use crate::storage::host_errno;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Publication {
    /// No temporary file was created. Refund the entire admission.
    NotStarted(Errno),
    /// Confirmed byte prefix and error before rename.
    Rejected(usize, Errno),
    /// The caller must still sync the parent directory.
    Renamed,
    /// Rename committed but the parent sync failed.
    Unsynced(Errno),
    Durable,
    /// The last known prefix is a lower bound. Recovery requires reopening.
    Unknown(usize, Errno),
}

pub(super) struct Pending {
    file: Box<dyn RecordIo>,
    pub(super) written: usize,
    pub(super) total: usize,
    pub(super) objects: bool,
}

impl Pending {
    pub(super) fn begin(
        store: &(impl Store + ?Sized),
        total: usize,
        objects: bool,
    ) -> Result<Self> {
        Ok(Self {
            file: store.record(Key::PendingManifest)?,
            written: 0,
            total,
            objects,
        })
    }

    pub(super) fn abort(self, store: &(impl Store + ?Sized)) {
        drop(self);
        let _ = store.remove(Key::PendingManifest);
    }

    pub(super) fn append(&mut self, bytes: &[u8]) -> Result<()> {
        if bytes.len() > self.total - self.written {
            return Err(Errno(22));
        }
        let (n, result) = io::write_record(&mut self.file, bytes);
        self.written += n;
        result.map_err(host_errno)
    }

    pub(super) fn finish(self, store: &(impl Store + ?Sized)) -> Result<()> {
        let result = (|| {
            if self.written != self.total {
                return Err(Errno(5));
            }
            self.file.sync_all().map_err(host_errno)?;
            if self.objects {
                store.sync_directory(Directory::Objects)?;
            }
            store.rename(Key::PendingManifest, Key::Manifest)
        })();
        if result.is_err() {
            self.abort(store);
        }
        result
    }
}

pub(super) fn replace(store: &(impl Store + ?Sized), bytes: &[u8], objects: bool) -> Publication {
    let mut pending = match Pending::begin(store, bytes.len(), objects) {
        Ok(pending) => pending,
        Err(e) => return Publication::NotStarted(e),
    };
    if let Err(e) = pending.append(bytes) {
        let n = pending.written;
        pending.abort(store);
        return Publication::Rejected(n, e);
    }
    match pending.finish(store) {
        Ok(()) => Publication::Renamed,
        Err(e) => Publication::Rejected(bytes.len(), e),
    }
}
