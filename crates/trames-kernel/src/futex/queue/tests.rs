// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use crate::futex::{resolve_key, WaitWord};
use core::cell::RefCell;

// Single-thread adapter forces a borrow failure on accidental recursive lock
// acquisition. The kernel does not require a hosted mutex or a Send executor.
struct Local;
impl Platform for Local {
    type Target = u32;
    type Blocked = core::convert::Infallible;
    type TicketLock<T> = RefCell<T>;
    type Mutex<T> = RefCell<T>;
}
const A: Key = (0, 1, 0x1000);
const B: Key = (0, 1, 0x1004);
const C: Key = (0, 1, 0x1100);

#[test]
fn empty_wake_does_not_acquire_bucket_after_every_removal_path() {
    let table: Arc<Table<Local>> = Arc::default();
    let empty = |key| {
        let _held = table.queues[shard(key)].guard();
        // A second borrow of this RefCell would panic.
        let effect = table
            .wake_regular(key, 1, 1, core::convert::identity)
            .unwrap();
        assert!(effect.tickets.is_empty());
        assert!(table.wake_local(key, 1, 1).unwrap().tickets.is_empty());
    };
    empty(A);
    assert!(table.wait_target(A, 1, 1, None, || Err(11)).is_err());
    empty(A);
    assert!(table.wait_vector(&[A, B], 1, None, || Err(11)).is_err());
    empty(A);
    empty(B);
    let wait = table
        .wait_target(A, 1, 1, None, || Ok::<_, u32>(()))
        .unwrap();
    let moved = table.requeue(A, B, 0, 1, || Ok(()), |e| e).unwrap();
    assert_eq!(moved.moved, 1);
    empty(A);
    assert_eq!(
        table
            .wake_regular(B, 1, 1, core::convert::identity)
            .unwrap()
            .tickets
            .len(),
        1
    );
    assert!(wait.woken());
    empty(B);
    let wait = table
        .wait_vector(&[A, B, C], 1, None, || Ok::<_, u32>(()))
        .unwrap();
    assert_eq!(table.wake_local(C, 1, 1).unwrap().tickets.len(), 1);
    assert_eq!(wait.value(), 2);
    drop(wait);
    empty(A);
    empty(B);
    let wait = table
        .wait_target(A, 1, 1, None, || Ok::<_, u32>(()))
        .unwrap();
    assert!(wait.timeout());
    wait.cancel();
    empty(A);
}

#[test]
fn concurrent_compare_and_wake_cannot_both_miss() {
    extern crate std;
    use std::sync::Barrier;
    let gate = Barrier::new(2);
    let word = AtomicU32::new(0);
    let table: Arc<Table<Hosted<u32>>> = Arc::default();
    std::thread::scope(|threads| {
        threads.spawn(|| {
            for _ in 0..2048 {
                gate.wait();
                word.store(1, Ordering::Relaxed);
                drop(
                    table
                        .wake_regular(A, 1, 1, core::convert::identity)
                        .unwrap(),
                );
                gate.wait();
            }
        });
        let mut missed = false;
        for i in 0..2048 {
            word.store(0, Ordering::Relaxed);
            gate.wait();
            let compare = || (word.load(Ordering::Relaxed) == 0).then_some(()).ok_or(11);
            let result = if i % 2 == 0 {
                table.wait_target(A, 1, 1, None, compare)
            } else {
                table.wait_vector(&[B, A], 1, None, compare)
            };
            gate.wait();
            if let Ok(wait) = result {
                missed |= !wait.woken() || wait.value() != i % 2;
            }
        }
        assert!(!missed);
    });
    assert!(table.is_empty());
}

#[test]
fn keys_preserve_private_scope_shared_aliases_and_pending_faults() {
    let tagged = if cfg!(feature = "guest-amd64") {
        0x1000u64
    } else {
        0xab00_0000_0000_1000
    };
    let limit = 1 << 48;
    assert_eq!(resolve_key(1, tagged, true, |_| panic!(), || 14), Ok(A));
    assert_eq!(
        resolve_key(
            2,
            tagged,
            false,
            |a| {
                assert_eq!(a, A.2);
                Ok(Some(B))
            },
            || 14
        ),
        Ok(B)
    );
    assert_eq!(
        resolve_key(2, tagged, false, |_| Ok(None), || 14),
        Ok((2, 2, A.2))
    );
    assert_eq!(resolve_key(1, limit, false, |_| panic!(), || 14), Err(14));
    assert_eq!(resolve_key(1, tagged, false, |_| Err(77), || 14), Err(77));
    let mut word = [0; 24];
    word[0] = 9;
    word[8..16].copy_from_slice(&tagged.to_le_bytes());
    word[16] = 0x82;
    assert_eq!(
        WaitWord::decode(word),
        Ok(WaitWord {
            address: tagged,
            value: 9,
            flags: 0x82
        })
    );
    for offset in [4, 17, 20] {
        word[offset] = 1;
        assert_eq!(WaitWord::decode(word), Err(22));
        word[offset] = 0;
    }
}

#[test]
fn resume_preserves_a_winning_index_and_defers_only_bucket_cleanup() {
    let table: Arc<Table<Local>> = Arc::default();
    let single = table
        .wait_target(A, 1, 1, None, || Ok::<_, u32>(()))
        .unwrap();
    assert_eq!(
        table
            .wake_regular(A, 1, 1, core::convert::identity)
            .unwrap()
            .tickets
            .len(),
        1
    );
    assert_eq!(single.complete(Resume::Wake, |_| panic!()), 0);
    for winner in [false, true] {
        let wait = table
            .wait_vector(&[A, B], 3, None, || Ok::<_, u32>(()))
            .unwrap();
        if winner {
            assert_eq!(
                table
                    .wake_regular(B, 1, 1, core::convert::identity)
                    .unwrap()
                    .tickets
                    .len(),
                1
            );
        }
        let mut retired = None;
        let value = wait.complete(Resume::Deadline, |wait| retired = Some(wait));
        assert_eq!(value, if winner { 1 } else { 0u64.wrapping_sub(110) });
        assert!(retired.is_some() && !table.is_empty());
        assert!(table
            .wake_regular(A, 1, 1, core::convert::identity)
            .unwrap()
            .tickets
            .is_empty());
        drop(retired);
        assert!(table.is_empty());
    }
}

#[test]
fn waitv_routes_a_requeued_member_once_to_the_latest_target() {
    let table: Arc<Table<Local>> = Arc::default();
    assert_eq!(shard(A), shard(C));
    assert_ne!(shard(A), shard(B));
    let wait = table
        .wait_vector(&[A, B, A], 9, None, || Ok::<_, u32>(()))
        .unwrap();
    let target = Arc::new(8);
    wait.ticket.bind(Arc::downgrade(&target));
    let moved = table.requeue(B, C, 0, 1, || Ok(()), |n| n).unwrap();
    assert_eq!(moved.moved, 1);
    let Batch::One(winner) = table
        .wake_regular(C, 1, 1, core::convert::identity)
        .unwrap()
        .tickets
    else {
        panic!("one inline waitv winner")
    };
    let (ticket, destination) = winner.delivery().unwrap();
    assert!(Arc::ptr_eq(&ticket, &wait.ticket));
    assert!(Arc::ptr_eq(&target, &destination.unwrap()));
    assert_eq!(wait.value(), 1);
    assert!(!wait.timeout());
    assert!(table
        .wake_regular(A, 3, 1, core::convert::identity)
        .unwrap()
        .tickets
        .is_empty());
    drop(wait);
    assert!(table.is_empty());
}

#[test]
fn compare_failure_and_wake_op_respect_same_and_distinct_buckets() {
    for (a, b) in [(B, A), (A, B), (A, C), (A, A)] {
        let table: Arc<Table<Local>> = Arc::default();
        let wait = |k, id| {
            table
                .wait_target(k, id, 1, None, || Ok::<_, u32>(()))
                .unwrap()
        };
        let one = wait(a, 1);
        let two = wait(b, 2);
        assert!(matches!(
            table.requeue(a, b, 1, 1, || Err(11), |n| n),
            Err(11)
        ));
        assert!(matches!(
            table.wake_op(a, b, [1, 1], || Err(14), |n| n),
            Err(14)
        ));
        assert!(!one.woken() && !two.woken());
        let result = table.wake_op(a, b, [1, 1], || Ok(true), |n| n).unwrap();
        assert_eq!(
            result.tickets.iter().map(|t| t.pid).collect::<Vec<_>>(),
            [1, 2]
        );
        assert!(table.is_empty());
    }
}

#[derive(Default)]
struct Word {
    value: u32,
    cancel_during_transfer: Option<Arc<Wait<Local>>>,
    fault: bool,
    delay_after_cancel: bool,
}
impl Words for Word {
    fn retry(error: &u32) -> bool {
        *error == 14 || *error == u32::MAX
    }
    type Error = u32;
    fn error(n: u32) -> u32 {
        n
    }
    fn read<const N: usize>(&self, _: u64) -> Result<[u8; N], u32> {
        if self.fault {
            return Err(14);
        }
        Ok(self.value.to_le_bytes().as_slice().try_into().unwrap())
    }
    fn compare_exchange(&mut self, _: u64, expected: u32, next: u32) -> Result<u32, u32> {
        let old = self.value;
        if old == expected {
            self.value = next;
            if let Some(wait) = self.cancel_during_transfer.take() {
                assert!(wait.timeout());
                self.fault = self.delay_after_cancel;
            }
        }
        Ok(old)
    }
    fn fence(&mut self, _: Ordering) {}
    fn key(&self, _: u64, _: u64) -> Result<Key, u32> {
        Ok(A)
    }
}

#[test]
fn one_wake_skips_expired_and_masked_waiters_and_keeps_rejected_delivery() {
    let table: Arc<Table<Local>> = Arc::default();
    let target = Arc::new(7);
    let add = |pid, bits| {
        table
            .wait_target(A, pid, bits, Some(Arc::downgrade(&target)), || {
                Ok::<_, u32>(())
            })
            .unwrap()
    };
    let expired = add(1, 1);
    assert!(expired.timeout());
    let masked = add(2, 2);
    let first = add(3, 1);
    let last = add(4, 1);
    let selection = table
        .wake_regular(A, 1, 1, core::convert::identity)
        .unwrap();
    assert!(matches!(selection.tickets, Batch::One(_)));
    let (effect, rejected) = selection.dispatch(
        |dest, ticket| {
            assert_eq!((*dest, ticket.pid), (7, 3));
            assert!(!table.is_empty());
            false
        },
        |_, _| unreachable!(),
    );
    assert_eq!(effect.total(), 1);
    assert_eq!(rejected.len(), 1);
    assert!(Arc::ptr_eq(&rejected[0], &first.ticket));
    assert!(first.woken() && !masked.woken() && !last.woken());
    let next = table
        .wake_regular(A, 1, 3, core::convert::identity)
        .unwrap();
    assert_eq!(next.tickets[0].pid, 2);
    assert_eq!(
        table
            .wake_regular(A, 1, 1, core::convert::identity)
            .unwrap()
            .tickets[0]
            .pid,
        4
    );
    drop(expired);
    assert!(table.is_empty());
}

#[test]
fn pi_hint_does_not_reject_an_unrelated_key_in_the_same_bucket() {
    let table: Arc<Table<Local>> = Arc::default();
    assert_eq!(shard(A), shard(C));
    let mut word = Word {
        value: 1,
        ..Default::default()
    };
    let pi = table
        .pi_lock(A, &mut word, A.2, 2, 2, None, false)
        .unwrap()
        .unwrap();
    let other = table
        .wait_target(C, 3, 1, None, || Ok::<_, u32>(()))
        .unwrap();
    assert!(matches!(
        table.wake_regular(A, 1, 1, core::convert::identity),
        Err(22)
    ));
    assert_eq!(
        table
            .wake_regular(C, 1, 1, core::convert::identity)
            .unwrap()
            .tickets[0]
            .pid,
        3
    );
    assert!(other.woken() && !pi.woken());
    assert!(pi.timeout());
    drop(pi);
    let first = table
        .wait_target(A, 4, 1, None, || Ok::<_, u32>(()))
        .unwrap();
    assert_eq!(
        table
            .wake_regular(A, 1, 1, core::convert::identity)
            .unwrap()
            .tickets[0]
            .pid,
        4
    );
    assert!(first.woken() && table.is_empty());
}

#[test]
fn pi_faults_leave_no_bucket_and_timeout_retries_the_owner_transfer() {
    let table: Arc<Table<Local>> = Arc::default();
    let mut word = Word {
        fault: true,
        ..Default::default()
    };
    let lock = |memory: &mut Word, tid| table.pi_lock(A, memory, A.2, tid, tid, None, false);
    assert!(matches!(lock(&mut word, 1), Err(14)));
    assert!(table.is_empty());
    word.fault = false;
    assert!(lock(&mut word, 1).unwrap().is_none());
    let two = lock(&mut word, 2).unwrap().unwrap();
    let three = lock(&mut word, 3).unwrap().unwrap();
    assert!(matches!(
        table.wake_regular(A, 1, 1, core::convert::identity),
        Err(22)
    ));
    assert!(matches!(
        table.requeue(B, A, 1, 1, || panic!(), |n| n),
        Err(22)
    ));
    word.cancel_during_transfer = Some(two.clone());
    let handoff = table
        .pi_unlock(A, &mut word, A.2, 1, &mut Handoff::default())
        .unwrap();
    assert_eq!(handoff.tickets.len(), 1);
    assert_eq!(handoff.tickets[0].pid, 3);
    assert_eq!(word.value, 0x8000_0003);
    assert_eq!(two.ticket.state(), State::TimedOut);
    assert!(three.woken());
    assert!(table.is_empty());
}

#[test]
fn exiting_pi_owner_wakes_after_unlock_and_preserves_owner_died() {
    let table: Arc<Table<Local>> = Arc::default();
    let mut word = Word {
        value: 1,
        ..Default::default()
    };
    let wait = table
        .pi_lock(A, &mut word, A.2, 2, 2, None, false)
        .unwrap()
        .unwrap();
    let mut wakes = 0;
    table
        .retire(
            &mut table.retirement(0),
            &mut word,
            1,
            A.1,
            |_| Ok(None),
            |result| {
                assert!(table.is_empty());
                wakes += result.tickets.len();
            },
        )
        .unwrap();
    assert_eq!(wakes, 1);
    assert!(wait.woken());
    assert_eq!(word.value, 0xc000_0002);
}

#[test]
fn same_target_broadcast_reuses_selection_and_allows_immediate_rebinding() {
    let table: Arc<Table<Local>> = Arc::default();
    let target = Arc::new(10);
    let waits: Vec<_> = (1..=128)
        .map(|pid| {
            table
                .wait_target(A, pid, 1, Some(Arc::downgrade(&target)), || Ok::<_, ()>(()))
                .unwrap()
        })
        .collect();
    let selected = table
        .wake_regular(A, 128, 1, core::convert::identity)
        .unwrap();
    let buffer = selected.tickets.as_ptr();
    let mut callbacks = 0;
    let (effect, unbound) = selected.dispatch(
        |_, _| unreachable!(),
        |t, tickets| {
            callbacks += 1;
            assert_eq!(*t, 10);
            assert!(table.is_empty());
            assert_eq!(tickets.as_ptr(), buffer);
            assert!(tickets.iter().map(|ticket| ticket.pid).eq(1..=128));
            for ticket in tickets {
                ticket.bind(Arc::downgrade(&target));
            }
            Vec::new()
        },
    );
    assert_eq!(callbacks, 1);
    assert_eq!(
        effect,
        Effect {
            woken: 128,
            moved: 0
        }
    );
    assert!(unbound.is_empty());
    drop(waits);
}

#[test]
fn dispatch_routes_by_identity_in_original_order_and_returns_unaccepted_tickets_once() {
    let table: Arc<Table<Local>> = Arc::default();
    // Equal values in distinct allocations must not merge destinations.
    let targets: Vec<_> = (0..32).map(|_| Arc::new(99)).collect();
    let expired = Arc::new(0);
    let waits: Vec<_> = (0..66)
        .map(|pid| {
            let target = match pid {
                64 => None,
                65 => Some(Arc::downgrade(&expired)),
                _ => Some(Arc::downgrade(&targets[pid as usize % 32])),
            };
            table
                .wait_target(A, pid, 1, target, || Ok::<_, ()>(()))
                .unwrap()
        })
        .collect();
    drop(expired);
    let mut index = 0;
    let (effect, unbound) = table
        .wake_regular(A, 100, 1, core::convert::identity)
        .unwrap()
        .dispatch(
            |_, _| unreachable!(),
            |target, tickets| {
                assert!(core::ptr::eq(target, targets[index].as_ref()));
                assert!(tickets
                    .iter()
                    .map(|t| t.pid)
                    .eq([index as u32, index as u32 + 32]));
                index += 1;
                if index == 3 {
                    alloc::vec![tickets[1].clone()]
                } else {
                    Vec::new()
                }
            },
        );
    assert_eq!(index, 32);
    assert!(unbound.iter().map(|t| t.pid).eq([64, 65, 34]));
    assert_eq!(effect.total(), 66);
    drop(waits);
    assert!(table.is_empty());
}

#[cfg(feature = "guest-amd64")]
#[test]
fn invalid_amd64_wake_cannot_alias_a_private_waiter() {
    let table: Arc<Table<Local>> = Arc::default();
    let wait = table
        .wait_target(A, 9, 1, None, || Ok::<_, ()>(()))
        .unwrap();
    for bad in [0xab00_0000_0000_1000, (1u64 << 47) - 4096, u64::MAX - 3] {
        let result = resolve_key(1, bad, true, |_| panic!(), || 14u32)
            .and_then(|key| table.wake_regular(key, 1, 1, core::convert::identity));
        assert!(!wait.woken(), "aliased private wait at {bad:#x}");
        assert!(matches!(result, Err(14)));
    }
    assert_eq!(
        table
            .wake_regular(A, 1, 1, core::convert::identity)
            .unwrap()
            .tickets
            .len(),
        1
    );
}

#[test]
fn futex2_reuses_only_accepted_input_and_resolves_live_keys_on_resume() {
    use crate::{
        futex::entry::{Access, Call, Ready},
        user_access::Failure,
    };
    use core::cell::Cell;
    struct Input {
        step: Cell<u8>,
        record_reads: Cell<u8>,
        key: Cell<Key>,
    }
    impl Access for Input {
        type Fault = u64;
        fn read(&self, at: u64, out: &mut [u8]) -> Result<(), Failure<u64>> {
            out.fill(0);
            match (at, out.len()) {
                (0x1ff8, 8) => {
                    assert_eq!(self.step.replace(1), 0);
                    out[0] = 9;
                }
                (0x2000, 8) if self.step.replace(2) == 1 => return Err(Failure::Page(at)),
                (0x2000, 8) => out[0] = 7,
                (0x2ff8, 8) => {
                    self.record_reads.set(self.record_reads.get() + 1);
                    out[0] = 11;
                }
                (0x3000, 16) => {
                    out[..8].copy_from_slice(&0x4000u64.to_le_bytes());
                    out[8] = 2;
                }
                (0x4000, 4) if self.key.get() == A => return Err(Failure::Page(at)),
                (0x4000, 4) => out[0] = 11,
                _ => panic!("unexpected read {at:#x}"),
            }
            Ok(())
        }
        fn shared_key(&self, at: u64) -> Result<Option<Key>, Failure<u64>> {
            assert_eq!(at, 0x4000);
            Ok(Some(self.key.get()))
        }
    }
    let table: Arc<Table<Yielding>> = Arc::default();
    let memory = Input {
        step: Cell::new(0),
        record_reads: Cell::new(0),
        key: Cell::new(A),
    };
    let mut call = Call::new(449, [0x2ff8, 1, 0, 0x1ff8, 1, 0]);
    let mut resume = || {
        call.progress(&table, &memory, (1, 3), None, |realtime, duration| {
            assert!(!realtime);
            assert_eq!(duration, core::time::Duration::new(9, 7));
            assert_eq!(memory.record_reads.get(), 0);
            Ok(18)
        })
    };
    assert!(matches!(resume(), Err(Failure::Page(0x2000))));
    assert!(matches!(resume(), Err(Failure::Page(0x4000))));
    assert!(table.is_empty());
    memory.key.set(B);
    let held = table.queues[shard(B)].guard();
    assert!(matches!(resume(), Err(Failure::Page(BUSY))));
    drop(held);
    let Ok(Ready::Wait(wait, Some(18))) = resume() else {
        panic!("missing timed wait")
    };
    assert_eq!(memory.record_reads.get(), 1);
    assert!(table
        .wake_regular(A, 1, 1, core::convert::identity)
        .unwrap()
        .tickets
        .is_empty());
    assert_eq!(
        table
            .wake_regular(B, 1, 1, core::convert::identity)
            .unwrap()
            .tickets
            .len(),
        1
    );
    assert!(wait.woken());
}

#[test]
fn futex2_requeue_preserves_ticket_and_rechecks_the_source_word() {
    use crate::{
        futex::entry::{Access, Call, Ready},
        user_access::Failure,
    };
    struct Words(u8);
    impl Access for Words {
        type Fault = ();
        fn read(&self, at: u64, out: &mut [u8]) -> Result<(), Failure<()>> {
            out.fill(0);
            match (at, out.len()) {
                (0x2000 | 0x2018, 24) => {
                    let addr = if at == 0x2000 { A.2 } else { B.2 };
                    out[8..16].copy_from_slice(&addr.to_le_bytes());
                    out[16] = 130;
                }
                (0x1000, 4) => out[0] = self.0,
                _ => panic!("unexpected word"),
            }
            Ok(())
        }
        fn shared_key(&self, _: u64) -> Result<Option<Key>, Failure<()>> {
            unreachable!()
        }
    }
    let table: Arc<Table<Local>> = Arc::default();
    let run = |number, args, value| {
        Call::<()>::new(number, args).progress(
            &table,
            &Words(value),
            (1, 2),
            None,
            |_, _| unreachable!(),
        )
    };
    let Ok(Ready::Wait(wait, None)) = run(455, [A.2, 0, 1, 130, 0, 0], 0) else {
        panic!("wait")
    };
    let args = [0x2000, 0, 0, 1, 0, 0];
    assert!(matches!(run(456, args, 1), Err(Failure::Error(11))));
    assert_eq!(wait.ticket.key(), A);
    assert!(matches!(run(456,args,0),Ok(Ready::Queue(s)) if s.moved==1));
    assert_eq!(wait.ticket.key(), B);
    let Ok(Ready::Queue(s)) = run(454, [B.2, 1, 1, 130, 0, 0], 0) else {
        panic!("wake")
    };
    assert_eq!(s.tickets.len(), 1);
    assert!(Arc::ptr_eq(&s.tickets[0], &wait.ticket));
}

#[test]
fn legacy_page_wait_retains_the_deadline_and_wake_op_commits_once() {
    use crate::{
        futex::entry::{
            legacy::{Modify, Update},
            Access, Call, Ready,
        },
        user_access::Failure,
    };
    use core::{cell::Cell, time::Duration};
    #[derive(Default)]
    struct Memory {
        reads: Cell<u32>,
        updates: u32,
        value: u32,
    }
    impl Access for Memory {
        type Fault = u64;
        fn read(&self, at: u64, bytes: &mut [u8]) -> Result<(), Failure<u64>> {
            self.reads.set(self.reads.get() + 1);
            match (self.reads.get(), at, bytes.len()) {
                (1, 0x2ff8, 8) => bytes.copy_from_slice(&3u64.to_le_bytes()),
                (2, 0x3000, 8) | (4, 0x1000, 4) => return Err(Failure::Page(at)),
                (3, 0x3000, 8) | (5, 0x1000, 4) => bytes.fill(0),
                _ => panic!("unexpected repeat of {at:#x}"),
            }
            Ok(())
        }
        fn shared_key(&self, _: u64) -> Result<Option<Key>, Failure<u64>> {
            unreachable!()
        }
    }
    impl Modify for Memory {
        fn update(&mut self, at: u64, op: Update) -> Result<u32, Failure<u64>> {
            assert_eq!(at, B.2);
            assert!(matches!(op, Update::Add(1)));
            self.updates += 1;
            if self.updates == 1 {
                return Err(Failure::Page(at));
            }
            self.value += 1;
            Ok(self.value - 1)
        }
    }
    let table: Arc<Table<Yielding>> = Arc::default();
    let mut memory = Memory::default();
    let mut call = Call::new(98, [A.2, 128, 0, 0x2ff8, 0, 0]);
    let mut run = || {
        call.legacy_wait(&table, &memory, (1, 1), None, |timeout| {
            assert_eq!(
                timeout,
                crate::futex::Timeout::Relative(Duration::from_secs(3))
            );
            assert_eq!(memory.reads.get(), 3);
            Ok(9)
        })
    };
    assert!(matches!(run(), Err(Failure::Page(0x3000))));
    let held = table.queues[shard(A)].guard();
    assert!(matches!(run(), Err(Failure::Page(BUSY))));
    drop(held);
    assert!(matches!(run(), Err(Failure::Page(0x1000))));
    assert!(table.is_empty());
    let Ok(Ready::Wait(wait, Some(9))) = run() else {
        panic!("deadline was lost")
    };
    let other = table
        .wait_target(B, 2, 1, None, || Ok::<_, u32>(()))
        .unwrap();
    let wake = Call::<()>::new(98, [A.2, 133, 0, 0, B.2, 0x10001000]);
    let held = table.queues[shard(A).max(shard(B))].guard();
    assert!(matches!(
        wake.legacy_queue(&table, &mut memory, 1),
        Err(Failure::Page(BUSY))
    ));
    assert_eq!(memory.updates, 0);
    drop(held);
    assert!(matches!(
        wake.legacy_queue(&table, &mut memory, 1),
        Err(Failure::Page(0x1004))
    ));
    assert!(!wait.woken() && !other.woken());
    assert_eq!(memory.value, 0);
    assert!(
        matches!(wake.legacy_queue(&table,&mut memory,1),Ok(Ready::Queue(s)) if s.tickets.len()==2)
    );
    assert_eq!(memory.value, 1);
    assert!(wait.woken() && other.woken());
    assert!(table.is_empty());
}

#[test]
fn pi_handoff_survives_a_fault_after_the_first_candidate_times_out() {
    let table: Arc<Table<Local>> = Arc::default();
    let mut word = Word {
        value: 1,
        delay_after_cancel: true,
        ..Default::default()
    };
    let lock = |memory: &mut Word, tid| {
        table
            .pi_lock(A, memory, A.2, tid, tid, None, false)
            .unwrap()
            .unwrap()
    };
    let two = lock(&mut word, 2);
    let three = lock(&mut word, 3);
    word.cancel_during_transfer = Some(two.clone());
    let mut transfer = Handoff::default();
    assert!(matches!(
        table.pi_unlock(A, &mut word, A.2, 1, &mut transfer),
        Err(14)
    ));
    assert_eq!(two.ticket.state(), State::TimedOut);
    assert_eq!(three.ticket.state(), State::Waiting);
    assert_eq!(word.value, 0x8000_0002);
    word.fault = false;
    assert!(matches!(
        table.pi_unlock(B, &mut word, B.2, 1, &mut transfer),
        Err(1)
    ));
    assert!(matches!(
        table.pi_unlock(A, &mut word, A.2, 4, &mut transfer),
        Err(1)
    ));
    word.value = 0xc000_0002;
    assert!(matches!(
        table.pi_unlock(A, &mut word, A.2, 1, &mut transfer),
        Err(1)
    ));
    assert_eq!(three.ticket.state(), State::Waiting);
    word.value = 0x8000_0002;
    let handoff = table
        .pi_unlock(A, &mut word, A.2, 1, &mut transfer)
        .expect("resume original unlock after page-in");
    assert_eq!(handoff.tickets.len(), 1);
    assert!(Arc::ptr_eq(&handoff.tickets[0], &three.ticket));
    assert_eq!(word.value, 0x8000_0003);
    assert!(table.is_empty());
}

#[test]
fn absolute_bitset_deadline_does_not_move_when_preempted_during_conversion() {
    use crate::{
        futex::entry::{Access, Call, Ready},
        user_access::Failure,
    };
    use core::time::Duration;
    struct Memory;
    impl Access for Memory {
        type Fault = ();
        fn read(&self, at: u64, bytes: &mut [u8]) -> Result<(), Failure<()>> {
            match (at, bytes.len()) {
                (0x2000, 16) => bytes.copy_from_slice(&5u128.to_le_bytes()),
                (0x1000, 4) => bytes.fill(0),
                _ => unreachable!(),
            }
            Ok(())
        }
        fn shared_key(&self, _: u64) -> Result<Option<Key>, Failure<()>> {
            unreachable!()
        }
    }
    let table: Arc<Table<Local>> = Arc::default();
    let mut call = Call::new(98, [A.2, 137, 0, 0x2000, 0, 1]);
    let epoch = Duration::from_secs(100);
    let expected = epoch + Duration::from_secs(5);
    // Guest time is 2 s at import and 3 s when the executor next runs.
    let Ok(Ready::Wait(_wait, Some(deadline))) =
        call.legacy_wait(&table, &Memory, (1, 1), None, |timeout| {
            timeout.resolve(
                || epoch,
                || epoch + Duration::from_secs(3),
                || unreachable!(),
                Duration::checked_add,
            )
        })
    else {
        panic!("missing deadline")
    };
    assert_eq!(deadline, expected);
}

#[test]
fn returning_owner_and_remote_dispatch_partition_all_committed_wakes() {
    let table: Arc<Table<Local>> = Arc::default();
    let target = Arc::new(1);
    let local = table
        .wait_vector(
            &[A, B],
            7,
            Some(Arc::downgrade(&target)),
            || Ok::<_, ()>(()),
        )
        .unwrap();
    let normal = table
        .wait_target(B, 8, 1, Some(Arc::downgrade(&target)), || Ok::<_, ()>(()))
        .unwrap();
    assert!(local.ticket.begin_return());
    assert_eq!(local.ticket.state(), State::Waiting);
    assert!(!local.ticket.begin_return());
    assert!(normal.ticket.begin_return());
    assert!(!normal.ticket.end_return());
    let selected = table.requeue(B, C, 0, 2, || Ok(()), |n| n).unwrap();
    assert_eq!(selected.moved, 2);
    let selected = table
        .wake_regular(C, 2, 1, core::convert::identity)
        .unwrap();
    assert!(local.ticket.end_return());
    assert_eq!(local.interrupt(), Ok(1));
    assert!(!local.timeout());
    // Even if the old selector runs after a new wait at this PID/key, it
    // must not wake that new registration or ask its scheduler to do so.
    let replacement = table
        .wait_target(C, 7, 1, None, || Ok::<_, ()>(()))
        .unwrap();
    let mut notified = Vec::new();
    let (effect, rejected) = selected.dispatch(
        |_, _| unreachable!(),
        |_, winners| {
            notified.extend(winners.iter().map(|t| t.pid));
            Vec::new()
        },
    );
    assert_eq!(effect.woken, 2);
    assert_eq!(notified, [8]);
    assert!(rejected.is_empty());
    assert!(!replacement.woken());
    assert_eq!(normal.interrupt(), Ok(0));
    assert!(!normal.ticket.begin_return());
    assert!(replacement.ticket.begin_return());
    assert!(replacement.timeout());
    assert!(!replacement.ticket.end_return());
    assert_eq!(replacement.interrupt(), Err(110));
    assert!(table.is_empty());
}

#[test]
fn a_selector_racing_the_final_return_has_exactly_one_delivery_owner() {
    extern crate std;
    use std::sync::Barrier;
    let table: Arc<Table<Hosted<u32>>> = Arc::default();
    let gate = Barrier::new(2);
    let target = Arc::new(4);
    let mut dispatched = [false; 2048];
    let mut received = [false; 2048];
    std::thread::scope(|workers| {
        workers.spawn(|| {
            for delivery in &mut dispatched {
                gate.wait();
                let selected = table
                    .wake_regular(A, 1, 1, core::convert::identity)
                    .unwrap();
                let _ = selected.dispatch(
                    |_, _| {
                        *delivery = true;
                        true
                    },
                    |_, _| unreachable!(),
                );
                gate.wait();
            }
        });
        for delivery in &mut received {
            let wait = table
                .wait_target(A, 1, 1, Some(Arc::downgrade(&target)), || Ok::<_, ()>(()))
                .unwrap();
            assert!(wait.ticket.begin_return());
            gate.wait();
            *delivery = wait.ticket.end_return();
            gate.wait();
        }
    });
    assert!(received
        .into_iter()
        .zip(dispatched)
        .all(|(local, remote)| local != remote));
    assert!(table.is_empty());
}

// Run the former fixed-slot board's ordering checks against the actual
// kernel table. The wake limit belongs to the caller, never to a bucket.
#[test]
fn fifo_masks_and_cancellation_across_multiple_wake_batches() {
    let table: Arc<Table<Local>> = Arc::default();
    let mut waits: Vec<Arc<Wait<Local>>> = Vec::new();
    for i in 0..13 {
        waits.push(
            table
                .wait_target(A, i, 1 + i % 2, None, || Ok::<_, u32>(()))
                .unwrap(),
        );
        if i == 7 {
            waits[0].cancel();
            waits[6].cancel();
        }
    }
    for (limit, bits, expected) in [
        (4, 1, &[2, 4, 8, 10][..]),
        (9, 1, &[12]),
        (2, 3, &[1, 3]),
        (9, 3, &[5, 7, 9, 11]),
        (9, 3, &[]),
    ] {
        let winners = table
            .wake_regular(A, limit, bits, core::convert::identity)
            .unwrap()
            .tickets;
        assert!(winners.iter().map(|t| t.pid).eq(expected.iter().copied()));
    }
    assert!(table.is_empty());
}

#[test]
fn collision_mask_fifo_and_recycled_slot() {
    use crate::futex::{entry::legacy::wake_parameters, WaitRequest};
    let table: Arc<Table<Local>> = Arc::default();
    assert_eq!(shard(A), shard(C));
    let register = |key, pid, bits, word: Result<u32, u32>| {
        let req = WaitRequest::parse([0, 9, 3, 0, 0, bits], |_| unreachable!()).unwrap();
        table.wait_target(key, pid, req.bits, None, || {
            req.compare(word?.to_le_bytes())
        })
    };
    assert_eq!(register(A, 1, 1, Ok(4)).err(), Some(11));
    assert_eq!(register(A, 1, 1, Err(14)).err(), Some(14));
    let one = register(A, 1, 2, Ok(3)).unwrap();
    let two = register(C, 2, 1, Ok(3)).unwrap();
    let old = register(A, 3, 3, Ok(3)).unwrap();
    let four = register(A, 4, 1, Ok(3)).unwrap();
    let (limit, bits) = wake_parameters([0, 138, 0, 0, 0, 1]).unwrap();
    let first = table
        .wake_regular(A, limit, bits, core::convert::identity)
        .unwrap();
    assert_eq!(first.tickets.len(), 1);
    assert!(old.woken());
    let new = register(A, 3, 2, Ok(3)).unwrap();
    old.cancel();
    two.cancel();
    assert!(table
        .wake_regular(C, 4, 1, core::convert::identity)
        .unwrap()
        .tickets
        .is_empty());
    let rest = table
        .wake_regular(A, 4, 3, core::convert::identity)
        .unwrap();
    assert!(rest.tickets.iter().map(|t| t.pid).eq([1, 4, 3]));
    assert!(one.woken() && four.woken() && new.woken());
    assert!(table.is_empty());
    assert_eq!(wake_parameters([0, 10, 1, 0, 0, 0]), Err(22));
}

// The holder stays on this test thread. Any synchronous bucket acquisition
// in the contended paths below would trip RefCell's second mutable borrow.
struct Yielding;
#[derive(Debug)]
struct Conflict;
const BUSY: u64 = u64::MAX;
impl Contention<crate::user_access::Failure<u64>> for Conflict {
    fn suspend(self) -> crate::user_access::Failure<u64> {
        crate::user_access::Failure::Page(BUSY)
    }
}
impl Contention<u32> for Conflict {
    fn suspend(self) -> u32 {
        u32::MAX
    }
}
impl Platform for Yielding {
    type Target = u32;
    type Blocked = Conflict;
    type Mutex<T> = RefCell<T>;
    type TicketLock<T> = RefCell<T>;
    fn enter<'a, T: 'a>(
        lock: &'a Self::Mutex<T>,
    ) -> Result<impl DerefMut<Target = T> + 'a, Conflict> {
        lock.try_borrow_mut().map_err(|_| Conflict)
    }
    fn cleanup<'a, T: 'a>(lock: &'a Self::Mutex<T>) -> Option<impl DerefMut<Target = T> + 'a> {
        lock.try_borrow_mut().ok()
    }
}

#[test]
fn busy_shard_releases_every_earlier_bucket_and_cancellation_needs_no_turn() {
    let table: Arc<Table<Yielding>> = Arc::default();
    let (low, high) = if shard(A) < shard(B) { (A, B) } else { (B, A) };
    let wait = table
        .wait_vector(&[low, high, high], 1, None, || Ok::<_, u32>(()))
        .unwrap();
    let survivor = table
        .wait_target(high, 2, 1, None, || Ok::<_, u32>(()))
        .unwrap();
    let held = table.queues[shard(high)].guard();
    assert!(matches!(
        table.wait_vector(&[high, low, low], 3, None, || -> Result<(), u32> {
            panic!()
        }),
        Err(u32::MAX)
    ));
    for (from, to) in [(low, high), (high, low), (high, high)] {
        assert!(matches!(
            table.requeue(from, to, 1, 1, || panic!(), core::convert::identity),
            Err(u32::MAX)
        ));
    }
    assert!(matches!(
        table.wake_regular(high, 1, 1, core::convert::identity),
        Err(u32::MAX)
    ));
    assert!(table.wake_local(high, 1, 1).is_err());
    assert!(wait.timeout());
    drop(wait);
    assert!(!table.queues[shard(low)].may_have_waiters());
    assert!(!survivor.woken());
    drop(held);
    assert_eq!(table.queues[shard(high)].guard()[&high].len(), 1);
    assert_eq!(table.wake_local(high, 1, 1).unwrap().tickets[0].pid, 2);
    assert!(survivor.woken() && table.is_empty());
}

#[test]
fn pending_pi_admission_and_exit_do_not_lose_transfer_or_replay_clear_tid() {
    let table: Arc<Table<Yielding>> = Arc::default();
    let mut word = Word {
        value: 1,
        ..Default::default()
    };
    let held = table.queues[shard(A)].guard();
    assert!(matches!(
        table.pi_lock(A, &mut word, A.2, 2, 2, None, false),
        Err(u32::MAX)
    ));
    assert!(matches!(
        table.pi_unlock(A, &mut word, A.2, 1, &mut Handoff::default()),
        Err(u32::MAX)
    ));
    assert_eq!(word.value, 1);
    drop(held);
    let pi = table
        .pi_lock(A, &mut word, A.2, 2, 2, None, false)
        .unwrap()
        .unwrap();
    let held = table.queues[shard(A)].guard();
    let mut state = table.retirement(0);
    assert_eq!(
        table.retire(&mut state, &mut word, 1, A.1, |_| panic!(), |_| panic!()),
        Err(u32::MAX)
    );
    assert!(!pi.woken());
    drop(held);
    table
        .retire(
            &mut state,
            &mut word,
            1,
            A.1,
            |_| Ok(None),
            |_| assert!(table.is_empty()),
        )
        .unwrap();
    assert!(pi.woken());
    assert_eq!(word.value, 0xc0000002);

    let join = table
        .wait_target(A, 3, 1, None, || Ok::<_, u32>(()))
        .unwrap();
    let mut state = table.retirement(0);
    let mut held = None;
    assert_eq!(
        table.retire(
            &mut state,
            &mut word,
            1,
            A.1,
            |memory| {
                memory.value = 0;
                held = Some(table.queues[shard(A)].guard());
                Ok(Some(A.2))
            },
            |_| panic!()
        ),
        Err(u32::MAX)
    );
    assert!(!join.woken());
    drop(held);
    word.value = 42;
    table
        .retire(
            &mut state,
            &mut word,
            1,
            A.1,
            |_| panic!(),
            |result| assert_eq!(result.tickets.len(), 1),
        )
        .unwrap();
    assert!(join.woken() && table.is_empty());
    assert_eq!(word.value, 42);
}

#[test]
fn owner_death_after_cancelled_pi_cas_resumes_the_exact_word() {
    let table: Arc<Table<Local>> = Arc::default();
    let mut word = Word {
        value: 1,
        delay_after_cancel: true,
        ..Default::default()
    };
    let two = table
        .pi_lock(A, &mut word, A.2, 2, 2, None, false)
        .unwrap()
        .unwrap();
    let three = table
        .pi_lock(A, &mut word, A.2, 3, 3, None, false)
        .unwrap()
        .unwrap();
    word.cancel_during_transfer = Some(two.clone());
    let mut state = table.retirement(0);
    assert_eq!(
        table.retire(&mut state, &mut word, 1, A.1, |_| panic!(), |_| panic!()),
        Err(14)
    );
    assert_eq!(word.value, 0xc0000002);
    assert!(!three.woken());
    word.fault = false;
    table
        .retire(
            &mut state,
            &mut word,
            1,
            A.1,
            |_| Ok(None),
            |r| assert_eq!(r.tickets[0].pid, 3),
        )
        .unwrap();
    assert_eq!(word.value, 0xc0000003);
    assert!(three.woken() && table.is_empty());
}

#[test]
fn cancellation_racing_requeue_and_unlock_reclaims_the_last_member() {
    extern crate std;
    use std::sync::{Barrier, Mutex};
    struct Shared;
    impl Platform for Shared {
        type Target = u32;
        type Blocked = Conflict;
        type Mutex<T> = Mutex<T>;
        type TicketLock<T> = Mutex<T>;
        fn enter<'a, T: 'a>(
            lock: &'a Self::Mutex<T>,
        ) -> Result<impl DerefMut<Target = T> + 'a, Conflict> {
            lock.try_lock().map_err(|_| Conflict)
        }
        fn cleanup<'a, T: 'a>(lock: &'a Self::Mutex<T>) -> Option<impl DerefMut<Target = T> + 'a> {
            lock.try_lock().ok()
        }
    }
    let table: Arc<Table<Shared>> = Arc::default();
    let barrier = Barrier::new(2);
    let (send, recv) = std::sync::mpsc::channel::<Arc<Wait<Shared>>>();
    std::thread::scope(|s| {
        let start = &barrier;
        s.spawn(move || {
            for wait in recv {
                start.wait();
                wait.cancel();
                drop(wait);
                start.wait();
            }
        });
        for i in 0..512 {
            let (from, to) = if i & 1 == 0 { (A, B) } else { (B, A) };
            let wait = table
                .wait_vector(&[from, from, C], 1, None, || Ok::<_, u32>(()))
                .unwrap();
            send.send(wait.clone()).unwrap();
            barrier.wait();
            let moved = table.requeue(from, to, 0, 2, || Ok(()), core::convert::identity);
            assert!(moved.is_ok() || matches!(moved, Err(u32::MAX)));
            barrier.wait();
            // Keep the original Wait alive until after checking reclamation.
            // A final Drop cannot repair a missed cleanup in this assertion.
            assert_eq!(wait.ticket.state(), State::Cancelled);
            assert!(table.is_empty());
            assert!(table.queues.iter().all(|bucket| !bucket.may_have_waiters()));
        }
        drop(send);
    });
}
