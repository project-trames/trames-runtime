// SPDX-License-Identifier: GPL-3.0-or-later
//! Hosted authority for the freestanding fixed-resource registration protocol.
use super::*;
use trames_kernel::files::uring::buffers::Allocation;
use trames_kernel::files::uring::resources::{Failure, Import, Source, Tables};
use trames_memory::{CpuMemory, MemoryError};
use trames_vfs::{DescriptorRing, UringFile, UringPin};

pub(crate) type Pins = Vec<(u64, u64, Arc<UringPin>)>;
struct Original<'a, M, F> {
    memory: &'a mut M,
    ring: &'a Uring,
    capture: F,
    limit: u64,
    pins: Option<&'a mut Pins>,
    cursor: usize,
}
impl<M: CpuMemory, F: FnMut(u32) -> Option<Result<UringFile>>> Source for Original<'_, M, F> {
    type File = UringFile;
    type Buffer = Arc<UringPin>;
    fn read<const N: usize>(&mut self, address: u64) -> Import<[u8; N]> {
        self.memory.read_array(address).map_err(|e| match e {
            MemoryError::Pending(_) => Failure::Retry,
            _ => Errno(14).into(),
        })
    }
    fn file(&mut self, fd: u32) -> Import<UringFile> {
        (self.capture)(fd)
            .ok_or(Failure::Retry)?
            .map_err(Into::into)
    }
    fn pin(&mut self, base: u64, len: u64) -> Import<Arc<UringPin>> {
        let i = self.cursor;
        self.cursor += 1;
        if let Some((addr, size, pin)) = self.pins.as_ref().and_then(|p| p.get(i)) {
            debug_assert_eq!((*addr, *size), (base, len));
            return Ok(pin.clone());
        }
        self.memory
            .check_user_range(base, len as usize)
            .map_err(|_| Errno(14))?;
        let mut retry = false;
        let pin = self.ring.pin(base, len, self.limit, || {
            match self.memory.pin_buffer_rw(base, len as usize) {
                Some(Ok(pin)) => Ok(pin),
                Some(Err(MemoryError::Pending(_))) | None => {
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
        let pin = pin?;
        if let Some(pins) = &mut self.pins {
            pins.push((base, len, pin.clone()));
        }
        Ok(pin)
    }
}

pub(crate) fn register(
    ring: &Arc<Uring>,
    mut a: [u64; 6],
    nofile: u32,
    locked: u64,
    pins: Option<&mut Pins>,
    memory: &mut impl CpuMemory,
    mut accept: impl FnMut(u32) -> Option<Result<UringFile>>,
) -> Option<Result<u64>> {
    a[1] = u64::from(trames_kernel::files::uring::registered::operation(a[1]));
    a[3] = u64::from(a[3] as u32);
    let mut retired_group = None;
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
    let mut retirement = None;
    let mut retired_event = None;
    let mut state = ring.state.lock().unwrap();
    let before = state.queue.overflow.len();
    let value: Import<u64> =
        (|| match a[1] as u32 {
            0..=3 | 6 | 13..=16 => {
                let mut source = Original {
                    ring,
                    memory,
                    capture: &mut capture,
                    limit: locked,
                    pins,
                    cursor: 0,
                };
                let UringState {
                    files,
                    buffers,
                    queue,
                    ..
                } = &mut *state;
                let (result, retired) = Tables {
                    files,
                    buffers,
                    queue,
                }
                .register(a, nofile, &mut source);
                retirement = Some(retired);
                result
            }
            25 => {
                if a[2] == 0 || a[3] != 0 {
                    return Err(Errno(22).into());
                }
                let bytes = memory.read_array(a[2]).map_err(|e| match e {
                    MemoryError::Pending(_) => Failure::Retry,
                    _ => Failure::Error(Errno(14)),
                })?;
                uring::direct::set_range(&mut state.files, bytes).map_err(Into::into)
            }
            22 | 23 | 26 => {
                if a[3] != 1 {
                    return Err(Errno(22).into());
                }
                let mut source = Original {
                    ring,
                    memory,
                    capture: &mut capture,
                    limit: locked,
                    pins,
                    cursor: 0,
                };
                let mut bytes = source.read::<40>(a[2])?;
                match a[1] {
                    22 => {
                        let owner = source.memory.instruction_identity().0;
                        state
                            .provided
                            .register::<Failure>(&bytes, owner, |allocation| match allocation {
                                Allocation::Map { size } => {
                                    ring.allocate_descriptors(size, locked).map_err(Into::into)
                                }
                                Allocation::Pin { address, size } => {
                                    source.pin(address, size).map(DescriptorRing::pinned)
                                }
                            })?;
                    }
                    23 => retired_group = state.provided.unregister(&bytes)?,
                    _ => {
                        state.provided.status(&mut bytes)?;
                        source
                            .memory
                            .write_array(a[2], bytes)
                            .map_err(|e| match e {
                                MemoryError::Pending(_) => Failure::Retry,
                                _ => Errno(14).into(),
                            })?;
                    }
                }
                Ok(0)
            }
            4 => {
                if a[3] != 1 {
                    return Err(Errno(22).into());
                }
                if state.eventfd.is_some() {
                    return Err(Errno(16).into());
                }
                let fd = u32::from_le_bytes(memory.read_array(a[2]).map_err(|_| Errno(14))?);
                let file = capture(fd).ok_or(Failure::Retry)??;
                if !file.is_eventfd() {
                    retired_event = Some(file);
                    return Err(Errno(22).into());
                }
                state.eventfd = Some(file);
                Ok(0)
            }
            5 => {
                if a[2] != 0 || a[3] != 0 {
                    return Err(Errno(22).into());
                }
                retired_event = Some(state.eventfd.take().ok_or(Errno(6))?);
                Ok(0)
            }
            8 => probe(a, memory).map_err(Into::into),
            _ => Err(Errno(22).into()),
        })();
    let tags = state.queue.overflow.len() != before;
    let event = if tags {
        let n = ring.flush(&mut state).unwrap_or(0);
        ring.completion_event(&state, n)
    } else {
        None
    };
    drop(state);
    drop((
        retired_group,
        retirement,
        retired_event,
        retired_graph,
        accepted_originals,
    ));
    if tags {
        ring.notify_completion(event);
    }
    match value {
        Err(Failure::Retry) => None,
        Err(Failure::Error(e)) => Some(Err(e)),
        Ok(n) => Some(Ok(n)),
    }
}
