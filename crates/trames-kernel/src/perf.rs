// SPDX-License-Identifier: GPL-3.0-or-later
//! Task-scoped software perf admission; accepted events retain the actual clock.
use crate::files::perf::{Import, Validated, SIZE};
use crate::user_access::{Cursor, Failure, UserMemory};

/// Only owned bytes survive a fault. No file, counter or quota is reserved
/// until the full prefix and every byte of the extension have been checked.
pub struct Input {
    address: u64,
    flags: u64,
    import: Import,
    cursor: Cursor,
    hint: bool,
}
impl Input {
    pub fn new(args: [u64; 6]) -> Self {
        Self {
            address: args[0],
            flags: args[4],
            import: Import::default(),
            cursor: Cursor::default(),
            hint: false,
        }
    }
    pub fn progress<M: UserMemory>(
        &mut self,
        memory: &mut M,
    ) -> Result<Validated, Failure<M::Fault>> {
        if self.flags & !15 != 0 {
            return Err(Failure::Error(22));
        }
        if !self.hint {
            let attr = self.import.read(
                self.address,
                |at, bytes| self.cursor.load(memory, at, bytes),
                |e| Failure::Error(e.0),
            )?;
            if let Some(attr) = attr {
                return Ok(attr);
            }
            self.hint = true;
        }
        // One best-effort scalar store. A page wait retains only the hint
        // stage. A permanent output failure cannot replace E2BIG.
        let at = self.address.checked_add(4).ok_or(Failure::Error(14))?;
        if let Err(Failure::Page(page)) = memory.store(at, &(SIZE as u32).to_le_bytes()) {
            return Err(Failure::Page(page));
        }
        Err(Failure::Error(7))
    }
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Target {
    Caller,
    Task(u32),
    Cpu,
    Cgroup(u32),
}
#[derive(Debug, PartialEq, Eq)]
pub struct Scope {
    pub target: Target,
    pub cpu: Option<u32>,
    pub group: Option<u32>,
    pub leader: bool,
    pub output: bool,
    pub cloexec: bool,
}
impl Scope {
    /// Run after attribute policy checks and before descriptor reservation.
    pub fn parse(a: [u64; 6], cpus: usize) -> Result<Self, u32> {
        let pid = a[1] as i32;
        let cpu = a[2] as i32;
        let flags = a[4];
        let cgroup = flags & 4 != 0;
        if flags & !15 != 0
            || cpu < -1
            || cpu >= cpus as i32
            || pid == -1 && cpu == -1
            || cgroup && (pid == -1 || cpu == -1)
        {
            return Err(22);
        }
        let target = if cgroup {
            Target::Cgroup(pid as u32)
        } else {
            match pid {
                0 => Target::Caller,
                -1 => Target::Cpu,
                _ => Target::Task(pid as u32),
            }
        };
        Ok(Self {
            target,
            cpu: (cpu >= 0).then_some(cpu as u32),
            group: (a[3] as i32 != -1).then_some(a[3] as u32),
            leader: flags & 1 == 0,
            output: flags & 2 != 0,
            cloexec: flags & 8 != 0,
        })
    }
}

#[cfg(feature = "hosted")]
use crate::signal::{IoRoutes, IoTask};
#[cfg(feature = "hosted")]
use trames_memory::CpuMemory;
#[cfg(feature = "hosted")]
use trames_vfs::{perf::Attr, DescriptorFactory, Errno, FdFlags};
#[cfg(feature = "hosted")]
mod open;
#[cfg(feature = "hosted")]
pub use open::OpenCall;

#[cfg(feature = "hosted")]
impl IoRoutes {
    pub fn perf_event_open(
        &self,
        caller: &IoTask,
        files: &FdFlags,
        factory: &DescriptorFactory,
        a: [u64; 6],
        cpus: usize,
        memory: &mut impl CpuMemory,
    ) -> Result<u64, Errno> {
        let attr = Input::new(a)
            .progress(&mut crate::user_access::View(memory))
            .map_err(|failure| match failure {
                Failure::Error(errno) => Errno(errno),
                Failure::Page(_) => Errno(14),
            })?
            .into();
        self.perf_open_attr(caller, files, factory, a, cpus, attr)
    }
    fn perf_open_attr(
        &self,
        caller: &IoTask,
        files: &FdFlags,
        factory: &DescriptorFactory,
        a: [u64; 6],
        cpus: usize,
        attr: Attr,
    ) -> Result<u64, Errno> {
        factory.check_perf_attr(&attr)?;
        self.directory.perf.observe_events();
        let request = Scope::parse(a, cpus).map_err(Errno)?;
        if matches!(request.target, Target::Cpu | Target::Cgroup(_)) {
            factory.check_perf_cpu()?;
        }
        let slot = factory.reserve_perf()?;
        let named = request
            .group
            .map(|fd| files.perf_event(fd)?.ok_or(Errno(9)))
            .transpose()?;
        let scope = match request.target {
            Target::Cgroup(fd) => Some(factory.perf_cgroup(files, fd)?),
            _ => None,
        };
        let retained = if let Target::Task(pid) = request.target {
            let global = self.namespace.global(pid).ok_or(Errno(3))?;
            Some(
                self.directory
                    .proc_task(global)
                    .filter(|task| task.live())
                    .ok_or(Errno(3))?,
            )
        } else {
            None
        };
        let target = retained.as_deref().unwrap_or(caller);
        // Self-monitoring must not recursively take the same credential
        // read lock when a publisher is queued.
        let credentials = caller.credentials().read().clone();
        target
            .credentials()
            .check_perf(&credentials, target.tgid() == caller.tgid())?;
        let leader = named.as_ref().filter(|_| request.leader);
        let output = named.as_ref().filter(|_| request.output);
        let clock = match (request.target, request.cpu) {
            (Target::Cpu | Target::Cgroup(_), Some(cpu)) => self.directory.perf.cpu(cpu, scope),
            (_, Some(cpu)) => target.proc_view.perf_clock().for_cpu(cpu),
            (_, None) => target.proc_view.perf_clock(),
        };
        slot.owned_by(&caller.proc_view)
            .publish(attr, clock, leader, output, request.cloexec, cpus)
            .map(u64::from)
    }
}

#[cfg(test)]
mod tests;
