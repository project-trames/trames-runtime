// SPDX-License-Identifier: GPL-3.0-or-later
//! NativeCall wire records, routing and accounting common to both deployments.
use trames_memory::{CpuMemory, MemoryError};

impl crate::Backend {
    pub(crate) fn arguments(
        memory: &impl CpuMemory,
        address: u64,
        size: u64,
    ) -> Result<[u64; 16], MemoryError> {
        let mut args = [0; 16];
        if size != 0 {
            stack64(memory, address, &mut args[..size as usize / 8])?;
        }
        Ok(args)
    }
}
#[derive(Debug, PartialEq, Eq)]
pub enum Invocation {
    Complete(u64),
    Pending(u64),
    Checkpoint,
}
#[derive(Clone, Copy, Debug, Default)]
pub struct TransferMetrics {
    pub shared_maps: u64,
    pub shared_map_bytes: u64,
    pub upload_bytes: u64,
    pub download_bytes: u64,
    pub direct_bytes: u64,
    pub buffered_bytes: u64,
    /// Synchronization boundaries, including those with no eligible ranges.
    pub coherent_syncs: u64,
    /// Coherent mapping ranges inspected, not bytes copied or unique pages.
    pub coherent_ranges: u64,
    pub coherent_upload_scanned_bytes: u64,
    pub coherent_download_scanned_bytes: u64,
}
impl TransferMetrics {
    pub fn merge(&mut self, other: Self) {
        self.shared_maps += other.shared_maps;
        self.shared_map_bytes += other.shared_map_bytes;
        self.upload_bytes += other.upload_bytes;
        self.download_bytes += other.download_bytes;
        self.direct_bytes += other.direct_bytes;
        self.buffered_bytes += other.buffered_bytes;
        self.coherent_syncs += other.coherent_syncs;
        self.coherent_ranges += other.coherent_ranges;
        self.coherent_upload_scanned_bytes += other.coherent_upload_scanned_bytes;
        self.coherent_download_scanned_bytes += other.coherent_download_scanned_bytes;
    }
    pub(crate) fn since(self, before: Self) -> Self {
        Self {
            shared_maps: self.shared_maps - before.shared_maps,
            shared_map_bytes: self.shared_map_bytes - before.shared_map_bytes,
            upload_bytes: self.upload_bytes - before.upload_bytes,
            download_bytes: self.download_bytes - before.download_bytes,
            direct_bytes: self.direct_bytes - before.direct_bytes,
            buffered_bytes: self.buffered_bytes - before.buffered_bytes,
            coherent_syncs: self.coherent_syncs - before.coherent_syncs,
            coherent_ranges: self.coherent_ranges - before.coherent_ranges,
            coherent_upload_scanned_bytes: self.coherent_upload_scanned_bytes
                - before.coherent_upload_scanned_bytes,
            coherent_download_scanned_bytes: self.coherent_download_scanned_bytes
                - before.coherent_download_scanned_bytes,
        }
    }
}

pub(super) fn stack64(
    m: &impl CpuMemory,
    address: u64,
    out: &mut [u64],
) -> Result<(), MemoryError> {
    // Owned initialized words: byte writes cannot create invalid u64 values;
    // the temporary byte borrow ends before words are observed or passed on.
    let bytes = unsafe {
        core::slice::from_raw_parts_mut(out.as_mut_ptr().cast::<u8>(), core::mem::size_of_val(out))
    };
    m.read(address, bytes)?;
    for word in out {
        *word = u64::from_le(*word);
    }
    Ok(())
}

pub(crate) fn records_only(op: u64) -> bool {
    matches!(op,
        41..=47 | 71..=76 | 94..=97 | 114 | 123..=124 | 132 | 134..=136 |
        140 | 142..=149 | 151 | 203..=205 | 210..=211 | 213 | 215 | 218 |
        225..=227 | 235..=236 | 253..=255 | 266..=270)
}
