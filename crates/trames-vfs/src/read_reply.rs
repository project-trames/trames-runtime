// SPDX-License-Identifier: GPL-3.0-or-later
//! Accepted read bytes and the original position transaction. Guest copyout
//! owns the committed prefix; numeric FD membership cannot redirect it.
use super::*;

/// Owned output stays with its accepted read through waits and guest copyout.
/// Each existing worker retains at most one 64KiB buffer, never a guest loan.
/// Owned-Vec consumers explicitly detach it and keep their original API cost.
#[derive(Default)]
pub struct ReadBuffer(Vec<u8>);
trames_shared::thread_local! {
    static SCRATCH: core::cell::RefCell<Vec<u8>> = const { core::cell::RefCell::new(Vec::new()) };
}
#[cfg(target_os = "none")]
const fn reuse_buffers() -> bool {
    true
}
#[cfg(not(target_os = "none"))]
fn reuse_buffers() -> bool {
    static ENABLED: trames_shared::Published<bool> = trames_shared::Published::new();
    *ENABLED.get_or_publish(|| {
        std::env::var_os("TRAMES_VFS_FAST_PATHS")
            .is_none_or(|v| v != "0" && v != "off" && v != "false")
    })
}
impl ReadBuffer {
    pub(crate) fn take() -> Self {
        if reuse_buffers() {
            Self(SCRATCH.with(|slot| core::mem::take(&mut *slot.borrow_mut())))
        } else {
            Self::default()
        }
    }
    pub fn into_vec(mut self) -> Vec<u8> {
        core::mem::take(&mut self.0)
    }
}
impl core::ops::Deref for ReadBuffer {
    type Target = Vec<u8>;
    fn deref(&self) -> &Vec<u8> {
        &self.0
    }
}
impl core::ops::DerefMut for ReadBuffer {
    fn deref_mut(&mut self) -> &mut Vec<u8> {
        &mut self.0
    }
}
impl Drop for ReadBuffer {
    fn drop(&mut self) {
        if self.0.capacity() == 0 || self.0.capacity() > 64 * 1024 || !reuse_buffers() {
            return;
        }
        // During worker TLS destruction simply release the allocation. The
        // short local slot borrow never surrounds IO, copyout or another drop.
        let _ = SCRATCH.try_with(|slot| {
            let mut slot = slot.borrow_mut();
            if self.0.capacity() >= slot.capacity() {
                self.0.clear();
                *slot = core::mem::take(&mut self.0);
            }
        });
    }
}

pub(crate) trait CommitRead: Send + Sync {
    fn commit(&mut self, copied: usize);
}
pub(crate) struct FileRead {
    file: SharedFd,
    pub(crate) offset: u64,
    copied: usize,
}
impl FileRead {
    pub(crate) fn begin(file: SharedFd) -> Result<Self> {
        let mut position = file.open.file_position.acquire()?;
        Self::begin_locked(&file, &mut position)
    }
    pub(crate) fn begin_locked(
        file: &SharedFd,
        position: &mut file_data::PositionGuard<'_>,
    ) -> Result<Self> {
        let offset = position.reserve().ok_or(Errno(11))?;
        Ok(Self {
            file: file.clone(),
            copied: 0,
            offset,
        })
    }
}
impl CommitRead for FileRead {
    fn commit(&mut self, copied: usize) {
        self.copied = copied;
    }
}
impl Drop for FileRead {
    fn drop(&mut self) {
        let end = (self.copied != 0).then(|| self.offset.wrapping_add(self.copied as u64));
        self.file.open.file_position.finish(end);
    }
}
enum ReadLease {
    File(FileRead),
    Other(Box<dyn CommitRead>),
    Zero(
        Arc<SharedOpenDescription>,
        u32,
        Option<Arc<dyn SignalReader>>,
    ),
    None,
}
pub struct ReadPosition {
    resource: ReadLease,
    copied: usize,
}
impl ReadPosition {
    pub(super) fn zero(
        open: Arc<SharedOpenDescription>,
        flags: u32,
        signals: Option<Arc<dyn SignalReader>>,
    ) -> Self {
        Self {
            resource: ReadLease::Zero(open, flags, signals),
            copied: 0,
        }
    }
    pub fn interrupted(&self) -> bool {
        matches!(&self.resource, ReadLease::Zero(_, _, Some(reader)) if reader.interrupted())
    }
    /// Record successful copy fragments. The actual position remains protected
    /// by the original lease until this accepted result is finished or dropped.
    pub fn record(&mut self, count: usize) {
        self.copied += count;
    }
}
impl Drop for ReadPosition {
    fn drop(&mut self) {
        match &mut self.resource {
            ReadLease::File(file) => file.commit(self.copied),
            ReadLease::Other(resource) => resource.commit(self.copied),
            ReadLease::Zero(open, flags, _) => {
                if self.copied != 0 {
                    open.copied_zeroes(*flags);
                }
            }
            ReadLease::None => {}
        }
        // The original resource then releases its position gate and readiness.
    }
}
pub struct ReadReply {
    bytes: ReadBuffer,
    position: ReadPosition,
}
impl ReadReply {
    pub(crate) fn needs_file(&self) -> bool {
        !self.bytes.is_empty() && matches!(self.position.resource, ReadLease::None)
    }
    pub fn len(&self) -> usize {
        self.bytes.len()
    }
    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }
    pub(crate) fn new(bytes: Vec<u8>, position: impl CommitRead + 'static) -> Self {
        Self {
            bytes: ReadBuffer(bytes),
            position: ReadPosition {
                resource: ReadLease::Other(Box::new(position)),
                copied: 0,
            },
        }
    }
    pub(crate) fn buffered(bytes: ReadBuffer, position: Option<FileRead>) -> Self {
        Self {
            bytes,
            position: ReadPosition {
                resource: position.map_or(ReadLease::None, ReadLease::File),
                copied: 0,
            },
        }
    }
    pub fn into_buffered_parts(self) -> (ReadBuffer, ReadPosition) {
        (self.bytes, self.position)
    }
    pub fn into_parts(self) -> (Vec<u8>, ReadPosition) {
        (self.bytes.into_vec(), self.position)
    }
    /// An owned-byte consumer has accepted the entire result without a guest
    /// copy that could fault. Commit once, while retaining its original lease.
    pub fn into_bytes(self) -> Vec<u8> {
        let (bytes, mut position) = self.into_parts();
        position.record(bytes.len());
        bytes
    }
}
impl FileValue {
    pub fn into_bytes(self) -> Option<Vec<u8>> {
        match self {
            Self::Bytes(bytes) => Some(bytes),
            Self::Read(reply) => Some(reply.into_bytes()),
            _ => None,
        }
    }
}

#[cfg(test)]
mod buffer_tests {
    use super::*;
    #[test]
    fn a_retained_output_cannot_be_reused_until_it_retires() {
        SCRATCH.with(|slot| slot.borrow_mut().clear());
        let mut first = ReadBuffer::take();
        first.resize(4096, 17);
        let first_pointer = first.as_ptr();
        let mut second = ReadBuffer::take();
        second.resize(4096, 29);
        assert_ne!(first_pointer, second.as_ptr());
        assert!(first.iter().all(|&byte| byte == 17));
        drop(first);
        let recycled = ReadBuffer::take();
        assert!(recycled.is_empty());
        if reuse_buffers() {
            assert_eq!(first_pointer, recycled.as_ptr());
        }
        assert!(second.iter().all(|&byte| byte == 29));
    }
    #[test]
    fn detached_owned_bytes_are_not_put_back_in_the_worker_slot() {
        let mut buffer = ReadBuffer::take();
        buffer.extend_from_slice(b"original owned result");
        let owned = buffer.into_vec();
        let mut next = ReadBuffer::take();
        next.resize(4096, 0);
        assert_eq!(owned, b"original owned result");
    }
}
