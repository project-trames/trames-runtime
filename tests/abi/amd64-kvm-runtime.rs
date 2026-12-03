// SPDX-License-Identifier: GPL-3.0-or-later
//! Real Memory/ELF/Linux/VFS integration on one bounded KVM worker.
//! This is still an experiment, not the session engine or a distro launcher.
#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
fn main() {
    eprintln!("this hardware experiment requires Linux/x86_64");
    std::process::exit(2);
}
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[path = "amd64_kvm/transport.rs"]
pub mod transport;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn main() {
    if let Err(error) = runtime::run() {
        eprintln!("amd64 Runtime KVM integration failed: {error}");
        std::process::exit(1);
    }
}
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod runtime {
    use super::transport::{self, Result, UserSlot, Vm};
    use parking_lot::{
        lock_api::{RawRwLock as _, RawRwLockRecursive as _},
        RawRwLock,
    };
    use std::{
        alloc::{alloc_zeroed, dealloc, Layout},
        ptr::NonNull,
        sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        },
    };
    use trames_execution::{ArchitecturalState, X86_64Abi, X86_64UserState};
    use trames_kernel::signal::{
        x86_64::{self, Exception},
        Action, Fault, Signals,
    };
    use trames_linux::{CapturedOutput, Linux, SyscallReturn};
    use trames_memory::{
        parallel::{Registry, View},
        Access, HardwareStorage, HardwareWriteFrame, Memory, MemoryError, Permissions, PAGE_SIZE,
    };

    const BASE: u64 = 0x200000;
    const BYTES: usize = 64 * 1024;
    const CALLS: [u32; 6] = [257, 1, 8, 0, 1, 10];
    const SITES: [u64; 6] = [0x11040, 0x11080, 0x110c0, 0x11100, 0x11140, 0x111c0];

    /// One VM's byte-borrow gate, only at host leases and KVM entry. Original
    /// Memory region guards still synchronize host accesses to shared objects.
    struct Gate(RawRwLock);
    struct Executing<'a>(&'a Gate);
    impl Gate {
        fn execute(&self) -> Executing<'_> {
            self.0.lock_exclusive();
            Executing(self)
        }
    }
    impl Drop for Executing<'_> {
        fn drop(&mut self) {
            // SAFETY: this guard owns the unique hardware execution lease.
            unsafe {
                self.0 .0.unlock_exclusive();
            }
        }
    }
    struct Backing {
        pointer: NonNull<u8>,
    }
    impl Backing {
        fn new() -> Result<Self> {
            // SAFETY: initialized, aligned allocation with matching Drop.
            let pointer = unsafe { alloc_zeroed(Layout::from_size_align(BYTES, 4096)?) };
            Ok(Self {
                pointer: NonNull::new(pointer).ok_or("canonical RAM allocation failed")?,
            })
        }
    }
    impl Drop for Backing {
        fn drop(&mut self) {
            // SAFETY: slot is unregistered first; all retained pages dropped.
            unsafe {
                dealloc(
                    self.pointer.as_ptr(),
                    Layout::from_size_align(BYTES, 4096).unwrap(),
                );
            }
        }
    }
    // SAFETY: bytes are only accessed under their region/host lease or one
    // hardware execution lease. No Rust reference survives into KVM_RUN.
    unsafe impl Send for Backing {}
    unsafe impl Sync for Backing {}
    struct Arena {
        // Drop order: stop the slot before freeing any of its backing bytes.
        slot: UserSlot,
        backing: Backing,
        gate: Gate,
        next: AtomicUsize,
    }
    impl Arena {
        fn new(vm: &Vm) -> Result<Arc<Self>> {
            let backing = Backing::new()?;
            // SAFETY: Arena is retained by each canonical page. UserSlot drops
            // before backing, and Gate excludes host byte borrows from KVM_RUN.
            let slot = unsafe { vm.user_slot(backing.pointer.as_ptr(), BYTES, BASE)? };
            Ok(Arc::new(Self {
                slot,
                backing,
                gate: Gate(RawRwLock::INIT),
                next: AtomicUsize::new(0),
            }))
        }
        fn page(
            self: &Arc<Self>,
            bytes: Option<&[u8]>,
        ) -> std::result::Result<Arc<dyn HardwareStorage>, MemoryError> {
            let offset = self
                .next
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |at| {
                    (at + 4096 <= BYTES).then_some(at + 4096)
                })
                .map_err(|_| MemoryError::BackingIo(12))?;
            if let Some(bytes) = bytes {
                assert_eq!(bytes.len(), 4096);
                // SAFETY: fresh, unpublished page; no CPU/host actor can reach it.
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        bytes.as_ptr(),
                        self.backing.pointer.as_ptr().add(offset),
                        4096,
                    );
                }
            }
            Ok(Arc::new(Page {
                arena: self.clone(),
                offset,
            }))
        }
    }
    struct Page {
        arena: Arc<Arena>,
        offset: usize,
    }
    // SAFETY: canonical stable page, exact lifetime via Arena and its registered
    // slot. Nested host leases are shared/recursive; hardware has an exclusive
    // lease for every KVM_RUN, including pending-I/O completion and final HLT.
    unsafe impl HardwareStorage for Page {
        fn pointer(&self) -> *mut u8 {
            // SAFETY: bounded allocation offset, retained until this Page drops.
            unsafe { self.arena.backing.pointer.as_ptr().add(self.offset) }
        }
        fn physical_address(&self) -> u64 {
            BASE + self.offset as u64
        }
        fn begin_host_access(&self) {
            self.arena.gate.0.lock_shared_recursive();
        }
        fn end_host_access(&self) {
            // SAFETY: paired begin_host_access from the original Memory guard.
            unsafe {
                self.arena.gate.0.unlock_shared();
            }
        }
    }
    struct Binding {
        address: u64,
        storage: Arc<dyn HardwareStorage>,
        write: Option<HardwareWriteFrame>,
        read_only: Option<Box<[u8; 4096]>>,
    }
    fn physical_snapshot(storage: &dyn HardwareStorage) -> Box<[u8; 4096]> {
        struct Borrow<'a>(&'a dyn HardwareStorage);
        impl Drop for Borrow<'_> {
            fn drop(&mut self) {
                self.0.end_host_access();
            }
        }
        storage.begin_host_access();
        let _borrow = Borrow(storage);
        let mut bytes = Box::new([0u8; 4096]);
        // SAFETY: stable initialized HardwareStorage page, stopped sole vCPU,
        // excluded hardware and no other byte actor in this fixed experiment.
        // Own the copy; no reference to guest bytes survives this host lease.
        unsafe {
            std::ptr::copy_nonoverlapping(storage.pointer(), bytes.as_mut_ptr(), 4096);
        }
        bytes
    }
    fn bind(
        vm: &Vm,
        arena: &Arc<Arena>,
        view: &View,
        ranges: &[(u64, u64, Permissions)],
    ) -> Result<Vec<Binding>> {
        let mut bindings = Vec::new();
        for &(start, end, permissions) in ranges {
            for address in (start..end).step_by(4096) {
                // A writable PTE must first cross Memory's normal COW/resident
                // admission boundary. Exporting only Read would corrupt a fork.
                let access = if permissions.write {
                    Access::Write
                } else if permissions.execute {
                    Access::Execute
                } else {
                    Access::Read
                };
                // SAFETY: sole frozen hardware View; joined mutation occurs only
                // after CPU stop, dirty publication, PTE retirement and View drop.
                let (storage, info) = unsafe {
                    view.export_hardware_page(address, access, |bytes| arena.page(bytes))?
                };
                // A GPA belongs to this VM's registered backing, not just to
                // an integer address range. Foreign exports require an import.
                let offset = storage
                    .physical_address()
                    .checked_sub(BASE)
                    .filter(|offset| *offset < BYTES as u64)
                    .ok_or("foreign hardware GPA")? as usize;
                // SAFETY: checked offset within the retained allocation; only
                // compare raw addresses, without borrowing live guest bytes.
                let expected = unsafe { arena.backing.pointer.as_ptr().add(offset) };
                if storage.pointer() != expected {
                    return Err("foreign VM storage requires an explicit import".into());
                }
                assert_eq!(info.permissions, permissions);
                assert!(!permissions.write || info.writable);
                vm.user_page(
                    address,
                    Some((
                        storage.physical_address(),
                        permissions.write,
                        permissions.execute,
                    )),
                );
                let write = permissions
                    .write
                    .then(|| view.hardware_write_frame(address))
                    .transpose()?;
                let read_only = (!permissions.write).then(|| physical_snapshot(storage.as_ref()));
                bindings.push(Binding {
                    address,
                    storage,
                    write,
                    read_only,
                });
            }
        }
        Ok(bindings)
    }
    fn execute(
        vm: &Vm,
        arena: &Arc<Arena>,
        memory: &mut Memory,
        linux: &mut Linux,
        marker: u64,
    ) -> Result<(u64, usize, usize)> {
        let mut registry = Registry::default();
        registry.use_hardware();
        let mut output = CapturedOutput::default();
        let mut calls = 0;
        let mut data_gpa = 0;
        let mut read_only_dirty = 0;
        let mut published_writes = 0;
        let original_code = memory.read_array::<4096>(0x11000)?;
        let mut protected_data = None;
        let mut fault_state = None;
        let mut signal_returned = false;
        let mut signals = Signals::default();
        signals.actions.set(
            11,
            Action {
                handler: 0x11400,
                flags: 0x0400_0004,
                restorer: 0x11480,
                mask: 0,
            },
        );
        vm.restart(marker)?;
        let mut initial = X86_64UserState::for_exec(0x11000, 0x13000);
        initial.regs.r15 = marker;
        initial.regs.rbp = 0xfeed;
        initial.fp.0[..2].copy_from_slice(&0x0b7fu16.to_le_bytes());
        initial.fp.0[24..28].copy_from_slice(&0x3f80u32.to_le_bytes());
        initial.fp.0[400..416].fill(0x5a);
        vm.restore_user(&initial)?;
        loop {
            memory.prepare_hardware()?;
            let ranges = memory.regions();
            let mut view = memory
                .parallel_view(&mut registry)
                .ok_or("parallel hardware admission failed")?;
            view.enable_hardware();
            let bindings = bind(vm, arena, &view, &ranges)?;
            let kind = {
                let _execution = arena.gate.execute();
                assert_eq!(vm.step()?, 2, "expected syscall or reported fault");
                let kind = vm.doorbell()?;
                vm.complete_io()?;
                kind
            };
            let dirty = arena.slot.dirty_pages()?;
            for binding in &bindings {
                if let Some(before) = &binding.read_only {
                    assert_eq!(&physical_snapshot(binding.storage.as_ref()), before,
                        "actual read-only hardware bytes must remain unchanged, including immutable exports");
                }
                let page = (binding.storage.physical_address() - BASE) as usize / 4096;
                if dirty[page / 64] & (1 << (page % 64)) != 0 {
                    // A writable EPT backing can be conservatively dirty even
                    // for a read-only guest PTE. Only Memory's authoritative
                    // writable bindings can acquire a publication token.
                    if let Some(token) = binding.write.clone() {
                        view.mark_hardware_frame_write(token)?;
                        published_writes += 1;
                    } else {
                        read_only_dirty += 1;
                    }
                }
                if binding.address == 0x20000 {
                    data_gpa = binding.storage.physical_address();
                }
                // No stale physical owner/PTE may survive joined COW/mprotect.
                vm.user_page(binding.address, None);
            }
            let mut user = vm.checkpoint_user()?;
            drop(bindings);
            drop(view);
            memory.commit_parallel()?;
            assert_eq!(
                memory.read_array::<4096>(0x11000)?,
                original_code,
                "a conservative dirty bit must not conceal changed RX bytes"
            );
            assert_eq!(
                memory.read_u64(0x20300)?,
                marker,
                "hardware stores must be canonical immediately"
            );
            if kind == 2 {
                assert_eq!(calls, CALLS.len());
                assert_eq!(
                    vm.fault(),
                    (7, 0x11300, 0x20308),
                    "mprotect must revoke the cached writable translation"
                );
                assert_eq!(
                    memory.read_array::<4096>(0x20000)?,
                    protected_data.ok_or("missing accepted mprotect snapshot")?,
                    "faulting user store must leave the entire read-only page unchanged"
                );
                assert!(
                    fault_state.is_none(),
                    "only the accepted protection fault may enter the handler"
                );
                let Exception::PageFault { address, access } =
                    x86_64::classify_exception(&user, vm.debug_status())
                        .ok_or("unclassified exception")?
                else {
                    return Err("unexpected non-page exception in ELF fixture".into());
                };
                let error = memory
                    .check(address, 1, access)
                    .expect_err("original Memory revoked write");
                let fault = Fault::memory(user.regs.rip, &error);
                assert_eq!((fault.signal, fault.code, fault.address), (11, 2, 0x20308));
                fault_state = Some(user.clone());
                assert!(signals.force_fault_for::<X86_64Abi>(fault));
                let (sig, shared) = signals
                    .select(false, false)
                    .ok_or("missing synchronous signal")?;
                assert_eq!((sig, shared), (11, false));
                let info = signals.take_signal(sig, shared);
                let mut prepared =
                    signals.prepare_x86_64(&user, sig, *info, signals.actions.get(11))?;
                prepared.progress(memory)?;
                let mut frame = signals.pending_frame_state();
                prepared.commit(&mut frame, &mut user);
                signals.commit_pending_frame(frame);
                vm.restore_user(&user)?;
                continue;
            }
            assert_eq!(kind, 1);
            if let Some(saved) = &fault_state {
                if !signal_returned {
                    let entry = user.syscall_entry(0x114c0);
                    assert_eq!((entry.dispatch_number(), entry.resume_pc), (15, 0x114c2));
                    assert_eq!((user.regs.r12, user.regs.r15), (0, 0), "guest handler ran");
                    assert_eq!(
                        user.fp,
                        Default::default(),
                        "handler starts with clean FP state"
                    );
                    let mut frame = signals.pending_frame_state();
                    let mut returned = x86_64::Return::new(user.regs.rsp)?;
                    let _ = returned.progress(&mut frame, &mut user, memory)?;
                    signals.commit_pending_frame(frame);
                    assert_eq!((signals.frames, signals.mask), (0, 0));
                    assert_eq!((user.regs.rip, user.regs.rsp), (0x11500, 0x13000));
                    assert_eq!(user.fp, saved.fp);
                    signal_returned = true;
                    vm.restore_user(&user)?;
                    continue;
                }
                let entry = user.syscall_entry(0x11540);
                assert_eq!((entry.dispatch_number(), entry.resume_pc), (60, 0x11542));
                assert_eq!(
                    (user.regs.r12, user.regs.r15, user.regs.rbp),
                    (saved.regs.r12, marker, 0xfeed)
                );
                assert_eq!(user.fp, saved.fp);
                assert_eq!(
                    (user.trap, user.error_code, user.fault_address),
                    (14, 7, 0x20308)
                );
                assert_eq!(
                    linux.dispatch_entry(7, entry, memory, &mut output),
                    SyscallReturn::Exit(0)
                );
                calls += 1;
                break;
            }
            assert!(calls < CALLS.len());
            let entry = user.syscall_entry(SITES[calls]);
            assert_eq!(entry.resume_pc, SITES[calls] + 2);
            assert_eq!(entry.dispatch_number(), CALLS[calls]);
            let SyscallReturn::Return(value) = linux.dispatch_entry(7, entry, memory, &mut output)
            else {
                return Err("unexpected blocking/exit from the fixed syscall fixture".into());
            };
            match calls {
                0 => assert!(value < 1024),
                1 | 3 | 4 => assert_eq!(value, 5),
                _ => assert_eq!(value, 0),
            }
            if calls == 5 {
                protected_data = Some(memory.read_array::<4096>(0x20000)?);
            }
            calls += 1;
            user.set_syscall_result(value);
            vm.restore_user(&user)?;
        }
        assert!(
            signal_returned,
            "the real handler and rt_sigreturn must finish"
        );
        assert_eq!(memory.read_array::<5>(0x20200)?, *b"hello");
        assert_eq!(output.stdout.read(5), b"hello");
        assert!(
            published_writes > 0,
            "actual writable KVM dirty bits must enter Runtime publication"
        );
        Ok((data_gpa, calls, read_only_dirty))
    }
    pub fn run() -> Result<()> {
        let args: Vec<_> = std::env::args().collect();
        let shim = std::fs::read(
            args.get(1)
                .ok_or("usage: amd64-kvm-runtime SHIM.bin USER.elf")?,
        )?;
        let elf = std::fs::read(args.get(2).ok_or("missing user ELF")?)?;
        let mut image = trames_elf::load_for::<X86_64Abi>(&elf, 8 * 1024 * 1024)?;
        assert_eq!(image.entry, 0x11000);
        image.memory.map(0x12000, PAGE_SIZE, Permissions::RW)?;
        let mut parent = image.memory;
        let mut linux = Linux::new(0);
        transport::watchdog(15);
        let vm = Vm::new(&shim)?;
        let arena = Arena::new(&vm)?;
        let (parent_gpa, parent_calls, parent_read_only) =
            execute(&vm, &arena, &mut parent, &mut linux, 0x1234)?;
        let mut child = parent.try_fork_for(8)?;
        child.protect(0x20000, PAGE_SIZE, Permissions::RW)?;
        let mut child_linux = linux.clone_with_resources(false, false, false);
        let (child_gpa, child_calls, child_read_only) =
            execute(&vm, &arena, &mut child, &mut child_linux, 0x5678)?;
        assert_ne!(
            parent_gpa, child_gpa,
            "writable child export must break COW"
        );
        assert_eq!(parent.read_u64(0x20300)?, 0x1234);
        assert_eq!(child.read_u64(0x20300)?, 0x5678);
        // Canonical owners can outlive the worker/VM and remain host-readable.
        drop(vm);
        assert_eq!(parent.read_array::<5>(0x20200)?, *b"hello");
        assert_eq!(child.read_array::<5>(0x20200)?, *b"hello");
        transport::watchdog(0);
        println!("{{\"hardware_executed\":true,\"canonical_memory\":true,\"real_linux_syscalls\":{},\"rt_sigreturns\":2,\"signal_handler_executed\":true,\"signal_restored_gpr_fp\":true,\"full_user_checkpoints\":true,\"elf_loaded\":true,\"file_round_trip\":true,\"stdout\":\"hello\",\"dirty_publication\":true,\"conservative_read_only_dirty\":{},\"read_only_bytes_unchanged\":true,\"mprotect_fault\":true,\"cow_isolated\":true,\"memory_survives_worker\":true,\"production_session\":false}}", parent_calls + child_calls, parent_read_only + child_read_only);
        Ok(())
    }
}
