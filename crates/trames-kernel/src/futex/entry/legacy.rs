// SPDX-License-Identifier: GPL-3.0-or-later
//! Original futex operations. Each page failure returns before queue effects.
//! A successful WAKE_OP update is never followed by another faultable access.
use super::{compare, key, Access, Call, Ready};
use crate::{
    futex::{
        queue::{Contention, Key, Platform, Table, Words},
        Timeout, WaitRequest,
    },
    user_access::Failure,
};
use alloc::sync::{Arc, Weak};
use core::time::Duration;
use Failure::Error;

pub enum Update {
    Set(u32),
    Add(u32),
    Or(u32),
    AndNot(u32),
    Xor(u32),
}
pub trait Modify: Access {
    fn update(&mut self, address: u64, operation: Update) -> Result<u32, Failure<Self::Fault>>;
}

pub fn parameters<M: Access>(memory: &M, vm: u64, a: [u64; 6]) -> Result<Key, Failure<M::Fault>> {
    if a[0] & 3 != 0 || a[1] & !0x1ff != 0 {
        return Err(Error(22));
    }
    // resolve_key validates the ABI range. Private keys never dereference
    // the word. WAIT and PI read it at comparison, WAKE_OP at atomic update.
    key(memory, vm, a[0], a[1] as u32)
}

/// Legacy WAKE and WAKE_BITSET both select at least one eligible
/// registration, even when the signed count is zero or negative.
pub fn wake_parameters(a: [u64; 6]) -> Result<(u32, u32), u32> {
    let bits = match a[1] & 127 {
        1 => u32::MAX,
        10 => a[5] as u32,
        _ => return Err(38),
    };
    if bits == 0 {
        return Err(22);
    }
    Ok(((a[2] as i32).max(1) as u32, bits))
}

impl<D> Call<D> {
    pub fn is_pi(&self) -> bool {
        self.is_legacy() && matches!(self.args[1] & 127, 6..=8)
    }

    /// LOCK_PI, UNLOCK_PI and TRYLOCK_PI return zero on success, even when
    /// an unlock handed a real ticket to the executor.
    pub fn pi<P: Platform, M: Access + Words<Error = Failure<<M as Access>::Fault>>>(
        &mut self,
        table: &Arc<Table<P>>,
        memory: &mut M,
        (vm, pid, tid): (u64, u32, u32),
        target: Option<Weak<P::Target>>,
        deadline: impl FnOnce(Duration) -> Result<D, u32>,
    ) -> Result<Ready<P, D>, Failure<M::Fault>>
    where
        P::Blocked: Contention<Failure<M::Fault>>,
    {
        let a = self.args;
        let key = parameters(memory, vm, a)?;
        match a[1] & 127 {
            op @ (6 | 8) => {
                if op == 6 {
                    self.timeout(memory, a[3], 0, |_, at| deadline(at))?;
                }
                match table.pi_lock(key, memory, a[0], pid, tid, target, op == 8)? {
                    Some(wait) => Ok(Ready::Wait(wait, self.deadline.take())),
                    None => Ok(Ready::Queue(Default::default())),
                }
            }
            7 => table
                .pi_unlock(key, memory, a[0], tid, &mut self.handoff)
                .map(Ready::Queue),
            _ => Err(Error(38)),
        }
    }

    pub fn requeues(&self) -> bool {
        self.number == 456 || (self.number == 98 && matches!(self.args[1] & 127, 3 | 4))
    }
    pub fn legacy_wait<P: Platform, M: Access>(
        &mut self,
        table: &Arc<Table<P>>,
        memory: &M,
        (vm, pid): (u64, u32),
        target: Option<Weak<P::Target>>,
        deadline: impl FnOnce(Timeout) -> Result<D, u32>,
    ) -> Result<Ready<P, D>, Failure<M::Fault>>
    where
        P::Blocked: Contention<Failure<M::Fault>>,
    {
        let mut a = self.args;
        let first = parameters(memory, vm, a)?;
        // The first completed timeout sets the deadline, even if comparison
        // subsequently suspends. Never restart a relative timeout.
        if self.deadline.is_some() {
            a[3] = 0;
        }
        let request = WaitRequest::parse_with(
            a,
            |address| {
                self.cursor
                    .load_with(address, &mut self.record[..16], |at, out| {
                        memory.read(at, out)
                    })?;
                Ok(self.record[..16].try_into().unwrap())
            },
            Error,
        )?;
        if let Some(timeout) = request.timeout {
            self.deadline = Some(deadline(timeout).map_err(Error)?);
        }
        let wait = table.wait_target(first, pid, request.bits, target, || {
            request
                .compare(memory.word(a[0])?.to_le_bytes())
                .map_err(Error)
        })?;
        Ok(Ready::Wait(wait, self.deadline.take()))
    }

    pub fn legacy_queue<P: Platform, M: Modify>(
        &self,
        table: &Table<P>,
        memory: &mut M,
        vm: u64,
    ) -> Result<Ready<P, D>, Failure<M::Fault>>
    where
        P::Blocked: Contention<Failure<M::Fault>>,
    {
        let a = self.args;
        let first = parameters(memory, vm, a)?;
        let selected = match a[1] & 127 {
            1 | 10 => {
                let (count, bits) = wake_parameters(a).map_err(Error)?;
                table.wake_regular(first, count, bits, Error)?
            }
            op @ (3 | 4) => {
                if a[4] & 3 != 0 || a[2] > i32::MAX as u64 || a[3] > i32::MAX as u64 {
                    return Err(Error(22));
                }
                let second = key(memory, vm, a[4], a[1] as u32)?;
                table.requeue(
                    first,
                    second,
                    a[2] as u32,
                    a[3] as u32,
                    || {
                        if op == 4 {
                            compare(memory, a[0], a[5] as u32)?;
                        }
                        Ok(())
                    },
                    Error,
                )?
            }
            5 => {
                if a[4] & 3 != 0 {
                    return Err(Error(22));
                }
                let second = key(memory, vm, a[4], a[1] as u32)?;
                let encoded = a[5] as u32;
                let mut arg = ((encoded << 8) as i32 >> 20) as u32;
                if encoded & (1 << 31) != 0 {
                    arg = 1u32 << (arg & 31);
                }
                let operation = match (encoded >> 28) & 7 {
                    0 => Update::Set(arg),
                    1 => Update::Add(arg),
                    2 => Update::Or(arg),
                    3 => Update::AndNot(arg),
                    4 => Update::Xor(arg),
                    _ => return Err(Error(38)),
                };
                let expected = (encoded << 20) as i32 >> 20;
                // Unlike futex2, legacy operations select at least one.
                let counts = [a[2], a[3]].map(|count| (count as i32).max(1) as u32);
                table.wake_op(
                    first,
                    second,
                    counts,
                    || {
                        let old = memory.update(a[4], operation)? as i32;
                        // Invalid comparison still commits the atomic update.
                        Ok(match (encoded >> 24) & 15 {
                            0 => old == expected,
                            1 => old != expected,
                            2 => old < expected,
                            3 => old >= expected,
                            4 => old <= expected,
                            5 => old > expected,
                            _ => return Err(Error(38)),
                        })
                    },
                    Error,
                )?
            }
            _ => return Err(Error(38)),
        };
        Ok(Ready::Queue(selected))
    }
}
