// SPDX-License-Identifier: GPL-3.0-or-later
//! Same-ISA session transport. The guest owns its scheduler, page tables,
//! timers and interrupt controller. Host workers only service device exits.
use crate::{deadline::Interrupt, Error, Result};
use kvm_bindings::{kvm_run, kvm_userspace_memory_region, KVM_EXIT_INTR};
use kvm_ioctls::{Kvm, VcpuFd, VmFd};
use parking_lot::{Condvar, Mutex};
use std::{
    io,
    os::fd::AsRawFd,
    ptr::NonNull,
    sync::{
        atomic::{AtomicU8, Ordering},
        Arc,
    },
};
use trames_execution::ExecutionInterrupt;
#[cfg(target_arch = "aarch64")]
#[path = "resident/aarch64.rs"]
mod arch;
#[cfg(target_arch = "x86_64")]
#[path = "resident/amd64.rs"]
mod arch;

const LOW: usize = 3 << 30;
pub const HEADER: usize = 0x100000;
const RUN: u8 = 0;
const PAUSE: u8 = 1;
const STOP: u8 = 2;

pub struct Ram {
    start: NonNull<u8>,
    length: usize,
}
// The private anonymous mapping moves with its owner. Only raw addresses
// escape shared access. A slice can only be obtained before registration.
unsafe impl Send for Ram {}
unsafe impl Sync for Ram {}
impl Ram {
    pub fn allocate(length: usize) -> Result<Self> {
        if length < HEADER + 4096 || length > isize::MAX as usize || !length.is_multiple_of(4096) {
            return Err(Error("invalid guest RAM size".into()));
        }
        let p = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                length,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE,
                -1,
                0,
            )
        };
        if p == libc::MAP_FAILED {
            return Err(Error::context("map guest RAM", io::Error::last_os_error()));
        }
        let Some(start) = NonNull::new(p.cast()) else {
            unsafe { libc::munmap(p, length) };
            return Err(Error("guest RAM at address zero".into()));
        };
        Ok(Self { start, length })
    }
    pub fn as_ptr(&self) -> *mut u8 {
        self.start.as_ptr()
    }
    pub fn bytes(&mut self) -> &mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(self.as_ptr(), self.length) }
    }
    #[cfg(target_arch = "x86_64")]
    fn set_word(&mut self, index: usize, value: u64) {
        let base = HEADER + index * 8;
        self.bytes()[base..base + 8].copy_from_slice(&value.to_le_bytes());
    }
}
impl Drop for Ram {
    fn drop(&mut self) {
        unsafe { libc::munmap(self.as_ptr().cast(), self.length) };
    }
}

struct Workers {
    handles: Vec<Option<Arc<Interrupt>>>,
    parked: usize,
    remaining: usize,
}
pub struct Machine {
    // Drop the VM before its RAM, and all Processor fds before the last VM handle.
    vm: VmFd,
    ram: Ram,
    run_size: usize,
    mode: AtomicU8,
    workers: Mutex<Workers>,
    changed: Condvar,
}
pub struct Processor {
    fd: VcpuFd,
    machine: Arc<Machine>,
    index: usize,
}
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Device {
    Entropy,
    Disk,
    Network,
    Console,
    Release,
}
enum Event {
    Device(Device),
    Exited(u32),
    Offline,
}
impl Machine {
    /// Boot a trusted, pre-packed Trames session. RAM above 3 GiB is mapped
    /// above the MMIO hole. No bytes are faulted in just to create a slot.
    pub fn create(mut ram: Ram, count: usize) -> Result<(Arc<Self>, Vec<Processor>)> {
        let kvm = Kvm::new().map_err(|e| Error::context("open KVM", e))?;
        if !kvm.check_extension(kvm_ioctls::Cap::ImmediateExit) {
            return Err(Error("KVM requires immediate_exit".into()));
        }
        if count == 0 || count > kvm.get_max_vcpus() {
            return Err(Error(format!("unsupported vCPU count {count}")));
        }
        let vm = kvm
            .create_vm()
            .map_err(|e| Error::context("create session VM", e))?;
        for (slot, offset, guest_phys_addr) in [(0, 0, 0), (1, LOW, 1u64 << 32)] {
            if offset >= ram.length {
                break;
            }
            let memory_size = if slot == 0 {
                ram.length.min(LOW)
            } else {
                ram.length - LOW
            } as u64;
            let region = kvm_userspace_memory_region {
                slot,
                flags: 0,
                guest_phys_addr,
                memory_size,
                userspace_addr: ram.as_ptr() as u64 + offset as u64,
            };
            // Disjoint page-aligned slots in a stationary mapping owned by this VM.
            unsafe { vm.set_user_memory_region(region) }
                .map_err(|e| Error::context("map KVM slot", e))?;
        }
        let run_size = kvm
            .get_vcpu_mmap_size()
            .map_err(|e| Error::context("KVM run size", e))?;
        let cpus = arch::setup(&kvm, &vm, count, &mut ram)?;
        let machine = Arc::new(Self {
            vm,
            ram,
            run_size,
            mode: AtomicU8::new(RUN),
            workers: Mutex::new(Workers {
                handles: vec![None; count],
                parked: 0,
                remaining: count,
            }),
            changed: Condvar::new(),
        });
        let processors = cpus
            .into_iter()
            .enumerate()
            .map(|(index, fd)| Processor {
                fd,
                index,
                machine: machine.clone(),
            })
            .collect();
        Ok((machine, processors))
    }
    pub fn ram(&self) -> &Ram {
        &self.ram
    }
    pub fn interrupt(&self) -> Result<()> {
        arch::interrupt(&self.vm)
    }
    /// Acknowledge a pause only after every worker is out of KVM_RUN and
    /// finished servicing its current synchronous device request.
    pub fn pause(&self) -> bool {
        let mut workers = self.workers.lock();
        if self.mode.load(Ordering::Relaxed) == STOP {
            return false;
        }
        self.mode.store(PAUSE, Ordering::Release);
        for handle in workers.handles.iter().flatten() {
            handle.request_exit();
        }
        while workers.parked < workers.remaining && self.mode.load(Ordering::Relaxed) == PAUSE {
            self.changed.wait(&mut workers);
        }
        workers.remaining > 0 && self.mode.load(Ordering::Relaxed) == PAUSE
    }
    pub fn resume(&self) {
        let _guard = self.workers.lock();
        if self.mode.load(Ordering::Relaxed) == PAUSE {
            self.mode.store(RUN, Ordering::Release);
            self.changed.notify_all();
        }
    }
    pub fn stop(&self) {
        let workers = self.workers.lock();
        if self.mode.swap(STOP, Ordering::Release) != STOP {
            for handle in workers.handles.iter().flatten() {
                handle.request_exit();
            }
            self.changed.notify_all();
        }
    }
    fn runnable(&self) -> bool {
        if self.mode.load(Ordering::Acquire) == RUN {
            return true;
        }
        let mut workers = self.workers.lock();
        workers.parked += 1;
        self.changed.notify_all();
        while self.mode.load(Ordering::Relaxed) == PAUSE {
            self.changed.wait(&mut workers);
        }
        workers.parked -= 1;
        self.mode.load(Ordering::Relaxed) == RUN
    }
}
impl Drop for Processor {
    fn drop(&mut self) {
        let mut workers = self.machine.workers.lock();
        workers.handles[self.index] = None;
        workers.remaining -= 1;
        self.machine.changed.notify_all();
    }
}
impl Processor {
    pub fn index(&self) -> usize {
        self.index
    }
    /// One owning host thread per vCPU. Only the boot CPU returns an exit
    /// status. Cancellation and normal secondary CPU shutdown return None.
    pub fn run<E: std::fmt::Display>(
        mut self,
        mut service: impl FnMut(Device) -> std::result::Result<(), E>,
    ) -> Result<Option<u8>> {
        let handle = Interrupt::new()?;
        let run = self.fd.get_kvm_run() as *mut kvm_run;
        let immediate = unsafe { &raw mut (*run).immediate_exit };
        // The fd retains the mapping until after the binding retires. Do
        // not form a kvm_run reference while a handler can update the byte.
        let _binding = unsafe { handle.bind(immediate) }?;
        self.machine.workers.lock().handles[self.index] = Some(handle.clone());
        while self.machine.runnable() {
            unsafe { immediate.write_volatile(0) };
            if handle.take_request() {
                continue;
            }
            let result =
                unsafe { libc::ioctl(self.fd.as_raw_fd(), 0xae80 as libc::c_ulong as _, 0) };
            if result != 0 {
                let error = io::Error::last_os_error();
                if error.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(Error::context("KVM_RUN", error));
            }
            let reason = unsafe { (&raw const (*run).exit_reason).read_volatile() };
            if reason == KVM_EXIT_INTR {
                continue;
            }
            match arch::decode(run, self.machine.run_size, self.index, reason)? {
                Event::Device(d) => service(d).map_err(|e| Error::context("device", e))?,
                Event::Offline if self.index != 0 => return Ok(None),
                Event::Exited(code) if self.index == 0 && code <= 255 => {
                    return Ok(Some(code as u8))
                }
                Event::Exited(code) => {
                    return Err(Error(format!("vCPU {} stopped with {code:#x}", self.index)))
                }
                Event::Offline => return Err(Error("primary vCPU went offline".into())),
            }
        }
        Ok(None)
    }
}
