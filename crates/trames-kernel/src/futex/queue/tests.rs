// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use crate::futex::{resolve_key, WaitWord};
use core::cell::RefCell;

// Single-thread adapter forces a borrow failure on accidental recursive lock
// acquisition. The kernel does not require a hosted mutex or a Send executor.
struct Local;
impl Platform for Local {
    type Target = u32;
    type Mutex<T> = RefCell<T>;
}
const A: Key = (0, 1, 0x1000);
const B: Key = (0, 1, 0x1004);
const C: Key = (0, 1, 0x1100);

#[test]
fn keys_preserve_private_scope_shared_aliases_and_pending_faults() {
    let tagged = 0xab00_0000_0000_1000;
    let limit = 1 << 48;
    assert_eq!(
        resolve_key(1, tagged, true, limit, |_| panic!(), || 14),
        Ok(A)
    );
    assert_eq!(
        resolve_key(
            2,
            tagged,
            false,
            limit,
            |a| {
                assert_eq!(a, A.2);
                Ok(Some(B))
            },
            || 14
        ),
        Ok(B)
    );
    assert_eq!(
        resolve_key(2, tagged, false, limit, |_| Ok(None), || 14),
        Ok((2, 2, A.2))
    );
    assert_eq!(
        resolve_key(1, limit, false, limit, |_| panic!(), || 14),
        Err(14)
    );
    assert_eq!(
        resolve_key(1, tagged, false, limit, |_| Err(77), || 14),
        Err(77)
    );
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
    let winner = table.wake_regular(C, 1, 1).unwrap().tickets.pop().unwrap();
    let (ticket, destination) = winner.delivery().unwrap();
    assert!(Arc::ptr_eq(&ticket, &wait.ticket));
    assert!(Arc::ptr_eq(&target, &destination.unwrap()));
    assert_eq!(wait.value(), 1);
    assert!(!wait.timeout());
    assert!(table.wake_regular(A, 3, 1).unwrap().tickets.is_empty());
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
}
impl Words for Word {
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
    assert!(matches!(table.wake_regular(A, 1, 1), Err(22)));
    assert!(matches!(
        table.requeue(B, A, 1, 1, || panic!(), |n| n),
        Err(22)
    ));
    word.cancel_during_transfer = Some(two.clone());
    let handoff = table.pi_unlock(A, &mut word, A.2, 1).unwrap();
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
    table.robust_exit(&mut word, 0, 1, A.1, |result| {
        assert!(table.is_empty());
        wakes += result.tickets.len();
    });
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
    let selected = table.wake_regular(A, 128, 1).unwrap();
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
    let (effect, unbound) = table.wake_regular(A, 100, 1).unwrap().dispatch(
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
