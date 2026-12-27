// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use alloc::{boxed::Box, collections::BTreeMap, sync::Weak};
use std::sync::Mutex;

/// Driver mappings replace only offered RAM, without giving the supervisor a
/// host address. Dropping a binding restores the original RAM before unpinning.
pub trait Aperture: Send + Sync {
    fn pin(&self, token: u64, offset: u64, len: usize) -> Result<Arc<dyn Sysmem>>;
    /// Post the registered interrupt token once the native event fires.
    /// Dropping the returned owner cancels and drains the registration.
    fn watch(&self, _token: u64, _source: Arc<dyn Completion>) -> Result<Arc<dyn Send + Sync>> {
        Err(1)
    }
    fn bind(
        &self,
        token: u64,
        offset: u64,
        memory: &dyn MappedMemory,
    ) -> Result<Box<dyn Send + Sync>>;
}
struct Page {
    // Order matters. The driver must still own the native bytes at unbind.
    binding: Mutex<Option<Box<dyn Send + Sync>>>,
    memory: Arc<dyn MappedMemory>,
    _storage: Arc<u64>,
}
#[derive(Clone)]
enum Entry {
    Adapter(Arc<dyn Adapter>),
    Device(Arc<dyn Device>),
    Context(Arc<dyn Context>),
    Paging(Arc<dyn PagingQueue>),
    Fence(Arc<dyn Synchronization>),
    Page(Arc<Page>),
    Range(Arc<dyn GpuRange>),
    Allocation(Arc<dyn Allocation>),
    Resource { _owner: Arc<dyn Resource> },
    HwQueue(Arc<dyn HwQueue>),
    Wait { _registration: Arc<dyn Send + Sync> },
}
#[derive(Default)]
struct Table {
    last: u64,
    objects: BTreeMap<u64, Entry>,
    mappings: BTreeMap<usize, Weak<u64>>,
}
impl Table {
    fn insert(&mut self, entry: Entry) -> u64 {
        self.last = self
            .last
            .checked_add(1)
            .expect("DXG capability space exhausted");
        self.objects.insert(self.last, entry);
        self.last
    }
}
pub struct Server {
    native: Arc<dyn Backend>,
    aperture: Arc<dyn Aperture>,
    table: Mutex<Table>,
}
impl Server {
    pub fn new(native: Arc<dyn Backend>, aperture: Arc<dyn Aperture>) -> Self {
        Self {
            native,
            aperture,
            table: Default::default(),
        }
    }
    fn insert(&self, entry: Entry) -> u64 {
        self.table.lock().unwrap().insert(entry)
    }
    fn get(&self, id: u64) -> Result<Entry> {
        self.table
            .lock()
            .unwrap()
            .objects
            .get(&id)
            .cloned()
            .ok_or(22)
    }
    fn adapter(&self, id: u64) -> Result<Arc<dyn Adapter>> {
        match self.get(id)? {
            Entry::Adapter(adapter) => Ok(adapter),
            _ => Err(22),
        }
    }
    fn device(&self, id: u64) -> Result<Arc<dyn Device>> {
        match self.get(id)? {
            Entry::Device(device) => Ok(device),
            _ => Err(22),
        }
    }
    fn page(&self, a: &mut Args, memory: Arc<dyn MappedMemory>) {
        a[9] = memory.length() as u64;
        a[10] = memory.offset() as u64;
        a[11] = u64::from(memory.writable());
        // Do not expose storage_key(): it may be the native virtual address.
        let key = memory.storage_key();
        let mut table = self.table.lock().unwrap();
        table.mappings.retain(|_, v| v.strong_count() != 0);
        let storage = table
            .mappings
            .get(&key)
            .and_then(Weak::upgrade)
            .unwrap_or_else(|| {
                let value = Arc::new(table.last + 1);
                table.mappings.insert(key, Arc::downgrade(&value));
                value
            });
        a[12] = *storage;
        a[8] = table.insert(Entry::Page(Arc::new(Page {
            binding: Default::default(),
            memory,
            _storage: storage,
        })));
    }
    pub fn request(&self, op: u64, id: u64, a: &mut Args, data: &[u8], out: &mut Vec<u8>) -> u64 {
        match self.dispatch(op, id, a, data, out) {
            Ok(status) => u64::from(status),
            Err(errno) => {
                out.clear();
                (-i64::from(errno)) as u64
            }
        }
    }
    fn fence_sync(&self, id: u64, a: &mut Args, data: &[u8]) -> Result<u32> {
        use Operation::*;
        let operation = Operation::decode(u32::try_from(a[0]).map_err(|_| 22u32)?).ok_or(22u32)?;
        let flags = u32::try_from(a[1]).map_err(|_| 22u32)?;
        let token = a[2];
        let cpu_wait = operation == WaitForSynchronizationObjectFromCpu;
        if (token != 0) != cpu_wait
            || data.is_empty()
            || !data.len().is_multiple_of(16)
            || data.len() > 131_072 * 16
        {
            return Err(22);
        }
        let (device, context) = match operation {
            WaitForSynchronizationObjectFromCpu | SignalSynchronizationObjectFromCpu => {
                (Some(self.device(id)?), None)
            }
            WaitForSynchronizationObjectFromGpu | SignalSynchronizationObjectFromGpu
                if flags == 0 =>
            {
                let Entry::Context(ctx) = self.get(id)? else {
                    return Err(22);
                };
                (None, Some(ctx))
            }
            _ => return Err(1),
        };
        let mut objects = Vec::with_capacity(data.len() / 16);
        let mut values = Vec::with_capacity(data.len() / 16);
        for pair in data.chunks_exact(16) {
            let handle = u64::from_le_bytes(pair[..8].try_into().unwrap());
            let Entry::Fence(fence) = self.get(handle)? else {
                return Err(22);
            };
            if !fence.monitored() {
                return Err(1);
            }
            objects.push(fence);
            values.push(u64::from_le_bytes(pair[8..].try_into().unwrap()));
        }
        let result = self.native.synchronize(SyncCall {
            operation,
            device,
            context,
            contexts: Vec::new(),
            objects,
            values,
            value: 0,
            flags,
        })?;
        if result.completion.is_some() != cpu_wait || !result.notifications.is_empty() {
            return Err(5);
        }
        a.fill(0);
        if let Some(completion) = result.completion {
            let registration = self.aperture.watch(token, completion)?;
            a[0] = self.insert(Entry::Wait {
                _registration: registration,
            });
        }
        Ok(result.status)
    }

    fn dispatch(
        &self,
        op: u64,
        id: u64,
        a: &mut Args,
        data: &[u8],
        out: &mut Vec<u8>,
    ) -> Result<u32> {
        if matches!(
            op,
            RESERVE | MAP | FREE | ALLOCATE | RESIDENT | QUEUE | COMMAND | WAIT
        ) {
            return self.gpu(op, id, a, data, out);
        }
        if op == FENCE_SYNC {
            return self.fence_sync(id, a, data);
        }
        if matches!(op, QUERY | CONTEXT | ESCAPE | CONTROL) {
            if data.len() > 128 * 1024 {
                return Err(22);
            }
            out.extend_from_slice(data);
        } else if !data.is_empty() {
            return Err(22);
        }
        match op {
            HELLO => Ok(VERSION),
            RELEASE => {
                let object = self.table.lock().unwrap().objects.remove(&id);
                // Native teardown may wait. Drop outside the capability table.
                drop(object.ok_or(22u32)?);
                Ok(0)
            }
            ENUM | OPEN => {
                let adapters = if op == ENUM {
                    self.native.enumerate(a[0])?
                } else {
                    alloc::vec![self.native.open(a[0])?]
                };
                for info in adapters {
                    let handle = self.insert(Entry::Adapter(info.adapter));
                    out.extend_from_slice(&handle.to_le_bytes());
                    out.extend_from_slice(&info.luid.to_le_bytes());
                    out.extend_from_slice(&info.sources.to_le_bytes());
                    out.extend_from_slice(&u32::from(info.present_move_regions).to_le_bytes());
                }
                Ok(0)
            }
            QUERY => self.adapter(id)?.query(a[0] as u32, out),
            FEATURE => {
                let (status, flags) = self.adapter(id)?.feature_enabled(a[0] as u32)?;
                a[0] = flags.into();
                Ok(status)
            }
            DEVICE => {
                let (status, device) = self.adapter(id)?.create_device(a[0] as u32)?;
                a[0] = self.insert(Entry::Device(device));
                Ok(status)
            }
            CONTEXT => {
                let (status, context) = self.device(id)?.create_context(
                    ContextArgs {
                        node: a[0] as u32,
                        affinity: a[1] as u32,
                        flags: a[2] as u32,
                        hint: a[3] as u32,
                    },
                    out,
                )?;
                a[0] = self.insert(Entry::Context(context));
                Ok(status)
            }
            PAGING => {
                let info = self
                    .device(id)?
                    .create_paging_queue(a[0] as i32, a[1] as u32)?;
                a[0] = self.insert(Entry::Paging(info.queue));
                a[1] = self.insert(Entry::Fence(info.fence));
                self.page(a, info.memory);
                Ok(info.status)
            }
            SYNC => {
                let info = self.device(id)?.create_synchronization(SyncArgs {
                    kind: a[0] as u32,
                    flags: a[1] as u32,
                    initial: a[2],
                    maximum: a[3] as u32,
                    affinity: a[4] as u32,
                    adapter: (a[5] != 0).then(|| self.adapter(a[5])).transpose()?,
                    target: a[6] as u32,
                    time: a[7],
                })?;
                a[1] = u64::from(info.object.monitored());
                a[0] = self.insert(Entry::Fence(info.object));
                a[2] = info.gpu_address;
                a[3] = u64::from(info.shared);
                a[8] = 0;
                if let Some(memory) = info.memory {
                    self.page(a, memory);
                }
                Ok(info.status)
            }
            ESCAPE if a[0] == 0 && a[1] == 0 => self.adapter(id)?.adapter_escape(out),
            ESCAPE => {
                let context = if a[1] == 0 {
                    None
                } else {
                    let Entry::Context(context) = self.get(a[1])? else {
                        return Err(22);
                    };
                    Some(context)
                };
                self.device(id)?
                    .escape(&*self.adapter(a[0])?, context.as_deref(), out)
            }
            CONTROL => {
                let operation = Operation::decode(a[0] as u32).ok_or(22u32)?;
                match self.get(id)? {
                    Entry::Adapter(adapter) => adapter.control(operation, out),
                    Entry::Device(device) => device.control(operation, out),
                    Entry::Context(context) => context.control(operation, out),
                    _ => Err(22),
                }
            }
            BIND => {
                let Entry::Page(page) = self.get(id)? else {
                    return Err(22);
                };
                let mut binding = page.binding.lock().unwrap();
                if binding.is_some() {
                    return Err(16);
                }
                *binding = Some(self.aperture.bind(a[0], a[1], &*page.memory)?);
                Ok(0)
            }
            _ => Err(25),
        }
    }
}

fn words(data: &[u8]) -> Result<impl Iterator<Item = u64> + '_> {
    if !data.len().is_multiple_of(8) {
        return Err(22);
    }
    Ok(data
        .chunks_exact(8)
        .map(|v| u64::from_le_bytes(v.try_into().unwrap())))
}
impl Server {
    fn paging(&self, id: u64) -> Result<Arc<dyn PagingQueue>> {
        let Entry::Paging(q) = self.get(id)? else {
            return Err(22);
        };
        Ok(q)
    }
    fn allocation(&self, id: u64) -> Result<Arc<dyn Allocation>> {
        let Entry::Allocation(v) = self.get(id)? else {
            return Err(22);
        };
        Ok(v)
    }
    fn ranges(&self, data: &[u8]) -> Result<Vec<Arc<dyn GpuRange>>> {
        let table = self.table.lock().unwrap();
        words(data)?
            .map(|id| match table.objects.get(&id) {
                Some(Entry::Range(r)) => Ok(r.clone()),
                _ => Err(22),
            })
            .collect()
    }
    fn gpu(&self, op: u64, id: u64, a: &mut Args, data: &[u8], out: &mut Vec<u8>) -> Result<u32> {
        let mut ranges = Vec::new();
        let mut size = 0;
        let call = match op {
            RESERVE => {
                if !data.is_empty() {
                    return Err(22);
                }
                size = a[3];
                GpuCall::Reserve(GpuReserve {
                    owner: match self.get(id)? {
                        Entry::Adapter(v) => GpuOwner::Adapter(v),
                        Entry::Paging(v) => GpuOwner::Queue(v),
                        _ => return Err(22),
                    },
                    base: a[0],
                    minimum: a[1],
                    maximum: a[2],
                    size,
                    kind: a[4] as u32,
                    protection: a[5],
                })
            }
            MAP => {
                ranges = self.ranges(data)?;
                size = a[4].checked_mul(4096).ok_or(22u32)?;
                GpuCall::Map(GpuMap {
                    queue: self.paging(id)?,
                    allocation: (a[7] != 0).then(|| self.allocation(a[7])).transpose()?,
                    ranges: ranges.clone(),
                    base: a[0],
                    minimum: a[1],
                    maximum: a[2],
                    offset_pages: a[3],
                    size_pages: a[4],
                    protection: a[5],
                    driver_protection: a[6],
                })
            }
            FREE => {
                ranges = self.ranges(data)?;
                GpuCall::Free {
                    adapter: self.adapter(id)?,
                    ranges: ranges.clone(),
                    base: a[0],
                    size: a[1],
                }
            }
            ALLOCATE => {
                let device = self.device(id)?;
                if !nvidia::allocation_flags(u32::try_from(a[0]).map_err(|_| 22u32)?) {
                    return Err(1);
                }
                let length = nvidia::allocation_size(data, a[1] != 0).ok_or(1u32)?;
                let sysmem = if a[1] == 0 {
                    None
                } else {
                    let pin = self.aperture.pin(
                        a[1],
                        a[2],
                        usize::try_from(length).map_err(|_| 22u32)?,
                    )?;
                    Some(pin)
                };
                let mut result = device.create_allocation(AllocationCreate {
                    resource: None,
                    runtime: Vec::new(),
                    private: Vec::new(),
                    standard: None,
                    flags: a[0] as u32,
                    tracing: 0,
                    inputs: alloc::vec![AllocationInput {
                        sysmem,
                        private: data.to_vec(),
                        source: 0,
                        flags: 0,
                        priority: 0
                    }],
                })?;
                let resource = result.resource.ok_or(5u32)?;
                let allocation = result.allocations.pop().ok_or(5u32)?;
                if !result.allocations.is_empty() || allocation.private.len() != data.len() {
                    return Err(5);
                }
                a[2] = u64::from(resource.synchronous_destroy());
                a[0] = self.insert(Entry::Resource { _owner: resource });
                a[1] = self.insert(Entry::Allocation(allocation.object));
                *out = allocation.private;
                return Ok(result.status);
            }
            RESIDENT => {
                if data.is_empty() || data.len() > 10240 * 8 {
                    return Err(22);
                }
                let allocations = words(data)?
                    .map(|id| self.allocation(id))
                    .collect::<Result<Vec<_>>>()?;
                let result = self.native.memory(MemoryCall {
                    operation: Operation::MakeResident,
                    device: None,
                    queue: Some(self.paging(id)?),
                    resource: None,
                    resources: Vec::new(),
                    allocations,
                    priorities: Vec::new(),
                    flags: a[0] as u32,
                    priority: 0,
                    offset: 0,
                    length: 0,
                    properties: None,
                })?;
                a[0] = result.fence;
                a[1] = result.bytes;
                return Ok(result.status);
            }
            QUEUE => {
                let Entry::Context(context) = self.get(id)? else {
                    return Err(22);
                };
                if data.len() > 128 * 1024 {
                    return Err(22);
                }
                out.extend_from_slice(data);
                let info = if a[1] == 0 {
                    context.create_hw_queue(a[0] as u32, out)?
                } else {
                    context.create_hw_queue_with_ring(a[0] as u32, out, self.allocation(a[1])?)?
                };
                a[0] = self.insert(Entry::HwQueue(info.queue));
                a[1] = self.insert(Entry::Fence(info.fence));
                a[2] = info.gpu_address;
                self.page(a, info.memory);
                return Ok(info.status);
            }
            COMMAND => {
                let Entry::HwQueue(queue) = self.get(id)? else {
                    return Err(22);
                };
                let (private, ids) = data.split_at_checked(a[3] as usize).ok_or(22u32)?;
                if private.len() > 128 * 1024 {
                    return Err(22);
                }
                GpuCall::Submission(Submission::Command(Command {
                    target: CommandTarget::Queue(queue),
                    address: a[0],
                    length: a[1] as u32,
                    fence: a[2],
                    private: private.to_vec(),
                    flags: 0,
                    present: 0,
                    primaries: Vec::new(),
                    histories: Vec::new(),
                    ranges: self.ranges(ids)?,
                }))
            }
            WAIT => {
                let Entry::HwQueue(queue) = self.get(id)? else {
                    return Err(22);
                };
                if data.is_empty() || !data.len().is_multiple_of(16) || data.len() > 32 * 16 {
                    return Err(22);
                }
                let mut objects = Vec::new();
                let mut values = Vec::new();
                for pair in data.chunks_exact(16) {
                    let token = u64::from_le_bytes(pair[..8].try_into().unwrap());
                    let Entry::Fence(object) = self.get(token)? else {
                        return Err(22);
                    };
                    objects.push(object);
                    values.push(u64::from_le_bytes(pair[8..].try_into().unwrap()));
                }
                GpuCall::Submission(Submission::Synchronize(HwQueueSync {
                    wait: true,
                    queues: alloc::vec![queue],
                    objects,
                    values,
                    flags: 0,
                }))
            }
            _ => return Err(25),
        };
        let result = self.native.gpu(call)?;
        a.fill(0);
        a[0] = result.address;
        a[1] = result.fence;
        if let Some(range) = result.range {
            // A map within an existing reservation returns that exact lease.
            if !ranges.iter().any(|v| Arc::ptr_eq(v, &range)) {
                a[3] = range.adapter_luid();
                a[4] = size;
                a[2] = self.insert(Entry::Range(range));
            }
        }
        if op == FREE {
            let ids = words(data)?;
            for (id, range) in ids.zip(ranges) {
                if range.empty() {
                    out.extend_from_slice(&id.to_le_bytes());
                }
            }
        }
        Ok(result.status)
    }
}
