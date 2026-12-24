// SPDX-License-Identifier: GPL-3.0-or-later
//! A full replacement belongs to the store, never to the syscall that
//! reached the WAL threshold. It contains no checkpoint or inode guard.
//! Mutators must join it before appending, truncating or reclaiming names.
use super::*;
use provider::Publication as Outcome;

pub(super) enum Source {
    Current,
    Refresh(BTreeMap<u64, [u8; 64]>),
    Replacement(Image),
}
impl Source {
    pub(super) fn matches(&self, current: &Image) -> bool {
        match self {
            Self::Current => true,
            Self::Refresh(changes) => changes.is_empty(),
            Self::Replacement(image) => image == current,
        }
    }
}
pub(in crate::storage) struct Publication {
    image: Option<Source>,
    bytes: Vec<u8>,
    permit: Option<cgroup::IoPermit>,
    objects: Option<u64>,
    #[cfg(any(target_os = "none", test))]
    upload: Option<provider::device::Upload>,
}

impl Publication {
    fn transfer(&mut self, disk: &DiskStore) -> Result<Outcome> {
        #[cfg(any(target_os = "none", test))]
        if let Some(cursor) = self.upload.as_mut() {
            return cursor.progress(&self.bytes, true);
        }
        Ok(disk
            .io
            .replace_manifest(&self.bytes, self.objects.is_some()))
    }

    /// Acknowledgement is the only place that consumes the original quota
    /// permit and changes the authoritative image. A failed directory sync
    /// after rename keeps the committed image and the previous journal.
    fn acknowledge(
        &mut self,
        disk: &DiskStore,
        state: &mut Option<ManifestSnapshot>,
        outcome: Outcome,
    ) -> Result<()> {
        let prefix = match outcome {
            Outcome::NotStarted(e) => return Err(e),
            Outcome::Rejected(n, _) | Outcome::Unknown(n, _) => n,
            _ => self.bytes.len(),
        };
        if let Some(permit) = self.permit.take() {
            permit.complete(prefix as u64);
        }
        match outcome {
            Outcome::Rejected(_, e) => return Err(e),
            Outcome::Unknown(_, e) => {
                if let Some(snapshot) = state {
                    snapshot.uncertain = true;
                }
                return Err(e);
            }
            _ => {}
        }
        if let Some(objects) = self.objects {
            #[cfg(test)]
            disk.sync_trace.lock().unwrap().push("objects");
            disk.objects_synced.fetch_max(objects, Ordering::Relaxed);
        }
        let root = disk.directory_generation.fetch_add(1, Ordering::Relaxed) + 1;
        if matches!(outcome, Outcome::Durable) {
            #[cfg(test)]
            disk.sync_trace.lock().unwrap().push("directory");
            disk.directory_synced.fetch_max(root, Ordering::Relaxed);
        }
        match self.image.take().unwrap() {
            Source::Current => state.as_mut().expect("current manifest").checkpointed = false,
            Source::Refresh(changes) => {
                // Until this acknowledgement the previous WAL prefix and
                // metadata are authoritative, including across suspended I/O.
                let current = state.as_mut().expect("refreshed manifest");
                current.checkpointed = false;
                for (ino, fixed) in changes {
                    current
                        .image
                        .nodes
                        .get_mut(&ino)
                        .expect("existing inode")
                        .fixed = fixed;
                }
            }
            Source::Replacement(image) => {
                if let Some(current) = state.as_mut() {
                    current.checkpointed = false;
                    current.image = image;
                } else {
                    *state = Some(ManifestSnapshot::new(image));
                }
            }
        }
        self.bytes = Vec::new();
        if let Outcome::Unsynced(e) = outcome {
            return Err(e);
        }
        Ok(())
    }
    fn advance(&mut self, disk: &DiskStore, state: &mut Option<ManifestSnapshot>) -> Result<()> {
        if self.image.is_some() {
            let outcome = self.transfer(disk)?;
            self.acknowledge(disk, state, outcome)?;
        }
        let current = state.as_mut().unwrap();
        // Generations and the original log's confirmed end survive waits.
        // Once reset succeeds, further joins cannot truncate the log again.
        disk.flush_directory(current, Directory::Root)?;
        disk.prepare_journal(current, true)?;
        disk.wal_bytes.store(0, Ordering::Relaxed);
        disk.wal_records.store(0, Ordering::Relaxed);
        disk.flush_directory(current, Directory::Root)?;
        disk.sweep(current)?;
        disk.flush_directory(current, Directory::Objects)?;
        current.checkpointed = true;
        Ok(())
    }
}

impl DiskStore {
    pub(super) fn publish(
        &self,
        state: &mut Option<ManifestSnapshot>,
        image: Source,
        bytes: Vec<u8>,
    ) -> Result<()> {
        let generation = self.objects_generation.load(Ordering::Relaxed);
        let objects =
            (self.objects_synced.load(Ordering::Relaxed) < generation).then_some(generation);
        let permit = cgroup::admit_io(bytes.len() as u64, true).map_err(host_errno)?;
        let mut job = Publication {
            image: Some(image),
            bytes,
            permit,
            objects,
            #[cfg(any(target_os = "none", test))]
            upload: if state.is_some() && resource_io::can_suspend() {
                self.io.upload(objects.is_some())
            } else {
                None
            },
        };
        let result = job.advance(self, state);
        #[cfg(any(target_os = "none", test))]
        if result == Err(Errno(11)) && resource_io::waiting() {
            if let Some(current) = state.as_mut() {
                current.publication = Some(Box::new(job));
            }
        }
        result
    }

    pub(in crate::storage) fn resume_publication(
        &self,
        _state: &mut Option<ManifestSnapshot>,
    ) -> Result<()> {
        #[cfg(any(target_os = "none", test))]
        if let Some(mut job) = _state.as_mut().and_then(|s| s.publication.take()) {
            let result = job.advance(self, _state);
            if result == Err(Errno(11)) && resource_io::waiting() {
                _state.as_mut().unwrap().publication = Some(job);
            }
            return result;
        }
        Ok(())
    }
}
