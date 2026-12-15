// SPDX-License-Identifier: GPL-3.0-or-later
//! Cold task-boundary copies. Successful fragments belong to one accepted
//! operation; providers are not invoked again after a backing-page wait.
use crate::files::Errno;
use crate::user_access::Failure;
use trames_memory::{CpuMemory, MemoryError, PageFault, PAGE_SIZE};

pub enum CopyError {
    Page(PageFault),
    Error(Errno),
}
pub(crate) fn write_bytes(
    memory: &mut impl CpuMemory,
    mut address: u64,
    bytes: &[u8],
) -> Result<(), MemoryError> {
    address = memory.user_pointer(address);
    let mut copied = 0;
    while copied < bytes.len() {
        let count = (bytes.len() - copied).min((PAGE_SIZE - address % PAGE_SIZE) as usize);
        memory.write(address, &bytes[copied..copied + count])?;
        copied += count;
        address = address
            .checked_add(count as u64)
            .ok_or(MemoryError::InvalidRange)?;
    }
    Ok(())
}
impl From<Failure<PageFault>> for CopyError {
    fn from(error: Failure<PageFault>) -> Self {
        match error {
            Failure::Error(n) => Self::Error(Errno(n)),
            Failure::Page(page) => Self::Page(page),
        }
    }
}
