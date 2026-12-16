// SPDX-License-Identifier: GPL-3.0-or-later
//! Immutable capability payloads, prepared before the namespace commit budget.
use super::*;
use provider::Stage;

/// A suspended projection owns this path; the provider keeps only a Weak.
/// The ordinary .cap file and its cache are unchanged until publication.
pub(crate) struct Staged {
    backing: Arc<DiskBacking>,
    key: Key,
    digest: [u8; 32],
}
impl Staged {
    pub(crate) fn new(backing: Arc<DiskBacking>, caps: file_caps::FileCaps) -> Result<Self> {
        let digest = super::cap_record::digest(backing.store()?, backing.inode)?;
        let bytes = super::cap_record::encode_digest(caps, digest)?;
        let permit = cgroup::admit_io(bytes.len() as u64, true).map_err(host_errno)?;
        let id = trames_memory::new_backing_identity();
        let key = Key::Staged(backing.inode, id, Stage::New);
        let mut file = backing.store()?.record(key)?;
        let staged = Self {
            backing,
            key,
            digest,
        };
        io_write::write_all(&mut file, &bytes, permit).map_err(host_errno)?;
        Ok(staged)
    }
}
impl Staged {
    pub(crate) fn matches(&self) -> Result<bool> {
        Ok(super::cap_record::digest(self.backing.store()?, self.backing.inode)? == self.digest)
    }
}
impl Drop for Staged {
    fn drop(&mut self) {
        if let Some(store) = &self.backing._store {
            let _ = store.io.remove(self.key);
        }
    }
}

/// A native rename rollback needs no second data write or IO admission. This
/// preserves in-process rollback. Data-bound grants permit deferred durability
/// without authorizing changed bytes after a lost sidecar unlink.
pub(crate) struct Published {
    backing: Arc<DiskBacking>,
    key: Key,
    backup: Option<Key>,
    old: Option<file_caps::FileCaps>,
}
impl DiskObject {
    pub(crate) fn publish_projected_caps(
        &mut self,
        caps: Option<file_caps::FileCaps>,
        staged: Option<&Staged>,
    ) -> Result<Published> {
        let store = self.backing.store()?;
        let key = Key::Grant(self.backing.inode);
        let id = trames_memory::new_backing_identity();
        let backup_key = Key::Staged(self.backing.inode, id, Stage::Old);
        let backup = if self.capabilities.is_some() {
            store.link(key, backup_key)?;
            Some(backup_key)
        } else {
            None
        };
        let published = Published {
            backing: self.backing.clone(),
            key,
            backup,
            old: self.capabilities,
        };
        let result = if caps.is_some() {
            let staged = staged.ok_or(Errno(5))?;
            if !Arc::ptr_eq(&staged.backing, &self.backing) {
                return Err(Errno(5));
            }
            let temp = Key::Staged(self.backing.inode, id, Stage::Publish);
            // Keep the immutable staged payload usable if a true manifest
            // error rolls back this publication.
            store.link(staged.key, temp)?;
            let result = store.rename(temp, published.key);
            if result.is_err() {
                let _ = store.remove(temp);
            }
            result
        } else {
            store.remove(published.key)
        };
        result?;
        self.capabilities = caps;
        self.backing.mark_caps_dirty();
        Ok(published)
    }
    pub(crate) fn rollback_projected_caps(&mut self, mut published: Published) -> Result<()> {
        let store = self.backing.store()?;
        match published.backup {
            Some(backup) => {
                if let Err(error) = store.rename(backup, published.key) {
                    // Keep the original inode record available on native
                    // failure instead of deleting the only rollback handle.
                    published.backup.take();
                    return Err(error);
                }
            }
            None => store.remove(published.key)?,
        }
        self.capabilities = published.old;
        self.backing.mark_caps_dirty();
        Ok(())
    }
}
impl Drop for Published {
    fn drop(&mut self) {
        if let Some(backup) = &self.backup {
            if let Some(store) = &self.backing._store {
                let _ = store.io.remove(*backup);
                store.objects_generation.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}
