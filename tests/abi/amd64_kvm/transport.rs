// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared bounded KVM transport for the hardware experiments, not a product backend.
use std::{
    cell::{Cell, RefCell},
    fs::{File, OpenOptions},
    io,
    mem::{offset_of, size_of},
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    ptr::NonNull,
    rc::Rc,
};
use trames_execution::{X86_64Registers, X86_64UserState};
use trames_x86_64::{
    monitor,
    paging::{TablePage, Tables},
};
#[path = "transport/context.rs"]
mod context;
#[path = "transport/interruption.rs"]
mod interruption;
pub use interruption::{Checkpoint, CheckpointKind};

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const RAM: usize = 2 * 1024 * 1024;
const IO: u64 = 0xae00;
const GET_REGS: u64 = 0x8090_ae81;
const SET_REGS: u64 = 0x4090_ae82;
const GET_SREGS: u64 = 0x8138_ae83;
const SET_SREGS: u64 = 0x4138_ae84;
unsafe extern "C" {
    fn ioctl(fd: i32, request: u64, ...) -> i32;
    fn mmap(address: *mut u8, len: usize, prot: i32, flags: i32, fd: i32, off: i64) -> *mut u8;
    fn munmap(address: *mut u8, len: usize) -> i32;
    fn alarm(seconds: u32) -> u32;
}
#[derive(Default, Clone, Copy)]
#[repr(C)]
pub struct Regs {
    rax: u64,
    rbx: u64,
    rcx: u64,
    rdx: u64,
    rsi: u64,
    rdi: u64,
    rsp: u64,
    rbp: u64,
    r8: u64,
    r9: u64,
    r10: u64,
    r11: u64,
    r12: u64,
    r13: u64,
    r14: u64,
    r15: u64,
    rip: u64,
    rflags: u64,
}
#[derive(Default, Clone, Copy)]
#[repr(C)]
struct Segment {
    base: u64,
    limit: u32,
    selector: u16,
    kind: u8,
    present: u8,
    dpl: u8,
    db: u8,
    s: u8,
    l: u8,
    g: u8,
    avl: u8,
    unusable: u8,
    padding: u8,
}
#[derive(Default)]
#[repr(C)]
struct Dtable {
    base: u64,
    limit: u16,
    padding: [u16; 3],
}
#[derive(Default)]
#[repr(C)]
struct Sregs {
    cs: Segment,
    ds: Segment,
    es: Segment,
    fs: Segment,
    gs: Segment,
    ss: Segment,
    tr: Segment,
    ldt: Segment,
    gdt: Dtable,
    idt: Dtable,
    cr0: u64,
    cr2: u64,
    cr3: u64,
    cr4: u64,
    cr8: u64,
    efer: u64,
    apic_base: u64,
    interrupt_bitmap: [u64; 4],
}
#[repr(C)]
struct Region {
    slot: u32,
    flags: u32,
    guest: u64,
    size: u64,
    host: u64,
}
#[derive(Default, Clone, Copy)]
#[repr(C)]
struct CpuidEntry {
    function: u32,
    index: u32,
    flags: u32,
    eax: u32,
    ebx: u32,
    ecx: u32,
    edx: u32,
    padding: [u32; 3],
}
#[repr(C)]
struct Cpuid {
    count: u32,
    padding: u32,
    entries: [CpuidEntry; 128],
}
#[repr(C)]
struct Msr {
    index: u32,
    reserved: u32,
    value: u64,
}
#[repr(C)]
struct Msrs {
    count: u32,
    padding: u32,
    entries: [Msr; 3],
}
// Independently asserted against Linux UAPI by x86_64-kvm.c.
const _: () = {
    assert!(size_of::<Regs>() == 144 && size_of::<Sregs>() == 312);
    assert!(size_of::<Segment>() == 24 && size_of::<Dtable>() == 16);
    assert!(size_of::<Region>() == 32 && size_of::<CpuidEntry>() == 40);
    assert!(offset_of!(Regs, rsp) == 48 && offset_of!(Sregs, cr0) == 224);
    assert!(offset_of!(Msrs, entries) == 8 && offset_of!(Cpuid, entries) == 8);
    assert!(size_of::<X86_64Registers>() == 144);
};
struct Mapping {
    pointer: NonNull<u8>,
    len: usize,
}
impl Mapping {
    fn new(len: usize, fd: i32, flags: i32) -> io::Result<Self> {
        // SAFETY: OS-owned mapping, with checked failure and a matching Drop.
        let pointer = unsafe { mmap(std::ptr::null_mut(), len, 3, flags, fd, 0) };
        if pointer as isize == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            pointer: NonNull::new(pointer).ok_or_else(|| io::Error::other("null mmap"))?,
            len,
        })
    }
    fn put(&self, at: usize, bytes: &[u8]) {
        assert!(at <= self.len && bytes.len() <= self.len - at);
        // SAFETY: setup/stopped-vCPU only; no reference into live RAM exists.
        unsafe {
            std::ptr::copy_nonoverlapping(
                bytes.as_ptr(),
                self.pointer.as_ptr().add(at),
                bytes.len(),
            )
        }
    }
    fn u64(&self, at: usize) -> u64 {
        assert!(at <= self.len - 8);
        // SAFETY: vCPU is stopped; copy plain bytes, never retain a RAM reference.
        unsafe { std::ptr::read_unaligned(self.pointer.as_ptr().add(at).cast()) }
    }
    fn u32(&self, at: usize) -> u32 {
        assert!(at <= self.len - 4);
        // SAFETY: this is a completed kvm_run output, while vCPU is stopped.
        unsafe { std::ptr::read_volatile(self.pointer.as_ptr().add(at).cast()) }
    }
    fn byte(&self, at: usize) -> u8 {
        assert!(at < self.len);
        // SAFETY: same stopped-kvm_run ownership as u32.
        unsafe { std::ptr::read_volatile(self.pointer.as_ptr().add(at)) }
    }
}
impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: all VM/vCPU handles have dropped before guest RAM.
        unsafe {
            munmap(self.pointer.as_ptr(), self.len);
        }
    }
}
fn call(fd: &impl AsRawFd, request: u64, argument: usize) -> io::Result<i32> {
    // SAFETY: request-specific scalar or live buffer is supplied by callers;
    // the creating thread owns every KVM operation and all mapped buffers.
    let value = unsafe { ioctl(fd.as_raw_fd(), request, argument) };
    if value < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(value)
    }
}
fn descriptor(fd: &impl AsRawFd, request: u64, argument: usize) -> io::Result<OwnedFd> {
    let raw = call(fd, request, argument)?;
    // SAFETY: successful CREATE_VM/CREATE_VCPU transfers a fresh descriptor.
    Ok(unsafe { OwnedFd::from_raw_fd(raw) })
}
fn pointer<T>(value: &mut T) -> usize {
    std::ptr::from_mut(value) as usize
}
fn segment(selector: u16, code: bool) -> Segment {
    Segment {
        selector,
        limit: u32::MAX,
        kind: if code { 11 } else { 3 },
        present: 1,
        db: u8::from(!code),
        s: 1,
        l: u8::from(code),
        g: 1,
        ..Default::default()
    }
}
struct TablePool {
    ram: Rc<Mapping>,
    next: Cell<usize>,
    free: RefCell<Vec<usize>>,
    reused: Cell<usize>,
}
struct ControlPage {
    pool: Rc<TablePool>,
    at: usize,
}
impl TablePool {
    fn allocate(self: &Rc<Self>) -> io::Result<ControlPage> {
        let at = if let Some(at) = self.free.borrow_mut().pop() {
            self.reused.set(self.reused.get() + 1);
            at
        } else {
            let at = self.next.get();
            if at > RAM - 4096 {
                return Err(io::Error::other("bounded private table pool exhausted"));
            }
            self.next.set(at + 4096);
            at
        };
        Ok(ControlPage {
            pool: self.clone(),
            at,
        })
    }
}
// SAFETY: aligned distinct 4 KiB offsets in a retained OS mapping. A slot is
// recycled only after its owning table leaves the retired queue after a flush.
// No Rust byte reference crosses KVM_RUN; all control writes are stopped-only.
unsafe impl TablePage for ControlPage {
    fn physical_address(&self) -> u64 {
        self.at as u64
    }
    fn pointer(&self) -> NonNull<u64> {
        // SAFETY: allocate checked the complete aligned page within RAM.
        unsafe { NonNull::new_unchecked(self.pool.ram.pointer.as_ptr().add(self.at).cast()) }
    }
}
impl Drop for ControlPage {
    fn drop(&mut self) {
        self.pool.free.borrow_mut().push(self.at);
    }
}
// Field drop order matters: no live memory slot may outlive its backing.
pub struct Vm {
    cpu: OwnedFd,
    _vm: OwnedFd,
    _kvm: File,
    run: Mapping,
    ram: Rc<Mapping>,
    tables: RefCell<Tables<ControlPage>>,
    table_pool: Rc<TablePool>,
    pending_io: Cell<bool>,
    xsave_bytes: usize,
    xsave2: bool,
}
/// Retains the VM descriptor and unregisters a slot before its backing drops.
pub struct UserSlot {
    fd: OwnedFd,
    slot: u32,
    pages: usize,
}
impl UserSlot {
    pub fn dirty_pages(&self) -> Result<Vec<u64>> {
        #[repr(C)]
        struct Dirty {
            slot: u32,
            padding: u32,
            bitmap: *mut u64,
        }
        let mut bits = vec![0u64; self.pages.div_ceil(64)];
        let mut request = Dirty {
            slot: self.slot,
            padding: 0,
            bitmap: bits.as_mut_ptr(),
        };
        call(&self.fd, 0x4010_ae42, pointer(&mut request))?;
        Ok(bits)
    }
}
impl Drop for UserSlot {
    fn drop(&mut self) {
        let mut region = Region {
            slot: self.slot,
            flags: 0,
            guest: 0,
            size: 0,
            host: 0,
        };
        let _ = call(&self.fd, 0x4020_ae46, pointer(&mut region));
    }
}
impl Drop for Vm {
    fn drop(&mut self) {
        // A canonical page can retain another VM fd. Remove the private slot
        // before private RAM drops even when those external owners survive us.
        let mut region = Region {
            slot: 0,
            flags: 0,
            guest: 0,
            size: 0,
            host: 0,
        };
        let _ = call(&self._vm, 0x4020_ae46, pointer(&mut region));
    }
}
impl Vm {
    /// # Safety
    /// One unique slot; the complete aligned initialized buffer must remain
    /// stable until UserSlot drops, and all hardware accesses must be gated.
    pub unsafe fn user_slot(&self, address: *mut u8, len: usize, gpa: u64) -> Result<UserSlot> {
        assert!((address as usize).is_multiple_of(4096));
        assert!(len > 0 && len.is_multiple_of(4096) && len <= 64 * 4096);
        assert!(gpa >= RAM as u64 && gpa.is_multiple_of(4096));
        let fd = self._vm.try_clone()?;
        let mut region = Region {
            slot: 1,
            flags: 1,
            guest: gpa,
            size: len as u64,
            host: address as u64,
        };
        call(&fd, 0x4020_ae46, pointer(&mut region))?;
        Ok(UserSlot {
            fd,
            slot: 1,
            pages: len / 4096,
        })
    }
    pub fn user_page(&self, address: u64, physical: Option<(u64, bool, bool)>) -> Result<()> {
        assert!(
            !self.pending_io.get(),
            "complete OUT before changing its table generation"
        );
        self.mapping_checkpoint()?;
        let mut tables = self.tables.borrow_mut();
        // SAFETY: owning thread, stopped vCPU. The monitor flushes CR3 before
        // every user entry. Canonical storage is retained by the caller.
        unsafe {
            if let Some((gpa, write, execute)) = physical {
                assert!(gpa >= RAM as u64);
                tables.map_user(address, gpa, write, execute, || self.table_pool.allocate())?;
            } else {
                tables.unmap_user(address);
            }
        }
        Ok(())
    }
    pub fn clear_user_pages(&self) {
        assert!(
            !self.pending_io.get(),
            "complete OUT before changing its table generation"
        );
        self.mapping_checkpoint()
            .expect("normalize user checkpoint before table edits");
        // SAFETY: same stopped root, with CR3 flush before the next user entry.
        unsafe {
            self.tables.borrow_mut().clear_users();
        }
    }
    pub fn table_pages(&self) -> usize {
        self.tables.borrow().table_pages()
    }
    pub fn table_allocations(&self) -> (usize, usize) {
        (
            (self.table_pool.next.get() - 0x20000) / 4096,
            self.table_pool.reused.get(),
        )
    }
    pub fn user_state(&self) -> X86_64Registers {
        // SAFETY: owning stopped vCPU, initialized aligned plain-u64 mailbox.
        unsafe { std::ptr::read(self.ram.pointer.as_ptr().add(0x8000).cast()) }
    }
    pub fn return_value(&self, value: u64) {
        self.ram.put(0x8000, &value.to_le_bytes());
    }
    pub fn fault(&self) -> (u64, u64, u64) {
        (
            self.ram.u64(0x80a0),
            self.ram.u64(0x80a8),
            self.ram.u64(0x80b0),
        )
    }
    pub fn restart(&self, marker: u64) -> Result<()> {
        assert!(!self.pending_io.get(), "complete the old task's OUT first");
        let mut regs = Regs {
            rip: monitor::VIRTUAL_BASE,
            rsp: monitor::STACK_TOP,
            rflags: 2,
            r15: marker,
            ..Default::default()
        };
        call(&self.cpu, SET_REGS, pointer(&mut regs))?;
        Ok(())
    }
    pub fn new(image: &[u8]) -> Result<Self> {
        context::verify_profile()?;
        assert!((0x1382..=0x2000).contains(&image.len()));
        // Allocate first so every constructor failure drops VM handles first.
        assert_eq!(
            &image[..monitor::CODE_SIZE as usize],
            monitor::image(),
            "use the library monitor"
        );
        let ram = Rc::new(Mapping::new(RAM, -1, 0x22)?);
        ram.put(0x10000, image);
        let table_pool = Rc::new(TablePool {
            ram: ram.clone(),
            next: Cell::new(0x20000),
            free: RefCell::default(),
            reused: Cell::new(0),
        });
        // SAFETY: new private pages cannot be reached by a running vCPU.
        let mut tables = unsafe { Tables::new(table_pool.allocate()?, 36)? };
        for (offset, gpa, write, execute) in [
            (0, 0x10000, false, true),
            (0x5000, 0x5000, false, false),
            (0x6000, 0x6000, false, false),
            (0x7000, 0x7000, false, false),
            (0x8000, 0x8000, true, false),
            (0x9000, 0x9000, true, false),
            (0xb000, 0xb000, true, false),
        ] {
            unsafe {
                tables.map_supervisor(
                    monitor::VIRTUAL_BASE + offset,
                    gpa,
                    write,
                    execute,
                    || table_pool.allocate(),
                )?;
            }
        }
        // Explicit fixture aliases only; Runtime clears them before entering
        // its canonical Memory. No other private GPA is exposed to user mode.
        for (va, write, execute) in [(0x11000, false, true), (0x12000, true, false)] {
            unsafe {
                tables.map_user(va, va, write, execute, || table_pool.allocate())?;
            }
        }
        let kvm = OpenOptions::new().read(true).write(true).open("/dev/kvm")?;
        assert_eq!(call(&kvm, IO, 0)?, 12, "KVM API");
        for capability in [3, 4, 55, 136] {
            // user memory, TSS address, XSAVE ioctl, immediate exit
            assert!(
                call(&kvm, IO + 3, capability)? > 0,
                "KVM capability {capability}"
            );
        }
        let vm = descriptor(&kvm, IO + 1, 0)?;
        // SET_XSAVE copies the VM-reported length even though its ioctl number
        // encodes 4096. Do not hand it a fixed short allocation on newer hosts.
        let xsave_size = call(&vm, IO + 3, 208)? as usize;
        let xsave2 = xsave_size != 0;
        let xsave_bytes = if xsave2 { xsave_size } else { 4096 };
        if !(4096..=65536).contains(&xsave_bytes) || !xsave_bytes.is_multiple_of(4) {
            return Err("unsupported KVM XSAVE buffer length".into());
        }
        call(&vm, IO + 0x47, 0xfffb_d000)?;
        let mut region = Region {
            slot: 0,
            flags: 0,
            guest: 0,
            size: RAM as u64,
            host: ram.pointer.as_ptr() as u64,
        };
        call(&vm, 0x4020_ae46, pointer(&mut region))?;
        let cpu = descriptor(&vm, IO + 0x41, 0)?;
        let map_size = call(&kvm, IO + 4, 0)? as usize;
        assert!((4096..=1024 * 1024).contains(&map_size));
        let run = Mapping::new(map_size, cpu.as_raw_fd(), 1)?;
        let mut cpuid = Cpuid {
            count: 128,
            padding: 0,
            entries: [CpuidEntry::default(); 128],
        };
        call(&kvm, 0xc008_ae05, pointer(&mut cpuid))?;
        assert!(cpuid.count <= 128);
        let supported = cpuid.entries;
        for (i, leaf) in [0, 1, 0x8000_0000, 0x8000_0001].into_iter().enumerate() {
            let mut entry = *supported
                .iter()
                .find(|e| e.function == leaf && e.index == 0)
                .ok_or("missing baseline CPUID leaf")?;
            entry.flags = 0;
            match leaf {
                0 => entry.eax = 1,
                1 => {
                    entry.ecx = 0;
                    entry.edx &= 0x0780_8171;
                }
                0x8000_0000 => entry.eax = 0x8000_0001,
                _ => {
                    entry.ecx = 0;
                    let required = (1 << 29) | (1 << 20) | (1 << 11);
                    assert_eq!(entry.edx & required, required, "long mode/NX/SYSCALL");
                    entry.edx = required;
                }
            }
            cpuid.entries[i] = entry;
        }
        cpuid.count = 4;
        call(&cpu, 0x4008_ae90, pointer(&mut cpuid))?;
        let tss = monitor::VIRTUAL_BASE + 0x6000;
        let tss_descriptor =
            103 | ((tss & 0x00ff_ffff) << 16) | (0x8b << 40) | ((tss >> 24 & 0xff) << 56);
        for (i, desc) in [
            0,
            0x00af_9b00_0000_ffffu64,
            0x00cf_9300_0000_ffff,
            0,
            0,
            0x00cf_f300_0000_ffff,
            0x00af_fb00_0000_ffff,
            tss_descriptor,
            tss >> 32,
        ]
        .into_iter()
        .enumerate()
        {
            ram.put(0x5000 + i * 8, &desc.to_le_bytes());
        }
        ram.put(0x6004, &monitor::STACK_TOP.to_le_bytes());
        ram.put(0x6024, &monitor::IST_TOP.to_le_bytes()); // IST1 for NMI/#DF/#MC
        ram.put(0x6066, &104u16.to_le_bytes()); // no user I/O bitmap
        for vector in 0..256 {
            let target: u64 = if vector < 32 {
                monitor::VIRTUAL_BASE + 0x500 + vector as u64 * 16
            } else {
                monitor::VIRTUAL_BASE + monitor::INTERNAL_OFFSET
            };
            let mut gate = [0u8; 16];
            gate[0..2].copy_from_slice(&(target as u16).to_le_bytes());
            gate[2..4].copy_from_slice(&8u16.to_le_bytes());
            gate[4] = u8::from(matches!(vector, 2 | 8 | 18));
            gate[5] = if matches!(vector, 3 | 4) { 0xee } else { 0x8e };
            gate[6..8].copy_from_slice(&((target >> 16) as u16).to_le_bytes());
            gate[8..12].copy_from_slice(&((target >> 32) as u32).to_le_bytes());
            ram.put(0x7000 + vector * 16, &gate);
        }
        let mut special = Sregs::default();
        call(&cpu, GET_SREGS, pointer(&mut special))?;
        special.cs = segment(8, true);
        special.ds = segment(16, false);
        special.es = special.ds;
        special.ss = special.ds;
        special.fs = segment(0, false);
        special.fs.dpl = 3;
        special.gs = special.fs;
        special.tr = Segment {
            base: tss,
            limit: 103,
            selector: 0x38,
            kind: 11,
            present: 1,
            ..Default::default()
        };
        special.ldt = Segment {
            unusable: 1,
            ..Default::default()
        };
        special.gdt = Dtable {
            base: monitor::VIRTUAL_BASE + 0x5000,
            limit: 71,
            ..Default::default()
        };
        special.idt = Dtable {
            base: monitor::VIRTUAL_BASE + 0x7000,
            limit: 4095,
            ..Default::default()
        };
        special.cr0 = 0x8001_0033; // PG/WP/NE/ET/MP/PE
        special.cr3 = tables.root_address();
        special.cr4 = 0x620; // PAE/OSFXSR/OSXMMEXCPT, no XSAVE
        special.efer = 0xd01; // SCE/LME/LMA/NXE
        call(&cpu, SET_SREGS, pointer(&mut special))?;
        let mut msrs = Msrs {
            count: 3,
            padding: 0,
            entries: [
                Msr {
                    index: 0xc000_0081,
                    reserved: 0,
                    value: (0x23 << 48) | (8 << 32),
                },
                Msr {
                    index: 0xc000_0082,
                    reserved: 0,
                    value: monitor::VIRTUAL_BASE + monitor::SYSCALL_OFFSET,
                },
                Msr {
                    index: 0xc000_0084,
                    reserved: 0,
                    value: 0x40700,
                },
            ],
        };
        assert_eq!(call(&cpu, 0x4008_ae89, pointer(&mut msrs))?, 3);
        let mut regs = Regs {
            rbx: 0xbb,
            rbp: 0xbc,
            rdi: 0x11,
            rsi: 0x22,
            rdx: 0x33,
            r10: 0x44,
            r8: 0x55,
            r9: 0x66,
            r12: 0xcc,
            r13: 0xdd,
            r14: 0xee,
            r15: 0xff,
            rip: monitor::VIRTUAL_BASE,
            rsp: monitor::STACK_TOP,
            rflags: 2,
            ..Default::default()
        };
        call(&cpu, SET_REGS, pointer(&mut regs))?;
        let vm = Self {
            cpu,
            _vm: vm,
            _kvm: kvm,
            run,
            ram,
            tables: RefCell::new(tables),
            table_pool,
            pending_io: Cell::new(false),
            xsave_bytes,
            xsave2,
        };
        let mut user = X86_64UserState::for_exec(0x11000, 0x13000);
        [
            user.regs.rdi,
            user.regs.rsi,
            user.regs.rdx,
            user.regs.r10,
            user.regs.r8,
            user.regs.r9,
        ] = [0x11, 0x22, 0x33, 0x44, 0x55, 0x66];
        [
            user.regs.rbx,
            user.regs.rbp,
            user.regs.r12,
            user.regs.r13,
            user.regs.r14,
            user.regs.r15,
        ] = [0xbb, 0xbc, 0xcc, 0xdd, 0xee, 0xff];
        vm.restore_user(&user)?;
        vm.restart(0)?;
        Ok(vm)
    }
    pub fn regs(&self) -> Result<Regs> {
        let mut regs = Regs::default();
        call(&self.cpu, GET_REGS, pointer(&mut regs))?;
        Ok(regs)
    }
    pub fn step(&self) -> Result<u32> {
        assert!(
            !self.pending_io.get(),
            "complete pending OUT before guest entry"
        );
        call(&self.cpu, IO + 0x80, 0)?;
        let reason = self.run.u32(8);
        self.pending_io.set(reason == 2);
        Ok(reason)
    }
    pub fn complete_io(&self) -> Result<()> {
        assert!(self.pending_io.get(), "no pending OUT to complete");
        // SAFETY: owning thread, stopped vCPU, UAPI's immediate_exit byte.
        unsafe {
            std::ptr::write_volatile(self.run.pointer.as_ptr().add(1), 1);
        }
        let result = call(&self.cpu, IO + 0x80, 0);
        unsafe {
            std::ptr::write_volatile(self.run.pointer.as_ptr().add(1), 0);
        }
        match result {
            Err(error) if error.raw_os_error() == Some(4) => {}
            Err(error) => return Err(error.into()),
            Ok(_) => {
                return Err(format!(
                    "I/O completion returned unexpected exit {}",
                    self.run.u32(8)
                )
                .into())
            }
        }
        self.pending_io.set(false);
        let rip = self.regs()?.rip;
        if [
            monitor::VIRTUAL_BASE + monitor::RESUME_OFFSET,
            monitor::VIRTUAL_BASE + monitor::EXCEPTION_OFFSET,
        ]
        .contains(&rip)
        {
            // SAFETY: an accepted user exit proves the monitor passed the CR3
            // flush before IRETQ. The vCPU is stopped after I/O completion.
            unsafe {
                self.tables.borrow_mut().after_flush();
            }
        }
        Ok(())
    }
    pub fn doorbell(&self) -> Result<u8> {
        assert_eq!(self.run.byte(32), 1, "OUT direction");
        assert_eq!(self.run.byte(33), 1, "OUT width");
        assert_eq!(self.run.u32(32) >> 16, 0xf4, "doorbell port");
        assert_eq!(self.run.u32(36), 1, "OUT count");
        let offset = usize::try_from(self.run.u64(40))?;
        let value = self.run.byte(offset);
        let mut special = Sregs::default();
        call(&self.cpu, GET_SREGS, pointer(&mut special))?;
        assert_eq!(special.cs.selector, 8, "trusted ring-0 doorbell");
        Ok(value)
    }
}
pub fn watchdog(seconds: u32) {
    assert!(seconds <= 30);
    // SAFETY: standalone bounded experiment, SIGALRM keeps its default action.
    unsafe {
        alarm(seconds);
    }
}
pub fn smoke() -> Result<()> {
    let image = std::fs::read(
        std::env::args()
            .nth(1)
            .ok_or("usage: amd64-kvm-smoke IMAGE.bin")?,
    )?;
    // Backstop if a broken fixture never exits KVM; external timeout also applies.
    unsafe {
        alarm(10);
    }
    let vm = Vm::new(&image)?;
    for index in 0..2u64 {
        let reason = vm.step()?;
        let regs = vm.regs()?;
        assert_eq!(
            reason,
            2,
            "expected IO, RIP={:#x}, detail={:#x}",
            regs.rip,
            vm.run.u64(32)
        );
        assert_eq!(vm.doorbell()?, 1);
        // Complete pending OUT before reading or changing the user context.
        vm.complete_io()?;
        assert_eq!(
            vm.regs()?.rip,
            monitor::VIRTUAL_BASE + monitor::RESUME_OFFSET
        );
        // SAFETY: stopped vCPU, aligned initialized plain-u64 wire context.
        let user = unsafe {
            std::ptr::read(
                vm.ram
                    .pointer
                    .as_ptr()
                    .add(0x8000)
                    .cast::<X86_64Registers>(),
            )
        };
        let instruction_pc = if index == 0 { 0x11180 } else { 0x11280 };
        let entry = user.syscall_entry(instruction_pc);
        assert_eq!(entry.dispatch_number(), 39);
        assert_eq!(entry.args, [0x11, 0x22, 0x33, 0x44, 0x55, 0x66]);
        assert_eq!(entry.resume_pc, instruction_pc + 2);
        assert_eq!((user.rsp, user.rbx, user.rbp), (0x13000, 0xbb, 0xbc));
        assert_eq!(
            [user.r12, user.r13, user.r14, user.r15],
            [0xcc, 0xdd, 0xee, 0xff]
        );
        assert_eq!(user.rflags & 0x400 != 0, index == 0);
        assert_eq!((user.rcx, user.r11), (entry.resume_pc, user.rflags));
        vm.ram.put(0x8000, &(42 + index).to_le_bytes());
    }
    let reason = vm.step()?;
    assert_eq!(reason, 2, "expected supervisor-page protection fault");
    assert_eq!(vm.doorbell()?, 2);
    vm.complete_io()?;
    assert_eq!(
        vm.regs()?.rip,
        monitor::VIRTUAL_BASE + monitor::EXCEPTION_OFFSET
    );
    assert_eq!(
        (vm.ram.u64(0x80a0), vm.ram.u64(0x80a8), vm.ram.u64(0x80b0)),
        (5, 0x11310, monitor::MAILBOX_ADDRESS),
        "user present/read #PF and exact RIP/CR2"
    );
    assert_eq!(
        vm.step()?,
        5,
        "trusted handler must halt after its completed OUT"
    );
    unsafe {
        alarm(0);
    }
    println!("{{\"hardware_executed\":true,\"vcpu_count\":1,\"ram_bytes\":{RAM},\"syscall_round_trips\":2,\"iretq_return\":true,\"registers_preserved\":true,\"supervisor_page_fault\":true,\"pending_io_completed\":true,\"production_backend\":false}}");
    Ok(())
}
