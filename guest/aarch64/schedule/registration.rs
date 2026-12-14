// SPDX-License-Identifier: GPL-3.0-or-later
//! Live thread lookup and robust lists in the single-CPU launch profile.
//! Never hold the run queue across a credential check or user access.
use super::*;
use crate::process::{self, User};
use trames_kernel::{
    futex::queue::{walk_robust, Words},
    query::Snapshot,
};

pub(crate) fn live(tid: u32) -> Result<usize, u32> {
    if tid == 0 || tid == active().tid {
        return Ok(active().slot);
    }
    smp::lock(&QUEUE)
        .as_ref()
        .and_then(|r| {
            r.queue
                .state
                .iter()
                .position(|&(id, state)| id == tid && state != State::Empty)
        })
        .ok_or(3)
}

// Only the dynamic single-CPU profile calls this. Snapshot identities
// before borrowing any task policy or process-group metadata.
pub(crate) fn visit(mut f: impl FnMut(u32, u32, &mut process::State)) {
    let states = smp::lock(&QUEUE).as_ref().map(|run| run.queue.state);
    let Some(states) = states else {
        with_state(|s| f(active().tid, family::ids().0, s));
        return;
    };
    for (id, (tid, status)) in states.into_iter().enumerate() {
        if status == State::Empty {
            continue;
        }
        let mut slot = SLOTS[id].0.borrow_mut();
        let tgid = if slot.bank == 0 { 1 } else { tid };
        if let Some(group) = family::group_of(tgid) {
            f(tid, group, slot.state.get_or_insert_with(Default::default));
        }
    }
}
pub fn target<T>(tid: u32, f: impl FnOnce(&mut process::State) -> T) -> Result<T, u32> {
    let id = live(tid)?;
    let mut slot = SLOTS[id].0.borrow_mut();
    Ok(f(slot.state.get_or_insert_with(Default::default)))
}

pub fn robust(number: u32, a: [u64; 6]) -> Result<u64, u32> {
    if number == 99 {
        if a[1] != 24 {
            return Err(22);
        }
        SLOTS[active().slot]
            .0
            .borrow_mut()
            .addresses
            .get_or_insert_with(Default::default)
            .set_robust(a[0]);
        return Ok(0);
    }
    let mut op = Snapshot::new(
        number,
        a,
        |tid| {
            let id = live(tid)?;
            let mut slot = SLOTS[id].0.borrow_mut();
            if slot.bank != memory::bank() {
                process::inspect(slot.state.get_or_insert_with(Default::default))?;
            }
            Ok(slot.addresses.as_ref().map_or(0, ThreadAddresses::robust))
        },
        || unreachable!(),
        |_| unreachable!(),
    )?;
    process::result(op.advance(&mut User, || unreachable!()))
}

impl Words for User {
    type Error = u32;
    fn error(n: u32) -> u32 {
        n
    }
    fn read<const N: usize>(&self, addr: u64) -> Result<[u8; N], u32> {
        let mut bytes = [0; N];
        memory::read(addr, &mut bytes)?;
        Ok(bytes)
    }
    fn compare_exchange(&mut self, addr: u64, expected: u32, next: u32) -> Result<u32, u32> {
        memory::compare_exchange(addr, expected, next)
    }
    fn fence(&mut self, order: core::sync::atomic::Ordering) {
        core::sync::atomic::fence(order)
    }
    fn key(&self, vm: u64, address: u64) -> Result<WordKey, u32> {
        resolve_key(vm, address, false, |_| Ok(None), || 14u32)
    }
}

// Called before the old address space is detached. The Guest admits no
// PI waits, so a tagged word cannot have a pending ownership transfer.
pub fn release_robust() {
    let head = SLOTS[active().slot]
        .0
        .borrow()
        .addresses
        .as_ref()
        .map_or(0, ThreadAddresses::take_robust);
    walk_robust(&mut User, head, active().tid, |_, addr, pi| {
        if !pi {
            if let Ok(key) = key(addr, false) {
                wake(key, 1, u32::MAX);
            }
        }
    });
}
