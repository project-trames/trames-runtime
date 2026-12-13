// SPDX-License-Identifier: GPL-3.0-or-later
//! No Memory, VFS, host locks or executor. Fault every individual fragment.
use super::*;
use alloc::vec::Vec;
use core::cell::RefCell;

struct Gates;
impl ShortLocks for Gates {
    type Gate<T> = RefCell<T>;
}
type Task = RseqFor<Gates>;
const TLS: u64 = 0x1000;
const CS: u64 = 0x1ff0;
const START: u64 = 0x3000;
const ABORT: u64 = 0x4002;
const SIG: u64 = 0xd428bc00;

struct Memory {
    bytes: [u8; 0x5000],
    log: Vec<(u64, usize, bool)>,
    pause: bool,
    retry: bool,
}
impl Memory {
    fn new() -> Self {
        Self {
            bytes: [0; 0x5000],
            log: Vec::new(),
            pause: false,
            retry: false,
        }
    }
    fn arm(&mut self) {
        for (at, n) in [
            (TLS + 8, CS),
            (CS, 0),
            (CS + 8, START),
            (CS + 16, 32),
            (CS + 24, ABORT),
        ] {
            self.bytes[at as usize..at as usize + 8].copy_from_slice(&n.to_le_bytes());
        }
        self.bytes[ABORT as usize - 4..ABORT as usize].copy_from_slice(&(SIG as u32).to_le_bytes());
    }
    fn id(&self, offset: usize) -> u32 {
        let at = TLS as usize + offset;
        u32::from_le_bytes(self.bytes[at..at + 4].try_into().unwrap())
    }
    fn access(&mut self, at: u64, len: usize, write: bool) -> Result<usize, Failure<u64>> {
        assert!(at % 4096 + len as u64 <= 4096);
        if self.pause && !self.retry {
            self.retry = true;
            return Err(Failure::Page(at));
        }
        self.retry = false;
        self.log.push((at, len, write));
        Ok((at & crate::GuestAbi::FAULT_ADDRESS_MASK) as usize)
    }
}
impl UserMemory for Memory {
    type Fault = u64;
    fn load(&mut self, at: u64, bytes: &mut [u8]) -> Result<(), Failure<u64>> {
        let start = self.access(at, bytes.len(), false)?;
        bytes.copy_from_slice(&self.bytes[start..start + bytes.len()]);
        Ok(())
    }
    fn store(&mut self, at: u64, bytes: &[u8]) -> Result<(), Failure<u64>> {
        let start = self.access(at, bytes.len(), true)?;
        self.bytes[start..start + bytes.len()].copy_from_slice(bytes);
        Ok(())
    }
}

#[test]
fn linux_legacy_registration_errors_and_cpu_ids() {
    let task = Task::default();
    let mut memory = Memory::new();
    // Same order and errno as tests/abi/linux-rseq.c.
    for (addr, len, flags, sig, error) in [
        (TLS, 32, 1, SIG, 22),
        (TLS, 32, 1 << 31, SIG, 22),
        (TLS, 31, 0, SIG, 22),
        (TLS + 4, 32, 0, SIG, 22),
        (TLS, 32, 0, SIG, 0),
        (TLS, 32, 0, SIG, 16),
        (TLS, 32, 0, 1, 1),
        (TLS, 64, 1, 1, 22),
        (TLS + 32, 32, 1, 1, 22),
        (TLS, 32, 1, 1, 1),
    ] {
        let result = Call::new([addr, len, flags, sig, 0, 0]).advance(&task, &mut memory);
        assert_eq!(
            result,
            if error == 0 {
                Ok(())
            } else {
                Err(Failure::Error(error))
            }
        );
    }
    assert!(memory.log.is_empty());
    for cpu in 0..6 {
        let mut resume = task.begin_resume(START, cpu).unwrap();
        assert_eq!(resume.advance(&task, &mut memory), Ok(START));
        assert_eq!(
            [memory.id(0), memory.id(4), memory.id(20), memory.id(24)],
            [cpu, cpu, 0, cpu]
        );
        assert!(task.begin_resume(START, cpu).is_none());
    }
    let args = [TLS, 32, 1, SIG, 0, 0];
    Call::new(args).advance(&task, &mut memory).unwrap();
    assert_eq!(
        [memory.id(0), memory.id(4), memory.id(20), memory.id(24)],
        [0, u32::MAX, 0, 0]
    );
    assert_eq!(
        Call::new(args).advance(&task, &mut memory),
        Err(Failure::Error(22))
    );
}

#[test]
fn all_fragments_resume_once_and_keep_new_preemptions() {
    let task = Task::default();
    let mut memory = Memory::new();
    Call::new([TLS, 32, 0, SIG, 0, 0])
        .advance(&task, &mut memory)
        .unwrap();
    memory.arm();
    memory.pause = true;
    task.preempt();
    let mut resume = task.begin_resume(START, 3).unwrap();
    task.preempt();
    let expected = [
        (TLS + 8, 8, false),
        (CS, 16, false),
        (0x2000, 16, false),
        (ABORT - 4, 2, false),
        (0x4000, 2, false),
        (TLS + 16, 4, false),
        (TLS + 8, 8, true),
        (TLS, 4, true),
        (TLS + 4, 4, true),
        (TLS + 20, 4, true),
        (TLS + 24, 4, true),
    ];
    for (i, &(at, _, _)) in expected.iter().enumerate() {
        assert_eq!(resume.advance(&task, &mut memory), Err(Failure::Page(at)));
        assert_eq!(memory.log, &expected[..i]);
        assert_eq!(resume.pc(), if i > 6 { ABORT } else { START });
        if i > 0 {
            let (prev, n, _) = expected[i - 1];
            // A concurrent writer changes the completed fragment while this
            // operation is parked. No resumed read or store may replay it.
            memory.bytes[prev as usize..prev as usize + n].fill(0xff);
        }
    }
    assert_eq!(resume.advance(&task, &mut memory), Ok(ABORT));
    assert_eq!(resume.advance(&task, &mut memory), Ok(ABORT));
    assert_eq!(memory.log, expected);
    assert_eq!(memory.id(0), u32::MAX);
    memory.pause = false;
    memory.arm();
    memory.bytes[TLS as usize + 16..TLS as usize + 20].fill(0);
    assert_eq!(
        task.begin_resume(START, 3)
            .unwrap()
            .advance(&task, &mut memory),
        Ok(ABORT)
    );
    assert!(task.begin_resume(START, 3).is_none());
}

#[test]
fn reset_does_not_unregister_until_the_last_store_or_replay_after_completion() {
    let task = Task::default();
    let mut memory = Memory::new();
    let register = [TLS, 32, 0, SIG, 0, 0];
    Call::new(register).advance(&task, &mut memory).unwrap();
    let mut reset = Call::new([TLS, 32, 1, SIG, 0, 0]);
    memory.pause = true;
    for (i, offset) in [0, 4, 20, 24].into_iter().enumerate() {
        assert_eq!(
            reset.advance(&task, &mut memory),
            Err(Failure::Page(TLS + offset))
        );
        assert_eq!(memory.log.len(), i);
        assert_eq!(
            Call::new(register).advance(&task, &mut memory),
            Err(Failure::Error(16))
        );
    }
    reset.advance(&task, &mut memory).unwrap();
    assert!(task.begin_signal(START).is_none());
    Call::new(register).advance(&task, &mut memory).unwrap();
    reset.advance(&task, &mut memory).unwrap();
    assert_eq!(memory.log.len(), 4);
    assert!(task.begin_signal(START).is_some());
}

#[test]
fn fork_inherits_and_exec_discards_an_accepted_registration() {
    let parent = Task::default();
    let mut memory = Memory::new();
    Call::new([TLS, 32, 0, SIG, 0, 0])
        .advance(&parent, &mut memory)
        .unwrap();
    let child = Task::default();
    child.inherit(&parent);
    parent.clear();
    assert!(parent.begin_signal(START).is_none());
    memory.arm();
    assert_eq!(
        child
            .begin_resume(START, 2)
            .unwrap()
            .advance(&child, &mut memory),
        Ok(ABORT)
    );
    memory.arm();
    assert_eq!(
        child
            .begin_signal(START)
            .unwrap()
            .advance(&child, &mut memory),
        Ok(ABORT)
    );
    assert_eq!(memory.id(4), 2);
}
