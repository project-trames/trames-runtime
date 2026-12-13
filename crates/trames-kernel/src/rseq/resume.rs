// SPDX-License-Identifier: GPL-3.0-or-later
//! One accepted notify-resume. Preserve completed input fragments, the PC
//! after fixup, and the exact output cursor across backing-page waits.
use super::*;
pub(super) const PAGE_SIZE: u64 = 4096;

#[derive(Clone, Copy)]
enum Step {
    Pointer,
    Descriptor(u64),
    Signature {
        abort: u64,
        inside: bool,
        flags: u32,
    },
    Flags(u64),
    Clear(u64),
    Publish,
    Done,
}

pub struct Resume {
    tls: u64,
    signature: u32,
    pc: u64,
    interrupted: bool,
    cpu: u32,
    step: Step,
    input: [u8; 32],
    copied: u8,
    ids: Ids,
}
impl Resume {
    pub fn pc(&self) -> u64 {
        self.pc
    }

    /// Only descriptors and signatures may straddle pages. A later fault
    /// must not cause a second read of the first page, even after mutation.
    fn read<const N: usize, M: UserMemory>(
        &mut self,
        memory: &mut M,
        address: u64,
    ) -> Result<[u8; N], Failure<M::Fault>> {
        while (self.copied as usize) < N {
            let start = self.copied as usize;
            let at = address + start as u64;
            let end = N.min(start + (PAGE_SIZE - at % PAGE_SIZE) as usize);
            memory.load(at, &mut self.input[start..end])?;
            self.copied = end as u8;
        }
        self.copied = 0;
        Ok(self.input[..N].try_into().unwrap())
    }

    pub fn advance<M: UserMemory>(
        &mut self,
        task: &RseqFor<impl ShortLocks>,
        memory: &mut M,
    ) -> Result<u64, Failure<M::Fault>> {
        loop {
            self.step = match self.step {
                Step::Pointer => {
                    let pointer = u64::from_le_bytes(self.read::<8, _>(memory, self.tls + 8)?);
                    if pointer == 0 {
                        Step::Clear(self.pc)
                    } else if pointer >= ADDRESS_LIMIT {
                        return Err(Failure::Error(22));
                    } else {
                        Step::Descriptor(pointer)
                    }
                }
                Step::Descriptor(pointer) => {
                    let bytes = self.read::<32, _>(memory, pointer)?;
                    let word = |at| u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap());
                    let (start, length, abort) = (word(8), word(16), word(24));
                    let end = start
                        .checked_add(length)
                        .filter(|end| *end < ADDRESS_LIMIT)
                        .ok_or(Failure::Error(22))?;
                    if bytes[..4] != [0; 4]
                        || abort >= ADDRESS_LIMIT
                        || (start..end).contains(&abort)
                    {
                        return Err(Failure::Error(22));
                    }
                    Step::Signature {
                        abort,
                        inside: (start..end).contains(&self.pc),
                        flags: u32::from_le_bytes(bytes[4..8].try_into().unwrap()),
                    }
                }
                Step::Signature {
                    abort,
                    inside,
                    flags,
                } => {
                    let at = abort.checked_sub(4).ok_or(Failure::Error(14))?;
                    if u32::from_le_bytes(self.read::<4, _>(memory, at)?) != self.signature {
                        return Err(Failure::Error(22));
                    }
                    if !inside {
                        Step::Clear(self.pc)
                    } else if flags != 0 {
                        return Err(Failure::Error(22));
                    } else {
                        Step::Flags(abort)
                    }
                }
                Step::Flags(abort) => {
                    if self.read::<4, _>(memory, self.tls + 16)? != [0; 4] {
                        return Err(Failure::Error(22));
                    }
                    if self.interrupted {
                        Step::Clear(abort)
                    } else {
                        Step::Publish
                    }
                }
                Step::Clear(next) => {
                    memory.store(self.tls + 8, &[0; 8])?;
                    self.pc = next;
                    Step::Publish
                }
                Step::Publish => {
                    self.ids.publish(memory, self.tls, Some(self.cpu))?;
                    task.cpu.store(self.cpu, Relaxed);
                    Step::Done
                }
                Step::Done => return Ok(self.pc),
            };
        }
    }
}
impl<P: ShortLocks> RseqFor<P> {
    pub fn begin_signal(&self, pc: u64) -> Option<Resume> {
        let cpu = self.cpu.load(Relaxed);
        self.begin_resume_event(pc, if cpu == u32::MAX { 0 } else { cpu }, SIGNAL)
    }
    /// An execution slot supplies both CPU and mm_cid. A new preemption
    /// during a page wait stays pending for the next user return.
    pub fn begin_resume(&self, pc: u64, cpu: u32) -> Option<Resume> {
        self.begin_resume_event(pc, cpu, 0)
    }
    fn begin_resume_event(&self, pc: u64, cpu: u32, event: u32) -> Option<Resume> {
        if self.address.load(Relaxed) == 0 {
            return None;
        }
        let current = self.cpu.load(Relaxed);
        if event == 0 && current == cpu && self.pending.load(Relaxed) == 0 {
            return None;
        }
        let registration = (*self.registration.guard())?;
        let migrate = current != u32::MAX && current != cpu;
        let events = self.pending.swap(0, Relaxed) | event | if migrate { MIGRATE } else { 0 };
        Some(Resume {
            tls: registration.address,
            signature: registration.signature,
            pc,
            cpu,
            interrupted: events & (PREEMPT | SIGNAL | MIGRATE) != 0,
            step: Step::Pointer,
            input: [0; 32],
            copied: 0,
            ids: Ids::default(),
        })
    }
}
