// SPDX-License-Identifier: GPL-3.0-or-later
//! Thread-affine KVM CPU, Runtime monitor/tables and complete baseline contexts.
use crate::{
    storage::{Allocation, NativeCpu, Vm, PAGE},
    Error, Result,
};
use kvm_bindings::*;
use kvm_ioctls::{Cap, Kvm, VcpuFd, VmFd};
use std::{
    marker::PhantomData,
    mem::ManuallyDrop,
    os::fd::AsRawFd,
    ptr::{self, NonNull},
    rc::Rc,
    sync::Arc,
};
use trames_execution::{X86_64FpState, X86_64Registers, X86_64UserState};
use trames_memory::HardwareStorage;
use trames_x86_64::{
    checkpoint::{self, Location},
    monitor,
    paging::{TablePage, Tables},
};

pub(crate) fn require_host() -> Result<()> {
    if unsafe { libc::sysconf(libc::_SC_PAGESIZE) } != 4096 {
        return Err(Error("amd64 KVM requires 4096-byte host pages".into()));
    }
    let kvm = Kvm::new().map_err(|e| Error::context("open amd64 KVM", e))?;
    if kvm.get_api_version() != 12 {
        return Err(Error("unsupported KVM API".into()));
    }
    for cap in [
        Cap::UserMemory,
        Cap::ImmediateExit,
        Cap::Xsave,
        Cap::VcpuEvents,
        Cap::SetTssAddr,
        Cap::SetIdentityMapAddr,
    ] {
        if !kvm.check_extension(cap) {
            return Err(Error(format!("amd64 KVM capability {cap:?} unavailable")));
        }
    }
    let mut fp = X86_64FpState::default();
    // SAFETY: local aligned initialized 512-byte buffer; FXSAVE changes no host state.
    unsafe {
        core::arch::asm!("fxsave64 [{}]", in(reg) fp.0.as_mut_ptr(), options(nostack, preserves_flags));
    }
    let mask = u32::from_le_bytes(fp.0[28..32].try_into().unwrap());
    if mask & X86_64FpState::MXCSR_MASK != X86_64FpState::MXCSR_MASK {
        return Err(Error(
            "host cannot support the baseline SSE2/DAZ profile".into(),
        ));
    }
    Ok(())
}
pub(crate) fn configure_vm(fd: &VmFd, requested: crate::Transport) -> Result<(bool, u64)> {
    if !matches!(requested, crate::Transport::Auto | crate::Transport::Out) {
        return Err(Error(
            "amd64 KVM uses the Runtime OUT transport; select auto or out".into(),
        ));
    }
    // Keep KVM's implicit legacy controls below the canonical arena GPA base,
    // rather than its defaults near 4GiB, which may overlap a later RAM slot.
    fd.set_tss_address(0x1000)
        .map_err(|e| Error::context("set amd64 legacy TSS", e))?;
    fd.set_identity_map_address(0x4000)
        .map_err(|e| Error::context("set amd64 identity map", e))?;
    Ok((false, 1 << 36))
}
struct Page(Arc<Allocation>);
// SAFETY: distinct initialized 4KiB allocations. The CPU is stopped for edits;
// Tables retains removed pages until a proven CR3 flush. No Rust byte ref escapes.
unsafe impl TablePage for Page {
    fn physical_address(&self) -> u64 {
        self.0.gpa()
    }
    fn pointer(&self) -> NonNull<u64> {
        NonNull::new(self.0.pointer().cast()).unwrap()
    }
}
fn segment(selector: u16, code: bool) -> kvm_segment {
    kvm_segment {
        selector,
        limit: u32::MAX,
        type_: if code { 11 } else { 3 },
        present: 1,
        db: u8::from(!code),
        s: 1,
        l: u8::from(code),
        g: 1,
        ..Default::default()
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Event {
    Doorbell(u8),
    Interrupted,
    Lease,
}
pub(crate) struct Machine {
    // Drop returns the stopped FD; its next owner rebuilds private controls.
    pub cpu: ManuallyDrop<VcpuFd>,
    pub(super) id: u64,
    vm: Arc<Vm>,
    control: Arc<Allocation>,
    tables: Tables<Page>,
    pub run: *mut kvm_run,
    run_size: usize,
    pending_io: bool,
    quarantined: bool,
    #[cfg(test)]
    pub captures: usize,
    xsave: Xsave,
    xsave2: bool,
    _local: PhantomData<Rc<()>>,
}
impl Machine {
    pub fn new(vm: Arc<Vm>) -> Result<Self> {
        let control = vm.allocate(0xc000)?;
        // SAFETY: these fresh private controls have not been exposed to hardware.
        unsafe {
            ptr::copy_nonoverlapping(monitor::image().as_ptr(), control.pointer(), 4096);
        }
        let tables = Self::new_tables(&vm, &control)?;
        let tss = monitor::VIRTUAL_BASE + 0x6000;
        let descriptor =
            103 | ((tss & 0x00ff_ffff) << 16) | (0x8b << 40) | ((tss >> 24 & 0xff) << 56);
        for (index, value) in [
            0,
            0x00af_9b00_0000_ffffu64,
            0x00cf_9300_0000_ffff,
            0,
            0,
            0x00cf_f300_0000_ffff,
            0x00af_fb00_0000_ffff,
            descriptor,
            tss >> 32,
        ]
        .into_iter()
        .enumerate()
        {
            unsafe {
                control
                    .pointer()
                    .add(0x5000 + index * 8)
                    .cast::<u64>()
                    .write_unaligned(value);
            }
        }
        unsafe {
            control
                .pointer()
                .add(0x6004)
                .cast::<u64>()
                .write_unaligned(monitor::STACK_TOP);
            control
                .pointer()
                .add(0x6024)
                .cast::<u64>()
                .write_unaligned(monitor::IST_TOP);
            control
                .pointer()
                .add(0x6066)
                .cast::<u16>()
                .write_unaligned(104);
        }
        for vector in 0..256 {
            let target = monitor::VIRTUAL_BASE
                + if vector < 32 {
                    0x500 + vector as u64 * 16
                } else {
                    monitor::INTERNAL_OFFSET
                };
            let mut gate = [0u8; 16];
            gate[..2].copy_from_slice(&(target as u16).to_le_bytes());
            gate[2..4].copy_from_slice(&8u16.to_le_bytes());
            gate[4] = u8::from(matches!(vector, 2 | 8 | 18));
            gate[5] = if matches!(vector, 3 | 4) { 0xee } else { 0x8e };
            gate[6..8].copy_from_slice(&((target >> 16) as u16).to_le_bytes());
            gate[8..12].copy_from_slice(&((target >> 32) as u32).to_le_bytes());
            unsafe {
                ptr::copy_nonoverlapping(
                    gate.as_ptr(),
                    control.pointer().add(0x7000 + vector * 16),
                    16,
                );
            }
        }
        control.publish();
        let xsave_bytes = vm.fd.check_extension_int(Cap::Xsave2);
        let xsave2 = xsave_bytes > 0;
        let bytes = if xsave2 { xsave_bytes as usize } else { 4096 };
        if !(4096..=65536).contains(&bytes) || !bytes.is_multiple_of(4) {
            return Err(Error("unsupported KVM XSAVE length".into()));
        }
        let xsave =
            Xsave::new((bytes - 4096) / 4).map_err(|e| Error::context("allocate host XSAVE", e))?;
        let run_size = vm
            .kvm
            .get_vcpu_mmap_size()
            .map_err(|e| Error::context("KVM run mapping size", e))?;
        let NativeCpu { id, mut cpu, fresh } = vm.acquire_cpu()?;
        let result = (|| {
            if fresh {
                cpu.set_cpuid2(&super::features::baseline(&vm.kvm)?)
                    .map_err(|e| Error::context("install baseline CPUID", e))?;
            }
            let flags = cpu
                .get_vcpu_events()
                .map_err(|e| Error::context("read pooled worker events", e))?
                .flags;
            cpu.set_vcpu_events(&kvm_vcpu_events {
                flags,
                ..Default::default()
            })
            .map_err(|e| Error::context("reset worker events", e))?;
            let mut special = cpu
                .get_sregs()
                .map_err(|e| Error::context("read initial amd64 controls", e))?;
            special.cs = segment(8, true);
            special.ds = segment(16, false);
            special.es = special.ds;
            special.ss = special.ds;
            special.fs = segment(0, false);
            special.fs.dpl = 3;
            special.gs = special.fs;
            special.tr = kvm_segment {
                base: tss,
                limit: 103,
                selector: 0x38,
                type_: 11,
                present: 1,
                ..Default::default()
            };
            special.ldt = kvm_segment {
                unusable: 1,
                ..Default::default()
            };
            special.gdt = kvm_dtable {
                base: monitor::VIRTUAL_BASE + 0x5000,
                limit: 71,
                ..Default::default()
            };
            special.idt = kvm_dtable {
                base: monitor::VIRTUAL_BASE + 0x7000,
                limit: 4095,
                ..Default::default()
            };
            special.cr0 = 0x8001_0033;
            special.cr3 = tables.root_address();
            special.cr4 = 0x620;
            special.efer = 0xd01;
            cpu.set_sregs(&special)
                .map_err(|e| Error::context("install amd64 controls", e))?;
            let msrs = Msrs::from_entries(&[
                kvm_msr_entry {
                    index: 0xc000_0081,
                    data: (0x23 << 48) | (8 << 32),
                    ..Default::default()
                },
                kvm_msr_entry {
                    index: 0xc000_0082,
                    data: monitor::VIRTUAL_BASE + monitor::SYSCALL_OFFSET,
                    ..Default::default()
                },
                kvm_msr_entry {
                    index: 0xc000_0084,
                    data: 0x40700,
                    ..Default::default()
                },
            ])
            .map_err(|e| Error::context("construct syscall MSRs", e))?;
            if cpu
                .set_msrs(&msrs)
                .map_err(|e| Error::context("install syscall MSRs", e))?
                != 3
            {
                return Err(Error("incomplete syscall MSRs".into()));
            }
            cpu.set_regs(&kvm_regs {
                rip: monitor::VIRTUAL_BASE + monitor::RESUME_OFFSET,
                rsp: monitor::STACK_TOP,
                rflags: 2,
                ..Default::default()
            })
            .map_err(|e| Error::context("initialize monitor", e))?;
            let run = cpu.get_kvm_run() as *mut kvm_run;
            Ok(run)
        })();
        let run = match result {
            Ok(run) => run,
            Err(error) => {
                // Failed initialization quarantines this consumed KVM ID.
                // Its FD cannot be safely reused with unknown pending state.
                return Err(error);
            }
        };
        Ok(Self {
            cpu: ManuallyDrop::new(cpu),
            id,
            vm,
            control,
            tables,
            run,
            run_size,
            pending_io: false,
            quarantined: false,
            #[cfg(test)]
            captures: 0,
            xsave,
            xsave2,
            _local: PhantomData,
        })
    }
    fn new_tables(vm: &Arc<Vm>, control: &Arc<Allocation>) -> Result<Tables<Page>> {
        let mut tables = unsafe {
            Tables::new(Page(vm.allocate(PAGE)?), 36)
                .map_err(|e| Error::context("create amd64 root", e))?
        };
        for (offset, write, execute) in [
            (0, false, true),
            (0x5000, false, false),
            (0x6000, false, false),
            (0x7000, false, false),
            (0x8000, true, false),
            (0x9000, true, false),
            (0xb000, true, false),
        ] {
            unsafe {
                tables
                    .map_supervisor(
                        monitor::VIRTUAL_BASE + offset,
                        control.gpa() + offset,
                        write,
                        execute,
                        || vm.allocate(PAGE).map(Page),
                    )
                    .map_err(|e| Error::context("map private amd64 controls", e))?;
            }
        }
        Ok(tables)
    }
    pub(super) fn sync_shared_root(
        &mut self,
        tables: &trames_x86_64::shared_paging::SharedTables<crate::storage::ControlPage>,
        version: &mut u64,
    ) -> Result<bool> {
        // This worker alone edits its private low PML4 half while stopped;
        // shared L3 owners remain in the mm until detachment and flush.
        Ok(unsafe { tables.sync_root(self.tables.root_page(), version) })
    }
    pub(super) fn invalidate_shared(&self) -> Result<()> {
        if self.pending_io {
            return Err(Error("complete OUT before CR3 invalidation".into()));
        }
        let special = self
            .cpu
            .get_sregs()
            .map_err(|e| Error::context("read live TLB controls", e))?;
        let mut parked = special;
        parked.cr3 = 0; // legal but never executed; all live roots are above GPA_BASE
                        // Linux's same-value SET_SREGS does NOT force an MMU reset. Two
                        // different CR3s enqueue KVM_REQ_TLB_FLUSH_GUEST, processed before any
                        // subsequent guest instruction (v6.14 x86.c __set_sregs_common).
        self.cpu
            .set_sregs(&parked)
            .map_err(|e| Error::context("invalidate KVM CR3", e))?;
        self.cpu
            .set_sregs(&special)
            .map_err(|e| Error::context("restore live TLB controls", e))
    }
    pub(super) fn detach_shared(&mut self) -> Result<()> {
        let root = self.tables.root_page();
        for i in 0..256 {
            unsafe {
                root.pointer().as_ptr().add(i).write(0);
            }
        }
        // A failed barrier leaves the private root inconsistent with
        // synced_pml4_version. Do not enter or pool this fd again.
        if let Err(error) = self.invalidate_shared() {
            self.quarantined = true;
            return Err(error);
        }
        Ok(())
    }
    pub(super) fn check_root(&self) -> Result<()> {
        if self.quarantined {
            return Err(Error("KVM root detachment failed".into()));
        }
        Ok(())
    }
    #[cfg(test)]
    pub(super) fn root_address(&self) -> u64 {
        self.tables.root_address()
    }
    fn read<T: Copy>(&self, at: usize) -> T {
        assert!(at + size_of::<T>() <= 0xc000);
        unsafe { self.control.pointer().add(at).cast::<T>().read_unaligned() }
    }
    fn write<T: Copy>(&self, at: usize, value: T) {
        assert!(at + size_of::<T>() <= 0xc000);
        unsafe {
            self.control
                .pointer()
                .add(at)
                .cast::<T>()
                .write_unaligned(value);
        }
    }
    pub fn regs(&self) -> Result<kvm_regs> {
        self.cpu
            .get_regs()
            .map_err(|e| Error::context("read amd64 GP", e))
    }
    pub fn location(&self) -> Result<Option<Location>> {
        let cs = self
            .cpu
            .get_sregs()
            .map_err(|e| Error::context("read stopped mode", e))?
            .cs
            .selector;
        Ok(checkpoint::location(self.regs()?.rip, cs))
    }
    pub fn events(&self) -> Result<kvm_vcpu_events> {
        self.cpu
            .get_vcpu_events()
            .map_err(|e| Error::context("read amd64 pending events", e))
    }
    pub fn unsupported_events(events: &kvm_vcpu_events) -> bool {
        events.interrupt.injected != 0
            || events.interrupt.shadow != 0
            || events.nmi.injected != 0
            || events.nmi.pending != 0
            || events.smi.smm != 0
            || events.smi.pending != 0
            || events.smi.smm_inside_nmi != 0
            || events.smi.latched_init != 0
            || events.triple_fault.pending != 0
    }
    pub fn restore(&mut self, state: &X86_64UserState) -> Result<()> {
        // This backend still exposes its original x87/SSE2-only profile.
        // Reject an imported AVX task before changing any native state.
        if state.avx.is_some() {
            return Err(Error(
                "AVX task outside baseline KVM x87/SSE2 profile".into(),
            ));
        }
        if self.pending_io || !checkpoint::restorable(state) {
            return Err(Error("invalid/incomplete amd64 restore".into()));
        }
        let events = self.events()?;
        if Self::unsupported_events(&events)
            || events.exception.injected != 0
            || events.exception.pending != 0
        {
            return Err(Error("settle hardware events before task restore".into()));
        }
        if !matches!(
            self.location()?,
            Some(Location::User | Location::Restoring | Location::Exception)
        ) {
            return Err(Error("finish partial monitor save before restore".into()));
        }
        // GET hides pending software exceptions but leaves their instruction
        // RIP for replay. Clear that latent event before changing task state;
        // its original task will execute the opcode again. Visible hard events
        // were rejected above and must be delivered before any task switch.
        self.cpu
            .set_vcpu_events(&events)
            .map_err(|e| Error::context("normalize portable amd64 events", e))?;
        let mut special = self
            .cpu
            .get_sregs()
            .map_err(|e| Error::context("read restore controls", e))?;
        special.cs = segment(8, true);
        special.ss = segment(16, false);
        special.cr2 = state.fault_address;
        special.fs = segment(0, false);
        special.fs.dpl = 3;
        special.fs.base = state.fs_base;
        special.gs = special.fs;
        special.gs.base = state.gs_base;
        self.cpu
            .set_sregs(&special)
            .map_err(|e| Error::context("restore amd64 TLS/CR2", e))?;
        let mut fp = state.fp.clone();
        fp.sanitize();
        // SAFETY: change only initialized xsave bytes, not the FAM length.
        unsafe {
            self.xsave.as_mut_fam_struct().xsave.region.fill(0);
        }
        self.xsave.as_mut_slice().fill(0);
        unsafe {
            ptr::copy_nonoverlapping(
                fp.0.as_ptr(),
                self.xsave
                    .as_mut_fam_struct()
                    .xsave
                    .region
                    .as_mut_ptr()
                    .cast(),
                512,
            );
        }
        unsafe {
            self.xsave.as_mut_fam_struct().xsave.region[128] = 3;
        }
        // SAFETY: the retained buffer was sized from this VM's XSAVE2 length.
        unsafe { self.cpu.set_xsave2(&self.xsave) }
            .map_err(|e| Error::context("restore x87/SSE2", e))?;
        self.write(0x8000, state.regs);
        for (at, value) in [
            (0x8090, u64::from(state.cs)),
            (0x8098, u64::from(state.ss)),
            (0x80a0, state.error_code),
            (0x80a8, state.regs.rip),
            (0x80b0, state.fault_address),
            (0x80b8, state.trap),
            (0x80c8, state.orig_rax),
        ] {
            self.write(at, value);
        }
        self.cpu
            .set_regs(&kvm_regs {
                rip: monitor::VIRTUAL_BASE + monitor::RESUME_OFFSET,
                rsp: monitor::STACK_TOP,
                rflags: 2,
                ..Default::default()
            })
            .map_err(|e| Error::context("reset complete user return", e))
    }
    pub fn capture(&mut self, location: Location) -> Result<X86_64UserState> {
        #[cfg(test)]
        {
            self.captures += 1;
        }
        if self.pending_io {
            return Err(Error("complete OUT before checkpoint".into()));
        }
        let special = self
            .cpu
            .get_sregs()
            .map_err(|e| Error::context("capture amd64 special state", e))?;
        let regs = if location == Location::User {
            let r = self.regs()?;
            X86_64Registers {
                rax: r.rax,
                rbx: r.rbx,
                rcx: r.rcx,
                rdx: r.rdx,
                rsi: r.rsi,
                rdi: r.rdi,
                rbp: r.rbp,
                rsp: r.rsp,
                r8: r.r8,
                r9: r.r9,
                r10: r.r10,
                r11: r.r11,
                r12: r.r12,
                r13: r.r13,
                r14: r.r14,
                r15: r.r15,
                rip: r.rip,
                rflags: r.rflags,
            }
        } else {
            self.read(0x8000)
        };
        if self.xsave2 {
            unsafe { self.cpu.get_xsave2(&mut self.xsave) }
                .map_err(|e| Error::context("capture host XSAVE2", e))?;
        } else {
            let xsave = self
                .cpu
                .get_xsave()
                .map_err(|e| Error::context("capture host XSAVE", e))?;
            unsafe {
                self.xsave.as_mut_fam_struct().xsave = xsave;
            }
        }
        let words = &self.xsave.as_fam_struct_ref().xsave.region;
        if (u64::from(words[128]) | u64::from(words[129]) << 32) & !3 != 0
            || words[130..144].iter().any(|&v| v != 0)
        {
            return Err(Error("xstate outside baseline x87/SSE2 profile".into()));
        }
        let mut fp = X86_64FpState::default();
        unsafe {
            ptr::copy_nonoverlapping(words.as_ptr().cast(), fp.0.as_mut_ptr(), 512);
        }
        fp.sanitize();
        let exception = location == Location::Exception;
        Ok(X86_64UserState {
            regs,
            orig_rax: if location == Location::User {
                u64::MAX
            } else {
                self.read(0x80c8)
            },
            fp,
            // The XSAVE header above positively rejects every component > SSE.
            avx: None,
            fs_base: special.fs.base,
            gs_base: special.gs.base,
            fs_selector: special.fs.selector,
            gs_selector: special.gs.selector,
            cs: if exception {
                self.read::<u64>(0x8090) as u16
            } else {
                0x33
            },
            ss: if exception {
                self.read::<u64>(0x8098) as u16
            } else {
                0x2b
            },
            trap: self.read(0x80b8),
            error_code: self.read(0x80a0),
            fault_address: special.cr2,
        })
    }
    pub fn debug_status(&self) -> u64 {
        self.read(0x80c0)
    }
    pub fn event(&mut self) -> Result<Event> {
        if self.pending_io {
            return Err(Error("pending OUT before KVM_RUN".into()));
        }
        let result = unsafe { libc::ioctl(self.cpu.as_raw_fd(), 0xae80 as libc::c_ulong as _, 0) };
        if result != 0 {
            return match std::io::Error::last_os_error().raw_os_error() {
                Some(libc::EINTR) => Ok(Event::Interrupted),
                Some(libc::EFAULT) => Ok(Event::Lease),
                _ => Err(Error::context(
                    "amd64 KVM_RUN",
                    std::io::Error::last_os_error(),
                )),
            };
        }
        let reason = unsafe { (&raw const (*self.run).exit_reason).read_volatile() };
        if reason == KVM_EXIT_INTR {
            return Ok(Event::Interrupted);
        }
        if reason != KVM_EXIT_IO {
            return Err(Error(format!("unexpected amd64 KVM exit {reason}")));
        }
        self.pending_io = true;
        let io = unsafe { (&raw const (*self.run).__bindgen_anon_1.io).read_volatile() };
        if io.direction != 1
            || io.size != 1
            || io.port != 0xf4
            || io.count != 1
            || io.data_offset >= self.run_size as u64
        {
            return Err(Error("invalid amd64 OUT layout".into()));
        }
        let special = self
            .cpu
            .get_sregs()
            .map_err(|e| Error::context("validate OUT mode", e))?;
        if special.cs.selector != 8 {
            return Err(Error("OUT outside trusted mode".into()));
        }
        let value = unsafe {
            (self.run.cast::<u8>())
                .add(io.data_offset as usize)
                .read_volatile()
        };
        self.complete_io()?;
        let expected = match value {
            1 => monitor::RESUME_OFFSET,
            2 => monitor::EXCEPTION_OFFSET,
            _ => return Err(Error(format!("private monitor fault OUT {value:#x}"))),
        };
        if self.regs()?.rip != monitor::VIRTUAL_BASE + expected {
            return Err(Error("unexpected OUT continuation".into()));
        }
        Ok(Event::Doorbell(value))
    }
    fn complete_io(&mut self) -> Result<()> {
        unsafe {
            (&raw mut (*self.run).immediate_exit).write_volatile(1);
        }
        let result = unsafe { libc::ioctl(self.cpu.as_raw_fd(), 0xae80 as libc::c_ulong as _, 0) };
        let error = std::io::Error::last_os_error();
        unsafe {
            (&raw mut (*self.run).immediate_exit).write_volatile(0);
        }
        if result != -1 || error.raw_os_error() != Some(libc::EINTR) {
            return Err(Error("OUT completion did not stop at its boundary".into()));
        }
        self.pending_io = false;
        Ok(())
    }
}
impl Drop for Machine {
    fn drop(&mut self) {
        // The fd is reusable only after emulation completed. A failed transport
        // is quarantined until VM destruction, never handed to a new executor.
        if (self.pending_io && self.complete_io().is_err()) || self.quarantined {
            unsafe {
                ManuallyDrop::drop(&mut self.cpu);
            }
            return;
        }
        let cpu = unsafe { ManuallyDrop::take(&mut self.cpu) };
        self.vm.return_cpu(NativeCpu {
            id: self.id,
            cpu,
            fresh: false,
        });
    }
}
