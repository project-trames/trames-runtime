// SPDX-License-Identifier: GPL-3.0-or-later
//! Futex admission. Only copied records and the absolute deadline survive a
//! fault. Keys and live comparisons belong to the current queue transaction.
pub mod legacy;
use super::{
    queue::{Contention, Key, Platform, Selection, Table, Wait},
    resolve_key, timespec_duration, validate_word, Timeout, WaitWord,
};
use crate::user_access::{Cursor, Failure};
use alloc::{
    sync::{Arc, Weak},
    vec::Vec,
};
use core::time::Duration;
use Failure::Error;

pub trait Access {
    type Fault;
    fn read(&self, address: u64, out: &mut [u8]) -> Result<(), Failure<Self::Fault>>;
    /// Live aligned load in the same transaction as queue publication.
    fn word(&self, address: u64) -> Result<u32, Failure<Self::Fault>> {
        let mut bytes = [0; 4];
        self.read(address, &mut bytes)?;
        Ok(u32::from_le_bytes(bytes))
    }
    fn shared_key(&self, address: u64) -> Result<Option<Key>, Failure<Self::Fault>>;
}

/// Normalized ABI numbers. Even unsupported legacy operations need the
/// same address/flag validation before returning their terminal errno.
pub fn handles(number: u32) -> bool {
    matches!(number, 98 | 449 | 454..=456)
}

pub enum Ready<P: Platform, D> {
    Wait(Arc<Wait<P>>, Option<D>),
    Queue(Selection<P>),
}

pub struct Call<D> {
    number: u32,
    args: [u64; 6],
    words: Vec<WaitWord>,
    deadline: Option<D>,
    record: [u8; 24],
    cursor: Cursor,
    handoff: super::queue::Handoff,
}

fn key<M: Access>(memory: &M, vm: u64, address: u64, flags: u32) -> Result<Key, Failure<M::Fault>> {
    if address & 3 != 0 {
        return Err(Error(22));
    }
    resolve_key(
        vm,
        address,
        flags & 128 != 0,
        |a| memory.shared_key(a),
        || Error(14),
    )
}

fn compare<M: Access>(memory: &M, address: u64, expected: u32) -> Result<(), Failure<M::Fault>> {
    if memory.word(address)? == expected {
        Ok(())
    } else {
        Err(Error(11))
    }
}

impl<D> Call<D> {
    pub fn new(number: u32, args: [u64; 6]) -> Self {
        Self {
            number,
            args,
            words: Vec::new(),
            deadline: None,
            record: [0; 24],
            cursor: Cursor::default(),
            handoff: Default::default(),
        }
    }
    pub fn is_legacy(&self) -> bool {
        self.number == 98
    }
    pub fn is_wait(&self) -> bool {
        matches!(self.number, 449 | 455)
            || (self.is_legacy() && matches!(self.args[1] & 127, 0 | 6 | 9))
    }

    /// Keep syscall selection, queue ownership and clock interpretation
    /// together. A platform only resolves a fully imported timeout once.
    pub fn run<P: Platform, M>(
        &mut self,
        table: &Arc<Table<P>>,
        memory: &mut M,
        identity: (u64, u32, u32),
        target: impl FnOnce() -> Option<Weak<P::Target>>,
        deadline: impl FnOnce(Timeout) -> Result<D, u32>,
    ) -> Result<Ready<P, D>, Failure<M::Fault>>
    where
        P::Blocked: Contention<Failure<M::Fault>>,
        M: legacy::Modify + super::queue::Words<Error = Failure<<M as Access>::Fault>>,
    {
        let target = if self.is_wait() { target() } else { None };
        if self.is_pi() {
            return self.pi(table, memory, identity, target, |at| {
                deadline(Timeout::Realtime(at))
            });
        }
        let caller = (identity.0, identity.1);
        if !self.is_legacy() {
            self.progress(table, memory, caller, target, |real, at| {
                deadline(if real {
                    Timeout::Realtime(at)
                } else {
                    Timeout::Monotonic(at)
                })
            })
        } else if self.is_wait() {
            self.legacy_wait(table, memory, caller, target, deadline)
        } else {
            self.legacy_queue(table, memory, caller.0)
        }
    }

    fn timeout<M: Access>(
        &mut self,
        memory: &M,
        address: u64,
        clock: u32,
        deadline: impl FnOnce(bool, Duration) -> Result<D, u32>,
    ) -> Result<(), Failure<M::Fault>> {
        if address != 0 && self.deadline.is_none() {
            if clock > 1 {
                return Err(Error(22));
            }
            self.cursor
                .load_with(address, &mut self.record[..16], |a, out| {
                    memory.read(a, out)
                })?;
            let absolute =
                timespec_duration(self.record[..16].try_into().unwrap()).map_err(Error)?;
            self.deadline = Some(deadline(clock == 0, absolute).map_err(Error)?);
        }
        Ok(())
    }

    fn vector<M: Access>(&mut self, memory: &M, count: usize) -> Result<(), Failure<M::Fault>> {
        if self.words.is_empty() {
            self.words.reserve_exact(count);
        }
        while self.words.len() < count {
            let address = self.args[0]
                .checked_add(self.words.len() as u64 * 24)
                .ok_or(Error(14))?;
            self.cursor
                .load_with(address, &mut self.record, |a, out| memory.read(a, out))?;
            self.words
                .push(WaitWord::decode(self.record).map_err(Error)?);
        }
        Ok(())
    }

    /// Resume only on Page. The executor publishes a selection after all
    /// queue guards are gone, or parks with the returned ticket and deadline.
    pub fn progress<P: Platform, M: Access>(
        &mut self,
        table: &Arc<Table<P>>,
        memory: &M,
        (vm, pid): (u64, u32),
        target: Option<Weak<P::Target>>,
        deadline: impl FnOnce(bool, Duration) -> Result<D, u32>,
    ) -> Result<Ready<P, D>, Failure<M::Fault>>
    where
        P::Blocked: Contention<Failure<M::Fault>>,
    {
        let a = self.args;
        match self.number {
            449 => {
                let count = a[1] as u32;
                if a[2] as u32 != 0 || !(1..=128).contains(&count) || a[0] == 0 {
                    return Err(Error(22));
                }
                self.timeout(memory, a[3], a[4] as u32, deadline)?;
                self.vector(memory, count as usize)?;
                let keys = self
                    .words
                    .iter()
                    .map(|w| key(memory, vm, w.address, w.flags))
                    .collect::<Result<Vec<_>, _>>()?;
                let wait = table.wait_vector(&keys, pid, target, || {
                    for word in &self.words {
                        compare(memory, word.address, word.value)?;
                    }
                    Ok(())
                })?;
                Ok(Ready::Wait(wait, self.deadline.take()))
            }
            455 => {
                let f = a[3] as u32;
                validate_word(f, a[1]).map_err(Error)?;
                validate_word(f, a[2]).map_err(Error)?;
                self.timeout(memory, a[4], a[5] as u32, deadline)?;
                if a[2] == 0 {
                    return Err(Error(22));
                }
                let key = key(memory, vm, a[0], f)?;
                let wait = table.wait_target(key, pid, a[2] as u32, target, || {
                    compare(memory, a[0], a[1] as u32)
                })?;
                Ok(Ready::Wait(wait, self.deadline.take()))
            }
            454 => {
                validate_word(a[3] as u32, a[1]).map_err(Error)?;
                if a[1] == 0 {
                    return Err(Error(22));
                }
                let key = key(memory, vm, a[0], a[3] as u32)?;
                // A negative int wakes one, while strict zero wakes none.
                let count = if (a[2] as i32) < 0 { 1 } else { a[2] as u32 };
                Ok(Ready::Queue(table.wake_regular(
                    key,
                    count,
                    a[1] as u32,
                    Error,
                )?))
            }
            456 => {
                if a[1] as u32 != 0 || a[0] == 0 {
                    return Err(Error(22));
                }
                self.vector(memory, 2)?;
                let [old, new] = self.words.as_slice() else {
                    unreachable!()
                };
                if old.flags != new.flags || (a[2] as i32) < 0 || (a[3] as i32) < 0 {
                    return Err(Error(22));
                }
                let from = key(memory, vm, old.address, old.flags)?;
                let to = key(memory, vm, new.address, new.flags)?;
                let effect = table.requeue(
                    from,
                    to,
                    a[2] as u32,
                    a[3] as u32,
                    || compare(memory, old.address, old.value),
                    Error,
                )?;
                Ok(Ready::Queue(effect))
            }
            _ => Err(Error(38)),
        }
    }
}
