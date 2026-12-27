// SPDX-License-Identifier: GPL-3.0-or-later
//! Win32 KMT on the calling guest worker, with retained native object lifetimes.
use super::*;
use crate::fd::{AsFd, AsRawFd};
use abi::Operation;
use std::collections::BTreeMap;
use std::os::windows::io::{FromRawHandle, OwnedHandle};
use std::{
    ffi::c_void,
    sync::{Mutex, OnceLock, Weak},
};
use windows_sys::Win32::System::LibraryLoader::{
    GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32,
};
use windows_sys::Win32::System::Memory::{
    VirtualQuery, MEMORY_BASIC_INFORMATION, MEM_COMMIT, PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE,
    PAGE_EXECUTE_WRITECOPY, PAGE_GUARD, PAGE_READONLY, PAGE_READWRITE, PAGE_WRITECOPY,
};
use windows_sys::Win32::{
    Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT},
    System::Threading::{CreateEventW, WaitForSingleObject},
};

type Call<T> = unsafe extern "system" fn(*mut T) -> i32;
type RawCall = unsafe extern "system" fn(*mut c_void) -> i32;
#[path = "dxg_windows_memory.rs"]
mod allocations;
#[path = "dxg_windows_gpuva.rs"]
mod gpuva;
#[path = "dxg_windows_sharing.rs"]
mod sharing;
#[path = "dxg_windows_submission.rs"]
mod submission;
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Info {
    handle: u32,
    low: u32,
    high: u32,
    sources: u32,
    preferred: u32,
}
#[repr(C)]
struct Enumeration {
    filter: u64,
    count: u32,
    adapters: *mut Info,
}
#[repr(C)]
struct Open {
    low: u32,
    high: u32,
    handle: u32,
}
#[repr(C)]
struct Close {
    handle: u32,
}
#[repr(C)]
struct Escape {
    adapter: u32,
    device: u32,
    kind: u32,
    flags: u32,
    data: *mut c_void,
    size: u32,
    context: u32,
}
const _: () = assert!(std::mem::size_of::<Escape>() == 32);
#[repr(C)]
struct Query {
    handle: u32,
    kind: u32,
    data: *mut c_void,
    size: u32,
}
// WDDM 3.2, also available when building with an older Windows SDK.
#[repr(C)]
struct Feature {
    handle: u32,
    id: u32,
    version: u16,
    flags: u16,
}
#[repr(C)]
#[derive(Default)]
struct CreateDevice {
    adapter: u64,
    flags: u32,
    device: u32,
    command_buffer: u64,
    command_size: u32,
    allocation_list: u64,
    allocation_count: u32,
    patch_list: u64,
    patch_count: u32,
}
#[repr(C)]
struct CreateContext {
    device: u32,
    node: u32,
    affinity: u32,
    flags: u32,
    data: *mut c_void,
    size: u32,
    hint: u32,
    context: u32,
}
#[repr(C)]
#[derive(Default)]
struct CreatePagingQueue {
    device: u32,
    priority: i32,
    queue: u32,
    fence: u32,
    cpu_address: usize,
    physical: u32,
}
#[repr(C)]
#[derive(Default)]
struct CreateSynchronization {
    device: u32,
    reserved: u32,
    kind: u32,
    flags: u32,
    data: [u64; 8],
    shared: u32,
    reserved1: u32,
    object: u32,
    reserved2: u32,
}
const _: () = {
    assert!(std::mem::size_of::<Info>() == 20);
    assert!(std::mem::size_of::<Enumeration>() == 24);
    assert!(std::mem::size_of::<Open>() == 12);
    assert!(std::mem::size_of::<Query>() == 24);
    assert!(std::mem::size_of::<Feature>() == 12);
    assert!(std::mem::size_of::<CreateDevice>() == 64);
    assert!(std::mem::offset_of!(CreateDevice, allocation_list) == 32);
    assert!(std::mem::size_of::<CreateContext>() == 40);
    assert!(std::mem::offset_of!(CreateContext, context) == 32);
    assert!(std::mem::size_of::<CreatePagingQueue>() == 32);
    assert!(std::mem::size_of::<CreateSynchronization>() == 96);
};
struct Api {
    share_objects: Option<sharing::ShareCall>,
    public: BTreeMap<Operation, RawCall>,
    mappings: Mutex<BTreeMap<usize, Weak<NativeRegion>>>,
    enumerate: Call<Enumeration>,
    open: Call<Open>,
    close: Call<Close>,
    query: Call<Query>,
    feature: Option<Call<Feature>>,
    create_device: Call<CreateDevice>,
    destroy_device: Call<Close>,
    create_context: Call<CreateContext>,
    destroy_context: Call<Close>,
}
impl Api {
    fn load() -> Option<Self> {
        // The system DLL remains loaded for the process lifetime, retaining the
        // typed function pointers. Never search the guest, cwd or PATH for it.
        let path: Vec<u16> = "gdi32.dll\0".encode_utf16().collect();
        let module = unsafe {
            LoadLibraryExW(
                path.as_ptr(),
                std::ptr::null_mut(),
                LOAD_LIBRARY_SEARCH_SYSTEM32,
            )
        };
        if module.is_null() {
            return None;
        }
        // Resolve the complete public inventory together. Missing newer-WDDM
        // exports affect that operation only; Linux descriptor operations use
        // their own translation and are not loaded as single-pointer calls.
        let public = Operation::ALL
            .iter()
            .filter_map(|op| {
                let name = op.native_symbol()?;
                let function = unsafe { GetProcAddress(module, name.as_ptr()) }?;
                let call = unsafe {
                    std::mem::transmute::<unsafe extern "system" fn() -> isize, RawCall>(function)
                };
                Some((*op, call))
            })
            .collect();
        macro_rules! symbol {
            ($name:literal, $ty:ty) => {{
                let function = unsafe { GetProcAddress(module, concat!($name, "\0").as_ptr()) }?;
                // These exact SDK exports have the corresponding C ABI.
                unsafe {
                    std::mem::transmute::<unsafe extern "system" fn() -> isize, Call<$ty>>(function)
                }
            }};
        }
        Some(Self {
            share_objects: sharing::load(module),
            public,
            mappings: Mutex::default(),
            enumerate: symbol!("D3DKMTEnumAdapters3", Enumeration),
            open: symbol!("D3DKMTOpenAdapterFromLuid", Open),
            close: symbol!("D3DKMTCloseAdapter", Close),
            query: symbol!("D3DKMTQueryAdapterInfo", Query),
            feature: (|| Some(symbol!("D3DKMTIsFeatureEnabled", Feature)))(),
            create_device: symbol!("D3DKMTCreateDevice", CreateDevice),
            destroy_device: symbol!("D3DKMTDestroyDevice", Close),
            create_context: symbol!("D3DKMTCreateContextVirtual", CreateContext),
            destroy_context: symbol!("D3DKMTDestroyContext", Close),
        })
    }
    fn scalar(&self, operation: Operation, handle: u32, at: usize, data: &mut [u8]) -> Result<u32> {
        let call = self.public.get(&operation).ok_or(1u32)?;
        let mut aligned = [0u64; 7];
        assert!(data.len() <= std::mem::size_of_val(&aligned));
        // All admitted scalar SDK records fit 56 bytes and align to at most 8.
        let native = unsafe {
            std::slice::from_raw_parts_mut(aligned.as_mut_ptr().cast::<u8>(), data.len())
        };
        native.copy_from_slice(data);
        native[at..at + 4].copy_from_slice(&handle.to_le_bytes());
        let result = status(unsafe { call(native.as_mut_ptr().cast()) });
        native[at..at + 4].copy_from_slice(&data[at..at + 4]);
        data.copy_from_slice(native);
        result
    }
}
struct Native;
static API: OnceLock<Option<Api>> = OnceLock::new();
fn api() -> &'static Api {
    API.get().unwrap().as_ref().unwrap()
}
pub(super) fn backend() -> Option<Arc<dyn Backend>> {
    API.get_or_init(Api::load).as_ref()?;
    Some(Arc::new(Native))
}
struct NativeAdapter(u32, OnceLock<bool>, u64, nvidia::management::Clients);
fn adapter_escape(handle: u32, data: &mut [u8]) -> Result<u32> {
    let call = api().public.get(&Operation::Escape).ok_or(1u32)?;
    let mut args = Escape {
        adapter: handle,
        device: 0,
        context: 0,
        flags: 0,
        kind: 0,
        data: data.as_mut_ptr().cast(),
        size: data.len() as u32,
    };
    // SAFETY: management::Clients validated this inline adapter request and
    // supplied the retained RM client. No nested CPU address is accepted.
    status(unsafe { call(std::ptr::from_mut(&mut args).cast()) })
}
impl NativeAdapter {
    fn nvidia(&self) -> bool {
        *self.1.get_or_init(|| {
            // Vendor-private layouts are meaningful only for the original KMD.
            let mut ids = [0u32; 7];
            let mut args = Query {
                handle: self.0,
                kind: 31,
                data: ids.as_mut_ptr().cast(),
                size: 28,
            };
            unsafe { (api().query)(&mut args) >= 0 && ids[1] == 0x10de }
        })
    }
}
struct NativeDevice {
    handle: u32,
    _adapter: Arc<NativeAdapter>,
}
struct NativeContext {
    handle: u32,
    _device: Arc<NativeDevice>,
}
struct NativePagingQueue {
    handle: u32,
    _device: Arc<NativeDevice>,
}
impl PagingQueue for NativePagingQueue {}
impl Drop for NativePagingQueue {
    fn drop(&mut self) {
        if let Some(call) = api().public.get(&Operation::DestroyPagingQueue) {
            let mut args = Close {
                handle: self.handle,
            };
            let _ = unsafe { call(std::ptr::from_mut(&mut args).cast()) };
        }
    }
}
struct NativeSynchronization {
    handle: u32,
    _device: Arc<NativeDevice>,
    _owner: Option<Arc<dyn Any + Send + Sync>>,
    owned: bool,
    kind: u32,
    flags: u32,
    event: Option<Arc<crate::fd::OwnedFd>>,
    cpu: usize,
}
impl Synchronization for NativeSynchronization {
    fn monitored(&self) -> bool {
        matches!(self.kind, 5..=7)
    }
}
impl Drop for NativeSynchronization {
    fn drop(&mut self) {
        if self.owned {
            if let Some(call) = api().public.get(&Operation::DestroySynchronizationObject) {
                let mut args = Close {
                    handle: self.handle,
                };
                let _ = unsafe { call(std::ptr::from_mut(&mut args).cast()) };
            }
        }
    }
}
struct NativeRegion {
    base: usize,
    length: usize,
    writable: bool,
    owners: Mutex<Vec<Arc<dyn Any + Send + Sync>>>,
}
struct NativeMapping {
    region: Arc<NativeRegion>,
    offset: usize,
}
struct NativeCompletion {
    event: Arc<crate::fd::OwnedFd>,
    _objects: Vec<Arc<dyn Synchronization>>,
    _contexts: Vec<Arc<dyn Context>>,
}
impl Completion for NativeCompletion {
    fn ready(&self) -> Result<bool> {
        let handle = self.event.as_raw_fd().handle().map_err(|_| 5u32)?;
        match unsafe { WaitForSingleObject(handle as _, 0) } {
            WAIT_OBJECT_0 => Ok(true),
            WAIT_TIMEOUT => Ok(false),
            _ => Err(5),
        }
    }
    fn descriptor(&self) -> std::io::Result<crate::fd::OwnedFd> {
        self.event.as_fd().try_clone_to_owned()
    }
}
fn completion_event() -> Result<Arc<crate::fd::OwnedFd>> {
    let handle = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
    if handle.is_null() {
        return Err(12);
    }
    let owned = unsafe { OwnedHandle::from_raw_handle(handle) };
    Ok(Arc::new(crate::fd::OwnedFd::from(owned)))
}
fn put32(data: &mut [u8], at: usize, value: u32) {
    data[at..at + 4].copy_from_slice(&value.to_le_bytes());
}
fn put64(data: &mut [u8], at: usize, value: u64) {
    data[at..at + 8].copy_from_slice(&value.to_le_bytes());
}
// SAFETY: constructed only after KMT creates a real retained mapping and
// VirtualQuery proves complete readable-page geometry and native protection.
unsafe impl MappedMemory for NativeMapping {
    fn storage_key(&self) -> usize {
        self.region.base
    }
    fn base(&self) -> *mut u8 {
        self.region.base as *mut u8
    }
    fn length(&self) -> usize {
        self.region.length
    }
    fn offset(&self) -> usize {
        self.offset
    }
    fn writable(&self) -> bool {
        self.region.writable
    }
}
fn mapped_value(
    address: usize,
    owner: Arc<dyn Any + Send + Sync>,
) -> Result<Arc<dyn MappedMemory>> {
    let granule = crate::page_size();
    let base = address & !(granule - 1);
    let end = base.checked_add(granule).ok_or(22u32)?;
    let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    if address == 0
        || address.checked_add(8).is_none_or(|stop| stop > end)
        || unsafe {
            VirtualQuery(
                base as *const c_void,
                &mut info,
                std::mem::size_of_val(&info),
            )
        } == 0
        || info.State != MEM_COMMIT
        || info.Protect & PAGE_GUARD != 0
        || (info.BaseAddress as usize)
            .checked_add(info.RegionSize)
            .is_none_or(|stop| stop < end)
    {
        return Err(22);
    }
    let protection = info.Protect & 0xff;
    let writable = matches!(
        protection,
        PAGE_READWRITE | PAGE_WRITECOPY | PAGE_EXECUTE_READWRITE | PAGE_EXECUTE_WRITECOPY
    );
    if !writable && !matches!(protection, PAGE_READONLY | PAGE_EXECUTE_READ) {
        return Err(13);
    }
    let region = {
        let mut mappings = api().mappings.lock().unwrap();
        mappings.retain(|_, mapping| mapping.strong_count() != 0);
        if let Some(region) = mappings.get(&base).and_then(Weak::upgrade) {
            region
        } else {
            let region = Arc::new(NativeRegion {
                base,
                length: granule,
                writable,
                owners: Mutex::new(Vec::new()),
            });
            mappings.insert(base, Arc::downgrade(&region));
            region
        }
    };
    // Original native resource owners are only dropped after the cache index
    // is unlocked. Page-level ownership covers sibling fence values together.
    if region.writable != writable || region.length != granule {
        return Err(1);
    }
    region.owners.lock().unwrap().push(owner);
    Ok(Arc::new(NativeMapping {
        region,
        offset: address - base,
    }))
}
impl Context for NativeContext {
    fn create_hw_queue(self: Arc<Self>, flags: u32, data: &mut [u8]) -> Result<HwQueueInfo> {
        submission::create(self, flags, data, None)
    }
    fn create_hw_queue_with_ring(
        self: Arc<Self>,
        flags: u32,
        data: &mut [u8],
        allocation: Arc<dyn Allocation>,
    ) -> Result<HwQueueInfo> {
        submission::create(self, flags, data, Some(allocation))
    }
    fn control(&self, operation: Operation, data: &mut [u8]) -> Result<u32> {
        if data.len() != 8
            || !matches!(
                operation,
                Operation::GetContextInProcessSchedulingPriority
                    | Operation::GetContextSchedulingPriority
                    | Operation::SetContextInProcessSchedulingPriority
                    | Operation::SetContextSchedulingPriority
            )
        {
            return Err(1);
        }
        api().scalar(operation, self.handle, 0, data)
    }
}
impl Drop for NativeContext {
    fn drop(&mut self) {
        let _ = unsafe {
            (api().destroy_context)(&mut Close {
                handle: self.handle,
            })
        };
    }
}
impl Device for NativeDevice {
    fn escape(
        &self,
        adapter: &dyn Adapter,
        context: Option<&dyn Context>,
        data: &mut [u8],
    ) -> Result<u32> {
        let adapter = (adapter as &dyn Any)
            .downcast_ref::<NativeAdapter>()
            .ok_or(22u32)?;
        if !std::ptr::eq(adapter, &*self._adapter) {
            return Err(22);
        }
        let context = context
            .map(|c| {
                let native = (c as &dyn Any)
                    .downcast_ref::<NativeContext>()
                    .ok_or(22u32)?;
                if !std::ptr::eq(self, &*native._device) {
                    return Err(22u32);
                }
                Ok(native.handle)
            })
            .transpose()?;
        if !adapter.nvidia() || !nvidia::escape(data, context.is_some()) {
            return Err(1);
        }
        let call = api().public.get(&Operation::Escape).ok_or(1u32)?;
        let mut args = Escape {
            adapter: adapter.0,
            device: self.handle,
            kind: 0,
            flags: 0,
            data: data.as_mut_ptr().cast(),
            size: data.len() as u32,
            context: context.unwrap_or(0),
        };
        // SAFETY: the validated buffer is inline and retained for this call.
        // Both KMT handles come from the same live device.
        status(unsafe { call(std::ptr::from_mut(&mut args).cast()) })
    }
    fn open_shared_sync(
        self: Arc<Self>,
        object: Arc<dyn SharedObject>,
        flags: u32,
        affinity: u32,
    ) -> Result<SyncInfo> {
        sharing::open_sync(self, object, flags, affinity)
    }
    fn shared_resource_info(&self, object: Arc<dyn SharedObject>) -> Result<ResourceInfo> {
        sharing::resource_info(self, object)
    }
    fn open_shared_resource(
        self: Arc<Self>,
        object: Arc<dyn SharedObject>,
        count: u32,
    ) -> Result<OpenedResource> {
        sharing::open_resource(self, object, count)
    }
    fn create_allocation(self: Arc<Self>, args: AllocationCreate) -> Result<AllocationCreated> {
        allocations::create(self, args)
    }
    fn create_synchronization(self: Arc<Self>, args: SyncArgs) -> Result<SyncInfo> {
        let call = api()
            .public
            .get(&Operation::CreateSynchronizationObject2)
            .ok_or(1u32)?;
        api()
            .public
            .get(&Operation::DestroySynchronizationObject)
            .ok_or(1u32)?;
        let mut native = CreateSynchronization {
            device: self.handle,
            kind: args.kind,
            flags: args.flags,
            ..Default::default()
        };
        let mut event = None;
        match args.kind {
            1 | 3 | 5 => {
                native.data[0] = args.initial;
                if args.kind == 5 {
                    native.data[3] = u64::from(args.affinity);
                }
            }
            2 => native.data[0] = u64::from(args.maximum) | ((args.initial as u32 as u64) << 32),
            4 => {
                let value = completion_event()?;
                native.data[0] = value.as_raw_fd().handle().map_err(|_| 5u32)? as u64;
                event = Some(value);
            }
            6 => {
                let adapter = args.adapter.ok_or(22u32)?;
                let adapter = (&*adapter as &dyn Any)
                    .downcast_ref::<NativeAdapter>()
                    .ok_or(22u32)?;
                native.data[0] = u64::from(adapter.0) | (u64::from(args.target) << 32);
                native.data[1] = args.time;
                native.data[4] = u64::from(args.affinity);
            }
            // Native fences have a separate WDDM 3.2 control path.
            _ => return Err(1),
        }
        let value = status(unsafe { call(std::ptr::from_mut(&mut native).cast()) })?;
        let (cpu, gpu) = match args.kind {
            5 => (native.data[1] as usize, native.data[2]),
            6 => (native.data[2] as usize, native.data[3]),
            _ => (0, 0),
        };
        let object = Arc::new(NativeSynchronization {
            handle: native.object,
            _device: self,
            _owner: None,
            owned: true,
            kind: args.kind,
            flags: args.flags,
            event,
            cpu,
        });
        let memory = if cpu == 0 {
            None
        } else {
            Some(mapped_value(cpu, object.clone())?)
        };
        Ok(SyncInfo {
            status: value,
            object,
            memory,
            gpu_address: gpu,
            shared: native.shared != 0,
        })
    }
    fn create_paging_queue(
        self: Arc<Self>,
        priority: i32,
        physical: u32,
    ) -> Result<PagingQueueInfo> {
        let call = api()
            .public
            .get(&Operation::CreatePagingQueue)
            .ok_or(1u32)?;
        // Every successful creation must retain its original destruction entry.
        api()
            .public
            .get(&Operation::DestroyPagingQueue)
            .ok_or(1u32)?;
        let mut args = CreatePagingQueue {
            device: self.handle,
            priority,
            physical,
            ..Default::default()
        };
        let value = status(unsafe { call(std::ptr::from_mut(&mut args).cast()) })?;
        let queue = Arc::new(NativePagingQueue {
            handle: args.queue,
            _device: self.clone(),
        });
        let memory = mapped_value(args.cpu_address, queue.clone())?;
        let fence = Arc::new(NativeSynchronization {
            handle: args.fence,
            _device: self,
            _owner: Some(queue.clone()),
            owned: false,
            kind: 5,
            flags: 0,
            event: None,
            cpu: args.cpu_address,
        });
        Ok(PagingQueueInfo {
            status: value,
            queue,
            fence,
            memory,
        })
    }
    fn control(&self, operation: Operation, data: &mut [u8]) -> Result<u32> {
        match (operation, data.len()) {
            (Operation::GetDeviceState, 56) => {
                let kind = u32::from_le_bytes(data[4..8].try_into().unwrap());
                // Present-state unions contain native window identifiers, not
                // the pointer-free execution/reset/page-fault public records.
                if !matches!(kind, 1 | 3 | 5) {
                    return Err(1);
                }
            }
            (Operation::MarkDeviceAsError, 8) => {}
            _ => return Err(1),
        }
        api().scalar(operation, self.handle, 0, data)
    }
    fn create_context(
        self: Arc<Self>,
        args: ContextArgs,
        data: &mut [u8],
    ) -> Result<(u32, Arc<dyn Context>)> {
        if !self._adapter.nvidia() || !inline_nvidia_context(data) {
            return Err(1);
        }
        let mut native = CreateContext {
            device: self.handle,
            node: args.node,
            affinity: args.affinity,
            flags: args.flags,
            data: data.as_mut_ptr().cast(),
            size: data.len() as u32,
            hint: args.hint,
            context: 0,
        };
        let value = status(unsafe { (api().create_context)(&mut native) })?;
        Ok((
            value,
            Arc::new(NativeContext {
                handle: native.context,
                _device: self,
            }),
        ))
    }
}
impl Drop for NativeDevice {
    fn drop(&mut self) {
        let _ = unsafe {
            (api().destroy_device)(&mut Close {
                handle: self.handle,
            })
        };
    }
}
impl Drop for NativeAdapter {
    fn drop(&mut self) {
        self.3.close(|packet| {
            let _ = adapter_escape(self.0, packet);
        });
        let _ = unsafe { (api().close)(&mut Close { handle: self.0 }) };
    }
}
// D3DKMT_ADAPTER_PERFDATA and D3DKMT_GPUVERSION have one input field,
// PhysicalAdapterIndex. Clear all remaining bytes, including ABI padding
// and the two inline UTF-16 arrays, before passing either query to KMT.
fn prepare_adapter_readings(kind: u32, data: &mut [u8]) -> bool {
    if !matches!((kind, data.len()), (62, 64) | (64, 132)) {
        return false;
    }
    data[4..].fill(0);
    true
}

impl Adapter for NativeAdapter {
    fn adapter_escape(&self, data: &mut [u8]) -> Result<u32> {
        if !self.nvidia() {
            return Err(1);
        }
        self.3
            .request(data, |packet| adapter_escape(self.0, packet))
    }
    fn control(&self, operation: Operation, data: &mut [u8]) -> Result<u32> {
        let at = match (operation, data.len()) {
            (Operation::QueryVideoMemoryInfo, 56)
            | (Operation::ChangeVideoMemoryReservation, 32) => {
                // Guest process identifiers/FDs are not Windows HANDLEs. Zero
                // denotes the current process in both interfaces.
                if data[..8] != [0; 8] {
                    return Err(1);
                }
                8
            }
            (Operation::QueryClockCalibration, 40) | (Operation::FlushHeapTransitions, 4) => 0,
            _ => return Err(1),
        };
        api().scalar(operation, self.0, at, data)
    }
    fn create_device(self: Arc<Self>, flags: u32) -> Result<(u32, Arc<dyn Device>)> {
        // Linux dxg creates modern devices and returns only hDevice. Legacy
        // command-buffer mappings and the differently named bit 3 are not
        // interchangeable with native Win32 output/flag semantics.
        if flags & !6 != 0 {
            return Err(1);
        }
        let mut args = CreateDevice {
            adapter: u64::from(self.0),
            flags,
            ..Default::default()
        };
        let value = status(unsafe { (api().create_device)(&mut args) })?;
        Ok((
            value,
            Arc::new(NativeDevice {
                handle: args.device,
                _adapter: self,
            }),
        ))
    }
    fn feature_enabled(&self, feature: u32) -> Result<(u32, u32)> {
        let call = api().feature.ok_or(1u32)?;
        let mut args = Feature {
            handle: self.0,
            id: feature,
            version: 0,
            flags: 0,
        };
        let value = status(unsafe { call(&mut args) })?;
        Ok((
            value,
            u32::from(args.version) | (u32::from(args.flags) << 16),
        ))
    }
    fn query(&self, kind: u32, data: &mut [u8]) -> Result<u32> {
        // Public, pointer-free SDK discovery structures. The Linux DXCore
        // thunk already converts its wchar_t fields to the 16-bit KMT ABI.
        // Only the explicit NVML prefix may remain in the NVIDIA output buffer.
        let admitted = (kind == 0 && self.nvidia() && prepare_nvidia_capabilities(data))
            || prepare_adapter_readings(kind, data)
            || matches!((kind, data.len()),
            (1, 524) | (3, 24) | (31, 28) | (4 | 52, 16) | (6 | 53, 12)
            | (8 | 54, 2080) | (12 | 13 | 15 | 30 | 55 | 56 | 57, 4)
            | (18 | 49, 8) | (65 | 66, 8192))
            // QUERYREGISTRY has a fixed 544-byte header followed by an inline
            // union, not a pointer. Its caller-supplied output capacity follows.
            || (kind == 48 && (552..=128 * 1024).contains(&data.len()));
        if !admitted {
            return Err(1);
        }
        let mut args = Query {
            handle: self.0,
            kind,
            data: data.as_mut_ptr().cast(),
            size: data.len() as u32,
        };
        status(unsafe { (api().query)(&mut args) })
    }
}
fn own(info: Info) -> AdapterInfo {
    AdapterInfo {
        adapter: Arc::new(NativeAdapter(
            info.handle,
            OnceLock::new(),
            u64::from(info.low) | (u64::from(info.high) << 32),
            Default::default(),
        )),
        luid: u64::from(info.low) | (u64::from(info.high) << 32),
        sources: info.sources,
        present_move_regions: info.preferred != 0,
    }
}
impl Backend for Native {
    fn share(&self, source: ShareSource) -> Result<(u32, Arc<dyn SharedObject>)> {
        sharing::share(source)
    }
    fn gpu(&self, call: GpuCall) -> Result<GpuResult> {
        gpuva::execute(call)
    }
    fn memory(&self, call: MemoryCall) -> Result<MemoryResult> {
        allocations::memory(call)
    }
    fn synchronize(&self, args: SyncCall) -> Result<SyncResult> {
        let function = api().public.get(&args.operation).ok_or(1u32)?;
        let mut objects: Vec<_> = args
            .objects
            .iter()
            .map(|object| {
                (&**object as &dyn Any)
                    .downcast_ref::<NativeSynchronization>()
                    .map(|object| object.handle)
                    .ok_or(22u32)
            })
            .collect::<Result<_>>()?;
        let contexts: Vec<_> = args
            .contexts
            .iter()
            .map(|context| {
                (&**context as &dyn Any)
                    .downcast_ref::<NativeContext>()
                    .map(|context| context.handle)
                    .ok_or(22u32)
            })
            .collect::<Result<_>>()?;
        let context = args
            .context
            .as_ref()
            .map(|context| {
                (&**context as &dyn Any)
                    .downcast_ref::<NativeContext>()
                    .map(|context| context.handle)
                    .ok_or(22u32)
            })
            .transpose()?
            .unwrap_or(0);
        let device = args
            .device
            .as_ref()
            .map(|device| {
                (&**device as &dyn Any)
                    .downcast_ref::<NativeDevice>()
                    .map(|device| device.handle)
                    .ok_or(22u32)
            })
            .transpose()?
            .unwrap_or(0);
        let monitored = args
            .objects
            .first()
            .is_some_and(|object| object.monitored());
        if args.operation == Operation::WaitForSynchronizationObjectFromGpu
            && args
                .objects
                .iter()
                .any(|object| object.monitored() != monitored)
        {
            return Err(1);
        }
        if matches!(
            args.operation,
            Operation::SignalSynchronizationObjectFromCpu
                | Operation::WaitForSynchronizationObjectFromCpu
                | Operation::SignalSynchronizationObjectFromGpu
                | Operation::SignalSynchronizationObjectFromGpu2
        ) && args.objects.iter().any(|object| !object.monitored())
        {
            return Err(1);
        }
        let mut notifications: Vec<(usize, Arc<dyn Completion>)> = Vec::new();
        if args.operation == Operation::SignalSynchronizationObject2 && args.flags & 2 == 0 {
            for (index, original) in args.objects.iter().enumerate() {
                let original = (&**original as &dyn Any)
                    .downcast_ref::<NativeSynchronization>()
                    .ok_or(22u32)?;
                if original.kind == 4 {
                    // Linux eventfds count submissions. Independent real native
                    // CPU-notification events avoid Win32 event coalescing.
                    let info = original._device.clone().create_synchronization(SyncArgs {
                        kind: 4,
                        flags: original.flags,
                        initial: 0,
                        maximum: 0,
                        affinity: 0,
                        adapter: None,
                        target: 0,
                        time: 0,
                    })?;
                    let native = (&*info.object as &dyn Any)
                        .downcast_ref::<NativeSynchronization>()
                        .ok_or(22u32)?;
                    objects[index] = native.handle;
                    let event = native.event.clone().ok_or(22u32)?;
                    let mut contexts = args.contexts.clone();
                    contexts.extend(args.context.iter().cloned());
                    notifications.push((
                        index,
                        Arc::new(NativeCompletion {
                            event,
                            _objects: vec![info.object],
                            _contexts: contexts,
                        }),
                    ));
                }
            }
        }
        let mut aligned = [0u64; 58];
        let data = unsafe {
            std::slice::from_raw_parts_mut(
                aligned.as_mut_ptr().cast::<u8>(),
                std::mem::size_of_val(&aligned),
            )
        };
        let mut event = None;
        match args.operation {
            Operation::SignalSynchronizationObject2 | Operation::WaitForSynchronizationObject2 => {
                if objects.len() > 32 || contexts.len() > 64 {
                    return Err(22);
                }
                put32(data, 0, context);
                put32(data, 4, objects.len() as u32);
                for (i, object) in objects.iter().enumerate() {
                    put32(data, 8 + 4 * i, *object);
                }
                if args.operation == Operation::SignalSynchronizationObject2 {
                    put32(data, 136, args.flags);
                    put32(data, 140, contexts.len() as u32);
                    for (i, context) in contexts.iter().enumerate() {
                        put32(data, 144 + 4 * i, *context);
                    }
                    if args.flags & 2 != 0 {
                        let owned = completion_event()?;
                        put64(
                            data,
                            400,
                            owned.as_raw_fd().handle().map_err(|_| 5u32)? as u64,
                        );
                        event = Some(owned);
                    } else {
                        put64(data, 400, args.value);
                    }
                } else {
                    put64(data, 136, args.value);
                }
            }
            Operation::SignalSynchronizationObjectFromCpu
            | Operation::WaitForSynchronizationObjectFromCpu => {
                if args.values.len() != objects.len() {
                    return Err(22);
                }
                put32(data, 0, device);
                put32(data, 4, objects.len() as u32);
                put64(data, 8, objects.as_ptr() as u64);
                put64(data, 16, args.values.as_ptr() as u64);
                if args.operation == Operation::SignalSynchronizationObjectFromCpu {
                    put32(data, 24, args.flags);
                } else {
                    // Always use the native asynchronous form. The original
                    // Runtime wait source returns its execution slot until the
                    // actual KMT event fires, including a Linux blocking wait.
                    let owned = completion_event()?;
                    put64(
                        data,
                        24,
                        owned.as_raw_fd().handle().map_err(|_| 5u32)? as u64,
                    );
                    put32(data, 32, args.flags);
                    event = Some(owned);
                }
            }
            Operation::SignalSynchronizationObjectFromGpu
            | Operation::WaitForSynchronizationObjectFromGpu => {
                put32(data, 0, context);
                put32(data, 4, objects.len() as u32);
                put64(data, 8, objects.as_ptr() as u64);
                let monitored = args
                    .objects
                    .first()
                    .is_some_and(|object| object.monitored());
                if args.operation == Operation::SignalSynchronizationObjectFromGpu || monitored {
                    if args.values.len() != objects.len() {
                        return Err(22);
                    }
                    put64(data, 16, args.values.as_ptr() as u64);
                } else {
                    put64(data, 16, args.value);
                }
            }
            Operation::SignalSynchronizationObjectFromGpu2 => {
                if args.flags & 2 == 0 && args.values.len() != objects.len() {
                    return Err(22);
                }
                put32(data, 0, objects.len() as u32);
                put64(data, 8, objects.as_ptr() as u64);
                put32(data, 16, args.flags);
                put32(data, 20, contexts.len() as u32);
                put64(data, 24, contexts.as_ptr() as u64);
                if args.flags & 2 != 0 {
                    let owned = completion_event()?;
                    put64(
                        data,
                        32,
                        owned.as_raw_fd().handle().map_err(|_| 5u32)? as u64,
                    );
                    event = Some(owned);
                } else {
                    put64(data, 32, args.values.as_ptr() as u64);
                }
            }
            _ => return Err(1),
        }
        let value = status(unsafe { function(data.as_mut_ptr().cast()) })?;
        let completion = event.map(|event| {
            Arc::new(NativeCompletion {
                event,
                _objects: args.objects,
                _contexts: {
                    let mut contexts = args.contexts;
                    contexts.extend(args.context);
                    contexts
                },
            }) as Arc<dyn Completion>
        });
        Ok(SyncResult {
            status: value,
            completion,
            notifications,
        })
    }
    fn enumerate(&self, filter: u64) -> Result<Vec<AdapterInfo>> {
        let mut entries = [Info::default(); 64];
        let mut args = Enumeration {
            filter,
            count: entries.len() as u32,
            adapters: entries.as_mut_ptr(),
        };
        status(unsafe { (api().enumerate)(&mut args) })?;
        let count = args.count as usize;
        if count > entries.len() {
            return Err(75);
        }
        Ok(entries[..count].iter().copied().map(own).collect())
    }
    fn open(&self, luid: u64) -> Result<AdapterInfo> {
        let mut args = Open {
            low: luid as u32,
            high: (luid >> 32) as u32,
            handle: 0,
        };
        status(unsafe { (api().open)(&mut args) })?;
        Ok(own(Info {
            handle: args.handle,
            low: luid as u32,
            high: (luid >> 32) as u32,
            ..Info::default()
        }))
    }
}
/// WSL dxgkrnl's NTSTATUS to Linux errno mapping, preserving nonnegative status.
fn status(value: i32) -> Result<u32> {
    if value >= 0 {
        return Ok(value as u32);
    }
    if std::env::var("TRAMES_DXG_TRACE").as_deref() == Ok("1") {
        eprintln!("[dxg] KMT NTSTATUS={:#010x}", value as u32);
    }
    Err(match value as u32 {
        0xc0000035 => 17,
        0xc0000017 => 12,
        0xc000000d => 22,
        0xc0000033 | 0xc0000034 => 2,
        0xc0000023 => 75,
        0xc00002b6 => 19,
        0xc0000022 => 13,
        0xc00000bb | 0xc0000002 => 1,
        0xc000001d => 95,
        0xc0000008 => 9,
        0xc01e0102 => 115,
        0xc0000024 => 91,
        _ => 22,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adapter_readings_keep_only_physical_index_and_require_exact_sdk_layouts() {
        for (kind, size) in [(62, 64), (64, 132)] {
            let mut bytes = vec![0xaa; size + 1];
            bytes[..4].copy_from_slice(&3u32.to_le_bytes());
            assert!(!prepare_adapter_readings(kind, &mut bytes));
            assert!(!prepare_adapter_readings(kind, &mut bytes[..size - 1]));
            assert!(!prepare_adapter_readings(63, &mut bytes[..size]));
            assert!(prepare_adapter_readings(kind, &mut bytes[..size]));
            assert_eq!(bytes[..4], 3u32.to_le_bytes());
            assert!(bytes[4..size].iter().all(|b| *b == 0));
            assert_eq!(bytes[size], 0xaa);
        }
    }

    #[test]
    #[ignore = "requires an installed NVIDIA WDDM driver on native Windows"]
    fn native_public_device_paging_sync_and_budget() {
        let backend = backend().expect("system KMT exports");
        let info = backend
            .enumerate(0)
            .unwrap()
            .into_iter()
            .find(|info| {
                (&*info.adapter as &dyn Any)
                    .downcast_ref::<NativeAdapter>()
                    .is_some_and(NativeAdapter::nvidia)
            })
            .expect("native NVIDIA adapter");
        let mut budget = [0; 56];
        info.adapter
            .control(Operation::QueryVideoMemoryInfo, &mut budget)
            .unwrap();
        let (_, device) = info.adapter.clone().create_device(0).unwrap();
        let paging = device.clone().create_paging_queue(0, 0).unwrap();
        assert!(!paging.memory.base().is_null());
        assert!(paging.memory.offset() + 8 <= paging.memory.length());
        let fence = device
            .clone()
            .create_synchronization(SyncArgs {
                kind: 5,
                flags: 0,
                initial: 7,
                maximum: 0,
                affinity: 1,
                adapter: None,
                target: 0,
                time: 0,
            })
            .unwrap();
        let memory = fence.memory.as_ref().expect("real monitored fence mapping");
        let value = unsafe { memory.base().add(memory.offset()).cast::<u64>() };
        assert_eq!(unsafe { value.read_volatile() }, 7);
        let call = |operation, value| SyncCall {
            operation,
            device: Some(device.clone()),
            context: None,
            contexts: Vec::new(),
            objects: vec![fence.object.clone()],
            values: vec![value],
            value: 0,
            flags: 0,
        };
        // Register an actual pending native event, then satisfy it through the
        // public CPU signal call. No test producer sets the Win32 event itself.
        let wait = backend
            .synchronize(call(Operation::WaitForSynchronizationObjectFromCpu, 8))
            .unwrap()
            .completion
            .unwrap();
        assert!(!wait.ready().unwrap());
        backend
            .synchronize(call(Operation::SignalSynchronizationObjectFromCpu, 8))
            .unwrap();
        let descriptor = wait.descriptor().unwrap();
        let handle = descriptor.as_raw_fd().handle().unwrap();
        assert_eq!(
            unsafe { WaitForSingleObject(handle as _, 5_000) },
            WAIT_OBJECT_0
        );
        assert!(wait.ready().unwrap());
        assert_eq!(unsafe { value.read_volatile() }, 8);
    }
}
