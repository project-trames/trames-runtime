// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use alloc::sync::Arc;
use core::sync::atomic::{AtomicUsize, Ordering::Relaxed};

#[cfg(all(feature = "stack-bounds", not(windows)))]
#[test]
fn bounds_follow_the_running_stack_across_nesting_yield_and_migration() {
    fn here() -> core::ops::Range<usize> {
        let marker = core::hint::black_box(1usize);
        let range = current_bounds().unwrap();
        assert!(range.contains(&core::ptr::addr_of!(marker).addr()));
        assert_eq!(range.len(), RESERVE);
        range
    }
    assert_eq!(current_bounds(), None);
    let run = Stack::allocate().unwrap().start(|cx| {
        let outer = here();
        let mut inner = Stack::allocate().unwrap();
        assert_ne!(inner.call(here), outer);
        assert_eq!(here(), outer);
        let panic = std::panic::catch_unwind(core::panic::AssertUnwindSafe(|| {
            inner.call(|| panic!("nested task"));
        }));
        assert!(panic.is_err());
        assert_eq!(here(), outer);
        // SAFETY: only owned values cross this suspension.
        assert_eq!(unsafe { cx.suspend(()) }, Resume::Wake);
        assert_eq!(here(), outer);
    });
    assert_eq!(current_bounds(), None);
    let Run::Waiting(ticket, ()) = run else {
        panic!()
    };
    std::thread::spawn(move || {
        assert_eq!(current_bounds(), None);
        assert!(matches!(ticket.resume(), Run::Done(_, ())));
        assert_eq!(current_bounds(), None);
    })
    .join()
    .unwrap();
}

#[test]
fn borrowed_turn_returns_on_the_same_thread_and_reuses_the_stack() {
    let mut stack = Stack::allocate().unwrap();
    let mut n = 5;
    let tid = std::thread::current().id();
    let pointer = stack.call(|| {
        n += 1;
        assert_eq!(tid, std::thread::current().id());
        let marker = core::hint::black_box(0u64);
        core::hint::black_box(core::ptr::addr_of!(marker)) as usize
    });
    assert_eq!(n, 6);
    assert!(pointer.abs_diff(core::ptr::addr_of!(stack) as usize) > 4096);
    #[cfg(not(windows))]
    assert!(stack.machine().context.contains(pointer));
    assert_eq!(stack.call(|| &mut n), &mut 6);
    assert_eq!(stack.call(|| [n; 8192])[4095], 6);
}
struct Observe(Arc<AtomicUsize>);
impl Drop for Observe {
    fn drop(&mut self) {
        self.0.fetch_add(1, Relaxed);
    }
}

#[test]
fn task_waits_rebind_the_new_record_and_keep_cold_entries_separate() {
    let task = Arc::new(TaskStack::default());
    task.prepare().unwrap();
    let released = Arc::new(AtomicUsize::new(0));
    let pointer = |i: usize| {
        let local = core::hint::black_box(i);
        core::hint::black_box(&local) as *const _ as usize
    };
    let mut stack_address = None;
    for i in 0..32 {
        let task = task.clone();
        let released = released.clone();
        let address = std::thread::spawn(move || {
            let mut caller = [i; 3];
            // Deliberately use a different dispatch record each time. No old
            // worker reference or CPU-local data may be read after wake.
            let mut record = Box::new(0usize);
            let guard = Observe(released.clone());
            let addr = task.dispatch(&mut *record, |current| {
                assert_eq!(*current, i);
                assert_eq!(released.load(Relaxed), i);
                caller[0] += 1;
                (
                    pointer(i),
                    Some(move |next: Option<&mut usize>| {
                        *next.unwrap() = i + 1;
                        drop(guard);
                    }),
                )
            });
            assert_eq!(caller[0], i + 1);
            for _ in 0..3 {
                assert!(addr.abs_diff(task.run(|| pointer(i))) < RESERVE);
            }
            assert_eq!(released.load(Relaxed), i);
            addr
        })
        .join()
        .unwrap();
        assert_eq!(*stack_address.get_or_insert(address), address);
    }
    let mut final_owner = 0usize;
    task.withdraw(&mut final_owner);
    assert_eq!(final_owner, 32);
    assert_eq!(released.load(Relaxed), 32);
    task.retire();
}

#[test]
fn withdrawal_and_exit_have_one_resume_right() {
    use std::sync::Barrier;
    // Cover both orders deterministically, then allow either worker to win.
    for turn in 0..34 {
        let task = TaskStack::default();
        task.prepare().unwrap();
        let gate = Arc::new(Barrier::new(2));
        let outcome = Arc::new(AtomicUsize::new(0));
        let finished = outcome.clone();
        let inside = gate.clone();
        let mut value = 0usize;
        task.dispatch(&mut value, |_| {
            (
                (),
                Some(move |next: Option<&mut usize>| {
                    let end = if let Some(slot) = next {
                        if turn == 1 {
                            // The resumption is already ours. Exit may mark this
                            // stack retired but cannot free the running frame.
                            inside.wait();
                            inside.wait();
                        }
                        *slot += 1;
                        1
                    } else {
                        2
                    };
                    assert_eq!(finished.swap(end, Relaxed), 0);
                }),
            )
        });
        std::thread::scope(|scope| {
            scope.spawn(|| {
                if turn != 0 {
                    gate.wait();
                }
                task.retire();
                if turn < 2 {
                    gate.wait();
                }
            });
            if turn != 1 {
                gate.wait();
            }
            task.withdraw(&mut value);
        });
        task.withdraw(&mut value);
        task.retire();
        assert_eq!(outcome.load(Relaxed), if value == 1 { 1 } else { 2 });
        if turn < 2 {
            assert_eq!(value, turn);
        }
    }
}

#[test]
fn retirement_and_cold_panic_cannot_consume_a_sleeping_syscall_twice() {
    for during in [false, true] {
        let task = Arc::new(TaskStack::default());
        task.prepare().unwrap();
        let released = Arc::new(AtomicUsize::new(0));
        let guard = Observe(released.clone());
        let peer = task.clone();
        task.dispatch(&mut (), |_| {
            if during {
                peer.retire();
            }
            (
                (),
                Some(move |next: Option<&mut ()>| {
                    assert!(next.is_none());
                    drop(guard);
                }),
            )
        });
        if !during {
            let trap = std::panic::catch_unwind(core::panic::AssertUnwindSafe(|| {
                task.run(|| panic!("cold checkpoint"));
            }));
            assert!(trap.is_err());
            assert_eq!(released.load(Relaxed), 0);
        }
        task.retire();
        task.retire();
        assert_eq!(released.load(Relaxed), 1);
    }
}

#[test]
fn alternating_tasks_withdraw_only_their_own_registration() {
    let tasks = [TaskStack::default(), TaskStack::default()];
    for (index, task) in tasks.iter().enumerate() {
        task.prepare().unwrap();
        task.dispatch(&mut 0usize, |_| {
            (
                (),
                Some(move |record: Option<&mut usize>| {
                    *record.unwrap() += index + 1;
                }),
            )
        });
    }
    let mut total = 0usize;
    for task in tasks.iter().rev() {
        task.withdraw(&mut total);
        task.withdraw(&mut total);
    }
    assert_eq!(total, 3);
}
#[inline(never)]
fn inner(cx: &mut Park<'_, (usize, u64), u64>, guard: Observe) -> u64 {
    let frame = core::hint::black_box([0x2026_1222_u64; 256]);
    let mut sum = 0;
    for i in 0..32 {
        let addr = core::hint::black_box(frame.as_ptr()) as usize;
        // SAFETY: only local scalars, the array and a Send owner survive.
        if unsafe { cx.suspend((addr, i)) } == Resume::Cancel {
            break;
        }
        sum += frame[i as usize] + i;
    }
    drop(guard);
    sum
}
#[test]
fn nested_call_keeps_stack_across_workers_without_borrowing_the_old_worker() {
    let released = Arc::new(AtomicUsize::new(0));
    let guard = Observe(released.clone());
    let mut run = Stack::allocate().unwrap().start(move |cx| inner(cx, guard));
    let mut address = None;
    for step in 0..32 {
        let Run::Waiting(ticket, (addr, n)) = run else {
            panic!()
        };
        assert_eq!(n, step);
        assert_eq!(*address.get_or_insert(addr), addr);
        assert_eq!(released.load(Relaxed), 0);
        run = std::thread::spawn(move || ticket.resume()).join().unwrap();
    }
    let Run::Done(mut stack, sum) = run else {
        panic!()
    };
    assert_eq!(sum, 32 * 0x2026_1222u64 + 496);
    assert_eq!(released.load(Relaxed), 1);
    assert_eq!(stack.call(|| 12), 12);
}
#[test]
fn early_drop_and_explicit_cancel_retire_live_frames_once() {
    for explicit in [true, false] {
        let released = Arc::new(AtomicUsize::new(0));
        let guard = Observe(released.clone());
        let run = Stack::allocate().unwrap().start(move |cx| inner(cx, guard));
        let Run::Waiting(ticket, _) = run else {
            panic!()
        };
        assert_eq!(released.load(Relaxed), 0);
        if explicit {
            let (mut stack, n) = ticket.cancel();
            assert_eq!(n, 0);
            assert_eq!(stack.call(|| 13), 13);
        } else {
            std::thread::spawn(move || drop(ticket)).join().unwrap();
        }
        assert_eq!(released.load(Relaxed), 1);
    }
}
#[test]
fn panic_unwinds_the_original_stack_before_resuming_the_dispatcher() {
    let mut stack = Stack::allocate().unwrap();
    let released = Arc::new(AtomicUsize::new(0));
    let result = std::panic::catch_unwind(core::panic::AssertUnwindSafe(|| {
        stack.call(|| {
            let _guard = Observe(released.clone());
            panic!("kernel test");
        })
    }));
    assert!(result.is_err());
    assert_eq!(released.load(Relaxed), 1);
    assert_eq!(stack.call(|| 14), 14);
}
