// SPDX-License-Identifier: GPL-3.0-or-later
//! Native D3DKMT capabilities. Guest CPU addresses and numeric host handles stay
//! on their respective sides; live native storage uses retained mapping objects.
use alloc::{sync::Arc, vec::Vec};
use core::any::Any;
#[path = "dxg_abi.rs"]
pub mod abi;

pub type Result<T> = core::result::Result<T, u32>;

pub trait Adapter: Any + Send + Sync {
    /// Device-less management calls use only this adapter's vendor session.
    fn adapter_escape(&self, _data: &mut [u8]) -> Result<u32> {
        Err(1)
    }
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
    /// Only typed, pointer-free private requests, on the original adapter.
    fn escape(
        &self,
        _adapter: &dyn Adapter,
        _context: Option<&dyn Context>,
        _data: &mut [u8],
    ) -> Result<u32> {
        Err(1)
    }
    fn open_shared_sync(
        self: Arc<Self>,
        _object: Arc<dyn SharedObject>,
        _flags: u32,
        _affinity: u32,
    ) -> Result<SyncInfo> {
        Err(1)
    }
    fn shared_resource_info(&self, _object: Arc<dyn SharedObject>) -> Result<ResourceInfo> {
        Err(1)
    }
    fn open_shared_resource(
        self: Arc<Self>,
        _object: Arc<dyn SharedObject>,
        _count: u32,
    ) -> Result<OpenedResource> {
        Err(1)
    }
    fn create_allocation(self: Arc<Self>, _args: AllocationCreate) -> Result<AllocationCreated> {
        Err(1)
    }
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
    fn create_hw_queue_with_ring(
        self: Arc<Self>,
        _flags: u32,
        _data: &mut [u8],
        _allocation: Arc<dyn Allocation>,
    ) -> Result<HwQueueInfo> {
        Err(1)
    }
    fn create_hw_queue(self: Arc<Self>, _flags: u32, _data: &mut [u8]) -> Result<HwQueueInfo> {
        Err(1)
    }
    fn control(&self, _operation: abi::Operation, _data: &mut [u8]) -> Result<u32> {
        Err(1)
    }
}
pub trait PagingQueue: Any + Send + Sync {}
pub trait HwQueue: Any + Send + Sync {}
pub struct HwQueueInfo {
    pub status: u32,
    pub queue: Arc<dyn HwQueue>,
    pub fence: Arc<dyn Synchronization>,
    pub memory: Arc<dyn MappedMemory>,
    pub gpu_address: u64,
}
pub trait Resource: Any + Send + Sync {
    /// True for resource-owned buffers whose final native release already
    /// performs synchronous destruction of the sole allocation.
    fn synchronous_destroy(&self) -> bool {
        false
    }
    fn allows_append(&self) -> bool {
        true
    }
}
pub trait Allocation: Any + Send + Sync {
    fn individually_destroyable(&self) -> bool {
        true
    }
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SharedKind {
    Synchronization,
    Resource,
}
pub trait SharedObject: Any + Send + Sync {
    fn kind(&self) -> SharedKind;
}
pub enum ShareSource {
    Synchronization(Arc<dyn Synchronization>),
    Resource(Arc<dyn Resource>),
}
pub struct ResourceInfo {
    pub status: u32,
    pub runtime_size: u32,
    pub resource_size: u32,
    pub allocation_size: u32,
    pub count: u32,
}
pub struct OpenedAllocation {
    pub object: Arc<dyn Allocation>,
    pub private_offset: usize,
    pub private_size: usize,
}
pub struct OpenedResource {
    pub status: u32,
    pub resource: Arc<dyn Resource>,
    pub allocations: Vec<OpenedAllocation>,
    pub runtime: Vec<u8>,
    pub private: Vec<u8>,
    pub allocation_private: Vec<u8>,
}
/// Retained canonical CPU storage supplied to an actual native device.
///
/// # Safety
/// Retain the original writable bytes and residency charges for the entire
/// object lifetime. Hosted exposes a stable contiguous alias governed by the
/// native API's synchronization. A resident provider uses bounded pin access
/// and must never interpret a guest address as a host pointer.
pub unsafe trait Sysmem: Any + Send + Sync {
    #[cfg(not(target_os = "none"))]
    fn pointer(&self) -> *mut u8;
    #[cfg(target_os = "none")]
    fn read_into(&self, offset: usize, dst: &mut [u8]) -> Result<()>;
    #[cfg(target_os = "none")]
    fn write(&self, offset: usize, src: &[u8]) -> Result<()>;
    fn length(&self) -> usize;
}
pub struct StandardAllocation {
    pub kind: u32,
    pub size: u64,
    pub flags: u32,
}
pub struct AllocationInput {
    pub sysmem: Option<Arc<dyn Sysmem>>,
    pub private: Vec<u8>,
    pub source: u32,
    pub flags: u32,
    pub priority: u32,
}
pub struct AllocationCreate {
    pub resource: Option<Arc<dyn Resource>>,
    pub runtime: Vec<u8>,
    pub private: Vec<u8>,
    pub standard: Option<StandardAllocation>,
    pub inputs: Vec<AllocationInput>,
    pub flags: u32,
    pub tracing: u64,
}
pub struct AllocationOutput {
    pub object: Arc<dyn Allocation>,
    pub private: Vec<u8>,
}
pub struct AllocationCreated {
    pub status: u32,
    pub resource: Option<Arc<dyn Resource>>,
    pub allocations: Vec<AllocationOutput>,
    pub private: Vec<u8>,
}
pub struct AllocationProperties {
    pub supported_segments: u32,
    pub preferred_segments: u32,
    pub mask: u32,
}
pub struct MemoryCall {
    pub operation: abi::Operation,
    pub device: Option<Arc<dyn Device>>,
    pub queue: Option<Arc<dyn PagingQueue>>,
    pub resource: Option<Arc<dyn Resource>>,
    pub resources: Vec<Arc<dyn Resource>>,
    pub allocations: Vec<Arc<dyn Allocation>>,
    pub priorities: Vec<u32>,
    pub flags: u32,
    pub priority: u32,
    pub offset: u64,
    pub length: u64,
    pub properties: Option<AllocationProperties>,
}
pub struct MemoryResult {
    pub status: u32,
    pub fence: u64,
    pub bytes: u64,
    pub values: Vec<u32>,
}
pub trait GpuRange: Any + Send + Sync {
    fn adapter_luid(&self) -> u64;
    fn contains(&self, address: u64, length: u64) -> bool;
    /// Nonblocking ownership metadata; called under the short VFS index lock.
    fn empty(&self) -> bool;
}
pub enum GpuOwner {
    Adapter(Arc<dyn Adapter>),
    Queue(Arc<dyn PagingQueue>),
}
pub struct GpuReserve {
    pub owner: GpuOwner,
    pub base: u64,
    pub minimum: u64,
    pub maximum: u64,
    pub size: u64,
    pub kind: u32,
    pub protection: u64,
}
pub struct GpuMap {
    pub queue: Arc<dyn PagingQueue>,
    pub allocation: Option<Arc<dyn Allocation>>,
    pub ranges: Vec<Arc<dyn GpuRange>>,
    pub base: u64,
    pub minimum: u64,
    pub maximum: u64,
    pub offset_pages: u64,
    pub size_pages: u64,
    pub protection: u64,
    pub driver_protection: u64,
}
pub struct GpuUpdateOp {
    pub kind: u32,
    pub base: u64,
    pub size: u64,
    pub allocation: Option<Arc<dyn Allocation>>,
    pub allocation_offset: u64,
    pub allocation_size: u64,
    pub destination: u64,
    pub protection: u64,
    pub driver_protection: u64,
}
pub struct GpuUpdate {
    pub device: Arc<dyn Device>,
    pub context: Arc<dyn Context>,
    pub fence: Arc<dyn Synchronization>,
    pub value: u64,
    pub flags: u32,
    pub operations: Vec<GpuUpdateOp>,
    pub ranges: Vec<Arc<dyn GpuRange>>,
}
pub enum CommandTarget {
    Contexts(Vec<Arc<dyn Context>>),
    Queue(Arc<dyn HwQueue>),
}
pub struct Command {
    pub target: CommandTarget,
    pub address: u64,
    pub length: u32,
    pub flags: u32,
    pub present: u64,
    pub fence: u64,
    pub private: Vec<u8>,
    pub primaries: Vec<Arc<dyn Allocation>>,
    pub histories: Vec<Arc<dyn Allocation>>,
    pub ranges: Vec<Arc<dyn GpuRange>>,
}
pub struct HwQueueSync {
    pub wait: bool,
    pub queues: Vec<Arc<dyn HwQueue>>,
    pub objects: Vec<Arc<dyn Synchronization>>,
    pub values: Vec<u64>,
    pub flags: u32,
}
pub enum Submission {
    Command(Command),
    Synchronize(HwQueueSync),
}
pub enum GpuCall {
    Submission(Submission),
    Reserve(GpuReserve),
    Map(GpuMap),
    Update(GpuUpdate),
    Free {
        ranges: Vec<Arc<dyn GpuRange>>,
        adapter: Arc<dyn Adapter>,
        base: u64,
        size: u64,
    },
}
pub struct GpuResult {
    pub status: u32,
    pub address: u64,
    pub fence: u64,
    pub range: Option<Arc<dyn GpuRange>>,
}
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
    /// Resident providers retain the callback until completion or cancellation.
    /// Dropping this registration disarms it. Callers check ready after subscribing
    /// to cover completion before the registration became visible.
    #[cfg(target_os = "none")]
    fn subscribe(&self, wake: Arc<dyn Fn() + Send + Sync>) -> alloc::boxed::Box<dyn Send + Sync>;
    #[cfg(not(target_os = "none"))]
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
    fn share(&self, _source: ShareSource) -> Result<(u32, Arc<dyn SharedObject>)> {
        Err(1)
    }
    fn gpu(&self, _call: GpuCall) -> Result<GpuResult> {
        Err(1)
    }
    fn memory(&self, _call: MemoryCall) -> Result<MemoryResult> {
        Err(1)
    }
    fn synchronize(&self, _call: SyncCall) -> Result<SyncResult> {
        Err(1)
    }
    fn enumerate(&self, filter: u64) -> Result<Vec<AdapterInfo>>;
    fn open(&self, luid: u64) -> Result<AdapterInfo>;
}

/// NVIDIA 610.88 CUDA can supply uninitialized allocator contents for
/// capability discovery. Preserve only NVML's explicit versioned prefix.
pub fn prepare_nvidia_capabilities(data: &mut [u8]) -> bool {
    if data.len() != 50_600 {
        return false;
    }
    let prefix = [0x4e564441u32, 0x10004, 50_600, 0x4e562a2a, 1];
    if prefix
        .iter()
        .zip(data[..20].chunks_exact(4))
        .all(|(v, b)| v.to_le_bytes() == b)
    {
        data[20..].fill(0);
    } else {
        data.fill(0);
    }
    true
}

#[path = "dxg_nvidia.rs"]
pub mod nvidia;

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
            data[end..].iter().all(|b| *b == 0) && core::str::from_utf8(&data[..end]).is_ok()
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
        && data[3168..3188].iter().all(|b| *b == 0)
        && matches!(
            u32::from_le_bytes(data[3188..3192].try_into().unwrap()),
            0 | 1
        )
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
    fn private_capabilities_discard_the_entire_uninitialized_input() {
        for byte in [0, 0xa6, 0xff] {
            let mut query = vec![byte; 50_600];
            query[1_928..1_932].copy_from_slice(&0x1daa1u32.to_le_bytes());
            assert!(prepare_nvidia_capabilities(&mut query));
            assert!(query.iter().all(|b| *b == 0));
        }
        let mut query = vec![0xa6; 50_600];
        for (i, v) in [0x4e564441u32, 0x10004, 50_600, 0x4e562a2a, 1]
            .into_iter()
            .enumerate()
        {
            query[4 * i..4 * i + 4].copy_from_slice(&v.to_le_bytes());
        }
        let header = query[..20].to_vec();
        assert!(prepare_nvidia_capabilities(&mut query));
        assert_eq!(query[..20], header);
        assert!(query[20..].iter().all(|b| *b == 0));
        assert!(!prepare_nvidia_capabilities(&mut []));
        assert!(!prepare_nvidia_capabilities(&mut vec![0; 50_608]));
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

/// Pointer-free type-3 HW queue input constructed by the original NVIDIA
/// libnvdxgdmal callback. Other inline variants have distinct authority/fields.
pub fn inline_nvidia_hw_queue(data: &[u8]) -> bool {
    let header = [0x4e564441u32, 0x10000, 180, 0x4e562a2a];
    data.len() == 180
        && header
            .iter()
            .zip(data[..16].chunks_exact(4))
            .all(|(word, bytes)| word.to_le_bytes() == bytes)
        && data[16] == 0
        && data[17] == 2
        && data[18..].iter().all(|b| *b == 0)
}

#[cfg(test)]
mod hw_queue_tests {
    use super::*;
    #[test]
    fn queue_metadata_admits_only_the_pointer_free_observed_form() {
        let mut data = vec![0; 180];
        for (i, word) in [0x4e564441u32, 0x10000, 180, 0x4e562a2a]
            .into_iter()
            .enumerate()
        {
            data[i * 4..i * 4 + 4].copy_from_slice(&word.to_le_bytes());
        }
        data[17] = 2;
        assert!(inline_nvidia_hw_queue(&data));
        for offset in [0, 4, 8, 12, 16, 17, 18, 24, 32, 64, 92, 120, 179] {
            let mut invalid = data.clone();
            invalid[offset] ^= 1;
            assert!(!inline_nvidia_hw_queue(&invalid), "offset {offset}");
        }
        data[17] = 6;
        assert!(!inline_nvidia_hw_queue(&data));
        assert!(!inline_nvidia_hw_queue(&[]));
    }
}
