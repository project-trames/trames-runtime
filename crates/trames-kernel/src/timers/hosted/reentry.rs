// SPDX-License-Identifier: GPL-3.0-or-later
use super::{
    tests::{call, setup},
    *,
};
use trames_shared::{IoSignal, IoWake};

struct Rearm(Arc<Timer>);
impl IoWake for Rearm {
    fn wake_io(&self, _: &Arc<IoSignal>) {
        // try_lock turns an otherwise recursive wait into a bounded failure.
        let mut state = self
            .0
            .state
            .try_lock()
            .expect("timer lock held across wake");
        state.set(Arm::default()).unwrap();
    }
}
fn probe(clock: u64, sig: u32, immediate: bool, inbox: bool) {
    let (timers, directory, task, mut memory) = setup();
    task.lifecycle().register(&task, 42);
    memory.write_array(0x1408, sig.to_le_bytes()).unwrap();
    call(
        &timers,
        &directory,
        &mut memory,
        107,
        [clock, 0x1400, 0x1000, 0, 0, 0],
    )
    .unwrap();
    let id = memory.read_u64(0x1000).unwrap();
    let timer = timers.lookup(42, id as i32).unwrap();
    let observer: Arc<dyn IoWake> = Arc::new(Rearm(timer.clone()));
    let signal = IoSignal::new(42, Arc::downgrade(&observer));
    let _subscription = if inbox {
        Some(task.process().subscribe(&signal))
    } else {
        task.set_wake(&signal);
        None
    };
    if immediate {
        task.proc_view.account(Duration::from_nanos(20), 0);
    }
    memory.write_array(0x1118, 1u64.to_le_bytes()).unwrap();
    call(
        &timers,
        &directory,
        &mut memory,
        110,
        [id, u64::from(immediate), 0x1100, 0, 0, 0],
    )
    .unwrap();
    if clock == 1 {
        timers.tick();
    } else if !immediate {
        task.proc_view.account(Duration::from_nanos(20), 0);
        task.check_cpu_timers();
    }
    assert!(signal.ready());
    assert_eq!(timer.state.lock().unwrap().deadline(), None);
}
#[test]
fn timer_unlocks_before_inbox_wake() {
    probe(1, 14, false, true);
}
#[test]
fn timer_unlocks_before_task_wake() {
    probe(1, 14, false, false);
}
#[test]
fn timer_unlocks_before_cpu_charge_wake() {
    probe(2, 14, false, false);
}
#[test]
fn timer_unlocks_before_immediate_cpu_continue_wake() {
    probe(3, 18, true, false);
}

#[test]
fn merged_thread_notification_commits_before_reentrant_disarm() {
    struct Reset(Arc<Timer>);
    impl IoWake for Reset {
        fn wake_io(&self, _: &Arc<IoSignal>) {
            let mut state = self.0.state.try_lock().expect("reentrant disarm");
            assert_eq!(state.overrun(), 1);
            state.set(Arm::default()).unwrap();
        }
    }
    let (timers, directory, task, _) = setup();
    let timer = Arc::new(Timer {
        clock: 1,
        cpu: None,
        signal: 14,
        value: 2,
        target: Some(directory.timer_target(42, Some(42)).unwrap()),
        state: Default::default(),
    });
    timer.deliver(7, timer.state.lock().unwrap());
    let observer: Arc<dyn IoWake> = Arc::new(Reset(timer.clone()));
    let signal = IoSignal::new(42, Arc::downgrade(&observer));
    task.set_wake(&signal);
    timer.deliver(7, timer.state.lock().unwrap());
    assert!(signal.ready());
    assert_eq!(timer.state.lock().unwrap().overrun(), 0);
    assert_eq!(task.inbox.take(14).unwrap().timer, Some((7, 1, 2)));
}
