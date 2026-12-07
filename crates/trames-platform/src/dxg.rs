// SPDX-License-Identifier: GPL-3.0-or-later
//! Native D3DKMT capabilities. Guest CPU addresses and numeric host handles stay
//! on their respective sides; live native storage uses retained mapping objects.
use std::{any::Any, sync::Arc};
#[path = "dxg_abi.rs"]
pub mod abi;

pub type Result<T> = std::result::Result<T, u32>;

pub trait Adapter: Any + Send + Sync {
    /// Pointer-free public controls. Native identifiers are restored before return.
    fn control(&self, _operation: abi::Operation, _data: &mut [u8]) -> Result<u32> {
        Err(1)
    }
    /// Only pointer-free, explicitly admitted KMT query structures are supported.
    fn query(&self, kind: u32, data: &mut [u8]) -> Result<u32>;
    /// Native status and the four-byte DXGK_ISFEATUREENABLED_RESULT value.
    fn feature_enabled(&self, _feature: u32) -> Result<(u32, u32)> {
        Err(1)
    }
    fn create_device(self: Arc<Self>, _flags: u32) -> Result<(u32, Arc<dyn Device>)> {
        Err(1)
    }
}
/// Retained native device lifetime; numeric host handles stay in the backend.
pub trait Device: Any + Send + Sync {
    fn create_synchronization(self: Arc<Self>, _args: SyncArgs) -> Result<SyncInfo> {
        Err(1)
    }
    fn create_paging_queue(
        self: Arc<Self>,
        _priority: i32,
        _physical: u32,
    ) -> Result<PagingQueueInfo> {
        Err(1)
    }
    fn control(&self, _operation: abi::Operation, _data: &mut [u8]) -> Result<u32> {
        Err(1)
    }
    fn create_context(
        self: Arc<Self>,
        _args: ContextArgs,
        _data: &mut [u8],
    ) -> Result<(u32, Arc<dyn Context>)> {
        Err(1)
    }
}
pub trait Context: Any + Send + Sync {
    fn control(&self, _operation: abi::Operation, _data: &mut [u8]) -> Result<u32> {
        Err(1)
    }
}
pub trait PagingQueue: Any + Send + Sync {}
pub trait Synchronization: Any + Send + Sync {
    fn monitored(&self) -> bool {
        true
    }
}
pub struct SyncArgs {
    pub kind: u32,
    pub flags: u32,
    pub initial: u64,
    pub maximum: u32,
    pub affinity: u32,
    pub adapter: Option<Arc<dyn Adapter>>,
    pub target: u32,
    pub time: u64,
}
pub struct SyncInfo {
    pub status: u32,
    pub object: Arc<dyn Synchronization>,
    pub memory: Option<Arc<dyn MappedMemory>>,
    pub gpu_address: u64,
    pub shared: bool,
}
pub struct SyncCall {
    pub operation: abi::Operation,
    pub device: Option<Arc<dyn Device>>,
    pub context: Option<Arc<dyn Context>>,
    pub contexts: Vec<Arc<dyn Context>>,
    pub objects: Vec<Arc<dyn Synchronization>>,
    pub values: Vec<u64>,
    pub value: u64,
    pub flags: u32,
}
pub trait Completion: Send + Sync {
    fn ready(&self) -> Result<bool>;
    fn descriptor(&self) -> std::io::Result<crate::fd::OwnedFd>;
}
pub struct SyncResult {
    pub status: u32,
    pub completion: Option<Arc<dyn Completion>>,
    pub notifications: Vec<(usize, Arc<dyn Completion>)>,
}
/// Complete stable native CPU mapping, retained through this capability.
///
/// # Safety
/// base..base+length must stay initialized and readable for this object's full
/// lifetime. writable() grants host CPU writes to the complete range. offset()
/// locates the actual resource value within it; foreign actors use raw accesses
/// and the original native synchronization contract.
pub unsafe trait MappedMemory: Send + Sync {
    /// Equal keys denote one retained physical mapping and byte-borrow domain.
    /// Every native resource sharing that mapping must remain retained with it.
    fn storage_key(&self) -> usize;
    fn base(&self) -> *mut u8;
    fn length(&self) -> usize;
    fn offset(&self) -> usize;
    fn writable(&self) -> bool;
}
pub struct PagingQueueInfo {
    pub status: u32,
    pub queue: Arc<dyn PagingQueue>,
    pub fence: Arc<dyn Synchronization>,
    pub memory: Arc<dyn MappedMemory>,
}
pub struct ContextArgs {
    pub node: u32,
    pub affinity: u32,
    pub flags: u32,
    pub hint: u32,
}
pub struct AdapterInfo {
    pub adapter: Arc<dyn Adapter>,
    pub luid: u64,
    pub sources: u32,
    pub present_move_regions: bool,
}
pub trait Backend: Send + Sync {
    fn synchronize(&self, _call: SyncCall) -> Result<SyncResult> {
        Err(1)
    }
    fn enumerate(&self, filter: u64) -> Result<Vec<AdapterInfo>>;
    fn open(&self, luid: u64) -> Result<AdapterInfo>;
}

// Captured from the unmodified NVIDIA WSL driver in the installed package.
// Both observed adapter-capability inputs are zero-initialized, optionally with
// one scalar set. Independent native KMT probes accept both exact inputs. No
// embedded guest address or handle is admitted by this narrow initial boundary.
#[cfg(any(windows, test))]
fn inline_nvidia_adapter_query(data: &[u8]) -> bool {
    data.len() == 50_600
        && matches!(
            u32::from_le_bytes(data[3_368..3_372].try_into().unwrap()),
            0 | 122_305
        )
        && data[..3_368].iter().all(|byte| *byte == 0)
        && data[3_372..].iter().all(|byte| *byte == 0)
}

// The installed libnvdxgdmal's 0x3cc0 constructor zeroes this complete object,
// initializes an inline header, and calls 0x36f0 for the three name/path arrays
// and PID scalar. That helper bounds each UTF-16 array to 256 elements. Native
// KMT accepts the original captured bytes. No pointer-bearing variant is admitted.
#[cfg(any(windows, test))]
fn inline_nvidia_context(data: &[u8]) -> bool {
    fn string(data: &[u8], wide: bool) -> bool {
        if wide {
            let words: Vec<_> = data
                .chunks_exact(2)
                .map(|b| u16::from_le_bytes([b[0], b[1]]))
                .collect();
            let Some(end) = words.iter().position(|w| *w == 0) else {
                return false;
            };
            words[end..].iter().all(|w| *w == 0)
                && char::decode_utf16(words[..end].iter().copied()).all(|c| c.is_ok())
        } else {
            let Some(end) = data.iter().position(|b| *b == 0) else {
                return false;
            };
            data[end..].iter().all(|b| *b == 0) && std::str::from_utf8(&data[..end]).is_ok()
        }
    }
    let header = [0x4e564441u32, 0x10000, 3200, 0x4e562a2a, 5, 0, 3, 12, 0, 0];
    data.len() == 3200
        && header
            .iter()
            .zip(data[..40].chunks_exact(4))
            .all(|(word, bytes)| word.to_le_bytes() == bytes)
        && string(&data[40..296], false)
        && string(&data[296..808], true)
        && string(&data[808..1320], true)
        && data[1320..3136].iter().all(|b| *b == 0)
        && data[3140..3144].iter().all(|b| *b == 0)
        && data[3144..3168].iter().all(|b| *b == 0xff)
        && data[3168..3192].iter().all(|b| *b == 0)
        && matches!(
            u32::from_le_bytes(data[3192..3196].try_into().unwrap()),
            0 | 1
        )
        && data[3196..].iter().all(|b| *b == 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn context_admits_inline_names_and_scalars_but_rejects_unknown_members() {
        let mut data = vec![0; 3200];
        for (i, word) in [0x4e564441u32, 0x10000, 3200, 0x4e562a2a, 5, 0, 3, 12, 0, 0]
            .into_iter()
            .enumerate()
        {
            data[4 * i..4 * i + 4].copy_from_slice(&word.to_le_bytes());
        }
        data[40..44].copy_from_slice(b"test");
        for at in [296, 808] {
            data[at..at + 2].copy_from_slice(&u16::from(b'a').to_le_bytes());
        }
        data[3136..3140].copy_from_slice(&7u32.to_le_bytes());
        data[3144..3168].fill(0xff);
        data[3192..3196].copy_from_slice(&1u32.to_le_bytes());
        assert!(inline_nvidia_context(&data));
        for at in [0, 4, 8, 16, 1320, 3140, 3168, 3196] {
            let mut invalid = data.clone();
            invalid[at] ^= 0x10;
            assert!(!inline_nvidia_context(&invalid), "offset {at}");
        }
        let mut invalid = data.clone();
        invalid[40..296].fill(b'a');
        assert!(!inline_nvidia_context(&invalid));
        assert!(!inline_nvidia_context(&[]));
    }
    #[test]
    fn private_adapter_query_does_not_admit_embedded_guest_addresses_or_unknown_inputs() {
        let mut query = vec![0; 50_600];
        assert!(inline_nvidia_adapter_query(&query));
        query[3_368..3_372].copy_from_slice(&122_305u32.to_le_bytes());
        assert!(inline_nvidia_adapter_query(&query));
        for offset in [0, 8, 3_360, 3_372, 50_592] {
            let mut injected = query.clone();
            injected[offset..offset + 8].copy_from_slice(&0x7fff_1234_0000u64.to_le_bytes());
            assert!(!inline_nvidia_adapter_query(&injected));
        }
        query[3_368] ^= 1;
        assert!(!inline_nvidia_adapter_query(&query));
        assert!(!inline_nvidia_adapter_query(&[]));
        assert!(!inline_nvidia_adapter_query(&vec![0; 50_608]));
    }
}

#[cfg(windows)]
#[path = "dxg_windows.rs"]
mod native;

/// Native Windows only. Other hosts do not acquire a synthetic GPU device.
pub fn backend() -> Option<Arc<dyn Backend>> {
    #[cfg(windows)]
    {
        native::backend()
    }
    #[cfg(not(windows))]
    {
        None
    }
}
