// SPDX-License-Identifier: GPL-3.0-or-later
use super::{
    enter::{Decision, Wait},
    execution::{Execution, Pass, Step},
    request::{Clock, Operation, Request, TimerInput},
    *,
};
use alloc::{collections::BTreeMap, vec::Vec};
use core::{
    cell::Cell,
    ops::{Deref, DerefMut},
    time::Duration,
};

struct Time(Cell<u64>);
impl Clock for Time {
    type Instant = u64;
    fn now(&self) -> u64 {
        self.0.get()
    }
    fn after(&self, base: u64, d: Duration) -> Option<u64> {
        base.checked_add(d.as_nanos() as u64)
    }
    fn realtime(&self, now: u64) -> Result<Duration> {
        Ok(Duration::from_nanos(now + 1000))
    }
}
struct Job(Request<u64>, Option<usize>);
impl Deref for Job {
    type Target = Request<u64>;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}
impl DerefMut for Job {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}
impl Operation for Job {
    type Instant = u64;
    fn key(&self) -> Option<usize> {
        self.1
    }
    fn has_selection(&self) -> bool {
        false
    }
}
fn job(op: u8, id: u64) -> Job {
    let mut sqe = UringSqe([0; 64]);
    sqe.0[0] = op;
    sqe.0[32..40].copy_from_slice(&id.to_le_bytes());
    Job(Request::new(sqe, id, 5, 1, None, |_, _| true), None)
}
struct Empty;
impl RingMemory for Empty {
    fn load_word(&self, _: usize) -> u32 {
        0
    }
    fn store_word(&self, _: usize, _: u32) {
        unreachable!()
    }
    fn read_submission(&self, _: usize) -> [u8; 64] {
        unreachable!()
    }
    fn write_completion(&self, _: usize, _: &[u8]) {
        unreachable!()
    }
}
#[derive(Default)]
struct Ring {
    queue: Queue,
    pending: VecDeque<Job>,
    running: BTreeMap<u64, UringRunning>,
    provided: buffers::Pools<()>,
    eventfd: Option<registration::Event<()>>,
}
impl Ring {
    fn driver(&mut self) -> Execution<'_, Job, (), ()> {
        Execution {
            queue: &mut self.queue,
            pending: &mut self.pending,
            running: &mut self.running,
            provided: &mut self.provided,
            eventfd: &mut self.eventfd,
        }
    }
    fn next(&mut self, pass: &mut Pass, clock: &Time) -> Step<Job> {
        self.driver().next(
            pass,
            Layout::new(16, 32).unwrap(),
            &Empty,
            clock,
            &mut Vec::new(),
        )
    }
}

#[test]
fn split_timer_preserves_prefix_and_never_reads_invalid_commands() {
    let mut bytes = TimerInput::default();
    let mut timer = job(11, 1);
    let time = Time(Cell::new(7));
    let import = |r: &mut Job, input: &mut TimerInput, first: bool| {
        r.import_timer(&time, Duration::from_nanos, |_| {
            input.read(4088, |at, b| {
                if at == 4088 {
                    assert!(first);
                    b.copy_from_slice(&1u64.to_le_bytes());
                } else if first {
                    return Err(Errno(14));
                } else {
                    b.copy_from_slice(&99u64.to_le_bytes());
                }
                Ok(())
            })
        })
    };
    assert_eq!(
        timer.import_timer(&time, Duration::from_nanos, |_| -> Result<_> { panic!() }),
        Err(Errno(22))
    );
    timer.sqe.0[24] = 1;
    assert_eq!(import(&mut timer, &mut bytes, true), Err(Errno(14)));
    assert_eq!(timer.timeout_duration, None);
    assert_eq!(import(&mut timer, &mut bytes, false), Ok(()));
    assert_eq!(timer.timeout_duration, Some(Duration::new(1, 99)));
    assert_eq!(timer.deadline, None);
}

#[test]
fn poll_update_resets_edge_history_when_replacing_mask_and_identity() {
    let mut r = job(6, 1);
    r.sqe.0[24] = 1;
    assert_eq!(r.observe_poll(1, [1, 0]), Ok(1));
    assert_eq!(r.observe_poll(1, [1, 0]), Err(Errno(11)));
    assert_eq!(r.observe_poll(1, [2, 0]), Ok(1));
    assert_eq!(r.observe_poll(0, [2, 0]), Err(Errno(11)));
    assert_eq!(r.observe_poll(1, [2, 0]), Ok(1));
    let mut update = job(7, 2);
    update.sqe.0[16] = 1;
    update.sqe.0[8] = 30;
    update.sqe.0[24] = 6;
    update.sqe.0[28] = 4;
    r.task = 2;
    let mut ring = Ring::default();
    ring.driver().insert(r);
    ring.driver().insert(update);
    let mut pass = Pass::new(&ring.queue, 5, 1);
    assert!(matches!(
        ring.next(&mut pass, &Time(Cell::new(0))),
        Step::Posted(Some(_))
    ));
    let target = &ring.pending[0];
    assert_eq!(
        (
            target.sqe.user_data(),
            target.events(),
            target.poll_ready,
            target.poll_epoch
        ),
        (30, 4, 0, [0; 2])
    );
}

#[test]
fn all_cancel_combines_opcode_description_and_data_without_consuming_later_sqes() {
    let mut ring = Ring::default();
    for (id, key, op, data) in [
        (1, 7, 6, 42),
        (2, 7, 6, 43),
        (3, 7, 22, 42),
        (4, 8, 6, 42),
        (5, 7, 6, 42),
        (7, 7, 6, 42),
    ] {
        let mut j = job(op, id);
        j.sqe.0[32] = data;
        j.1 = Some(key);
        j.owner = 27;
        j.task = 2;
        ring.driver().insert(j);
    }
    let mut cancel = job(14, 6);
    cancel.1 = Some(7);
    cancel.sqe.0[16] = 42;
    cancel.sqe.0[24] = 6;
    cancel.sqe.0[28] = 1 | 2 | 16 | 32;
    ring.driver().insert(cancel);
    let mut pass = Pass::new(&ring.queue, 5, 1);
    assert!(matches!(
        ring.next(&mut pass, &Time(Cell::new(0))),
        Step::Posted(Some(_))
    ));
    assert_eq!(
        ring.queue.overflow,
        [(42, -125, 0), (42, -125, 0), (6, 2, 0)]
    );
    assert_eq!(
        ring.pending.iter().map(|r| r.sequence).collect::<Vec<_>>(),
        [2, 3, 4, 7]
    );
    let mut old = Vec::new();
    assert_eq!(ring.driver().cancel_task(5, 1, &mut old), 0);
    assert_eq!(ring.driver().cancel_task(27, 2, &mut old), 4);
    assert_eq!(old.len(), 4);
    assert!(ring.queue.active.is_empty());
}

#[test]
fn executing_and_parked_cancellation_share_identity_but_only_complete_once() {
    let mut ring = Ring::default();
    let mut read = job(22, 1);
    read.1 = Some(44);
    ring.driver().insert(read);
    let clock = Time(Cell::new(3));
    let mut pass = Pass::new(&ring.queue, 5, 1);
    let Step::Issue(r) = ring.next(&mut pass, &clock) else {
        panic!()
    };
    let cancel = |id| {
        let mut c = job(14, id);
        c.1 = Some(44);
        c.sqe.0[28] = 2;
        c
    };
    ring.driver().insert(cancel(2));
    assert!(matches!(
        ring.next(&mut pass, &clock),
        Step::Posted(Some(_))
    ));
    assert_eq!(ring.queue.overflow.pop_front(), Some((2, -114, 0)));
    let (posted, old) = ring.driver().resume(
        &mut pass,
        (Layout::new(2, 4).unwrap(), &Empty),
        &clock,
        r,
        Some(Err(Errno(11))),
        0,
    );
    assert!(!posted && old.is_none());
    assert!(ring.running.is_empty());
    ring.driver().insert(cancel(3));
    assert!(matches!(
        ring.next(&mut pass, &clock),
        Step::Posted(Some(_))
    ));
    assert_eq!(ring.queue.overflow, [(1, -125, 0), (3, 0, 0)]);
    assert!(matches!(ring.next(&mut pass, &clock), Step::Idle));
}

#[test]
fn absolute_realtime_expiration_keeps_the_negative_result_and_advances_a_soft_link() {
    let time = Time(Cell::new(70));
    let mut r = job(11, 1);
    r.sqe.0[24] = 1;
    r.sqe.0[28] = 1 | 8 | 32;
    r.import_timer(&time, Duration::from_nanos, |_| {
        let mut b = [0; 16];
        b[8..].copy_from_slice(&1100u64.to_le_bytes());
        Ok::<_, Errno>(b)
    })
    .unwrap();
    assert_eq!(r.deadline, Some(100));
    r.sqe.0[1] = 4;
    let mut next = job(0, 2);
    next.dependency = Some((1, false));
    let mut ring = Ring::default();
    ring.driver().insert(r);
    ring.driver().insert(next);
    let mut pass = Pass::new(&ring.queue, 5, 1);
    assert!(matches!(ring.next(&mut pass, &time), Step::Idle));
    time.0.set(100);
    let mut pass = Pass::new(&ring.queue, 5, 1);
    assert!(matches!(ring.next(&mut pass, &time), Step::Posted(Some(_))));
    assert!(matches!(ring.next(&mut pass, &time), Step::Posted(Some(_))));
    assert_eq!(ring.queue.overflow, [(1, -62, 0), (2, 0, 0)]);
    assert_eq!(ring.queue.timeout_completions, 1);
    assert_eq!(ring.queue.completion_count, 1);
}

#[test]
fn wait_deadline_switches_once_and_respects_timeout_completions_and_signals() {
    let mut wait = Wait {
        deadline: Some(40),
        minimum: Some(20),
        timeouts: u32::MAX,
    };
    assert_eq!(
        wait.poll(0, 2, u32::MAX, 19, false),
        Decision::Pending(Some(20))
    );
    assert_eq!(
        wait.poll(0, 2, u32::MAX, 20, false),
        Decision::Pending(Some(40))
    );
    assert_eq!(
        wait.poll(1, 2, u32::MAX, 21, false),
        Decision::Pending(Some(40))
    );
    assert_eq!(
        wait.poll(0, 2, u32::MAX, 40, false),
        Decision::Ready(Err(Errno(62)))
    );
    assert_eq!(wait.poll(0, 2, 0, 20, false), Decision::Ready(Ok(())));
    assert_eq!(
        wait.poll(0, 2, u32::MAX, 21, true),
        Decision::Ready(Err(Errno(4)))
    );
    assert_eq!(wait.poll(1, 2, u32::MAX, 21, true), Decision::Ready(Ok(())));
}

#[test]
fn exiting_issuer_cannot_rearm_or_lose_an_already_completed_shot() {
    for (outcome, expected) in [
        (None, -125),
        (Some(Err(Errno(11))), -125),
        (Some(Err(Errno(5))), -5),
        (Some(Ok((8, true))), 8),
    ] {
        let mut ring = Ring::default();
        let clock = Time(Cell::new(1));
        let mut req = job(6, 1);
        req.sqe.0[24] = 1; // multishot poll
        ring.driver().insert(req);
        let mut pass = Pass::new(&ring.queue, 5, 1);
        let Step::Issue(r) = ring.next(&mut pass, &clock) else {
            panic!()
        };
        let mut retired = Vec::new();
        for (owner, task) in [(5, 2), (4, 1)] {
            assert_eq!(ring.driver().cancel_task(owner, task, &mut retired), 0);
            assert!(!ring.running[&1].exiting);
        }
        for _ in 0..2 {
            assert_eq!(ring.driver().cancel_task(5, 1, &mut retired), 0);
            assert!(ring.queue.overflow.is_empty());
        }
        let (posted, old) = ring.driver().resume(
            &mut pass,
            (Layout::new(2, 4).unwrap(), &Empty),
            &clock,
            r,
            outcome,
            0,
        );
        assert!(posted && old.is_some());
        assert!(ring.running.is_empty() && ring.pending.is_empty());
        assert_eq!(ring.queue.overflow, [(1, expected, 0)]);
        // The same submitter identity may be reused after retirement.
        ring.driver().insert(job(22, 2));
        let Step::Issue(next) = ring.next(&mut pass, &clock) else {
            panic!()
        };
        assert!(!ring.running[&next.sequence].exiting);
    }
}
