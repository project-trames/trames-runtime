// SPDX-License-Identifier: GPL-3.0-or-later
//! Per-ring registration. Task-local ring indices and cross-ring clones
//! are resolved by the caller before entering this single-ring path.
use super::{
    buffers::{Allocation, Group, Pools},
    resources::{Failure, Import, Retirement, Source, Tables},
    *,
};
use alloc::vec;

pub trait Authority: Source {
    type Descriptors;
    fn read_bytes(&mut self, address: u64, bytes: &mut [u8]) -> Import<()>;
    fn write_bytes(&mut self, address: u64, bytes: &[u8]) -> Import<()>;
    fn is_event_file(&self, file: &Self::File) -> bool;
    fn descriptors(&mut self, allocation: Allocation) -> Import<Self::Descriptors>;
}

/// Keep worker completion positions only for an async-only listener.
/// CQ indices wrap independently of this registration's lifetime.
pub struct Event<F> {
    file: F,
    workers: Option<VecDeque<u64>>,
    published: u64,
    signal: bool,
}
impl<F> Event<F> {
    /// Record before posting the corresponding CQE. Forced async execution
    /// counts as a worker completion. A task resuming ordinary poll does not.
    pub fn issued(&mut self, queue: &Queue, sqe: &UringSqe) {
        if sqe.flags() & 16 == 0 {
            return;
        }
        if let Some(workers) = &mut self.workers {
            workers.push_back(self.published.wrapping_add(queue.overflow.len() as u64));
        }
    }
    fn publish(&mut self, count: u64) {
        self.signal = count != 0 && self.workers.is_none();
        if let Some(workers) = &mut self.workers {
            while workers
                .front()
                .is_some_and(|n| n.wrapping_sub(self.published) < count)
            {
                workers.pop_front();
                self.signal = true;
            }
        }
        self.published = self.published.wrapping_add(count);
    }
    /// One notification per published batch. Disabled events are consumed
    /// along with that publication, never replayed on re-enabling.
    pub fn notification(&self, memory: &impl RingMemory) -> Option<&F> {
        (self.signal && memory.load_word(84) & 1 == 0).then_some(&self.file)
    }
}
impl Queue {
    pub fn publish_completions<F>(
        &mut self,
        layout: Layout,
        memory: &impl RingMemory,
        event: Option<&mut Event<F>>,
    ) -> Result<u64> {
        let count = self.flush(layout, memory)?;
        if let Some(event) = event {
            event.publish(count);
        }
        Ok(count)
    }
}

pub struct Registry<'a, F, B, D> {
    pub tables: Tables<'a, F, B>,
    pub provided: &'a mut Pools<D>,
    pub eventfd: &'a mut Option<Event<F>>,
}

/// All potentially final references, including a rejected event file,
/// must leave the ring's critical section before their destructors run.
#[must_use]
pub struct Retired<F, B, D> {
    tables: Option<Retirement<F, B>>,
    group: Option<Group<D>>,
    file: Option<F>,
}

impl<F, B, D> Registry<'_, F, B, D> {
    pub fn register(
        &mut self,
        mut args: [u64; 6],
        nofile: u32,
        owner: u64,
        source: &mut impl Authority<File = F, Buffer = B, Descriptors = D>,
    ) -> (Import<u64>, Retired<F, B, D>) {
        let op = registered::operation(args[1]);
        let arg = args[2];
        let n = args[3] as u32;
        let mut retired = Retired {
            tables: None,
            group: None,
            file: None,
        };
        let result = (|| -> Import<u64> {
            match op {
                0..=3 | 6 | 13..=16 => {
                    args[1] = op.into();
                    args[3] = n.into();
                    let (result, old) = self.tables.register(args, nofile, source);
                    retired.tables = Some(old);
                    return result;
                }
                4 | 7 if n == 1 => {
                    if self.eventfd.is_some() {
                        return Err(Errno(16).into());
                    }
                    let fd = u32::from_le_bytes(source.read(arg)?);
                    let file = source.file(fd)?;
                    if !source.is_event_file(&file) {
                        retired.file = Some(file);
                        return Err(Errno(22).into());
                    }
                    *self.eventfd = Some(Event {
                        file,
                        workers: (op == 7).then(VecDeque::new),
                        published: 0,
                        signal: false,
                    });
                }
                5 if n == 0 && arg == 0 => {
                    retired.file = Some(self.eventfd.take().ok_or(Errno(6))?.file);
                }
                8 if arg != 0 && n <= 256 => {
                    let mut bytes = vec![0; probe_size(n)];
                    source.read_bytes(arg, &mut bytes)?;
                    probe(n, &mut bytes)?;
                    source.write_bytes(arg, &bytes)?;
                }
                25 if n == 0 && arg != 0 => {
                    return direct::set_range(self.tables.files, source.read(arg)?)
                        .map_err(Into::into)
                }
                22 | 23 | 26 if n == 1 && arg != 0 => {
                    let mut bytes = source.read::<40>(arg)?;
                    match op {
                        22 => self
                            .provided
                            .register::<Failure>(&bytes, owner, |a| source.descriptors(a))?,
                        23 => retired.group = self.provided.unregister(&bytes)?,
                        _ => {
                            self.provided.status(&mut bytes)?;
                            source.write_bytes(arg, &bytes)?;
                        }
                    }
                }
                _ => return Err(Errno(22).into()),
            }
            Ok(0)
        })();
        (result, retired)
    }
}
