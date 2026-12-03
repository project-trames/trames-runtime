// SPDX-License-Identifier: GPL-3.0-or-later
//! Interrupted-entry reconciliation; never exports a partially saved shim.
use super::*;
use trames_x86_64::checkpoint::{self, Location};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckpointKind {
    Yield,
    Syscall,
    Exception,
}
pub struct Checkpoint {
    pub kind: CheckpointKind,
    pub state: X86_64UserState,
    pub finished_save: bool,
}
#[derive(Default)]
#[repr(C)]
struct Events {
    exception: [u8; 8],
    interrupt: [u8; 4],
    nmi: [u8; 4],
    sipi: u32,
    flags: u32,
    smi: [u8; 4],
    triple_fault: u8,
    reserved: [u8; 26],
    exception_has_payload: u8,
    exception_payload: u64,
}
#[derive(Default)]
#[repr(C)]
struct GuestDebug {
    control: u32,
    pad: u32,
    registers: [u64; 8],
}
const _: () = {
    assert!(size_of::<Events>() == 64 && offset_of!(Events, exception_payload) == 56);
    assert!(size_of::<GuestDebug>() == 72);
};
impl Regs {
    fn user(&self) -> X86_64Registers {
        X86_64Registers {
            rax: self.rax,
            rbx: self.rbx,
            rcx: self.rcx,
            rdx: self.rdx,
            rsi: self.rsi,
            rdi: self.rdi,
            rbp: self.rbp,
            rsp: self.rsp,
            r8: self.r8,
            r9: self.r9,
            r10: self.r10,
            r11: self.r11,
            r12: self.r12,
            r13: self.r13,
            r14: self.r14,
            r15: self.r15,
            rip: self.rip,
            rflags: self.rflags,
        }
    }
}
impl Vm {
    pub(super) fn mapping_checkpoint(&self) -> Result<()> {
        if !matches!(
            self.stopped_location()?,
            Some(Location::Restoring | Location::Exception)
        ) {
            return Err(
                "normalize the stopped user state before changing its table generation".into(),
            );
        }
        Ok(())
    }
    pub(super) fn events_settled(&self) -> Result<()> {
        let mut events = Events::default();
        call(&self.cpu, 0x8040_ae9f, pointer(&mut events))?;
        // No IRQ chip, device interrupts, NMI/SMI or nested execution are part
        // of this profile. A pending/injected exception must not silently vanish
        // when replacing a task. Interrupt shadows also need a future ABI policy.
        if events.exception[0] != 0
            || events.exception[3] != 0
            || events.interrupt[0] != 0
            || events.interrupt[3] != 0
            || events.nmi[..2] != [0, 0]
            || events.smi != [0; 4]
            || events.triple_fault != 0
        {
            return Err("hardware events must settle before a portable user checkpoint".into());
        }
        Ok(())
    }
    /// Run once with the caller's thread-local signal/timer guard installed.
    /// None is a host interruption, not a guest signal or an old exit_reason.
    pub fn step_interruptible(&self) -> Result<Option<u32>> {
        assert!(!self.pending_io.get(), "complete pending OUT first");
        match call(&self.cpu, IO + 0x80, 0) {
            Err(error) if error.raw_os_error() == Some(4) => Ok(None),
            Err(error) => Err(error.into()),
            Ok(_) => {
                let reason = self.run.u32(8);
                self.pending_io.set(reason == 2);
                Ok((reason != 10).then_some(reason))
            }
        }
    }
    /// # Safety
    /// The pointer is accessed only by this creator thread's signal handler,
    /// with signal publication/retirement blocked, and never outlives this Vm.
    pub unsafe fn immediate_exit_pointer(&self) -> *mut u8 {
        unsafe { self.run.pointer.as_ptr().add(1) }
    }
    /// Test-only deterministic stop injection, not ordinary execution policy.
    pub fn fixture_single_step(&self, enabled: bool) -> Result<()> {
        let mut debug = GuestDebug {
            control: if enabled { 3 } else { 0 },
            ..Default::default()
        };
        call(&self.cpu, 0x4048_ae9b, pointer(&mut debug))?;
        Ok(())
    }
    /// A host debug breakpoint injects a precise stop without changing the
    /// task's TF or the R11 value captured by its SYSCALL.
    pub fn fixture_breakpoint(&self, rip: u64) -> Result<()> {
        let mut debug = GuestDebug {
            control: 0x20001,
            ..Default::default()
        };
        debug.registers[0] = rip;
        debug.registers[7] = 0x401;
        call(&self.cpu, 0x4048_ae9b, pointer(&mut debug))?;
        Ok(())
    }
    /// Verify fail-closed behavior for a hardware event that has not entered
    /// the monitor. It must not disappear when switching portable task state.
    pub fn fixture_pending_invalid_opcode(&self) -> Result<()> {
        let mut events = Events::default();
        call(&self.cpu, 0x8040_ae9f, pointer(&mut events))?;
        events.exception = [1, 6, 0, 0, 0, 0, 0, 0];
        call(&self.cpu, 0x4040_aea0, pointer(&mut events))?;
        Ok(())
    }
    pub fn stopped_location(&self) -> Result<Option<Location>> {
        let mut special = Sregs::default();
        call(&self.cpu, GET_SREGS, pointer(&mut special))?;
        Ok(checkpoint::location(self.regs()?.rip, special.cs.selector))
    }
    pub fn stopped_pc(&self) -> Result<u64> {
        Ok(self.regs()?.rip)
    }
    /// Reconcile a host interrupt without ever executing another user
    /// instruction. A save-in-progress contains only trusted straight-line
    /// monitor code ending in OUT. A return-in-progress still has a full mailbox
    /// and may be abandoned/restarted. No ordinary instruction polls a flag.
    pub fn checkpoint_interrupted(&self) -> Result<Checkpoint> {
        if self.pending_io.get() {
            return Err("complete pending OUT before reconciling interruption".into());
        }
        self.events_settled()?;
        let regs = self.regs()?;
        let mut special = Sregs::default();
        call(&self.cpu, GET_SREGS, pointer(&mut special))?;
        let location = checkpoint::location(regs.rip, special.cs.selector)
            .ok_or("interrupted outside the accepted user/monitor profile")?;
        if location == Location::Saving {
            // The caller has ended its deadline guard. Keep physical bindings
            // alive while finishing the old task's save. A signal race may
            // interrupt again; never expose the partial mailbox on that path.
            let begin = std::time::Instant::now();
            for _ in 0..64 {
                unsafe { self.immediate_exit_pointer().write_volatile(0) };
                match self.step_interruptible()? {
                    None if begin.elapsed() < std::time::Duration::from_millis(50) => continue,
                    Some(2) => {
                        let doorbell = self.doorbell()?;
                        self.complete_io()?;
                        let rip = self.regs()?.rip;
                        let kind = match (doorbell, rip) {
                            (1, pc) if pc == monitor::VIRTUAL_BASE + monitor::RESUME_OFFSET => {
                                CheckpointKind::Syscall
                            }
                            (2, pc) if pc == monitor::VIRTUAL_BASE + monitor::EXCEPTION_OFFSET => {
                                CheckpointKind::Exception
                            }
                            _ => {
                                return Err("interrupted monitor save reached an invalid OUT".into())
                            }
                        };
                        return Ok(Checkpoint {
                            kind,
                            state: self.checkpoint_user()?,
                            finished_save: true,
                        });
                    }
                    _ => break,
                }
            }
            return Err("interrupted monitor save did not reach its bounded checkpoint".into());
        }
        let (kind, state) = match location {
            Location::User => {
                // User entry proves the monitor's CR3 reload. Table edits are
                // forbidden at live-user stops until restore_user normalizes
                // the CPU back to that flushing return path.
                unsafe { self.tables.borrow_mut().after_flush() };
                let mut state = self.capture_user(
                    regs.user(),
                    &special,
                    special.cs.selector,
                    special.ss.selector,
                )?;
                // A live user stop has no accepted syscall to restart. The
                // previous mailbox may still describe a completed syscall.
                state.orig_rax = u64::MAX;
                (CheckpointKind::Yield, state)
            }
            Location::Restoring => (
                CheckpointKind::Yield,
                self.capture_user(self.user_state(), &special, 0x33, 0x2b)?,
            ),
            Location::Exception => (CheckpointKind::Exception, self.checkpoint_user()?),
            Location::Saving => unreachable!(),
        };
        Ok(Checkpoint {
            kind,
            state,
            finished_save: false,
        })
    }
}
