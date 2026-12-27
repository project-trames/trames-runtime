// SPDX-License-Identifier: GPL-3.0-or-later
//! Experimental /dev/dxg ABI. Typed host objects stay in the originating process.
//! Inputs precede provider effects; accepted controls retain outputs and roll
//! back unpublished handles if their original copyout is cancelled or faults.
use super::*;
use alloc::sync::Weak;
use core::{sync::atomic::AtomicU32, sync::atomic::Ordering};
#[cfg(not(target_os = "none"))]
use std::sync::Mutex;
use trames_memory::{CopiedOutput, CpuMemory, MappingLease, Memory, SharedMapping, PAGE_SIZE};
use trames_platform::dxg::abi::Operation;
pub use trames_platform::dxg::{
    Adapter, AdapterInfo, Allocation, Backend, Completion, Context, ContextArgs, Device,
    MappedMemory, PagingQueue, PagingQueueInfo, Resource, SyncArgs, SyncCall, SyncInfo,
    Synchronization,
};
use trames_shared::Published;
use trames_shared::{collections::CatalogMap, state::Catalog};
#[path = "dxg_allocations.rs"]
mod allocations;
#[path = "dxg_gpuva.rs"]
mod gpuva;
#[path = "dxg_events.rs"]
mod notifications;
#[path = "dxg_sharing.rs"]
mod sharing;
#[path = "dxg_submission.rs"]
mod submission;
#[path = "dxg_sync_file.rs"]
mod sync_interop;
#[cfg(any(test, target_os = "none", all(windows, target_arch = "x86_64")))]
#[path = "dxg_wire.rs"]
pub mod wire;
pub use allocations::NativeProgress;

#[cfg(target_os = "none")]
pub(crate) fn resident_subscription(
    completion: &dyn Completion,
    signal: &Arc<IoSignal>,
) -> Box<dyn Send + Sync> {
    let signal = Arc::downgrade(signal);
    completion.subscribe(Arc::new(move || {
        if let Some(signal) = signal.upgrade() {
            signal.notify();
        }
    }))
}

type StorageMaps = Arc<Catalog<BTreeMap<usize, Weak<SharedMapping>>>>;
static STORAGE_MAPS: Published<StorageMaps> = Published::new();

const OPEN: u32 = 0xc00c4701;
const CREATE_DEVICE: u32 = 0xc0404702;
const DESTROY_DEVICE: u32 = 0xc0044719;
const CREATE_CONTEXT: u32 = 0xc0284704;
const DESTROY_CONTEXT: u32 = 0xc0044705;
const QUERY: u32 = 0xc0184709;
const ENUM2: u32 = 0xc0104714;
const CLOSE: u32 = 0xc0044715;
const ENUM3: u32 = 0xc018473e;
const FEATURE: u32 = 0xc00c4749;

pub(super) struct Devices {
    backend: Arc<dyn Backend>,
    processes: Catalog<BTreeMap<u32, Weak<File>>>,
    mappings: StorageMaps,
}
impl Devices {
    fn new(backend: Arc<dyn Backend>) -> Arc<Self> {
        Arc::new(Self {
            backend,
            processes: Default::default(),
            mappings: STORAGE_MAPS.get_or_publish(Default::default).clone(),
        })
    }
    pub(super) fn open(&self, tgid: u32) -> Arc<File> {
        self.processes.edit(|processes| {
            if let Some(file) = processes.get(&tgid).and_then(Weak::upgrade) {
                return file;
            }
            processes.retain(|_, process| process.strong_count() != 0);
            let file = Arc::new(File {
                tgid,
                backend: self.backend.clone(),
                next: AtomicU32::new(1),
                objects: Default::default(),
                mappings: self.mappings.clone(),
                notifications: Default::default(),
                gpu_ranges: Default::default(),
            });
            processes.insert(tgid, Arc::downgrade(&file));
            file
        })
    }
}
pub struct File {
    tgid: u32,
    backend: Arc<dyn Backend>,
    next: AtomicU32,
    objects: Catalog<CatalogMap<u32, Object>>,
    mappings: StorageMaps,
    notifications: Catalog<CatalogMap<usize, Arc<notifications::Notification>>>,
    gpu_ranges: Catalog<Vec<Arc<dyn trames_platform::dxg::GpuRange>>>,
}
#[derive(Clone)]
enum Object {
    Adapter(Arc<AdapterInfo>),
    Device(Arc<dyn Device>),
    Context {
        device: u32,
        native: Arc<dyn Context>,
    },
    Resource {
        device: u32,
        native: Arc<dyn Resource>,
    },
    Allocation {
        device: u32,
        parent: u32,
        native: Arc<dyn Allocation>,
        sysmem: Option<u64>,
    },
    PagingQueue {
        device: u32,
        native: Arc<dyn PagingQueue>,
        mapping: Arc<Published<Vec<MappingLease>>>,
    },
    HwQueue {
        context: u32,
        device: u32,
        native: Arc<dyn trames_platform::dxg::HwQueue>,
        mapping: Arc<Published<Vec<MappingLease>>>,
    },
    Synchronization {
        parent: u32,
        native: Arc<dyn Synchronization>,
        mapping: Option<Arc<Published<Vec<MappingLease>>>>,
        notification: Option<NativeEvent>,
    },
}
impl Object {
    fn parent(&self) -> Option<u32> {
        match self {
            Self::Adapter(_) | Self::Device(_) => None,
            Self::Context { device, .. }
            | Self::PagingQueue { device, .. }
            | Self::Resource { device, .. } => Some(*device),
            Self::Allocation { parent, .. } => Some(*parent),
            Self::HwQueue { context, .. } => Some(*context),
            Self::Synchronization { parent, .. } => Some(*parent),
        }
    }
}
struct MappingImport {
    native: Arc<dyn MappedMemory>,
    owner: Arc<Published<Vec<MappingLease>>>,
    output: u64,
    after: Vec<(u64, Vec<u8>)>,
    whole: Option<(u64, Vec<u8>, usize)>,
}
/// Retained by the original ioctl across real user-copy waits, not recomputed.
pub struct Control {
    file: Arc<File>,
    unpublished: Vec<u32>,
    imports: Vec<MappingImport>,
    cleanup: bool,
    factory: Option<DescriptorFactory>,
    #[cfg(target_os = "none")]
    registration: Option<Box<dyn Send + Sync>>,
    completion: Option<Arc<dyn Completion>>,
    accepted: BTreeMap<u32, Object>,
    native_work: Option<allocations::CreateWork>,
    gpu_work: Option<gpuva::Work>,
    executor: Option<Arc<dyn trames_memory::SyncExecutor>>,
    prepared_fd: Option<crate::PreparedDescriptor>,
}
impl Control {
    pub fn new(file: Arc<File>) -> Self {
        Self {
            file,
            unpublished: Vec::new(),
            imports: Vec::new(),
            cleanup: false,
            factory: None,
            #[cfg(target_os = "none")]
            registration: None,
            completion: None,
            accepted: BTreeMap::new(),
            native_work: None,
            gpu_work: None,
            executor: crate::file_actor::sync_executor(),
            prepared_fd: None,
        }
    }
    pub fn finish(mut self) -> Result<()> {
        if let Some(fd) = self.prepared_fd.take() {
            fd.publish()?;
        }
        self.unpublished.clear();
        Ok(())
    }
    pub fn with_factory(file: Arc<File>, factory: DescriptorFactory) -> Self {
        let mut control = Self::new(file);
        control.factory = Some(factory);
        control
    }
    pub fn with_executor(mut self, executor: Option<Arc<dyn trames_memory::SyncExecutor>>) -> Self {
        if executor.is_some() {
            self.executor = executor;
        }
        self
    }
    pub fn completion(&self) -> Option<Arc<dyn Completion>> {
        self.completion.clone()
    }
    /// Arm the accepted completion before retrying ready. The original
    /// control retains a resident registration until resume or cancellation.
    pub fn subscribe_completion(
        &mut self,
        signal: &Arc<IoSignal>,
        subscriptions: &mut Vec<IoSubscription>,
    ) {
        let completion = self.completion.as_ref().expect("pending device work");
        #[cfg(not(target_os = "none"))]
        {
            let fd = completion
                .descriptor()
                .map(|fd| HostFd::retained(fd, Arc::new(completion.clone())));
            subscriptions.push(IoSubscription::native(fd, signal));
        }
        #[cfg(target_os = "none")]
        {
            let _ = subscriptions;
            self.registration = Some(resident_subscription(&**completion, signal));
        }
    }
    pub fn completion_ready(&mut self) -> Result<bool> {
        if let Some(completion) = &self.completion {
            if !completion.ready().map_err(Errno)? {
                return Ok(false);
            }
            #[cfg(target_os = "none")]
            drop(self.registration.take());
            self.completion = None;
        }
        Ok(true)
    }
    fn object(&mut self, handle: u32) -> Result<Object> {
        if let Some(object) = self.accepted.get(&handle) {
            return Ok(object.clone());
        }
        let object = self.file.lookup(handle).ok_or(Errno(22))?;
        self.accepted.insert(handle, object.clone());
        Ok(object)
    }
    pub fn has_mapping_work(&self) -> bool {
        !self.imports.is_empty() || self.cleanup
    }
    pub fn apply_mappings(
        &mut self,
        memory: &mut Memory,
        output: &mut CopiedOutput,
    ) -> Result<bool> {
        while let Some(import) = self.imports.pop() {
            let native = import.native;
            let length = native.length() as u64;
            if length == 0
                || !length.is_multiple_of(PAGE_SIZE)
                || !(native.base() as usize).is_multiple_of(PAGE_SIZE as usize)
                || native
                    .offset()
                    .checked_add(8)
                    .is_none_or(|end| end > native.length())
            {
                return Err(Errno(22));
            }
            // Provider queries are outside the repeatable table edit. Only
            // the winning alias escapes, and no guest mapping is installed here.
            let key = native.storage_key();
            let writable = native.writable();
            let base = native.base();
            let mapping = self.file.mappings.edit(|mappings| {
                mappings.retain(|_, mapping| mapping.strong_count() != 0);
                if let Some(mapping) = mappings.get(&key).and_then(Weak::upgrade) {
                    mapping
                } else {
                    // SAFETY: MappedMemory retains complete stable native bytes,
                    // including their actual physical access and owner cohort.
                    let mapping = unsafe {
                        if writable {
                            SharedMapping::from_allocation(base, length as usize, native.clone())
                        } else {
                            SharedMapping::from_readonly_allocation(
                                base,
                                length as usize,
                                native.clone(),
                            )
                        }
                    };
                    let mapping = Arc::new(mapping);
                    mappings.insert(key, Arc::downgrade(&mapping));
                    mapping
                }
            });
            let start = 0x7fff_fc00_0000u64.min(memory.va_limit().saturating_sub(0x400_0000));
            let address = memory
                .find_free(start, length)
                .or_else(|| memory.find_free(0x1000_0000, length))
                .ok_or(Errno(12))?;
            let lease = memory
                .map_imported_resource(
                    address,
                    length,
                    (*mapping).clone().retaining(mapping.clone()),
                )
                .map_err(|_| Errno(12))?;
            import.owner.set(vec![lease]).map_err(|_| Errno(22))?;
            let value = (address + native.offset() as u64).to_le_bytes();
            if let Some((address, mut bytes, at)) = import.whole {
                bytes[at..at + 8].copy_from_slice(&value);
                output.push(address, bytes);
            } else {
                output.push_scalar(import.output, &value);
            }
            for (address, bytes) in import.after {
                output.push(address, bytes);
            }
            self.cleanup = true;
        }
        if self.cleanup {
            if !memory.reap_mapping_cleanup().map_err(|_| Errno(12))? {
                return Ok(false);
            }
            self.cleanup = false;
        }
        Ok(true)
    }
    fn insert(&mut self, info: AdapterInfo) -> Result<u32> {
        self.insert_object(Object::Adapter(Arc::new(info)))
    }
    fn insert_object(&mut self, object: Object) -> Result<u32> {
        let id = self
            .file
            .next
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .map_err(|_| Errno(24))?;
        self.file
            .objects
            .edit(|objects| objects.insert(id, object.clone()));
        self.unpublished.push(id);
        Ok(id)
    }
    fn insert_context(
        &mut self,
        parent: u32,
        original: &Arc<dyn Device>,
        native: Arc<dyn Context>,
    ) -> Result<u32> {
        let id = self
            .file
            .next
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .map_err(|_| Errno(24))?;
        self.file.objects.edit(|objects| {
            if !matches!(objects.get(&parent), Some(Object::Device(device)) if Arc::ptr_eq(device, original))
            {
                return Err(Errno(22));
            }
            objects.insert(
                id,
                Object::Context {
                    device: parent,
                    native: native.clone(),
                },
            );
            Ok(())
        })?;
        self.unpublished.push(id);
        Ok(id)
    }
    fn insert_queue(
        &mut self,
        parent: u32,
        original: &Arc<dyn Device>,
        info: PagingQueueInfo,
        output: u64,
    ) -> Result<(u32, u32)> {
        let reserve = || {
            self.file
                .next
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
                .map_err(|_| Errno(24))
        };
        let queue = reserve()?;
        let fence = reserve()?;
        let mapping = Arc::new(Published::new());
        self.file.objects.edit(|objects| {
            if !matches!(objects.get(&parent), Some(Object::Device(device)) if Arc::ptr_eq(device, original))
            {
                return Err(Errno(22));
            }
            objects.insert(
                queue,
                Object::PagingQueue {
                    device: parent,
                    native: info.queue.clone(),
                    mapping: mapping.clone(),
                },
            );
            objects.insert(
                fence,
                Object::Synchronization {
                    parent: queue,
                    native: info.fence.clone(),
                    mapping: None,
                    notification: None,
                },
            );
            Ok(())
        })?;
        self.unpublished.extend([queue, fence]);
        self.imports.push(MappingImport {
            native: info.memory,
            owner: mapping,
            output,
            after: Vec::new(),
            whole: None,
        });
        Ok((queue, fence))
    }
    fn insert_sync(
        &mut self,
        parent: u32,
        original: &Arc<dyn Device>,
        info: SyncInfo,
        output: u64,
        notification: Option<NativeEvent>,
    ) -> Result<u32> {
        let id = self
            .file
            .next
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .map_err(|_| Errno(24))?;
        let mapping = info.memory.as_ref().map(|_| Arc::new(Published::new()));
        self.file.objects.edit(|objects| {
            if !matches!(objects.get(&parent), Some(Object::Device(device)) if Arc::ptr_eq(device, original))
            {
                return Err(Errno(22));
            }
            objects.insert(
                id,
                Object::Synchronization {
                    parent,
                    native: info.object.clone(),
                    mapping: mapping.clone(),
                    notification: notification.clone(),
                },
            );
            Ok(())
        })?;
        self.unpublished.push(id);
        if let Some(native) = info.memory {
            self.imports.push(MappingImport {
                native,
                owner: mapping.unwrap(),
                output,
                after: Vec::new(),
                whole: None,
            });
        }
        Ok(id)
    }
}
impl Drop for Control {
    fn drop(&mut self) {
        // Release native adapters after unlocking the small handle index.
        if self.unpublished.is_empty() {
            return;
        }
        let removed: Vec<_> = self.file.objects.edit(|table| {
            self.unpublished
                .iter()
                .filter_map(|id| table.remove(id))
                .collect()
        });
        drop(removed);
    }
}
fn read_u32s(memory: &impl CpuMemory, address: u64, count: usize) -> Result<Vec<u32>> {
    let mut data = vec![0; count.checked_mul(4).ok_or(Errno(22))?];
    memory.read(address, &mut data).map_err(|_| Errno(14))?;
    Ok(data
        .chunks_exact(4)
        .map(|word| u32::from_le_bytes(word.try_into().unwrap()))
        .collect())
}
fn read_u64s(memory: &impl CpuMemory, address: u64, count: usize) -> Result<Vec<u64>> {
    let mut data = vec![0; count.checked_mul(8).ok_or(Errno(22))?];
    memory.read(address, &mut data).map_err(|_| Errno(14))?;
    Ok(data
        .chunks_exact(8)
        .map(|word| u64::from_le_bytes(word.try_into().unwrap()))
        .collect())
}
fn u32_at(data: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(data[at..at + 4].try_into().unwrap())
}
fn u64_at(data: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(data[at..at + 8].try_into().unwrap())
}
impl File {
    fn lookup(&self, handle: u32) -> Option<Object> {
        self.objects
            .inspect(|objects| objects.get(&handle).cloned())
    }
    fn remove_tree(
        &self,
        control: &mut Control,
        handle: u32,
        class: fn(&Object) -> bool,
    ) -> Result<()> {
        let removed = self.objects.edit(|objects| {
            if !objects.get(&handle).is_some_and(class) {
                return Err(Errno(22));
            }
            let mut ids = vec![handle];
            let mut children = BTreeMap::<u32, Vec<u32>>::new();
            for (id, object) in objects.iter() {
                if let Some(parent) = object.parent() {
                    children.entry(parent).or_default().push(*id);
                }
            }
            let mut cursor = 0;
            while cursor < ids.len() {
                let parent = ids[cursor];
                if let Some(next) = children.remove(&parent) {
                    ids.extend(next);
                }
                cursor += 1;
            }
            Ok(ids
                .into_iter()
                .rev()
                .filter_map(|id| objects.remove(&id))
                .collect::<Vec<_>>())
        })?;
        control.cleanup |= removed.iter().any(|object| matches!(object, Object::PagingQueue { mapping, .. } if mapping.get().is_some())
            || matches!(object, Object::HwQueue { mapping, .. } if mapping.get().is_some())
            || matches!(object, Object::Synchronization { mapping: Some(mapping), .. } if mapping.get().is_some()));
        drop(removed);
        Ok(())
    }
    fn adapter(&self, handle: u32) -> Result<Arc<AdapterInfo>> {
        match self.lookup(handle) {
            Some(Object::Adapter(info)) => Ok(info),
            _ => Err(Errno(22)),
        }
    }
    pub fn prepare_ioctl(
        &self,
        control: &mut Control,
        tgid: u32,
        request: u32,
        address: u64,
        memory: &impl CpuMemory,
        output: &mut CopiedOutput,
    ) -> Result<u64> {
        if tgid != self.tgid {
            return Err(Errno(25));
        }
        let result = self.prepare(control, request, address, memory, output);
        #[cfg(not(target_os = "none"))]
        if std::env::var_os("TRAMES_DXG_TRACE").is_some() {
            trames_shared::eprintln!("[dxg] tgid={tgid} ioctl={request:#010x} result={result:?}");
        }
        result
    }
    fn prepare(
        &self,
        control: &mut Control,
        request: u32,
        address: u64,
        memory: &impl CpuMemory,
        output: &mut CopiedOutput,
    ) -> Result<u64> {
        let Some(operation) = Operation::decode(request) else {
            return Err(Errno(25));
        };
        if allocations::handles(operation) {
            return allocations::prepare(self, control, operation, address, memory, output);
        }
        if sharing::handles(operation) {
            return sharing::prepare(self, control, operation, address, memory, output);
        }
        if sync_interop::handles(operation) {
            return sync_interop::prepare(self, control, operation, address, memory, output);
        }
        if submission::handles(operation) {
            return submission::prepare(self, control, operation, address, memory, output);
        }
        if gpuva::handles(operation) {
            return gpuva::prepare(self, control, operation, address, memory);
        }
        if matches!(
            operation,
            Operation::SignalSynchronizationObject2
                | Operation::WaitForSynchronizationObject2
                | Operation::SignalSynchronizationObjectFromCpu
                | Operation::WaitForSynchronizationObjectFromCpu
                | Operation::SignalSynchronizationObjectFromGpu
                | Operation::WaitForSynchronizationObjectFromGpu
                | Operation::SignalSynchronizationObjectFromGpu2
        ) {
            let mut args = vec![0; ((request >> 16) & 0x3fff) as usize];
            memory.read(address, &mut args).map_err(|_| Errno(14))?;
            let fixed = matches!(
                operation,
                Operation::SignalSynchronizationObject2 | Operation::WaitForSynchronizationObject2
            );
            let gpu2 = operation == Operation::SignalSynchronizationObjectFromGpu2;
            let cpu = matches!(
                operation,
                Operation::SignalSynchronizationObjectFromCpu
                    | Operation::WaitForSynchronizationObjectFromCpu
            );
            let flags = match operation {
                Operation::SignalSynchronizationObject2 => u32_at(&args, 136),
                Operation::SignalSynchronizationObjectFromGpu2 => u32_at(&args, 16),
                Operation::SignalSynchronizationObjectFromCpu => u32_at(&args, 24),
                Operation::WaitForSynchronizationObjectFromCpu => u32_at(&args, 32),
                _ => 0,
            };
            let count = u32_at(&args, if gpu2 { 0 } else { 4 }) as usize;
            if count > 131_072 || (fixed && count > 32) || (count == 0 && flags & 2 == 0) {
                return Err(Errno(22));
            }
            let handles = if fixed {
                (0..count).map(|i| u32_at(&args, 8 + 4 * i)).collect()
            } else {
                read_u32s(memory, u64_at(&args, 8), count)?
            };
            let mut objects = Vec::with_capacity(count);
            let mut targets = Vec::with_capacity(count);
            for handle in handles {
                match control.object(handle)? {
                    Object::Synchronization {
                        native,
                        notification,
                        ..
                    } => {
                        objects.push(native);
                        targets.push(notification);
                    }
                    _ => return Err(Errno(22)),
                }
            }
            let mut device = None;
            let mut context = None;
            if !gpu2 {
                match control.object(u32_at(&args, 0))? {
                    Object::Device(native) if cpu => device = Some(native),
                    Object::Context { native, .. } if !cpu => context = Some(native),
                    _ => return Err(Errno(22)),
                }
            }
            let mut contexts = Vec::new();
            if matches!(
                operation,
                Operation::SignalSynchronizationObject2
                    | Operation::SignalSynchronizationObjectFromGpu2
            ) {
                let count = u32_at(&args, if gpu2 { 20 } else { 140 }) as usize;
                if count > 131_072 || (!gpu2 && count > 64) {
                    return Err(Errno(22));
                }
                let handles = if gpu2 {
                    read_u32s(memory, u64_at(&args, 24), count)?
                } else {
                    (0..count).map(|i| u32_at(&args, 144 + 4 * i)).collect()
                };
                for handle in handles {
                    match control.object(handle)? {
                        Object::Context { native, .. } => contexts.push(native),
                        _ => return Err(Errno(22)),
                    }
                }
            }
            let mut value = 0;
            let mut values = Vec::new();
            if fixed {
                value = u64_at(
                    &args,
                    if operation == Operation::SignalSynchronizationObject2 {
                        400
                    } else {
                        136
                    },
                );
            } else if gpu2 {
                if flags & 2 != 0 {
                    value = u64_at(&args, 32);
                } else {
                    values = read_u64s(memory, u64_at(&args, 32), count)?;
                }
            } else if operation == Operation::WaitForSynchronizationObjectFromGpu
                && objects.first().is_some_and(|object| !object.monitored())
            {
                value = u64_at(&args, 16);
            } else {
                values = read_u64s(memory, u64_at(&args, 16), count)?;
            }
            let event_fd = if operation == Operation::WaitForSynchronizationObjectFromCpu {
                let event = u64_at(&args, 24);
                (event != 0).then_some(event)
            } else if matches!(
                operation,
                Operation::SignalSynchronizationObject2
                    | Operation::SignalSynchronizationObjectFromGpu2
            ) && flags & 2 != 0
            {
                // The pinned kernel's GPU2 variant uses zero as a null event
                // and requires no objects. Legacy Signal2 accepts eventfd 0.
                if gpu2 && (value == 0 || count != 0) {
                    return Err(Errno(22));
                }
                Some(value)
            } else {
                None
            };
            let event = if let Some(event_fd) = event_fd {
                Some(
                    control
                        .factory
                        .as_ref()
                        .ok_or(Errno(95))?
                        .native_event(event_fd as u32)?,
                )
            } else {
                None
            };
            let result = self
                .backend
                .synchronize(SyncCall {
                    operation,
                    device,
                    context,
                    contexts,
                    objects,
                    values,
                    value,
                    flags,
                })
                .map_err(Errno)?;
            for (index, completion) in result.notifications {
                let event = targets.get(index).cloned().flatten().ok_or(Errno(22))?;
                notifications::attach(&control.file, completion, event)?;
            }
            if let Some(completion) = result.completion {
                if let Some(event) = event {
                    notifications::attach(&control.file, completion, event)?;
                } else {
                    control.completion = Some(completion);
                }
            }
            return Ok(u64::from(result.status));
        }
        // The public scalar family shares one captured-input/native-effect/
        // retained-output path. Pointer and mapping controls are separate.
        let scalar = match operation {
            Operation::QueryVideoMemoryInfo | Operation::ChangeVideoMemoryReservation => {
                Some((8, 0))
            }
            Operation::QueryClockCalibration | Operation::FlushHeapTransitions => Some((0, 0)),
            Operation::GetDeviceState | Operation::MarkDeviceAsError => Some((0, 1)),
            Operation::GetContextInProcessSchedulingPriority
            | Operation::GetContextSchedulingPriority
            | Operation::SetContextInProcessSchedulingPriority
            | Operation::SetContextSchedulingPriority => Some((0, 2)),
            _ => None,
        };
        if let Some((at, class)) = scalar {
            let size = ((request >> 16) & 0x3fff) as usize;
            let mut args = vec![0; size];
            memory.read(address, &mut args).map_err(|_| Errno(14))?;
            let handle = u32_at(&args, at);
            let object = self.lookup(handle).ok_or(Errno(22))?;
            let status = match (class, object) {
                (0, Object::Adapter(info)) => info.adapter.control(operation, &mut args),
                (1, Object::Device(device)) => device.control(operation, &mut args),
                (2, Object::Context { native, .. }) => native.control(operation, &mut args),
                _ => return Err(Errno(22)),
            }
            .map_err(Errno)?;
            // Only documented outputs are copied, never native identifiers.
            let range = match operation {
                Operation::QueryVideoMemoryInfo => Some(16..48),
                Operation::QueryClockCalibration => Some(12..40),
                Operation::GetDeviceState => Some(8..56),
                Operation::GetContextInProcessSchedulingPriority
                | Operation::GetContextSchedulingPriority => Some(4..8),
                _ => None,
            };
            if let Some(range) = range {
                output.push(
                    address.checked_add(range.start as u64).ok_or(Errno(14))?,
                    args[range].to_vec(),
                );
            }
            return Ok(u64::from(status));
        }
        match operation as u32 {
            ENUM2 | ENUM3 => {
                let (filter, capacity, pointer, count_address) = if request == ENUM3 {
                    let args = memory.read_array::<24>(address).map_err(|_| Errno(14))?;
                    (
                        u64_at(&args, 0),
                        u32_at(&args, 8),
                        u64_at(&args, 16),
                        address.checked_add(8).ok_or(Errno(14))?,
                    )
                } else {
                    let args = memory.read_array::<16>(address).map_err(|_| Errno(14))?;
                    (0, u32_at(&args, 0), u64_at(&args, 8), address)
                };
                if filter & !3 != 0 || (pointer != 0 && capacity > 64) {
                    return Err(Errno(22));
                }
                let entries = self.backend.enumerate(filter).map_err(Errno)?;
                if pointer != 0 && (capacity as usize) < entries.len() {
                    return Err(Errno(75));
                }
                output.push_scalar(count_address, &(entries.len() as u32).to_le_bytes());
                if pointer != 0 {
                    let mut data = Vec::with_capacity(entries.len() * 20);
                    for entry in entries {
                        let luid = entry.luid;
                        let sources = entry.sources;
                        let preferred = u32::from(entry.present_move_regions);
                        data.extend(control.insert(entry)?.to_le_bytes());
                        data.extend(luid.to_le_bytes());
                        data.extend(sources.to_le_bytes());
                        data.extend(preferred.to_le_bytes());
                    }
                    output.push(pointer, data);
                }
                Ok(0)
            }
            OPEN => {
                let args = memory.read_array::<12>(address).map_err(|_| Errno(14))?;
                let info = self.backend.open(u64_at(&args, 0)).map_err(Errno)?;
                let handle = control.insert(info)?;
                output.push_scalar(
                    address.checked_add(8).ok_or(Errno(14))?,
                    &handle.to_le_bytes(),
                );
                Ok(0)
            }
            CLOSE => {
                let handle =
                    u32::from_le_bytes(memory.read_array::<4>(address).map_err(|_| Errno(14))?);
                let info = self.objects.edit(|objects| {
                    if !matches!(objects.get(&handle), Some(Object::Adapter(_))) {
                        return Err(Errno(22));
                    }
                    Ok(objects.remove(&handle))
                })?;
                drop(info);
                Ok(0)
            }
            CREATE_DEVICE => {
                let args = memory.read_array::<64>(address).map_err(|_| Errno(14))?;
                let info = self.adapter(u32_at(&args, 0))?;
                let (status, device) = info
                    .adapter
                    .clone()
                    .create_device(u32_at(&args, 8))
                    .map_err(Errno)?;
                let handle = control.insert_object(Object::Device(device))?;
                output.push_scalar(
                    address.checked_add(12).ok_or(Errno(14))?,
                    &handle.to_le_bytes(),
                );
                Ok(u64::from(status))
            }
            DESTROY_DEVICE => {
                let args = memory.read_array::<4>(address).map_err(|_| Errno(14))?;
                self.remove_tree(control, u32_at(&args, 0), |object| {
                    matches!(object, Object::Device(_))
                })?;
                Ok(0)
            }
            value if value == Operation::CreateSynchronizationObject2 as u32 => {
                let args = memory.read_array::<96>(address).map_err(|_| Errno(14))?;
                let handle = u32_at(&args, 0);
                let device = match control.object(handle)? {
                    Object::Device(native) => native,
                    _ => return Err(Errno(22)),
                };
                let kind = u32_at(&args, 8);
                let adapter = if kind == 6 {
                    match control.object(u32_at(&args, 16))? {
                        Object::Adapter(info) => Some(info.adapter.clone()),
                        _ => return Err(Errno(22)),
                    }
                } else {
                    None
                };
                let input = SyncArgs {
                    kind,
                    flags: u32_at(&args, 12),
                    initial: match kind {
                        1 => u64::from(u32_at(&args, 16)),
                        2 => u64::from(u32_at(&args, 20)),
                        _ => u64_at(&args, 16),
                    },
                    maximum: u32_at(&args, 16),
                    affinity: u32_at(&args, if kind == 6 { 48 } else { 40 }),
                    adapter,
                    target: u32_at(&args, 20),
                    time: u64_at(&args, 24),
                };
                let notification = if kind == 4 {
                    Some(
                        control
                            .factory
                            .as_ref()
                            .ok_or(Errno(95))?
                            .native_event(u64_at(&args, 16) as u32)?,
                    )
                } else {
                    None
                };
                let info = device
                    .clone()
                    .create_synchronization(input)
                    .map_err(Errno)?;
                let status = info.status;
                let gpu = info.gpu_address;
                let shared = info.shared;
                let handle = control.insert_sync(
                    handle,
                    &device,
                    info,
                    address
                        .checked_add(if kind == 6 { 32 } else { 24 })
                        .ok_or(Errno(14))?,
                    notification,
                )?;
                if matches!(kind, 5 | 6) {
                    output.push_scalar(
                        address
                            .checked_add(if kind == 6 { 40 } else { 32 })
                            .ok_or(Errno(14))?,
                        &gpu.to_le_bytes(),
                    );
                }
                output.push_scalar(
                    address.checked_add(80).ok_or(Errno(14))?,
                    &(if shared { handle } else { 0 }).to_le_bytes(),
                );
                output.push_scalar(
                    address.checked_add(88).ok_or(Errno(14))?,
                    &handle.to_le_bytes(),
                );
                Ok(u64::from(status))
            }
            value if value == Operation::DestroySynchronizationObject as u32 => {
                let args = memory.read_array::<4>(address).map_err(|_| Errno(14))?;
                self.remove_tree(control, u32_at(&args, 0), |object| {
                    matches!(object, Object::Synchronization { .. })
                })?;
                Ok(0)
            }
            value if value == Operation::CreatePagingQueue as u32 => {
                let args = memory.read_array::<32>(address).map_err(|_| Errno(14))?;
                let handle = u32_at(&args, 0);
                let device = match self.lookup(handle) {
                    Some(Object::Device(device)) => device,
                    _ => return Err(Errno(22)),
                };
                let info = device
                    .clone()
                    .create_paging_queue(u32_at(&args, 4) as i32, u32_at(&args, 24))
                    .map_err(Errno)?;
                let status = info.status;
                let (queue, fence) = control.insert_queue(
                    handle,
                    &device,
                    info,
                    address.checked_add(16).ok_or(Errno(14))?,
                )?;
                output.push_scalar(
                    address.checked_add(8).ok_or(Errno(14))?,
                    &queue.to_le_bytes(),
                );
                output.push_scalar(
                    address.checked_add(12).ok_or(Errno(14))?,
                    &fence.to_le_bytes(),
                );
                Ok(u64::from(status))
            }
            value if value == Operation::DestroyPagingQueue as u32 => {
                let args = memory.read_array::<4>(address).map_err(|_| Errno(14))?;
                self.remove_tree(control, u32_at(&args, 0), |object| {
                    matches!(object, Object::PagingQueue { .. })
                })?;
                Ok(0)
            }
            CREATE_CONTEXT => {
                let args = memory.read_array::<40>(address).map_err(|_| Errno(14))?;
                let handle = u32_at(&args, 0);
                let size = u32_at(&args, 24) as usize;
                let pointer = u64_at(&args, 16);
                if size > 128 * 1024 {
                    return Err(Errno(22));
                }
                let mut data = vec![0; size];
                memory.read(pointer, &mut data).map_err(|_| Errno(14))?;
                let device = match self.lookup(handle) {
                    Some(Object::Device(device)) => device,
                    _ => return Err(Errno(22)),
                };
                let context = ContextArgs {
                    node: u32_at(&args, 4),
                    affinity: u32_at(&args, 8),
                    flags: u32_at(&args, 12),
                    hint: u32_at(&args, 28),
                };
                let (status, native) = device
                    .clone()
                    .create_context(context, &mut data)
                    .map_err(Errno)?;
                let context = control.insert_context(handle, &device, native)?;
                // dxgkrnl returns updated private data before publishing hContext.
                output.push(pointer, data);
                output.push_scalar(
                    address.checked_add(32).ok_or(Errno(14))?,
                    &context.to_le_bytes(),
                );
                Ok(u64::from(status))
            }
            DESTROY_CONTEXT => {
                let args = memory.read_array::<4>(address).map_err(|_| Errno(14))?;
                self.remove_tree(control, u32_at(&args, 0), |object| {
                    matches!(object, Object::Context { .. })
                })?;
                Ok(0)
            }
            value if value == Operation::Escape as u32 => {
                let args = memory.read_array::<32>(address).map_err(|_| Errno(14))?;
                if u32_at(&args, 8) != 0 || u32_at(&args, 12) != 0 {
                    return Err(Errno(1));
                }
                let size = u32_at(&args, 24) as usize;
                if size == 0 || size > 128 * 1024 {
                    return Err(Errno(22));
                }
                let pointer = u64_at(&args, 16);
                let mut data = vec![0; size];
                memory.read(pointer, &mut data).map_err(|_| Errno(14))?;
                let adapter = self.adapter(u32_at(&args, 0))?;
                if u32_at(&args, 4) == 0 && u32_at(&args, 28) == 0 {
                    let status = adapter.adapter.adapter_escape(&mut data).map_err(Errno)?;
                    output.push(pointer, data);
                    return Ok(u64::from(status));
                }
                let Object::Device(device) = control.object(u32_at(&args, 4))? else {
                    return Err(Errno(22));
                };
                let context = match u32_at(&args, 28) {
                    0 => None,
                    id => match control.object(id)? {
                        Object::Context {
                            device: owner,
                            native,
                        } if owner == u32_at(&args, 4) => Some(native),
                        _ => return Err(Errno(22)),
                    },
                };
                let status = device
                    .escape(&*adapter.adapter, context.as_deref(), &mut data)
                    .map_err(Errno)?;
                output.push(pointer, data);
                Ok(u64::from(status))
            }
            QUERY => {
                let args = memory.read_array::<24>(address).map_err(|_| Errno(14))?;
                let handle = u32_at(&args, 0);
                let kind = u32_at(&args, 4);
                let pointer = u64_at(&args, 8);
                let size = u32_at(&args, 16) as usize;
                #[cfg(not(target_os = "none"))]
                if std::env::var_os("TRAMES_DXG_TRACE").is_some() {
                    trames_shared::eprintln!("[dxg] query type={kind} bytes={size}");
                }
                if size == 0 || size > 128 * 1024 {
                    return Err(Errno(22));
                }
                let mut data = vec![0; size];
                memory.read(pointer, &mut data).map_err(|_| Errno(14))?;
                let info = self.adapter(handle)?;
                let status = info.adapter.query(kind, &mut data).map_err(Errno)?;
                output.push(pointer, data);
                Ok(u64::from(status))
            }
            FEATURE => {
                let args = memory.read_array::<12>(address).map_err(|_| Errno(14))?;
                let info = self.adapter(u32_at(&args, 0))?;
                let (status, result) = info
                    .adapter
                    .feature_enabled(u32_at(&args, 4))
                    .map_err(Errno)?;
                output.push_scalar(
                    address.checked_add(8).ok_or(Errno(14))?,
                    &result.to_le_bytes(),
                );
                Ok(u64::from(status))
            }
            _ => Err(Errno(25)),
        }
    }
    #[cfg(not(target_os = "none"))]
    pub fn ioctl(
        self: &Arc<Self>,
        tgid: u32,
        request: u32,
        address: u64,
        memory: &mut impl CpuMemory,
    ) -> Result<u64> {
        let mut control = Control::new(self.clone());
        let mut output = CopiedOutput::default();
        let mut result =
            self.prepare_ioctl(&mut control, tgid, request, address, memory, &mut output)?;
        if control.has_native_work() {
            let owner = memory.mapping_owner().ok_or(Errno(95))?;
            result = match control.progress_native(owner, &mut output)? {
                NativeProgress::Complete(status) => status,
                NativeProgress::Page(_) => return Err(Errno(14)),
                NativeProgress::Authority => return Err(Errno(16)),
            };
        }
        if control.has_mapping_work() {
            let owner = memory.mapping_owner().ok_or(Errno(95))?;
            if !control.apply_mappings(owner, &mut output)? {
                return Err(Errno(16));
            }
        }
        if !control.completion_ready()? {
            // Synchronous embeddings wait on the same actual native source.
            // Production workers take IoctlControl's subscription/slot path.
            let completion = control.completion().unwrap();
            let mut wait = trames_shared::HostWait::new().map_err(|_| Errno(5))?;
            while !control.completion_ready()? {
                wait.begin();
                wait.watch_owned(
                    trames_shared::HostFd::retained(
                        completion.descriptor().map_err(|_| Errno(5))?,
                        Arc::new(completion.clone()),
                    ),
                    false,
                )
                .map_err(|_| Errno(5))?;
                if !control.completion_ready()? {
                    wait.wait().map_err(|_| Errno(5))?;
                }
            }
        }
        if let Some(status) = control.progress_device(&mut output)? {
            result = status;
        }
        output.progress(memory).map_err(|_| Errno(14))?;
        control.finish()?;
        Ok(result)
    }
}
impl Vfs {
    /// Cold explicit opt-in. Discovery does not imply CUDA execution support.
    pub fn enable_dxg(&self, backend: Arc<dyn Backend>) -> Result<()> {
        self.pseudo
            .borrow()
            .dxg
            .set(Devices::new(backend))
            .map_err(|_| Errno(16))
    }
}

#[cfg(test)]
#[path = "dxg_tests.rs"]
mod tests;
