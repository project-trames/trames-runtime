// SPDX-License-Identifier: GPL-3.0-or-later
//! The boot file owner supplies original descriptions and physical leases.
//! All registration opcodes, copies, validation and retirement use the same
//! protocol as Hosted. No file table borrow survives a retry.
use super::*;
use trames_kernel::files::uring::{
    buffers::{self, Allocation, Pools},
    control,
    registered::{indexed, CloneBuffers, RingFiles, TaskFiles},
    registration::{Authority, Event, Registry},
    replay::Journal,
    resources::Account,
    resources::{Failure, Import, Source, Table, Tables},
};
use trames_kernel::files::Errno;

#[derive(Default)]
pub(super) struct State {
    pub queue: Queue,
    pub files: Option<Table<Rc<Description>>>,
    pub buffers: Option<Table<Rc<memory::PinnedPages>>>,
    pub provided: Pools<memory::DescriptorPages>,
    pub(super) requests: super::execution::Requests,
    pub(super) eventfd: Option<Event<Rc<Description>>>,
}
type Slots = Rc<RefCell<RingFiles<Rc<Description>>>>;
pub(in crate::files) type Tasks = TaskFiles<usize, Slots>;

pub(in crate::files) struct Registration {
    target: Rc<Description>,
    args: [u64; 6],
    slots: Option<Slots>,
    control: Option<control::Control<Rc<Description>>>,
    journal: Journal<Rc<Description>, Rc<memory::PinnedPages>>,
    pin: Option<memory::PinBuilder>,
    result: Option<u64>,
    limit: u64,
}

impl Files {
    pub(in crate::files) fn forget_rings(&mut self, task: usize) {
        // A parked control owns its original table and a partial pin can
        // already hold physical pages even before the table is published.
        if matches!(self.waiting[task], Some(wait::Call::Registration(_))) {
            self.waiting[task] = None;
        }
        self.cancel_ring_work(task);
        self.ring_tasks.forget(task);
    }

    fn ring_binding(&self, fd: u32) -> Result<Rc<Description>, Errno> {
        let open = &self.slot(fd).map_err(Errno)?.open;
        if !matches!(open.object, Object::Ring(_)) {
            return Err(Errno(95));
        }
        Ok(open.clone())
    }

    pub(super) fn ring_target(
        &mut self,
        args: [u64; 6],
        register: bool,
    ) -> Result<Rc<Description>, Errno> {
        let index = args[0] as u32;
        if indexed(args, register)? {
            let slots = self
                .ring_tasks
                .slots(crate::schedule::slot(), false)
                .ok_or(Errno(22))?;
            let original = slots.borrow().lookup(index)?.clone();
            Ok(original)
        } else {
            self.ring_binding(index)
        }
    }

    #[cfg_attr(not(ring_probe), allow(dead_code))]
    pub(in crate::files) fn begin_registration(
        &mut self,
        args: [u64; 6],
    ) -> Result<wait::Call, u32> {
        let target = self.ring_target(args, true).map_err(|e| e.0)?;
        let control = control::Control::new(args);
        let slots = control.as_ref().and_then(|c| {
            self.ring_tasks
                .slots(crate::schedule::slot(), c.creates_table())
        });
        Ok(wait::Call::Registration(Box::new(Registration {
            target,
            args,
            control,
            slots,
            journal: Default::default(),
            pin: None,
            result: None,
            limit: process::locked(),
        })))
    }
}

struct Original<'a> {
    slots: Option<&'a Slots>,
    fault: Option<memory::FileFrame>,
    pin: &'a mut Option<memory::PinBuilder>,
    files: &'a Files,
    ring: &'a Ring,
    limit: u64,
}
impl Original<'_> {
    fn require(&mut self, at: u64, len: usize, write: bool) -> Import<()> {
        if let Some(page) = vectors::pending_range(&self.files.root, at, len, write) {
            self.fault = Some(page);
            return Err(Failure::Retry);
        }
        Ok(())
    }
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
        if self.pin.is_none() {
            let charge = self
                .ring
                .account
                .as_ref()
                .map(|a| a.charge(base, len, self.limit))
                .transpose()?;
            *self.pin = Some(memory::PinBuilder::new(base, len, charge).map_err(Errno)?);
        }
        while let Some(va) = self.pin.as_ref().unwrap().next_page() {
            self.require(va, 4096, true)?;
            self.pin.as_mut().unwrap().acquire().map_err(Errno)?;
        }
        Ok(self.pin.take().unwrap().finish())
    }
}
impl Authority for Original<'_> {
    type Descriptors = memory::DescriptorPages;
    fn read_bytes(&mut self, at: u64, b: &mut [u8]) -> Import<()> {
        self.require(at, b.len(), false)?;
        memory::read(at, b).map_err(|e| Errno(e).into())
    }
    fn write_bytes(&mut self, at: u64, b: &[u8]) -> Import<()> {
        self.require(at, b.len(), true)?;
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

    fn import(
        &self,
        journal: &mut Journal<Rc<Description>, Rc<memory::PinnedPages>>,
        args: [u64; 6],
        original: &mut Original<'_>,
    ) -> Import<u64> {
        let mut state = self.state.borrow_mut();
        let State {
            queue,
            files,
            buffers,
            provided,
            eventfd,
            ..
        } = &mut *state;
        let before = queue.overflow.len();
        let registry = Registry {
            tables: Tables {
                queue,
                files,
                buffers,
            },
            provided,
            eventfd,
        };
        let (result, retired) = journal.register(
            registry,
            args,
            process::nofile(),
            memory::space_identity(),
            original,
        );
        let changed = before != queue.overflow.len();
        drop(state);
        drop(retired);
        if changed {
            self.publish()?;
        }
        result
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
        if count != 0 {
            self.notify.wake();
        }
        Ok(count)
    }
}

impl control::Access for Original<'_> {
    type File = Rc<Description>;
    fn read(&mut self, at: u64, b: &mut [u8]) -> Import<()> {
        self.read_bytes(at, b)
    }
    fn write(&mut self, at: u64, b: &[u8]) -> Import<()> {
        self.write_bytes(at, b)
    }
    fn binding(&self, fd: u32) -> Result<Self::File, Errno> {
        self.files.ring_binding(fd)
    }
    fn slots<R>(&self, f: impl FnOnce(&mut RingFiles<Self::File>) -> R) -> Option<R> {
        Some(f(&mut self.slots?.borrow_mut()))
    }
    fn occupied(&self) -> bool {
        self.ring.state.borrow().buffers.is_some()
    }
    fn clone_buffers(&self, file: &Self::File, spec: &CloneBuffers) -> Result<u64, Errno> {
        let Object::Ring(source) = &file.object else {
            return Err(Errno(95));
        };
        let dest = self.ring;
        let compatible =
            Account::compatible((dest.space, &dest.account), (source.space, &source.account));
        let src = (!core::ptr::eq(dest, source.as_ref())).then(|| source.state.borrow());
        let mut state = dest.state.borrow_mut();
        let State { buffers, queue, .. } = &mut *state;
        let (retired, notify) =
            spec.apply(src.as_ref().map(|s| &s.buffers), buffers, queue, compatible)?;
        drop((state, src));
        drop(retired);
        if notify {
            dest.publish()?;
        }
        Ok(0)
    }
}
impl Registration {
    pub(in crate::files) fn failure(&self, error: u32) -> ResultCode {
        self.control
            .as_ref()
            .map_or(Err(error), |c| c.failure(Errno(error)).map_err(|e| e.0))
    }
    pub(in crate::files) fn run(&mut self, files: &Files) -> wait::Progress {
        use wait::Progress;
        let Object::Ring(ring) = &self.target.object else {
            unreachable!()
        };
        let mut original = Original {
            files,
            ring,
            limit: self.limit,
            slots: self.slots.as_ref(),
            fault: None,
            pin: &mut self.pin,
        };
        let result = (|| -> Import<u64> {
            if let Some(control) = &mut self.control {
                return control.progress(&mut original);
            }
            if self.result.is_none() {
                self.result = Some(ring.import(&mut self.journal, self.args, &mut original)?);
            }
            self.journal.copy_out(|at, b| original.write_bytes(at, b))?;
            Ok(self.result.unwrap())
        })();
        match result {
            Ok(n) => Progress::Ready(Ok(n)),
            Err(Failure::Error(e)) => Progress::Ready(Err(e.0)),
            Err(Failure::Retry) => {
                Progress::Page(original.fault.expect("registration storage wait"))
            }
        }
    }
}
