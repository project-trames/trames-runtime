// SPDX-License-Identifier: GPL-3.0-or-later
//! Run the same policy without VFS, a host inbox, or an executor.
use super::*;
use alloc::sync::Arc;
use core::time::Duration;
use trames_execution::{Aarch64Abi, X86_64Abi};

fn queued(sender: u32) -> Info {
    Info {
        sender,
        ..Default::default()
    }
}
fn timer(id: i32, extra: i32) -> Info {
    Info {
        timer: Some((id, extra, 42)),
        ..Default::default()
    }
}

#[test]
fn selection_keeps_sender_alive_until_translation_and_consumes_before_timeout() {
    let mut q = PendingQueue::default();
    let sender = Arc::new(81);
    let weak = Arc::downgrade(&sender);
    assert_eq!(
        q.push_with(17, queued(81), |id| {
            assert_eq!(id, 81);
            Some(sender)
        }),
        Ok(true)
    );
    assert_eq!(q.push_with(17, queued(40), |_| panic!()), Ok(false));
    let request = Wait::parse(
        137,
        [0x1000, 0x2000, 0x3000, 8, 0, 0],
        |_| Ok(u64::MAX),
        |_| Ok([0; 16]),
        |duration| {
            assert_eq!(duration, Duration::ZERO);
            Some(77)
        },
    )
    .unwrap();
    assert!(request.is_ready(|| q.bits(), |_| panic!(), || panic!()));
    let selected = request
        .select(
            |mask| {
                assert_eq!(mask, !UNBLOCKABLE);
                q.dequeue(mask)
            },
            |id| {
                assert_eq!(id, *weak.upgrade().unwrap());
                7
            },
            |_| panic!(),
        )
        .unwrap()
        .unwrap();
    assert!(weak.upgrade().is_none());
    assert_eq!((selected.signal, selected.address), (17, 0x2000));
    assert_eq!(selected.bytes[16..20], 7u32.to_le_bytes());
    assert_eq!(
        request
            .select(|mask| q.dequeue(mask), |_| panic!(), |d| d == 77)
            .err(),
        Some(11)
    );
    assert!(q.is_empty());
}

#[test]
fn accounting_survives_replacement_full_queue_restore_and_discard() {
    let mut q = PendingQueue::<()>::default();
    assert_eq!(q.push(0, Info::default()), Err(22));
    assert_eq!(q.push(65, Info::default()), Err(22));
    q.push(11, queued(6)).unwrap();
    assert_eq!(q.timer(11, timer(4, 2), |_| panic!()), (2, true));
    assert_eq!(
        q.timer(11, timer(4, i32::MAX), |_| panic!()),
        (i32::MAX, false)
    );
    q.replace_fault(
        11,
        Info {
            fault: Some(7),
            ..Default::default()
        },
    );
    assert_eq!(q.first_fault(), Some(11));
    assert_eq!(q.bits(), 1 << 10);
    assert_eq!(q.remove(&11).unwrap().fault, Some(7));
    assert_eq!(q.peek(11).unwrap().timer, Some((4, i32::MAX, 42)));
    for i in 0..4095 {
        q.push(64, queued(i)).unwrap();
    }
    assert_eq!(q.push(35, queued(1)), Err(11));
    let accepted = q.remove(&64).unwrap();
    q.push(35, queued(1)).unwrap();
    q.restore(64, accepted);
    assert_eq!(q.push(35, queued(1)), Err(11));
    q.discard(64);
    assert_eq!(q.bits(), (1 << 10) | (1 << 34));
    assert_eq!(q.push(35, queued(2)), Ok(true));
    q.clear();
    assert_eq!(q.bits(), 0);
    assert_eq!(q.push(64, queued(1)), Ok(true));
    assert_eq!(q.dequeue(u64::MAX).unwrap().0, 64);
}

#[test]
fn handler_reset_requires_successful_claim_and_exec_keeps_ignored_actions() {
    let mut table = ActionTable::default();
    let one = Action {
        handler: 0x4000,
        flags: 0x8000_0000,
        mask: 2,
        ..Default::default()
    };
    table.exchange(10, Some(one), |v| assert_eq!(v, one));
    assert_eq!(table.claim(10, || None::<u32>), None);
    assert_eq!(table.claim(10, || Some(19)), Some((one, 19)));
    assert_eq!(table.get(10).handler, 0);
    table.set_handler(10, 0x5000);
    table.accept(10, one);
    assert_eq!(table.get(10).handler, 0x5000);
    table.set(
        17,
        Action {
            handler: 1,
            restorer: 0x1000,
            ..one
        },
    );
    let exec = table.exec();
    assert_eq!(
        exec.get(17),
        Action {
            handler: 1,
            ..Default::default()
        }
    );
    assert_eq!(exec.get(10), Action::default());
    assert_eq!(table.get(17).mask, 2);
    assert_eq!(exec.masks(), (1 << 16, 0));
    assert_eq!(table.masks(), (1 << 16, 1 << 9));
    assert_eq!(one.handler_mask(10, UNBLOCKABLE), 2 | (1 << 9));
    let passive = Action {
        flags: 0x4000_0000,
        ..one
    };
    assert_eq!(passive.handler_mask(10, UNBLOCKABLE), 2);
    let ignored = exec.get(17);
    assert!(ignored.auto_reap() && !ignored.child_notice(1));
    assert!(!ignored.admits(false, false, false));
    assert!(ignored.admits(true, false, true));
    assert!(ignored.admits(false, true, false));
    assert!(!ignored.admits(false, true, true));
    assert_eq!(Action::validate(9, true), Err(22));
    assert_eq!(Action::validate(19, false), Ok(19));
}

#[test]
fn replaced_masks_invalidate_old_leases_and_preserve_the_outer_mask() {
    let mut task = IoContext {
        mask: 1,
        ..Default::default()
    };
    let old = task.temporary(2);
    let current = task.temporary(4 | UNBLOCKABLE);
    assert_eq!(task.finish_temporary(old), None);
    assert_eq!((task.mask, task.wait_mask), (4, Some(1)));
    assert_eq!(task.adopt_wait(8), 1);
    assert_eq!(task.finish_temporary(current), Some(1));
    assert_eq!(task.restore_wait(), None);
    let abandoned = task.temporary(16);
    task.trace_mask(32 | UNBLOCKABLE);
    assert_eq!(task.finish_temporary(abandoned), None);
    assert_eq!(task.mask, 32);
    let interrupted = task.temporary(64);
    task.commit(128, None, 1, Default::default());
    assert_eq!(task.finish_temporary(interrupted), None);
    assert_eq!(task.mask, 128);
    assert!(MaskInput::parse(3, Some(0)).is_err());
    assert_eq!(MaskInput::parse(3, None).unwrap().apply(1), None);
    assert_eq!(
        MaskInput::parse(0, Some(2 | UNBLOCKABLE)).unwrap().apply(1),
        Some(3)
    );
}

#[test]
fn alternate_stack_red_zone_and_tagged_fault_addresses_follow_the_selected_abi() {
    let mut stack = AltStack::default();
    let tiny = AltStack {
        sp: 0x4000,
        size: 2048,
        flags: SS_AUTODISARM,
    };
    assert_eq!(stack.update::<Aarch64Abi>(0, Some(tiny)), Err(12));
    assert!(stack.update::<X86_64Abi>(0, Some(tiny)).is_ok());
    let action = Action {
        flags: 0x0800_0000,
        handler: 0x1000,
        ..Default::default()
    };
    let selected = stack.frame(0x9000, action, 128).unwrap();
    assert_eq!((selected.top, selected.floor), (0x4800, 0x4000));
    assert_eq!(selected.entered, AltStack::default());
    stack.flags = 0;
    assert_eq!(stack.frame(0x4600, action, 128).unwrap().top, 0x4580);
    assert_eq!(stack.frame(0x4600, action, 0).unwrap().top, 0x4600);
    assert_eq!(stack.update::<X86_64Abi>(0x4600, Some(tiny)), Err(1));
    let fault = Fault {
        signal: 11,
        code: 1,
        address: 0xab00_0000_0000_1234,
    };
    assert_eq!(
        fault.precise::<Aarch64Abi>(action, 0).unwrap().fault,
        Some(0x1234)
    );
    assert_eq!(
        fault.precise::<X86_64Abi>(action, 0).unwrap().fault,
        Some(fault.address)
    );
    assert!(fault.precise::<Aarch64Abi>(action, 1 << 10).is_none());
}

#[derive(Default)]
struct Inboxes {
    thread: PendingQueue<()>,
    process: PendingQueue<()>,
    trace: bool,
    stop: bool,
}
impl DeliverySource for Inboxes {
    fn thread_bits(&self) -> u64 {
        self.thread.bits()
    }
    fn process_bits(&self) -> u64 {
        self.process.bits()
    }
    fn next_thread(&self, mask: u64) -> Option<u32> {
        self.thread.next(mask)
    }
    fn next_process(&self, mask: u64) -> Option<u32> {
        self.process.next(mask)
    }
    fn fault(&self) -> Option<u32> {
        self.thread.first_fault()
    }
    fn tracing_stop(&self) -> bool {
        self.trace
    }
    fn job_stop(&self) -> bool {
        self.stop
    }
}

#[test]
fn kill_precise_fault_and_ordinary_delivery_share_priority_and_stop_rules() {
    let mut q = Inboxes::default();
    assert_eq!(q.delivery(|| panic!(), || panic!()), None);
    q.process.push(1, queued(1)).unwrap();
    q.thread.push(2, queued(2)).unwrap();
    q.thread.push(7, queued(2)).unwrap();
    assert_eq!(q.select_return(0, false, || 0), Some((7, false)));
    assert_eq!(q.select_return(0, false, || 1 << 6), Some((2, false)));
    q.thread.replace_fault(
        11,
        Info {
            fault: Some(42),
            ..Default::default()
        },
    );
    assert_eq!(
        q.select_return(u64::MAX, false, || panic!()),
        Some((11, false))
    );
    q.process.push(9, queued(0)).unwrap();
    assert_eq!(q.delivery(|| panic!(), || panic!()), Some((9, true)));
    q.process.discard(9);
    q.process.push(18, queued(1)).unwrap();
    q.stop = true;
    assert_eq!(q.delivery(|| u64::MAX, || false), Some((18, true)));
    q.trace = true;
    assert_eq!(q.select_pending(u64::MAX), None);
    q.trace = false;
    q.stop = false;
    assert_eq!(q.frozen(0, |_| Action::default()).unwrap().0, 2);
}

#[test]
fn wait_argument_order_and_payload_union_survive_without_host_bindings() {
    let mut args = [0, 0, 1, 7, 0, 0];
    assert_eq!(
        Wait::<u64>::parse(137, args, |_| panic!(), |_| panic!(), |_| panic!()).err(),
        Some(22)
    );
    args[3] = 8;
    assert_eq!(
        Wait::<u64>::parse(137, args, |_| Err(14), |_| panic!(), |_| panic!()).err(),
        Some(14)
    );
    assert_eq!(
        Wait::<u64>::parse(137, args, |_| Ok(1), |_| Ok([0xff; 16]), |_| panic!()).err(),
        Some(22)
    );
    for mut info in [
        timer(1, 0),
        Info {
            poll: Some((0, 1)),
            ..queued(1)
        },
        Info {
            user: Some([0; 48]),
            ..queued(1)
        },
        Info {
            fault: Some(0),
            ..queued(1)
        },
    ] {
        info.translate_sender(|_| panic!("non-PID union accessed as PID"));
    }
}
