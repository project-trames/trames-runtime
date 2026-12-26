// SPDX-License-Identifier: GPL-3.0-or-later
//! A new physical object belongs to the operation that reserved the inode.
//! No pathname, filesystem guard, fd-table lock or quota borrow survives a wait.
use super::*;

#[derive(Default)]
pub(crate) enum Creation {
    #[default]
    Vacant,
    #[cfg(any(target_os = "none", test))]
    Issued(Arc<DiskBacking>, Arc<provider::device::Submission>),
    #[cfg(any(target_os = "none", test))]
    Unpublished(Arc<file_data::PlainFile>),
}
impl Creation {
    /// Ordinary allocation advances next_inode once the board has accepted
    /// the key. Overlay copy-up already owns a reserved key at this point.
    pub(crate) fn create(
        &mut self,
        disk: &Arc<DiskStore>,
        inode: u64,
        next: Option<&mut u64>,
    ) -> Result<FileData> {
        #[cfg(any(target_os = "none", test))]
        {
            let same = |source: &DiskBacking| {
                source._store.as_ref().is_some_and(|s| Arc::ptr_eq(s, disk))
                    && (next.is_some() || source.inode == inode)
            };
            match self {
                Self::Vacant => {}
                Self::Issued(source, _) if same(source) => return self.finish(),
                Self::Unpublished(file)
                    if file.disk_source().is_some_and(|(source, _)| same(&source)) =>
                {
                    // The namespace may have rolled back insertion while a
                    // journal open or older checkpoint was still completing.
                    return Ok(FileData::Plain(file.clone()));
                }
                // Revalidation chose another store. A successful late reply
                // still retires its key in the original store.
                _ => *self = Self::Vacant,
            }
        }
        let following = inode.checked_add(1).ok_or(Errno(28))?;
        disk.prepare_create(inode)?;
        #[cfg(any(target_os = "none", test))]
        if resource_io::can_suspend() {
            if let Some(channel) = disk.io.object_channel() {
                let source = disk.empty_object(inode, None);
                let request = provider::device::Submission::create(&source, channel)?;
                *self = Self::Issued(source, request);
                if let Some(next) = next {
                    *next = following;
                }
                return self.finish();
            }
        }
        let file = disk.io.create_object(inode)?;
        let source = disk.empty_object(inode, Some(&file));
        drop(disk.newborn.replace(Some((inode, file))));
        source.created();
        if let Some(next) = next {
            *next = following;
        }
        Ok(source.unpublished())
    }
    #[cfg(any(target_os = "none", test))]
    fn finish(&mut self) -> Result<FileData> {
        let Self::Issued(_, request) = self else {
            unreachable!()
        };
        request.wait_ready()?;
        // The device reply is single-consumer, including an error. A real
        // wait above retains its original request until it can be collected.
        let Self::Issued(source, request) = core::mem::take(self) else {
            unreachable!()
        };
        request.reply()?;
        let data = source.unpublished();
        let FileData::Plain(file) = &data else {
            unreachable!()
        };
        *self = Self::Unpublished(file.clone());
        Ok(data)
    }
}
impl DiskBacking {
    pub(crate) fn created(&self) {
        self.remove_on_drop.store(true, Ordering::Relaxed);
        self._store
            .as_ref()
            .unwrap()
            .objects_generation
            .fetch_add(1, Ordering::Relaxed);
    }
    fn unpublished(self: Arc<Self>) -> FileData {
        FileData::disk(DiskObject {
            capabilities: None,
            #[cfg(any(target_os = "none", test))]
            issued: None,
            #[cfg(any(target_os = "none", test))]
            writeback: None,
            backing: self,
        })
    }
}
impl DiskStore {
    #[cfg(test)]
    pub(super) fn create(self: &Arc<Self>, inode: u64) -> Result<FileData> {
        Creation::default().create(self, inode, None)
    }
    fn prepare_create(&self, inode: u64) -> Result<()> {
        // Only failed unpublished allocations can reuse an inode. Serialize
        // their removal with a durable sweep, rechecking after admission.
        // An unrelated or hostile path is always subject to create_new.
        if self.objects.contains(inode) {
            let mut checkpoint = self.checkpoint.acquire()?;
            self.resume_publication(&mut checkpoint)?;
            if checkpoint.as_ref().is_some_and(ManifestSnapshot::failed) {
                return Err(Errno(5));
            }
            if let Some(current) = checkpoint.as_mut() {
                self.reclaim(current, inode)?;
            } else {
                self.objects.reclaim(inode, |ino| self.remove_object(ino))?;
            }
        }
        Ok(())
    }
    fn empty_object(self: &Arc<Self>, inode: u64, file: Option<&DiskLease>) -> Arc<DiskBacking> {
        Arc::new(DiskBacking {
            length: 0.into(),
            files: trames_shared::state::Slot::new(FileHandles {
                entries: [None, file.map(Arc::downgrade)],
                newborn: file.is_some(),
                ..Default::default()
            }),
            charge: trames_shared::Published::new(),
            preallocated_on_load: 0,
            // Even a newly created empty object needs its first barrier.
            dirty: 1.into(),
            remove_on_drop: false.into(),
            _store: Some(self.clone()),
            #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
            host: None,
            inode,
        })
    }
}
