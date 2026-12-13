// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use crate::user_access::{Failure, UserMemory};
use core::{
    cell::{Cell, RefCell},
    time::Duration,
};

struct Local;
impl ShortLocks for Local {
    type Gate<T> = RefCell<T>;
}

fn policy() -> Policy<Local> {
    let mut values = MutableLimits([(u64::MAX, u64::MAX); 11]);
    values.0[MutableLimits::index(7).unwrap()] = (64, 128);
    Policy::new(values)
}
const FIXED: FixedLimits = FixedLimits {
    stack: 1 << 20,
    tasks: 1024,
    address_space: 1 << 28,
};

#[test]
fn exchange_rejects_invalid_or_unauthorized_pairs_before_publication() {
    let policy = policy();
    let published = Cell::new(64);
    let exchange = |resource, pair, root| {
        policy.exchange(resource, pair, FIXED, 256, |v| published.set(v), root)
    };
    assert_eq!(exchange(6, None, false), Ok((1024, 1024)));
    assert_eq!(exchange(99, None, false), Err(22));
    assert_eq!(exchange(7, Some((2, 1)), false), Err(22));
    assert_eq!(exchange(7, Some((1, 129)), false), Err(1));
    assert_eq!(exchange(7, Some((1, 257)), true), Err(1));
    assert_eq!(published.get(), 64);
    assert_eq!(exchange(7, Some((12, 256)), true), Ok((64, 128)));
    assert_eq!(published.get(), 12);
    assert_eq!(policy.get(7), (12, 256));
    assert_eq!(exchange(6, Some((10, 11)), false), Ok((1024, 1024)));
    assert_eq!(policy.task_limit(), 10);
    assert_eq!(exchange(6, None, false), Ok((10, 11)));
}

#[test]
fn sample_outside_gate_rechecks_concurrent_change_and_preserves_fork() {
    let policy = policy();
    assert_eq!(policy.cpu_signal(|| panic!()), None);
    policy.set(0, (1, 3), |_| panic!());
    let child = Policy::<Local>::new(policy.snapshot());
    assert_eq!(
        policy.cpu_signal(|| {
            policy.set(0, (4, 5), |_| panic!());
            Duration::from_secs(3)
        }),
        None
    );
    assert_eq!(policy.cpu_signal(|| Duration::from_secs(4)), Some(24));
    assert_eq!(policy.cpu_signal(|| Duration::from_secs(4)), None);
    assert_eq!(policy.cpu_signal(|| Duration::from_secs(5)), Some(9));
    assert_eq!(child.get(0), (1, 3));
    assert_eq!(child.cpu_signal(|| Duration::from_secs(1)), Some(24));
}

struct Alias {
    bytes: [u8; 16],
    reads: u8,
    writes: u8,
}
impl UserMemory for Alias {
    type Fault = u64;
    fn load(&mut self, at: u64, bytes: &mut [u8]) -> Result<(), Failure<u64>> {
        self.reads += 1;
        match self.reads {
            1 => {
                assert_eq!(at, 4093);
                bytes.copy_from_slice(&self.bytes[..3]);
            }
            2 => return Err(Failure::Page(at)),
            3 => {
                assert_eq!(at, 4096);
                bytes.copy_from_slice(&self.bytes[3..]);
            }
            _ => panic!(),
        }
        Ok(())
    }
    fn store(&mut self, at: u64, bytes: &[u8]) -> Result<(), Failure<u64>> {
        self.writes += 1;
        match self.writes {
            1 => {
                assert_eq!(at, 4093);
                self.bytes[..3].copy_from_slice(bytes);
            }
            2 => return Err(Failure::Page(at)),
            3 => {
                assert_eq!(at, 4096);
                self.bytes[3..].copy_from_slice(bytes);
            }
            _ => panic!(),
        }
        Ok(())
    }
}
#[test]
fn unaligned_alias_survives_both_page_waits_without_retarget_or_replay() {
    let policy = policy();
    let mut op = Transfer::new(261, [0, 7, 4093, 4093, 0, 0]);
    let mut memory = Alias {
        bytes: transfer::encode((8, 16)),
        reads: 0,
        writes: 0,
    };
    assert_eq!(
        op.advance(&mut memory, |_, _| panic!()),
        Err(Failure::Page(4096))
    );
    memory.bytes[..3].fill(0xff);
    assert_eq!(
        op.advance(&mut memory, |resource, next| {
            assert_eq!(next, Some((8, 16)));
            policy.exchange(resource, next, FIXED, 256, |_| {}, false)
        }),
        Err(Failure::Page(4096))
    );
    assert_eq!(policy.get(7), (8, 16));
    assert_eq!(memory.bytes[..3], [64, 0, 0]);
    memory.bytes[..3].fill(0xaa);
    policy.set(7, (4, 8), |_| {});
    for _ in 0..2 {
        assert_eq!(op.advance(&mut memory, |_, _| panic!()), Ok(()));
    }
    assert_eq!(memory.bytes[..3], [0xaa; 3]);
    assert_eq!(memory.bytes[3..], transfer::encode((64, 128))[3..]);
    assert_eq!(policy.get(7), (4, 8));
}
#[test]
fn overflowing_output_is_terminal_and_preserves_the_exchange() {
    let mut op = Transfer::new(261, [0, 7, 0, u64::MAX - 2, 0, 0]);
    struct Last;
    impl UserMemory for Last {
        type Fault = ();
        fn load(&mut self, _: u64, _: &mut [u8]) -> Result<(), Failure<()>> {
            panic!()
        }
        fn store(&mut self, at: u64, v: &[u8]) -> Result<(), Failure<()>> {
            assert_eq!(at, u64::MAX - 2);
            assert_eq!(v, &[64, 0, 0]);
            Ok(())
        }
    }
    assert_eq!(
        op.advance(&mut Last, |_, _| Ok((64, 128))),
        Err(Failure::Error(14))
    );
    assert_eq!(
        op.advance(&mut Last, |_, _| panic!()),
        Err(Failure::Error(14))
    );
}
