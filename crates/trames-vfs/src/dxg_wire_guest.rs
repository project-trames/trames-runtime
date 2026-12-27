// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use core::any::Any;

/// A synchronous supervisor lane. Accepted offers are retired by the
/// monitor only after the original RAM mapping has been restored.
///
/// # Safety
/// Fresh offers and allocations must be exclusive page-aligned physical
/// RAM. A retained registration must keep the exact pinned subrange alive
/// and the monitor must exclude simultaneous overlapping device grants.
/// On an ambiguous transport failure the lane retains the offered RAM.
pub unsafe trait Link: Send + Sync {
    fn call(
        &self,
        op: u64,
        id: u64,
        args: &mut Args,
        data: &[u8],
        expected: usize,
    ) -> Result<(u32, Vec<u8>)>;
    fn offer(&self, len: usize) -> Option<(u64, u64, SharedMapping)>;
    #[cfg(target_os = "none")]
    fn allocate_ram(&self, len: usize) -> Option<SharedMapping>;
    #[cfg(target_os = "none")]
    fn retain_pin(
        &self,
        memory: SharedMapping,
        len: usize,
        pin: trames_memory::PinnedBuffer,
    ) -> Option<(u64, u64)>;
    fn retire(&self, token: u64);
    /// Reserve a unique interrupt route *before* submitting a CPU wait.
    /// The returned source must latch completion even before subscribe().
    fn completion_route(&self) -> Result<(u64, Arc<dyn Completion>)> {
        Err(1)
    }
}

pub fn connect(link: Arc<dyn Link>) -> Option<Arc<dyn Backend>> {
    let (version, _) = link.call(HELLO, 0, &mut [0; 16], &[], 0).ok()?;
    (version == VERSION).then(|| Arc::new(Remote(link)) as Arc<dyn Backend>)
}
struct Remote(Arc<dyn Link>);

struct Capability {
    link: Arc<dyn Link>,
    id: u64,
}
impl Drop for Capability {
    fn drop(&mut self) {
        let _ = self.link.call(RELEASE, self.id, &mut [0; 16], &[], 0);
    }
}
impl Capability {
    fn child(&self, id: u64) -> Self {
        Self {
            link: self.link.clone(),
            id,
        }
    }
    fn peer(&self, value: &dyn Any) -> Result<u64> {
        let other = value.downcast_ref::<Capability>().ok_or(22u32)?;
        if !Arc::ptr_eq(&other.link, &self.link) {
            return Err(22);
        }
        Ok(other.id)
    }
    fn call(
        &self,
        op: u64,
        args: &mut Args,
        data: &[u8],
        expected: usize,
    ) -> Result<(u32, Vec<u8>)> {
        self.link.call(op, self.id, args, data, expected)
    }
    fn inline(&self, op: u64, args: &mut Args, data: &mut [u8]) -> Result<u32> {
        let (status, out) = self.call(op, args, data, data.len())?;
        if out.len() != data.len() {
            return Err(5);
        }
        data.copy_from_slice(&out);
        Ok(status)
    }
    fn scalar(&self, op: Operation, data: &mut [u8]) -> Result<u32> {
        let mut args = [0; 16];
        args[0] = op as u64;
        self.inline(CONTROL, &mut args, data)
    }
    fn mapping(&self, args: &Args) -> Result<Arc<dyn MappedMemory>> {
        let page = self.child(args[8]);
        let len = usize::try_from(args[9]).map_err(|_| 22u32)?;
        let offset = usize::try_from(args[10]).map_err(|_| 22u32)?;
        if len == 0
            || !len.is_multiple_of(4096)
            || offset.checked_add(8).is_none_or(|end| end > len)
        {
            return Err(22);
        }
        let (token, at, memory) = self.link.offer(len).ok_or(12u32)?;
        let mut a = [0; 16];
        a[0] = token;
        a[1] = at;
        if let Err(error) = page.call(BIND, &mut a, &[], 0) {
            // A lost reply may follow a successful bind. In that case the
            // monitor must release the pin; never recycle it optimistically.
            if error != 5 {
                self.link.retire(token);
            }
            return Err(error);
        }
        Ok(Arc::new(View {
            _page: page,
            memory,
            offset,
            writable: args[11] != 0,
            key: args[12] as usize,
        }))
    }
}
struct View {
    _page: Capability,
    memory: SharedMapping,
    offset: usize,
    writable: bool,
    key: usize,
}
// SAFETY: BIND replaced the backing of these dedicated frames. The retained
// capability restores RAM before either the monitor pin or the pages expire.
unsafe impl MappedMemory for View {
    fn storage_key(&self) -> usize {
        self.key
    }
    fn base(&self) -> *mut u8 {
        self.memory.allocation_pointer()
    }
    fn length(&self) -> usize {
        self.memory.allocation_len()
    }
    fn offset(&self) -> usize {
        self.offset
    }
    fn writable(&self) -> bool {
        self.writable
    }
}
impl Remote {
    fn adapters(&self, op: u64, value: u64) -> Result<Vec<AdapterInfo>> {
        let mut args = [0; 16];
        args[0] = value;
        let (_, raw) = self.0.call(op, 0, &mut args, &[], 0)?;
        if !raw.len().is_multiple_of(24) {
            return Err(5);
        }
        Ok(raw
            .chunks_exact(24)
            .map(|r| AdapterInfo {
                adapter: Arc::new(Capability {
                    link: self.0.clone(),
                    id: u64::from_le_bytes(r[..8].try_into().unwrap()),
                }),
                luid: u64::from_le_bytes(r[8..16].try_into().unwrap()),
                sources: u32::from_le_bytes(r[16..20].try_into().unwrap()),
                present_move_regions: r[20] != 0,
            })
            .collect())
    }
}
struct PendingSync {
    route: Arc<dyn Completion>,
    _registration: Capability,
}
impl Completion for PendingSync {
    fn ready(&self) -> Result<bool> {
        self.route.ready()
    }
    #[cfg(target_os = "none")]
    fn subscribe(&self, wake: Arc<dyn Fn() + Send + Sync>) -> alloc::boxed::Box<dyn Send + Sync> {
        self.route.subscribe(wake)
    }
    #[cfg(not(target_os = "none"))]
    fn descriptor(&self) -> trames_shared::io::Result<trames_platform::fd::OwnedFd> {
        self.route.descriptor()
    }
}

impl Backend for Remote {
    fn synchronize(&self, call: SyncCall) -> Result<SyncResult> {
        let id = match call.operation {
            Operation::WaitForSynchronizationObjectFromCpu
            | Operation::SignalSynchronizationObjectFromCpu => {
                self.id(call.device.as_deref().ok_or(22u32)?)?
            }
            Operation::WaitForSynchronizationObjectFromGpu
            | Operation::SignalSynchronizationObjectFromGpu => {
                self.id(call.context.as_deref().ok_or(22u32)?)?
            }
            _ => return Err(1),
        };
        if !call.contexts.is_empty()
            || call.objects.is_empty()
            || call.objects.len() > 131_072
            || call.objects.len() != call.values.len()
            || call.value != 0
        {
            return Err(22);
        }
        let mut data = Vec::with_capacity(16 * call.objects.len());
        for (object, value) in call.objects.iter().zip(&call.values) {
            let fence = (&**object as &dyn Any)
                .downcast_ref::<Fence>()
                .ok_or(22u32)?;
            if !fence.monitored() {
                return Err(1);
            }
            data.extend_from_slice(&self.id(&fence.0)?.to_le_bytes());
            data.extend_from_slice(&value.to_le_bytes());
        }
        let mut a = [0; 16];
        a[0] = call.operation as u64;
        a[1] = call.flags.into();
        let route = if call.operation == Operation::WaitForSynchronizationObjectFromCpu {
            let (token, source) = self.0.completion_route()?;
            a[2] = token;
            Some(source)
        } else {
            None
        };
        let (status, _) = self.0.call(FENCE_SYNC, id, &mut a, &data, 0)?;
        // The accepted completion owns the native wait until the original
        // syscall or eventfd subscriber is finished, including cancellation.
        let completion = if let Some(route) = route {
            if a[0] == 0 {
                return Err(5);
            }
            Some(Arc::new(PendingSync {
                route,
                _registration: Capability {
                    link: self.0.clone(),
                    id: a[0],
                },
            }) as Arc<dyn Completion>)
        } else {
            None
        };
        Ok(SyncResult {
            status,
            completion,
            notifications: Vec::new(),
        })
    }
    fn gpu(&self, call: GpuCall) -> Result<GpuResult> {
        self.transaction(call)
    }
    fn memory(&self, call: MemoryCall) -> Result<MemoryResult> {
        if call.operation != Operation::MakeResident || !call.priorities.is_empty() {
            return Err(1);
        }
        let mut data = Vec::new();
        for allocation in &call.allocations {
            data.extend_from_slice(&self.id(&**allocation)?.to_le_bytes())
        }
        let mut a = [0; 16];
        a[0] = call.flags.into();
        let token = self.id(call.queue.as_deref().ok_or(22u32)?)?;
        let (status, _) = self.0.call(RESIDENT, token, &mut a, &data, 0)?;
        Ok(MemoryResult {
            status,
            fence: a[0],
            bytes: a[1],
            values: Vec::new(),
        })
    }
    fn enumerate(&self, filter: u64) -> Result<Vec<AdapterInfo>> {
        self.adapters(ENUM, filter)
    }
    fn open(&self, luid: u64) -> Result<AdapterInfo> {
        self.adapters(OPEN, luid)?.pop().ok_or(19)
    }
}
impl Adapter for Capability {
    fn adapter_escape(&self, data: &mut [u8]) -> Result<u32> {
        self.inline(ESCAPE, &mut [0; 16], data)
    }
    fn query(&self, kind: u32, data: &mut [u8]) -> Result<u32> {
        let mut a = [0; 16];
        a[0] = kind.into();
        if kind == 0 && !prepare_nvidia_capabilities(data) {
            return Err(1);
        }
        self.inline(QUERY, &mut a, data)
    }
    fn feature_enabled(&self, feature: u32) -> Result<(u32, u32)> {
        let mut a = [0; 16];
        a[0] = feature.into();
        let (status, _) = self.call(FEATURE, &mut a, &[], 0)?;
        Ok((status, a[0] as u32))
    }
    fn create_device(self: Arc<Self>, flags: u32) -> Result<(u32, Arc<dyn Device>)> {
        let mut a = [0; 16];
        a[0] = flags.into();
        let (status, _) = self.call(DEVICE, &mut a, &[], 0)?;
        Ok((status, Arc::new(self.child(a[0]))))
    }
    fn control(&self, op: Operation, data: &mut [u8]) -> Result<u32> {
        self.scalar(op, data)
    }
}
impl Device for Capability {
    fn create_allocation(self: Arc<Self>, mut args: AllocationCreate) -> Result<AllocationCreated> {
        if args.resource.is_some()
            || args.standard.is_some()
            || args.inputs.len() != 1
            || !nvidia::allocation_flags(args.flags)
            || !args.runtime.is_empty()
            || !args.private.is_empty()
            || args.tracing != 0
        {
            return Err(1);
        }
        let input = args.inputs.pop().unwrap();
        if input.source != 0 || input.flags != 0 || input.priority != 0 {
            return Err(1);
        }
        let length = nvidia::allocation_size(&input.private, input.sysmem.is_some()).ok_or(1u32)?;
        let mut a = [0; 16];
        a[0] = args.flags.into();
        #[cfg(target_os = "none")]
        let offered = if let Some(pin) = &input.sysmem {
            let value = (&**pin as &dyn Any).downcast_ref::<Offer>().ok_or(22u32)?;
            if !Arc::ptr_eq(&value.link, &self.link) || length != value.len as u64 {
                return Err(22);
            }
            a[1] = value.token;
            a[2] = value.at;
            Some(value)
        } else {
            None
        };
        #[cfg(not(target_os = "none"))]
        if input.sysmem.is_some() || length == 0 {
            return Err(1);
        }
        let reply = self.call(ALLOCATE, &mut a, &input.private, input.private.len());
        #[cfg(target_os = "none")]
        if let Some(pin) = offered {
            if reply.is_ok() || matches!(reply, Err(5)) {
                pin.accepted
                    .store(true, core::sync::atomic::Ordering::Relaxed);
            }
        }
        let (status, private) = reply?;
        Ok(AllocationCreated {
            status,
            resource: Some(Arc::new(Buffer {
                _cap: self.child(a[0]),
                synchronous: a[2] != 0,
            })),
            allocations: alloc::vec![AllocationOutput {
                object: Arc::new(self.child(a[1])),
                private
            }],
            private: Vec::new(),
        })
    }
    fn control(&self, op: Operation, data: &mut [u8]) -> Result<u32> {
        self.scalar(op, data)
    }
    fn escape(
        &self,
        adapter: &dyn Adapter,
        context: Option<&dyn Context>,
        data: &mut [u8],
    ) -> Result<u32> {
        let mut a = [0; 16];
        a[0] = self.peer(adapter)?;
        a[1] = context.map(|c| self.peer(c)).transpose()?.unwrap_or(0);
        self.inline(ESCAPE, &mut a, data)
    }
    fn create_context(
        self: Arc<Self>,
        args: ContextArgs,
        data: &mut [u8],
    ) -> Result<(u32, Arc<dyn Context>)> {
        let mut a = [0; 16];
        a[..4].copy_from_slice(&[
            args.node.into(),
            args.affinity.into(),
            args.flags.into(),
            args.hint.into(),
        ]);
        let status = self.inline(CONTEXT, &mut a, data)?;
        Ok((status, Arc::new(self.child(a[0]))))
    }
    fn create_paging_queue(
        self: Arc<Self>,
        priority: i32,
        physical: u32,
    ) -> Result<PagingQueueInfo> {
        let mut a = [0; 16];
        a[0] = u64::from(priority as u32);
        a[1] = physical.into();
        let (status, _) = self.call(PAGING, &mut a, &[], 0)?;
        Ok(PagingQueueInfo {
            status,
            queue: Arc::new(self.child(a[0])),
            fence: Arc::new(Fence(self.child(a[1]), true)),
            memory: self.mapping(&a)?,
        })
    }
    fn create_synchronization(self: Arc<Self>, args: SyncArgs) -> Result<SyncInfo> {
        let mut a = [0; 16];
        a[..8].copy_from_slice(&[
            args.kind.into(),
            args.flags.into(),
            args.initial,
            args.maximum.into(),
            args.affinity.into(),
            args.adapter
                .as_deref()
                .map(|v| self.peer(v))
                .transpose()?
                .unwrap_or(0),
            args.target.into(),
            args.time,
        ]);
        let (status, _) = self.call(SYNC, &mut a, &[], 0)?;
        Ok(SyncInfo {
            status,
            object: Arc::new(Fence(self.child(a[0]), a[1] != 0)),
            gpu_address: a[2],
            shared: a[3] != 0,
            memory: (a[8] != 0).then(|| self.mapping(&a)).transpose()?,
        })
    }
}
impl Context for Capability {
    fn create_hw_queue(self: Arc<Self>, flags: u32, data: &mut [u8]) -> Result<HwQueueInfo> {
        self.queue(flags, data, 0)
    }
    fn create_hw_queue_with_ring(
        self: Arc<Self>,
        flags: u32,
        data: &mut [u8],
        allocation: Arc<dyn Allocation>,
    ) -> Result<HwQueueInfo> {
        self.queue(flags, data, self.peer(&*allocation)?)
    }
    fn control(&self, op: Operation, data: &mut [u8]) -> Result<u32> {
        self.scalar(op, data)
    }
}
impl PagingQueue for Capability {}
struct Fence(Capability, bool);
impl Synchronization for Fence {
    fn monitored(&self) -> bool {
        self.1
    }
}

impl Capability {
    fn queue(&self, flags: u32, data: &mut [u8], allocation: u64) -> Result<HwQueueInfo> {
        let mut a = [0; 16];
        a[0] = flags.into();
        a[1] = allocation;
        let status = self.inline(QUEUE, &mut a, data)?;
        Ok(HwQueueInfo {
            status,
            queue: Arc::new(self.child(a[0])),
            fence: Arc::new(Fence(self.child(a[1]), true)),
            gpu_address: a[2],
            memory: self.mapping(&a)?,
        })
    }
}
impl HwQueue for Capability {}
impl Allocation for Capability {
    fn individually_destroyable(&self) -> bool {
        false
    }
}
struct Buffer {
    _cap: Capability,
    synchronous: bool,
}
impl Resource for Buffer {
    fn allows_append(&self) -> bool {
        false
    }
    fn synchronous_destroy(&self) -> bool {
        self.synchronous
    }
}
struct Range {
    cap: Capability,
    luid: u64,
    base: u64,
    size: u64,
    released: core::sync::atomic::AtomicBool,
}
impl GpuRange for Range {
    fn adapter_luid(&self) -> u64 {
        self.luid
    }
    fn contains(&self, at: u64, size: u64) -> bool {
        size != 0
            && !self.empty()
            && at
                .checked_sub(self.base)
                .and_then(|offset| offset.checked_add(size))
                .is_some_and(|end| end <= self.size)
    }
    fn empty(&self) -> bool {
        self.released.load(core::sync::atomic::Ordering::Relaxed)
    }
}
impl Remote {
    fn id(&self, object: &dyn Any) -> Result<u64> {
        let cap = object.downcast_ref::<Capability>().ok_or(22u32)?;
        if !Arc::ptr_eq(&cap.link, &self.0) {
            return Err(22);
        }
        Ok(cap.id)
    }
    fn transaction(&self, mut call: GpuCall) -> Result<GpuResult> {
        let mut a = [0; 16];
        let mut data = Vec::new();
        // The transaction may be the last owner after a concurrent close.
        // Borrow its capabilities through exchange so RELEASE cannot precede
        // the command. Only take the inline capture to reuse its storage.
        let mut ranges: &[Arc<dyn GpuRange>] = &[];
        let (op, id) = match &mut call {
            GpuCall::Reserve(r) => {
                a[..6].copy_from_slice(&[
                    r.base,
                    r.minimum,
                    r.maximum,
                    r.size,
                    r.kind.into(),
                    r.protection,
                ]);
                (
                    RESERVE,
                    match &r.owner {
                        GpuOwner::Adapter(owner) => self.id(&**owner)?,
                        GpuOwner::Queue(owner) => self.id(&**owner)?,
                    },
                )
            }
            GpuCall::Map(m) => {
                a[..8].copy_from_slice(&[
                    m.base,
                    m.minimum,
                    m.maximum,
                    m.offset_pages,
                    m.size_pages,
                    m.protection,
                    m.driver_protection,
                    m.allocation
                        .as_deref()
                        .map(|v| self.id(v))
                        .transpose()?
                        .unwrap_or(0),
                ]);
                ranges = &m.ranges;
                (MAP, self.id(&*m.queue)?)
            }
            GpuCall::Free {
                ranges: rs,
                adapter,
                base,
                size,
            } => {
                a[0] = *base;
                a[1] = *size;
                ranges = rs;
                (FREE, self.id(&**adapter)?)
            }
            GpuCall::Submission(Submission::Command(cmd)) => {
                let CommandTarget::Queue(queue) = &cmd.target else {
                    return Err(1);
                };
                if cmd.flags != 0
                    || cmd.present != 0
                    || !cmd.primaries.is_empty()
                    || !cmd.histories.is_empty()
                {
                    return Err(1);
                }
                a[..4].copy_from_slice(&[
                    cmd.address,
                    cmd.length.into(),
                    cmd.fence,
                    cmd.private.len() as u64,
                ]);
                data = core::mem::take(&mut cmd.private);
                ranges = &cmd.ranges;
                (COMMAND, self.id(&**queue)?)
            }
            GpuCall::Submission(Submission::Synchronize(wait)) => {
                if !wait.wait
                    || wait.queues.len() != 1
                    || wait.objects.len() != wait.values.len()
                    || wait.flags != 0
                {
                    return Err(1);
                }
                for (object, value) in wait.objects.iter().zip(&wait.values) {
                    let fence = (&**object as &dyn Any)
                        .downcast_ref::<Fence>()
                        .ok_or(22u32)?;
                    data.extend_from_slice(&self.id(&fence.0)?.to_le_bytes());
                    data.extend_from_slice(&value.to_le_bytes());
                }
                (WAIT, self.id(&*wait.queues[0])?)
            }
            _ => return Err(1),
        };
        for range in ranges {
            let r = (&**range as &dyn Any)
                .downcast_ref::<Range>()
                .ok_or(22u32)?;
            data.extend_from_slice(&self.id(&r.cap)?.to_le_bytes());
        }
        let (status, reply) = self.0.call(
            op,
            id,
            &mut a,
            &data,
            if op == FREE { data.len() } else { 0 },
        )?;
        if op == FREE {
            for r in ranges
                .iter()
                .filter_map(|r| (&**r as &dyn Any).downcast_ref::<Range>())
            {
                if reply.chunks_exact(8).any(|id| id == r.cap.id.to_le_bytes()) {
                    r.released
                        .store(true, core::sync::atomic::Ordering::Relaxed);
                }
            }
        }
        let range = (a[2] != 0).then(|| {
            Arc::new(Range {
                cap: Capability {
                    link: self.0.clone(),
                    id: a[2],
                },
                luid: a[3],
                base: a[0],
                size: a[4],
                released: false.into(),
            }) as Arc<dyn GpuRange>
        });
        Ok(GpuResult {
            status,
            address: a[0],
            fence: a[1],
            range,
        })
    }
}

#[cfg(target_os = "none")]
struct Offer {
    link: Arc<dyn Link>,
    pin: trames_memory::PinnedBuffer,
    len: usize,
    token: u64,
    at: u64,
    accepted: core::sync::atomic::AtomicBool,
}
#[cfg(target_os = "none")]
impl Drop for Offer {
    fn drop(&mut self) {
        if !self.accepted.load(core::sync::atomic::Ordering::Relaxed) {
            self.link.retire(self.token)
        }
    }
}
#[cfg(target_os = "none")]
// SAFETY: the offer retains the original pinned pages and charges. The
// monitor gets the exclusive RAM token and offset, never a CPU pointer.
unsafe impl Sysmem for Offer {
    fn length(&self) -> usize {
        self.len
    }
    fn read_into(&self, at: usize, dst: &mut [u8]) -> Result<()> {
        self.pin.read_into(at, dst).map_err(|_| 14)
    }
    fn write(&self, at: usize, src: &[u8]) -> Result<()> {
        self.pin.write(at, src).map_err(|_| 14)
    }
}
#[cfg(target_os = "none")]
pub(crate) fn pin(
    device: &dyn Device,
    memory: &mut trames_memory::Memory,
    address: u64,
    len: usize,
) -> core::result::Result<Arc<dyn Sysmem>, trames_memory::MemoryError> {
    use trames_memory::MemoryError;
    let cap = (device as &dyn Any)
        .downcast_ref::<Capability>()
        .ok_or(MemoryError::BackingIo(95))?;
    // SAFETY: only the lane's fresh whole pages may be promoted. An
    // existing run is offered again at its exact offset with a new token.
    // The monitor checks active intervals before publishing any allocation.
    let (pin, ram) = unsafe { memory.pin_device_ram(address, len, || cap.link.allocate_ram(len))? };
    let (token, at) = cap
        .link
        .retain_pin(ram, len, pin.clone())
        .ok_or(MemoryError::BackingIo(12))?;
    Ok(Arc::new(Offer {
        link: cap.link.clone(),
        pin,
        len,
        token,
        at,
        accepted: false.into(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Recorder(Mutex<Vec<(u64, u64)>>);
    // SAFETY: this lane never shares RAM or returns a native mapping.
    unsafe impl Link for Recorder {
        fn call(
            &self,
            op: u64,
            id: u64,
            a: &mut Args,
            data: &[u8],
            _: usize,
        ) -> Result<(u32, Vec<u8>)> {
            self.0.lock().unwrap().push((op, id));
            if op == RESIDENT {
                assert_eq!(data, &3u64.to_le_bytes());
                a[0] = 101;
            } else if op == COMMAND {
                assert_eq!(data, b"body");
                assert_eq!(a[2], 1024);
                a.fill(0);
            }
            Ok((0, Vec::new()))
        }
        fn offer(&self, _: usize) -> Option<(u64, u64, SharedMapping)> {
            None
        }
        fn retire(&self, _: u64) {
            unreachable!()
        }
    }

    #[test]
    fn final_request_owners_release_only_after_exchange() {
        let link = Arc::new(Recorder::default());
        let cap = |id| {
            Arc::new(Capability {
                id,
                link: link.clone(),
            })
        };
        let remote = Remote(link.clone());
        let result = remote
            .memory(MemoryCall {
                operation: Operation::MakeResident,
                device: None,
                queue: Some(cap(2)),
                allocations: alloc::vec![cap(3)],
                resource: None,
                resources: Vec::new(),
                priorities: Vec::new(),
                flags: 0,
                priority: 0,
                offset: 0,
                length: 0,
                properties: None,
            })
            .unwrap();
        assert_eq!(result.fence, 101);
        {
            let mut log = link.0.lock().unwrap();
            assert_eq!(log[0], (RESIDENT, 2));
            log[1..].sort_unstable();
            assert_eq!(&log[1..], &[(RELEASE, 2), (RELEASE, 3)]);
            log.clear();
        }
        let result = remote
            .gpu(GpuCall::Submission(Submission::Command(Command {
                target: CommandTarget::Queue(cap(4)),
                address: 0xdeadbeef,
                length: 1,
                flags: 0,
                present: 0,
                fence: 1024,
                private: b"body".to_vec(),
                primaries: Vec::new(),
                histories: Vec::new(),
                ranges: Vec::new(),
            })))
            .unwrap();
        assert!(result.range.is_none());
        assert_eq!(*link.0.lock().unwrap(), [(COMMAND, 4), (RELEASE, 4)]);
    }
}
