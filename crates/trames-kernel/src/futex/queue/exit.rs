// SPDX-License-Identifier: GPL-3.0-or-later
//! Exit owns the original task and mm. Keep only scalar progress and owned
//! keys across suspension. A failed user address is best effort, a temporary
//! loss of the page or queue must resume the same operation.
use super::*;

#[derive(Clone, Copy)]
enum Step {
    Snapshot,
    Header,
    List,
    Clear,
    Done,
}

#[derive(Clone, Copy)]
enum Action {
    Owner(u64),
    Resolve(u64, bool),
    Wake(Key),
    Transfer(Key, u64, bool),
}

pub struct Retirement {
    step: Step,
    shards: u64,
    owned: Vec<Key>,
    head: u64,
    next: u64,
    offset: i64,
    pending: u64,
    remaining: usize,
    action: Option<Action>,
    handoff: Handoff,
}

impl<P: Platform> Table<P> {
    pub fn retirement(&self, head: u64) -> Retirement {
        Retirement {
            step: Step::Snapshot,
            shards: self.pi_shards.load(Ordering::Relaxed),
            owned: Vec::new(),
            head,
            next: 0,
            offset: 0,
            pending: 0,
            // Linux ROBUST_LIST_LIMIT, excluding list_op_pending.
            remaining: 2048,
            action: None,
            handoff: Handoff::default(),
        }
    }

    fn snapshot(&self, state: &mut Retirement, tid: u32, vm: u64) -> Result<(), P::Blocked> {
        let i = state.shards.trailing_zeros() as usize;
        let queues = self.queues[i].try_enter()?;
        state.shards &= state.shards - 1;
        let mut active = false;
        for (&key, queue) in queues.iter() {
            let Some(waiter) = queue
                .iter()
                .find(|t| t.pi_tid != 0 && t.state() == State::Waiting)
            else {
                continue;
            };
            active = true;
            // A shared backing offset is not a virtual address.
            if matches!(key.0, 0 | 2)
                && key.1 == vm
                && waiter.pi_owner.load(Ordering::Relaxed) == tid
            {
                state.owned.push(key);
            }
        }
        if !active {
            self.pi_shards.fetch_and(!(1 << i), Ordering::Relaxed);
        }
        state.owned.reverse();
        Ok(())
    }

    /// Advance the list cursor before running an action. Never reread an
    /// accepted link, redo OWNER_DIED, or clear a reused TID after a wait.
    pub fn retire<M: Words>(
        &self,
        state: &mut Retirement,
        memory: &mut M,
        tid: u32,
        vm: u64,
        mut clear_tid: impl FnMut(&mut M) -> Result<Option<u64>, M::Error>,
        mut publish: impl FnMut(Selection<P>),
    ) -> Result<(), M::Error>
    where
        P::Blocked: Contention<M::Error>,
    {
        loop {
            if let Some(action) = state.action {
                let result =
                    self.release_action(action, &mut state.handoff, memory, tid, vm, &mut publish);
                match result {
                    Ok(next) => state.action = next,
                    Err(error) if M::retry(&error) => return Err(error),
                    Err(_) => {
                        state.handoff = Handoff::default();
                        state.action = None;
                    }
                }
                continue;
            }
            match state.step {
                Step::Snapshot => {
                    if let Some(key) = state.owned.pop() {
                        state.action = Some(Action::Transfer(key, key.2, true));
                    } else if state.shards != 0 {
                        self.snapshot(state, tid, vm).map_err(Contention::suspend)?;
                    } else {
                        state.step = if state.head == 0 {
                            Step::Clear
                        } else {
                            Step::Header
                        };
                    }
                }
                Step::Header => match memory.read::<24>(state.head) {
                    Ok(header) => {
                        state.next = u64::from_le_bytes(header[..8].try_into().unwrap());
                        state.offset = i64::from_le_bytes(header[8..16].try_into().unwrap());
                        state.pending = u64::from_le_bytes(header[16..].try_into().unwrap());
                        state.step = Step::List;
                    }
                    Err(error) if M::retry(&error) => return Err(error),
                    Err(_) => state.step = Step::Clear,
                },
                Step::List => {
                    let link = state.next & !1;
                    let entry = if link != 0 && link != state.head && state.remaining != 0 {
                        let next = match memory.read::<8>(link) {
                            Ok(next) => u64::from_le_bytes(next),
                            Err(error) if M::retry(&error) => return Err(error),
                            Err(_) => {
                                state.next = 0;
                                continue;
                            }
                        };
                        state.remaining -= 1;
                        let entry = core::mem::replace(&mut state.next, next);
                        if link == state.pending & !1 {
                            continue;
                        }
                        entry
                    } else {
                        state.step = Step::Clear;
                        if state.pending & !1 == 0 {
                            continue;
                        }
                        state.pending
                    };
                    let address = (entry & !1).wrapping_add_signed(state.offset);
                    if address & 3 == 0 {
                        state.action = Some(if entry & 1 == 0 {
                            Action::Owner(address)
                        } else {
                            Action::Resolve(address, true)
                        });
                    }
                }
                Step::Clear => {
                    match clear_tid(memory) {
                        Ok(address) => state.action = address.map(|a| Action::Resolve(a, false)),
                        Err(error) if M::retry(&error) => return Err(error),
                        Err(_) => {}
                    }
                    state.step = Step::Done;
                }
                Step::Done => return Ok(()),
            }
        }
    }

    fn release_action<M: Words>(
        &self,
        action: Action,
        handoff: &mut Handoff,
        memory: &mut M,
        tid: u32,
        vm: u64,
        publish: &mut impl FnMut(Selection<P>),
    ) -> Result<Option<Action>, M::Error>
    where
        P::Blocked: Contention<M::Error>,
    {
        match action {
            Action::Owner(address) => loop {
                let word = u32::from_le_bytes(memory.read(address)?);
                if word & 0x3fff_ffff != tid {
                    break;
                }
                let next = (word & 0x8000_0000) | 0x4000_0000;
                if memory.compare_exchange(address, word, next)? == word {
                    return Ok((word & 0x8000_0000 != 0).then_some(Action::Resolve(address, false)));
                }
            },
            Action::Resolve(address, pi) => {
                let key = memory.key(vm, address)?;
                return Ok(Some(if pi {
                    Action::Transfer(key, address, false)
                } else {
                    Action::Wake(key)
                }));
            }
            Action::Wake(key) => publish(
                self.wake_local(key, 1, u32::MAX)
                    .map_err(Contention::suspend)?,
            ),
            Action::Transfer(key, address, snapshot) => {
                let reason = if snapshot {
                    PiRelease::WaiterSnapshot
                } else {
                    PiRelease::RobustEntry
                };
                let selection = Table::pi_release(
                    self.queues[shard(key)].enter()?,
                    key,
                    memory,
                    address,
                    tid,
                    reason,
                    handoff,
                )?;
                publish(selection);
            }
        }
        Ok(None)
    }
}
