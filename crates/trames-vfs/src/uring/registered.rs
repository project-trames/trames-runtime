// SPDX-License-Identifier: GPL-3.0-or-later
//! Resolve a ring OFD once. Holding the shared description keeps the ring and
//! its mappings alive even after the ordinary descriptor is closed and reused.
use super::*;
use trames_kernel_files::uring::registered::CloneBuffers;

impl SharedFiles {
    pub fn ring_binding(&self, fd: u32) -> Result<SharedFd> {
        let file = match self.lookup(fd) {
            Some(file) => file?,
            None => SharedFd::new(
                self.observation_descriptor(fd)?
                    .open
                    .borrow()
                    .shared
                    .clone(),
            ),
        };
        if file.uring().is_none() {
            return Err(Errno(95));
        }
        Ok(file)
    }
}
impl Uring {
    pub fn clone_buffers(self: &Arc<Self>, source: &Arc<Self>, spec: &CloneBuffers) -> Result<u64> {
        let same_account = self.address_space == source.address_space
            && match (&self.account, &source.account) {
                (None, None) => true,
                (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                _ => false,
            };
        // Paired transactions always lock in allocation order. No task slots,
        // user copies, FD membership or release callbacks under either lock.
        let (mut dst, src) = if Arc::ptr_eq(self, source) {
            (self.state.lock().unwrap(), None)
        } else if Arc::as_ptr(self) < Arc::as_ptr(source) {
            (
                self.state.lock().unwrap(),
                Some(source.state.lock().unwrap()),
            )
        } else {
            let src = source.state.lock().unwrap();
            (self.state.lock().unwrap(), Some(src))
        };
        let input = src.as_ref().map_or(&dst.buffers, |s| &s.buffers);
        let transfer = spec.prepare(input, &dst.buffers, same_account)?;
        let UringState { buffers, queue, .. } = &mut *dst;
        let before = queue.overflow.len();
        let retired = transfer.publish(buffers, queue);
        let tags = queue.overflow.len() != before;
        drop(src);
        let event = if tags {
            let n = self.flush(&mut dst).unwrap_or(0);
            self.completion_event(&dst, n)
        } else {
            None
        };
        drop(dst);
        drop(retired);
        if tags {
            self.notify_completion(event);
        }
        Ok(0)
    }
}

impl DescriptorFactory {
    /// A private output destination for existing open, FIFO and socket providers.
    /// No entry is ever reserved or published in the process files_struct.
    pub fn uring_output(&self) -> Self {
        let mut output = self.clone();
        output.files = SharedFiles::default();
        output
    }
}
impl SharedFiles {
    pub fn install_uring_file(&self, file: &UringFile, cloexec: bool) -> Result<u32> {
        let mut descriptor = file.retained().0;
        descriptor.cloexec = cloexec.into();
        self.install_slot(fd_table::Slot::from_descriptor(&descriptor))
    }
}
