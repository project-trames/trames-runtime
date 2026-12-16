// SPDX-License-Identifier: GPL-3.0-or-later
//! GPU VA jobs reuse the existing blocking executor. Jobs retain native objects
//! and captured GPU addresses; guest CPU output addresses stay in Control.
use super::*;
use core::sync::atomic::AtomicBool;
use trames_platform::dxg::{
    GpuCall, GpuMap, GpuOwner, GpuReserve, GpuResult, GpuUpdate, GpuUpdateOp,
};
#[cfg(not(target_os = "none"))]
use trames_platform::{fd::AsFd, NotifyReceiver, NotifySender};

struct Job {
    backend: Arc<dyn Backend>,
    input: trames_shared::state::Slot<Option<Request>>,
    result: trames_shared::state::Slot<Option<Result<GpuResult>>>,
    done: AtomicBool,
    #[cfg(target_os = "none")]
    ready: Arc<Readiness>,
    #[cfg(not(target_os = "none"))]
    receiver: NotifyReceiver,
    #[cfg(not(target_os = "none"))]
    sender: NotifySender,
}
enum Request {
    Gpu(GpuCall),
    Wait(SyncCall),
}
impl Job {
    fn finish(&self, result: Result<GpuResult>) {
        let mut result = Some(result);
        if !self.result.with(|slot| {
            if self.done.load(Ordering::Relaxed) {
                return false;
            }
            *slot = result.take();
            self.done.store(true, Ordering::Release);
            true
        }) {
            return;
        }
        #[cfg(not(target_os = "none"))]
        let _ = self.sender.notify();
        #[cfg(target_os = "none")]
        self.ready.notify_atomic();
    }
}
impl Completion for Job {
    #[cfg(target_os = "none")]
    fn subscribe(&self, wake: Arc<dyn Fn() + Send + Sync>) -> Box<dyn Send + Sync> {
        self.ready.on_completion(wake)
    }
    fn ready(&self) -> trames_platform::dxg::Result<bool> {
        Ok(self.done.load(Ordering::Acquire))
    }
    #[cfg(not(target_os = "none"))]
    fn descriptor(&self) -> trames_shared::io::Result<trames_platform::fd::OwnedFd> {
        self.receiver.as_fd().try_clone_to_owned()
    }
}
impl trames_memory::SyncResource for Job {
    fn layout(&self) -> Option<Arc<trames_memory::layout::Layout>> {
        None
    }
    fn sync(&self) -> core::result::Result<(), trames_memory::MemoryError> {
        if self.done.load(Ordering::Acquire) {
            return Ok(());
        }
        let input = self.input.replace(None);
        if let Some(input) = input {
            let result = match input {
                Request::Gpu(input) => self.backend.gpu(input),
                Request::Wait(input) => self.backend.synchronize(input).and_then(|result| {
                    if result.completion.is_some() || !result.notifications.is_empty() {
                        return Err(5);
                    }
                    Ok(GpuResult {
                        status: result.status,
                        address: 0,
                        fence: 0,
                        range: None,
                    })
                }),
            };
            self.finish(result.map_err(Errno));
        }
        Ok(())
    }
    fn failed(&self, _: trames_memory::MemoryError) {
        self.finish(Err(Errno(5)));
    }
}
struct CompletionReceipt(Arc<Job>);
impl trames_memory::SyncCompletion for CompletionReceipt {
    fn complete(self: Box<Self>, result: core::result::Result<(), trames_memory::MemoryError>) {
        if result.is_err() {
            self.0.finish(Err(Errno(5)));
        }
    }
}
pub(super) enum Plan {
    Reserve(u64),
    Map(u64),
    Status,
    Update(u64),
}
pub(super) struct Work {
    job: Arc<Job>,
    plan: Plan,
}
impl Control {
    pub fn progress_device(&mut self, output: &mut CopiedOutput) -> Result<Option<u64>> {
        let Some(work) = &self.gpu_work else {
            return Ok(None);
        };
        if !work.job.ready().map_err(Errno)? {
            return Ok(None);
        }
        let work = self.gpu_work.take().unwrap();
        let result = work.job.result.replace(None).ok_or(Errno(5))??;
        self.file.gpu_ranges.edit(|ranges| {
            ranges.retain(|r| !r.empty());
            if let Some(range) = &result.range {
                if !ranges.iter().any(|r| Arc::ptr_eq(r, range)) {
                    ranges.push(range.clone());
                }
            }
        });
        match work.plan {
            Plan::Reserve(at) => output.push_scalar(
                at.checked_add(56).ok_or(Errno(14))?,
                &result.address.to_le_bytes(),
            ),
            Plan::Map(at) => {
                output.push_scalar(
                    at.checked_add(96).ok_or(Errno(14))?,
                    &result.fence.to_le_bytes(),
                );
                output.push_scalar(
                    at.checked_add(88).ok_or(Errno(14))?,
                    &result.address.to_le_bytes(),
                );
            }
            Plan::Update(at) => output.push_scalar(
                at.checked_add(40).ok_or(Errno(14))?,
                &result.fence.to_le_bytes(),
            ),
            Plan::Status => {}
        }
        Ok(Some(u64::from(result.status)))
    }
}
pub(super) fn handles(operation: Operation) -> bool {
    matches!(
        operation,
        Operation::ReserveGpuVirtualAddress
            | Operation::FreeGpuVirtualAddress
            | Operation::MapGpuVirtualAddress
            | Operation::UpdateGpuVirtualAddress
    )
}
pub(super) fn ranges(file: &File) -> Vec<Arc<dyn trames_platform::dxg::GpuRange>> {
    file.gpu_ranges.edit(|ranges| {
        // Native empty() reads an atomic ownership flag; it never waits on a GPU
        // transaction. Actual interval lookup happens on the existing blocking pool.
        ranges.retain(|r| !r.empty());
        ranges.clone()
    })
}
pub(super) fn prepare(
    file: &File,
    control: &mut Control,
    operation: Operation,
    address: u64,
    memory: &impl CpuMemory,
) -> Result<u64> {
    let mut input = vec![0; ((operation as u32 >> 16) & 0x3fff) as usize];
    memory.read(address, &mut input).map_err(|_| Errno(14))?;
    let (call, plan) = match operation {
        Operation::ReserveGpuVirtualAddress => {
            let owner = match control.object(u32_at(&input, 0))? {
                Object::Adapter(info) => GpuOwner::Adapter(info.adapter.clone()),
                Object::PagingQueue { native, .. } => GpuOwner::Queue(native),
                _ => return Err(Errno(22)),
            };
            (
                GpuCall::Reserve(GpuReserve {
                    owner,
                    base: u64_at(&input, 8),
                    minimum: u64_at(&input, 16),
                    maximum: u64_at(&input, 24),
                    size: u64_at(&input, 32),
                    kind: u32_at(&input, 40),
                    protection: u64_at(&input, 48),
                }),
                Plan::Reserve(address),
            )
        }
        Operation::FreeGpuVirtualAddress => {
            let adapter = match control.object(u32_at(&input, 0))? {
                Object::Adapter(info) => info.adapter.clone(),
                _ => return Err(Errno(22)),
            };
            (
                GpuCall::Free {
                    ranges: ranges(file),
                    adapter,
                    base: u64_at(&input, 8),
                    size: u64_at(&input, 16),
                },
                Plan::Status,
            )
        }
        Operation::MapGpuVirtualAddress => {
            let (device, queue) = match control.object(u32_at(&input, 0))? {
                Object::PagingQueue { device, native, .. } => (device, native),
                _ => return Err(Errno(22)),
            };
            let allocation = match u32_at(&input, 32) {
                0 => None,
                handle => match control.object(handle)? {
                    Object::Allocation {
                        device: owner,
                        native,
                        ..
                    } if owner == device => Some(native),
                    _ => return Err(Errno(22)),
                },
            };
            (
                GpuCall::Map(GpuMap {
                    queue,
                    allocation,
                    ranges: ranges(file),
                    base: u64_at(&input, 8),
                    minimum: u64_at(&input, 16),
                    maximum: u64_at(&input, 24),
                    offset_pages: u64_at(&input, 40),
                    size_pages: u64_at(&input, 48),
                    protection: u64_at(&input, 56),
                    driver_protection: u64_at(&input, 64),
                }),
                Plan::Map(address),
            )
        }
        Operation::UpdateGpuVirtualAddress => {
            let device_id = u32_at(&input, 0);
            let device = match control.object(device_id)? {
                Object::Device(native) => native,
                _ => return Err(Errno(22)),
            };
            let context = match control.object(u32_at(&input, 4))? {
                Object::Context { device, native } if device == device_id => native,
                _ => return Err(Errno(22)),
            };
            let fence = match control.object(u32_at(&input, 8))? {
                Object::Synchronization { native, .. } => native,
                _ => return Err(Errno(22)),
            };
            let count = u32_at(&input, 12) as usize;
            if count == 0 || count > 128 * 1024 / 64 {
                return Err(Errno(22));
            }
            let mut data = vec![0; count * 64];
            memory
                .read(u64_at(&input, 16), &mut data)
                .map_err(|_| Errno(14))?;
            let mut operations = Vec::with_capacity(count);
            for entry in data.chunks_exact(64) {
                let kind = u32_at(entry, 0);
                if kind > 3 {
                    return Err(Errno(22));
                }
                let allocation = if matches!(kind, 0 | 3) {
                    match control.object(u32_at(entry, 24))? {
                        Object::Allocation { device, native, .. } if device == device_id => {
                            Some(native)
                        }
                        _ => return Err(Errno(22)),
                    }
                } else {
                    None
                };
                operations.push(GpuUpdateOp {
                    kind,
                    base: u64_at(entry, 8),
                    size: u64_at(entry, 16),
                    allocation,
                    allocation_offset: if matches!(kind, 0 | 3) {
                        u64_at(entry, 32)
                    } else {
                        0
                    },
                    allocation_size: if matches!(kind, 0 | 3) {
                        u64_at(entry, 40)
                    } else {
                        0
                    },
                    destination: if kind == 2 { u64_at(entry, 24) } else { 0 },
                    protection: if kind == 1 {
                        u64_at(entry, 24)
                    } else if kind == 3 {
                        u64_at(entry, 48)
                    } else {
                        0
                    },
                    driver_protection: if kind == 3 { u64_at(entry, 56) } else { 0 },
                });
            }
            (
                GpuCall::Update(GpuUpdate {
                    device,
                    context,
                    fence,
                    value: u64_at(&input, 40),
                    flags: u32_at(&input, 48),
                    operations,
                    ranges: ranges(file),
                }),
                Plan::Update(address),
            )
        }
        _ => unreachable!(),
    };
    submit(file, control, call, plan)
}
pub(super) fn submit(file: &File, control: &mut Control, call: GpuCall, plan: Plan) -> Result<u64> {
    submit_request(file, control, Request::Gpu(call), plan)
}
pub(super) fn submit_sync_wait(file: &File, control: &mut Control, call: SyncCall) -> Result<u64> {
    submit_request(file, control, Request::Wait(call), Plan::Status)
}
fn submit_request(file: &File, control: &mut Control, call: Request, plan: Plan) -> Result<u64> {
    if control.factory.is_some() && control.executor.is_none() {
        return Err(Errno(95));
    }
    #[cfg(not(target_os = "none"))]
    let (receiver, sender) = trames_platform::notification().map_err(|_| Errno(12))?;
    let job = Arc::new(Job {
        backend: file.backend.clone(),
        input: trames_shared::state::Slot::new(Some(call)),
        result: Default::default(),
        done: AtomicBool::new(false),
        #[cfg(target_os = "none")]
        ready: Arc::default(),
        #[cfg(not(target_os = "none"))]
        receiver,
        #[cfg(not(target_os = "none"))]
        sender,
    });
    control.completion = Some(job.clone());
    control.gpu_work = Some(Work {
        job: job.clone(),
        plan,
    });
    if let Some(executor) = &control.executor {
        executor.submit(job.clone(), Box::new(CompletionReceipt(job)));
    } else {
        trames_memory::SyncResource::sync(&*job).map_err(|_| Errno(5))?;
    }
    Ok(0) // Replaced with the original native result after completion.
}
