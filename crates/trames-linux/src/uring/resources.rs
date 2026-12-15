// SPDX-License-Identifier: GPL-3.0-or-later
//! Hosted authority for the freestanding fixed-resource registration protocol.
use super::*;
use trames_kernel::files::uring::buffers::Allocation;
use trames_kernel::files::uring::registration::{Authority, Registry};
use trames_kernel::files::uring::resources::{Failure, Import, Source, Tables};
use trames_memory::{CpuMemory, MemoryError, PageFault};
use trames_vfs::{DescriptorRing, UringFile, UringPin};

#[derive(Default)]
pub(crate) struct Pending {
    journal: trames_kernel::files::uring::replay::Journal<UringFile, Arc<UringPin>>,
    pub fault: Option<PageFault>,
}
impl Pending {
    pub fn copy_out(&mut self, memory: &mut impl CpuMemory) -> Import<()> {
        self.journal.copy_out(|at, bytes| {
            memory
                .write(at, bytes)
                .map_err(|e| copy_error(&mut self.fault, e))
        })
    }
}
struct Original<'a, M, F> {
    memory: &'a mut M,
    ring: &'a Uring,
    capture: F,
    limit: u64,
    fault: &'a mut Option<PageFault>,
}
impl<M: CpuMemory, F: FnMut(u32) -> Option<Result<UringFile>>> Source for Original<'_, M, F> {
    type File = UringFile;
    type Buffer = Arc<UringPin>;
    fn read<const N: usize>(&mut self, address: u64) -> Import<[u8; N]> {
        let mut bytes = [0; N];
        self.read_bytes(address, &mut bytes)?;
        Ok(bytes)
    }
    fn file(&mut self, fd: u32) -> Import<UringFile> {
        (self.capture)(fd)
            .ok_or(Failure::Retry)?
            .map_err(Into::into)
    }
    fn pin(&mut self, base: u64, len: u64) -> Import<Arc<UringPin>> {
        self.memory
            .check_user_range(base, len as usize)
            .map_err(|_| Errno(14))?;
        let mut retry = false;
        let pin = self.ring.pin(base, len, self.limit, || {
            match self.memory.pin_buffer_rw(base, len as usize) {
                Some(Ok(pin)) => Ok(pin),
                Some(Err(MemoryError::Pending(fault))) => {
                    *self.fault = Some(fault);
                    retry = true;
                    Err(Errno(14))
                }
                None => {
                    retry = true;
                    Err(Errno(14))
                }
                Some(Err(MemoryError::Limit)) => Err(Errno(12)),
                Some(Err(MemoryError::BackingIo(95))) => Err(Errno(95)),
                Some(Err(_)) => Err(Errno(14)),
            }
        });
        if retry {
            return Err(Failure::Retry);
        }
        Ok(pin?)
    }
}

pub(crate) fn copy_error(wait: &mut Option<PageFault>, e: MemoryError) -> Failure {
    match e {
        MemoryError::Pending(fault) => {
            *wait = Some(fault);
            Failure::Retry
        }
        _ => Failure::Error(Errno(14)),
    }
}
impl<M: CpuMemory, F: FnMut(u32) -> Option<Result<UringFile>>> Authority for Original<'_, M, F> {
    type Descriptors = DescriptorRing;
    fn read_bytes(&mut self, address: u64, bytes: &mut [u8]) -> Import<()> {
        self.memory
            .read(address, bytes)
            .map_err(|e| copy_error(self.fault, e))
    }
    fn write_bytes(&mut self, address: u64, bytes: &[u8]) -> Import<()> {
        self.memory
            .write(address, bytes)
            .map_err(|e| copy_error(self.fault, e))
    }
    fn is_event_file(&self, file: &UringFile) -> bool {
        file.is_eventfd()
    }
    fn descriptors(&mut self, allocation: Allocation) -> Import<DescriptorRing> {
        match allocation {
            Allocation::Map { size } => self
                .ring
                .allocate_descriptors(size, self.limit)
                .map_err(Into::into),
            Allocation::Pin { address, size } => {
                self.pin(address, size).map(DescriptorRing::pinned)
            }
        }
    }
}

pub(crate) fn register(
    ring: &Arc<Uring>,
    a: [u64; 6],
    nofile: u32,
    locked: u64,
    pending: Option<&mut Pending>,
    memory: &mut impl CpuMemory,
    mut accept: impl FnMut(u32) -> Option<Result<UringFile>>,
) -> Option<Result<u64>> {
    let owner = memory.instruction_identity().0;
    let mut accepted_originals = Vec::new();
    let mut retired_graph = Vec::new();
    let mut capture = |fd| {
        let file = match accept(fd)? {
            Ok(file) => file,
            Err(e) => return Some(Err(e)),
        };
        let (bound, retired) = ring.bind_file_deferred(&file);
        if !retired.is_empty() {
            retired_graph.push(retired);
        }
        accepted_originals.push(file);
        Some(bound)
    };
    let mut direct_fault = None;
    let (journal, fault) = match pending {
        Some(p) => (Some(&mut p.journal), &mut p.fault),
        None => (None, &mut direct_fault),
    };
    let mut source = Original {
        ring,
        memory,
        capture: &mut capture,
        limit: locked,
        fault,
    };
    let mut state = ring.state.lock().unwrap();
    let before = state.queue.overflow.len();
    let UringState {
        files,
        buffers,
        queue,
        provided,
        eventfd,
        ..
    } = &mut *state;
    let mut registry = Registry {
        tables: Tables {
            files,
            buffers,
            queue,
        },
        provided,
        eventfd,
    };
    let (value, retirement) = match journal {
        Some(log) => log.register(registry, a, nofile, owner, &mut source),
        None => registry.register(a, nofile, owner, &mut source),
    };
    let tags = state.queue.overflow.len() != before;
    let event = if tags {
        let n = ring.flush(&mut state).unwrap_or(0);
        ring.completion_event(&state, n)
    } else {
        None
    };
    drop(state);
    drop((retirement, retired_graph, accepted_originals));
    if tags {
        ring.notify_completion(event);
    }
    match value {
        Err(Failure::Retry) => None,
        Err(Failure::Error(e)) => Some(Err(e)),
        Ok(n) => Some(Ok(n)),
    }
}
