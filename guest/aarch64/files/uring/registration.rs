// SPDX-License-Identifier: GPL-3.0-or-later
//! The boot file owner supplies original descriptions and physical leases.
//! All registration opcodes, copies, validation and retirement use the same
//! protocol as Hosted. No file table borrow survives a retry.
use super::*;
use trames_kernel::files::uring::{
    buffers::{self, Allocation, Pools},
    registration::{Authority, Event, Registry},
    resources::{Failure, Import, Source, Table, Tables},
};
use trames_kernel::files::Errno;

#[derive(Default)]
pub(super) struct State {
    pub queue: Queue,
    pub files: Option<Table<Rc<Description>>>,
    pub buffers: Option<Table<Rc<memory::PinnedPages>>>,
    pub provided: Pools<memory::DescriptorPages>,
    eventfd: Option<Event<Rc<Description>>>,
}
struct Original<'a> {
    files: &'a Files,
    ring: &'a Ring,
    limit: u64,
}
impl Source for Original<'_> {
    type File = Rc<Description>;
    type Buffer = Rc<memory::PinnedPages>;
    fn read<const N: usize>(&mut self, at: u64) -> Import<[u8; N]> {
        let mut bytes = [0; N];
        self.read_bytes(at, &mut bytes)?;
        Ok(bytes)
    }
    fn file(&mut self, fd: u32) -> Import<Self::File> {
        let open = &self.files.slot(fd).map_err(Errno)?.open;
        if matches!(open.object, Object::Ring(_)) || open.flags.path_only() {
            return Err(Errno(9).into());
        }
        Ok(open.clone())
    }
    fn pin(&mut self, base: u64, len: u64) -> Import<Self::Buffer> {
        if memory::cold_buffer(base, len as usize, true).is_some() {
            return Err(Failure::Retry);
        }
        let charge = self
            .ring
            .account
            .as_ref()
            .map(|a| a.charge(base, len, self.limit))
            .transpose()?;
        Ok(Rc::new(
            memory::PinnedPages::new(base, len, charge).map_err(Errno)?,
        ))
    }
}
impl Authority for Original<'_> {
    type Descriptors = memory::DescriptorPages;
    fn read_bytes(&mut self, at: u64, b: &mut [u8]) -> Import<()> {
        if memory::cold_buffer(at, b.len(), false).is_some() {
            return Err(Failure::Retry);
        }
        memory::read(at, b).map_err(|e| Errno(e).into())
    }
    fn write_bytes(&mut self, at: u64, b: &[u8]) -> Import<()> {
        if memory::cold_buffer(at, b.len(), true).is_some() {
            return Err(Failure::Retry);
        }
        memory::store(at, b).map_err(|e| Errno(e).into())
    }
    fn is_event_file(&self, file: &Self::File) -> bool {
        matches!(file.object, Object::Event(_))
    }
    fn descriptors(&mut self, a: Allocation) -> Import<Self::Descriptors> {
        Ok(memory::DescriptorPages(match a {
            Allocation::Pin { address, size } => self.pin(address, size)?,
            Allocation::Map { size } => {
                let charge = self
                    .ring
                    .account
                    .as_ref()
                    .map(|a| a.charge(0, size, self.limit))
                    .transpose()?;
                Rc::new(memory::PinnedPages::descriptors(size, charge).map_err(Errno)?)
            }
        }))
    }
}
impl Ring {
    pub(in crate::files) fn mapping(
        &self,
        open: Rc<Description>,
        offset: u64,
        len: u64,
        shared: bool,
    ) -> Result<memory::Source, u32> {
        if let Some(id) = buffers::mapping_id(offset).map_err(|e| e.0)? {
            return self
                .state
                .borrow()
                .provided
                .descriptors(id)
                .ok_or(12u32)?
                .0
                .source(open, len);
        }
        self.pages.source(open, offset, len, shared)
    }

    #[cfg_attr(not(ring_probe), allow(dead_code))]
    pub(super) fn register(&self, files: &Files, args: [u64; 6], limit: u64) -> Import<u64> {
        let mut original = Original {
            files,
            ring: self,
            limit,
        };
        let mut state = self.state.borrow_mut();
        let State {
            queue,
            files,
            buffers,
            provided,
            eventfd,
        } = &mut *state;
        let before = queue.overflow.len();
        let (value, retired) = Registry {
            tables: Tables {
                queue,
                files,
                buffers,
            },
            provided,
            eventfd,
        }
        .register(
            args,
            process::nofile(),
            memory::owner_id() as u64,
            &mut original,
        );
        let changed = before != queue.overflow.len();
        drop(state);
        drop(retired);
        if changed {
            self.publish()?;
        }
        value
    }
    pub(super) fn publish(&self) -> Result<u64, Errno> {
        let mut state = self.state.borrow_mut();
        let State { queue, eventfd, .. } = &mut *state;
        let count = queue.publish_completions(self.pages.layout, &self.pages, eventfd.as_mut())?;
        let event = eventfd
            .as_ref()
            .and_then(|e| e.notification(&self.pages))
            .cloned();
        drop(state);
        if let Some(open) = event {
            if let Object::Event(counter) = &open.object {
                counter.completion();
            }
        }
        self.notify.wake();
        Ok(count)
    }
}
