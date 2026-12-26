// SPDX-License-Identifier: GPL-3.0-or-later
//! An issued write temporarily owns this inode's existing byte transaction.
//! The device keeps the request and copied input, never a guard or a borrow.
//! An abandoned cursor cannot release the mutation early or replay a prefix.
use super::*;
use crate::disk_provider::device::Submission;
use trames_shared::{
    sync::{RwLockReadGuard, RwLockWriteGuard},
    ResourceWait,
};

pub(super) struct Data<T>(resource_io::Data<T>);
impl Data<Bytes> {
    pub(super) fn new(bytes: Bytes) -> Self {
        Self(resource_io::Data::new(bytes))
    }
    fn pending(bytes: &Bytes) -> Option<Arc<Submission>> {
        let Bytes::Disk(disk) = bytes else {
            return None;
        };
        disk.issued.as_ref()?.upgrade().filter(|io| !io.ready())
    }
    pub(super) fn admit_write(
        &self,
    ) -> core::result::Result<RwLockWriteGuard<'_, Bytes>, Arc<dyn ResourceWait>> {
        let mut guard = self.0.admit_write()?;
        if let Some(request) = Self::pending(&guard) {
            return Err(request);
        }
        if let Bytes::Disk(disk) = &mut *guard {
            disk.issued = None;
        }
        Ok(guard)
    }
    pub(super) fn write(&self) -> Result<RwLockWriteGuard<'_, Bytes>> {
        self.admit_write().map_err(resource_io::blocked)
    }
    pub(super) fn read(&self) -> Result<RwLockReadGuard<'_, Bytes>> {
        let guard = self.0.read()?;
        if let Some(request) = Self::pending(&guard) {
            drop(guard);
            return Err(request.pending());
        }
        Ok(guard)
    }
    pub(super) fn try_write(&self) -> Option<RwLockWriteGuard<'_, Bytes>> {
        let guard = self.0.try_write()?;
        Self::pending(&guard).is_none().then_some(guard)
    }
    pub(super) fn try_read(&self) -> Option<RwLockReadGuard<'_, Bytes>> {
        let guard = self.0.try_read()?;
        Self::pending(&guard).is_none().then_some(guard)
    }
}

pub(crate) struct Issued {
    pub request: Arc<Submission>,
    pub offset: u64,
    offered: usize,
    more: bool,
}
impl Issued {
    pub fn continues(&self, count: usize) -> bool {
        count == self.offered && self.more
    }
}
pub(crate) enum Write<'a> {
    Mapped(Arc<trames_memory::SharedPage>),
    User {
        open: &'a Arc<SharedOpenDescription>,
        credentials: &'a Credentials,
        append: bool,
        limit: u64,
        signal: &'a Cell<bool>,
    },
}

impl storage::FileData {
    pub(crate) fn submit_write(
        &self,
        offset: u64,
        bytes: &[u8],
        user: Write<'_>,
    ) -> Result<Option<Issued>> {
        if !resource_io::can_suspend() || bytes.is_empty() {
            return Ok(None);
        }
        self.submit_through(offset, bytes, user, Vec::new())
    }
    pub(crate) fn submit_through(
        &self,
        offset: u64,
        bytes: &[u8],
        user: Write<'_>,
        projections: Vec<mapped::WriteTarget>,
    ) -> Result<Option<Issued>> {
        match self {
            Self::Plain(file) => file.submit_write(offset, bytes, user, projections),
            Self::Layer(layer) if layer.upper => {
                let node = layer.node.state.read_for_io()?;
                let Content::File(file) = &node.content else {
                    return Err(Errno(5));
                };
                file.submit_through(offset, bytes, user, projections)
            }
            Self::Mapped(mapped) => mapped.submit_through(offset, bytes, user, projections),
            _ => Ok(None),
        }
    }
}

impl PlainFile {
    pub(crate) fn submit_write(
        self: &Arc<Self>,
        offset: u64,
        bytes: &[u8],
        user: Write<'_>,
        projections: Vec<mapped::WriteTarget>,
    ) -> Result<Option<Issued>> {
        let Some(backing) = self.backing.as_ref() else {
            return Ok(None);
        };
        let Some(channel) = backing.write_channel() else {
            return Ok(None);
        };
        let mut guard = self.bytes.write()?;
        self.check_transaction()?;
        let Bytes::Disk(disk) = &mut *guard else {
            unreachable!()
        };
        let before = self.len();
        let offset = if matches!(user, Write::User { append: true, .. }) {
            before
        } else {
            offset
        };
        let count = match &user {
            Write::User { limit, signal, .. } => {
                Vfs::write_length(offset, bytes.len(), *limit, || signal.set(true))?
            }
            Write::Mapped(_) => bytes.len(),
        };
        if count == 0 {
            return Ok(None);
        }
        let window = count.min(channel.max_write_payload());
        let (offered, growth) = self.reserve_write(offset, window)?;
        disk.revoke_caps()?;
        backing.mark_dirty(1);
        let owner = self.clone();
        let (writer, source) = match user {
            Write::User {
                open, credentials, ..
            } => (Some((open.clone(), credentials.clone())), None),
            Write::Mapped(page) => (None, Some(page)),
        };
        let retain = writer
            .as_ref()
            .and_then(|(open, _)| open._disk_file.as_ref())
            .is_some_and(|slot| slot.get().is_none());
        let request = Submission::write(
            backing,
            channel,
            offset,
            &bytes[..offered],
            retain,
            move |result, file| {
                let backing = owner.backing.as_ref().unwrap();
                backing.allocation_changed();
                let Ok(input) = result else { return };
                if let Some((open, _)) = &writer {
                    if let Some((slot, file)) = open._disk_file.as_ref().zip(file) {
                        slot.get_or_publish(|| backing.cache_lease(file, true));
                    }
                }
                if input.is_empty() {
                    return;
                }
                let length = before.max(offset + input.len() as u64);
                owner.publish_write(offset, input, before, length, source.as_deref());
                if let Some(growth) = growth {
                    growth.commit(length)
                }
                owner.publish_length(length);
                for projection in projections.into_iter().rev() {
                    projection.publish(offset, input, length, source.as_deref());
                }
                if let Some((open, credentials)) = writer {
                    owner.modified(credentials.has_cap(capabilities::FSETID), |gid| {
                        let visible = open.mount_resource.get().map_or(gid, |mount| {
                            mounts::idmap::Ids::from_mount(&mount.identity).visible(true, gid)
                        });
                        credentials.in_group(visible)
                    });
                }
            },
        )?;
        disk.issued = Some(Arc::downgrade(&request));
        Ok(Some(Issued {
            request,
            offset,
            offered,
            more: count > window && offered == window,
        }))
    }
}

// Both stages are resumable. A full-file barrier acknowledged before a
// busy capability lane must never be re-issued on re-entry.
#[derive(Default)]
pub(crate) enum Barrier {
    #[default]
    Start,
    File(u64, Arc<Submission>),
    Caps(Option<u64>, Option<Arc<Submission>>),
}
impl PlainFile {
    pub(crate) fn sync_cursor(
        &self,
        data_only: bool,
        dirty_only: bool,
        saved: &mut Barrier,
    ) -> Result<()> {
        let bytes = self.bytes.read()?;
        let Bytes::Disk(disk) = &*bytes else {
            return Ok(());
        };
        Self::progress_barrier(disk, data_only, dirty_only, saved)
    }
    pub(super) fn sync_store(&self) -> Result<()> {
        let mut bytes = self.bytes.write()?;
        let Bytes::Disk(disk) = &mut *bytes else {
            return Ok(());
        };
        // A checkpoint may help a previous caller finish its original
        // barrier. If a writer overtook it, also cover the newer revision.
        if let Some(mut barrier) = disk.writeback.take() {
            if let Err(error) = Self::progress_barrier(disk, false, true, &mut barrier) {
                if resource_io::waiting() {
                    disk.writeback = Some(barrier);
                }
                return Err(error);
            }
        }
        let mut barrier = Barrier::Start;
        let result = Self::progress_barrier(disk, false, true, &mut barrier);
        if result.is_err() && resource_io::waiting() && !matches!(barrier, Barrier::Start) {
            disk.writeback = Some(Box::new(barrier));
        }
        result
    }
    fn progress_barrier(
        disk: &DiskObject,
        data_only: bool,
        dirty_only: bool,
        saved: &mut Barrier,
    ) -> Result<()> {
        let backing = &disk.backing;
        if matches!(saved, Barrier::Start) {
            if dirty_only && backing._store.is_some() && backing.dirty.load(Ordering::Relaxed) == 0
            {
                return Ok(());
            }
            if !resource_io::can_suspend() || !backing.direct_read(1) {
                return disk.sync_content(data_only);
            }
            let Some(channel) = backing.store()?.page_channel() else {
                return disk.sync_content(data_only);
            };
            *saved = Barrier::File(
                backing.allocation_revision(),
                Submission::barrier(backing, channel.as_ref(), data_only)?,
            );
        }
        if let Barrier::File(revision, request) = saved {
            request.wait_ready()?;
            let result = request.take().expect("one file barrier owner");
            let unchanged = backing.allocation_revision() == *revision;
            backing.allocation_changed();
            result?;
            *saved = Barrier::Caps(unchanged.then(|| backing.allocation_revision()), None);
        }
        let Barrier::Caps(revision, pending) = saved else {
            unreachable!()
        };
        if pending.is_none() && backing.dirty.load(Ordering::Relaxed) & 2 != 0 {
            if let Some(channel) = backing.store()?.page_channel().filter(|c| c.async_writes()) {
                *pending = Some(Submission::sync_caps(channel.as_ref(), backing.inode)?);
            } else {
                backing.sync_caps()?;
            }
        }
        if let Some(request) = pending {
            request.wait_ready()?;
            match request.take().expect("one capability barrier owner") {
                Ok(_) | Err(Errno(2)) => (),
                Err(e) => return Err(e),
            }
        }
        if !data_only && *revision == Some(backing.allocation_revision()) {
            backing.dirty.store(0, Ordering::Relaxed);
        }
        Ok(())
    }
}
