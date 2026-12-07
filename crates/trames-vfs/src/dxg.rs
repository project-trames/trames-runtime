// SPDX-License-Identifier: GPL-3.0-or-later
//! Initial /dev/dxg discovery ABI. Host handles stay in the originating process.
//! Inputs precede provider effects; accepted controls retain outputs and roll
//! back unpublished handles if their original copyout is cancelled or faults.
use super::*;
use std::sync::{
    Mutex, Weak,
    atomic::{AtomicU32, Ordering},
};
use trames_memory::{CopiedOutput, CpuMemory};
pub use trames_platform::dxg::{Adapter, AdapterInfo, Backend};

const OPEN: u32 = 0xc00c4701;
const QUERY: u32 = 0xc0184709;
const ENUM2: u32 = 0xc0104714;
const CLOSE: u32 = 0xc0044715;
const ENUM3: u32 = 0xc018473e;

pub(super) struct Devices {
    backend: Arc<dyn Backend>,
    processes: Mutex<BTreeMap<u32, Weak<File>>>,
}
impl Devices {
    fn new(backend: Arc<dyn Backend>) -> Arc<Self> {
        Arc::new(Self {
            backend,
            processes: Mutex::default(),
        })
    }
    pub(super) fn open(&self, tgid: u32) -> Arc<File> {
        let mut processes = self.processes.lock().unwrap();
        if let Some(file) = processes.get(&tgid).and_then(Weak::upgrade) {
            return file;
        }
        processes.retain(|_, process| process.strong_count() != 0);
        let file = Arc::new(File {
            tgid,
            backend: self.backend.clone(),
            next: AtomicU32::new(1),
            adapters: Mutex::default(),
        });
        processes.insert(tgid, Arc::downgrade(&file));
        file
    }
}
pub struct File {
    tgid: u32,
    backend: Arc<dyn Backend>,
    next: AtomicU32,
    adapters: Mutex<BTreeMap<u32, Arc<AdapterInfo>>>,
}
/// Retained by the original ioctl across real user-copy waits, not recomputed.
pub struct Control {
    file: Arc<File>,
    unpublished: Vec<u32>,
}
impl Control {
    pub fn new(file: Arc<File>) -> Self {
        Self {
            file,
            unpublished: Vec::new(),
        }
    }
    pub fn finish(mut self) {
        self.unpublished.clear();
    }
    fn insert(&mut self, info: AdapterInfo) -> Result<u32> {
        let id = self
            .file
            .next
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .map_err(|_| Errno(24))?;
        self.file
            .adapters
            .lock()
            .unwrap()
            .insert(id, Arc::new(info));
        self.unpublished.push(id);
        Ok(id)
    }
}
impl Drop for Control {
    fn drop(&mut self) {
        // Release native adapters after unlocking the small handle index.
        let removed: Vec<_> = {
            let mut table = self.file.adapters.lock().unwrap();
            self.unpublished
                .drain(..)
                .filter_map(|id| table.remove(&id))
                .collect()
        };
        drop(removed);
    }
}
fn u32_at(data: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(data[at..at + 4].try_into().unwrap())
}
fn u64_at(data: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(data[at..at + 8].try_into().unwrap())
}
impl File {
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
        if std::env::var_os("TRAMES_DXG_TRACE").is_some() {
            eprintln!("[dxg] tgid={tgid} ioctl={request:#010x} result={result:?}");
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
        match request {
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
                let info = self
                    .adapters
                    .lock()
                    .unwrap()
                    .remove(&handle)
                    .ok_or(Errno(22))?;
                drop(info);
                Ok(0)
            }
            QUERY => {
                let args = memory.read_array::<24>(address).map_err(|_| Errno(14))?;
                let handle = u32_at(&args, 0);
                let kind = u32_at(&args, 4);
                let pointer = u64_at(&args, 8);
                let size = u32_at(&args, 16) as usize;
                if std::env::var_os("TRAMES_DXG_TRACE").is_some() {
                    eprintln!("[dxg] query type={kind} bytes={size}");
                }
                if size == 0 || size > 128 * 1024 {
                    return Err(Errno(22));
                }
                let mut data = vec![0; size];
                memory.read(pointer, &mut data).map_err(|_| Errno(14))?;
                let info = self
                    .adapters
                    .lock()
                    .unwrap()
                    .get(&handle)
                    .cloned()
                    .ok_or(Errno(22))?;
                let status = info.adapter.query(kind, &mut data).map_err(Errno)?;
                output.push(pointer, data);
                Ok(u64::from(status))
            }
            _ => Err(Errno(25)),
        }
    }
    pub fn ioctl(
        self: &Arc<Self>,
        tgid: u32,
        request: u32,
        address: u64,
        memory: &mut impl CpuMemory,
    ) -> Result<u64> {
        let mut control = Control::new(self.clone());
        let mut output = CopiedOutput::default();
        let result =
            self.prepare_ioctl(&mut control, tgid, request, address, memory, &mut output)?;
        output.progress(memory).map_err(|_| Errno(14))?;
        control.finish();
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
