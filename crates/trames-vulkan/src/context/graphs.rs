// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use trames_memory::{Memory, Permissions};
const AT: u64 = 0x1000;
const OUT: u64 = 0x2000;
fn memory() -> Memory {
    let mut m = Memory::default();
    m.map(AT, 0x3000, Permissions::RW).unwrap();
    m
}
fn words(m: &mut Memory, args: &[u64]) {
    for (i, arg) in args.iter().enumerate() {
        m.write_array(AT + i as u64 * 8, arg.to_le_bytes()).unwrap();
    }
}
fn invoke(c: &Context, m: &mut Memory, op: u64, args: &[u64]) -> Invocation {
    words(m, args);
    c.invoke(m, op, AT, args.len() as u64 * 8, None).0.unwrap()
}
fn ok(c: &Context, m: &mut Memory, op: u64, args: &[u64]) -> u64 {
    assert_eq!(invoke(c, m, op, args), Invocation::Complete(0), "op {op}");
    m.read_u64(OUT).unwrap()
}
fn devices(c: &Context, m: &mut Memory) -> (u64, [u64; 3]) {
    let instance = ok(c, m, 1, &[OUT]);
    m.write_array(0x2100, 1u32.to_le_bytes()).unwrap();
    let physical = ok(c, m, 3, &[instance, 0x2100, OUT]);
    ok(c, m, 6, &[physical, 0x2100, 0x2200]);
    let count = u32::from_le_bytes(m.read_array(0x2100).unwrap());
    let family = (0..count)
        .find(|i| u32::from_le_bytes(m.read_array(0x2200 + u64::from(*i) * 24).unwrap()) & 2 != 0)
        .unwrap();
    let devices = std::array::from_fn(|_| ok(c, m, 8, &[physical, u64::from(family), OUT]));
    (instance, devices)
}
#[test]
fn compact_argument_snapshot_is_read_once_and_preserves_error_boundaries() {
    let c = Context::new(Backend::new());
    let mut m = memory();
    words(&mut m, &[OUT]);
    let call = c.prepare(&m, 79, AT, 8).unwrap();
    words(&mut m, &[u64::MAX]);
    let mut lease = call.try_lock().unwrap();
    assert_eq!(
        call.invoke(&mut lease, &mut m, None, None).0,
        Ok(Invocation::Complete(0))
    );
    drop(lease);
    assert_eq!(m.read_array::<24>(OUT).unwrap(), [0; 24]);
    assert!(c.prepare(&m, 79, u64::MAX, 8).is_err());
    // Invalid wire sizes retain Vulkan ERROR_UNKNOWN, without touching memory.
    assert_eq!(
        c.invoke(&mut m, 79, u64::MAX, 129, None).0,
        Ok(Invocation::Complete(-13i64 as u64))
    );
}
#[test]
#[ignore = "requires original native Vulkan driver"]
fn hardware_same_instance_devices_have_independent_leases_and_snapshot_authority() {
    let c = Context::new(Backend::new());
    let mut m = memory();
    let (instance, [d0, d1, d2]) = devices(&c, &mut m);
    assert_eq!(c.0.graphs.inspect(|routes| routes.len()), 2);
    words(&mut m, &[d1, 1, OUT]);
    let call = c.prepare(&m, 48, AT, 24).unwrap();
    words(&mut m, &[d2, 1, OUT]);
    let blocked = c.prepare(&m, 48, AT, 24).unwrap();
    let lease = blocked.try_lock().unwrap();
    let peer = c.clone();
    let (send, recv) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        let mut m = memory();
        let f = ok(&peer, &mut m, 48, &[d0, 1, OUT]);
        ok(&peer, &mut m, 50, &[d0, f]);
        ok(&peer, &mut m, 49, &[d0, f]);
        send.send(()).unwrap();
    });
    assert!(blocked.try_lock().is_none());
    let mut selected = call
        .try_lock()
        .expect("another original device must be admitted");
    assert_eq!(
        call.invoke(&mut selected, &mut m, None, None).0,
        Ok(Invocation::Complete(0))
    );
    let fence = m.read_u64(OUT).unwrap();
    drop(selected);
    let independent = recv.recv_timeout(std::time::Duration::from_secs(2));
    drop(lease);
    worker.join().unwrap();
    independent.expect("independent native work waited on another device");
    ok(&c, &mut m, 50, &[d1, fence]);
    assert_ne!(
        invoke(&c, &mut m, 50, &[d2, fence]),
        Invocation::Complete(0)
    );
    ok(&c, &mut m, 49, &[d1, fence]);
    for d in [d2, d1, d0] {
        ok(&c, &mut m, 9, &[d]);
    }
    assert!(c.0.graphs.inspect(|routes| routes.is_empty()));
    ok(&c, &mut m, 2, &[instance]);
}
#[cfg(trames_moltenvk)]
#[test]
#[ignore = "requires original MoltenVK completion observer"]
fn hardware_child_jobs_and_retirement_keep_the_original_device() {
    let c = Context::new(Backend::new());
    let mut m = memory();
    let (instance, [d0, d1, d2]) = devices(&c, &mut m);
    let f = ok(&c, &mut m, 48, &[d1, 0, OUT]);
    m.write_array(0x2300, f.to_le_bytes()).unwrap();
    let Invocation::Pending(job) = invoke(&c, &mut m, 201, &[d1, 0x2300, 1, 1, u64::MAX]) else {
        panic!("fence must park")
    };
    assert_eq!(job >> 32, d1 >> 32);
    assert_eq!(c.poll(&mut m, job).unwrap(), None);
    let routed = c.prepare_job(job);
    let lease = routed.try_lock().unwrap();
    let weak = routed.context.downgrade();
    c.retire();
    assert!(routed.context.0.retirement.lock().unwrap().is_some());
    drop(lease);
    assert!(routed.context.0.retirement.lock().unwrap().is_none());
    c.abandon(job);
    ok(&c, &mut m, 49, &[d1, f]);
    for d in [d2, d1, d0] {
        ok(&c, &mut m, 9, &[d]);
    }
    drop(routed);
    assert!(weak.upgrade().is_none());
    ok(&c, &mut m, 2, &[instance]);
}
#[test]
#[ignore = "requires original native Vulkan driver"]
fn hardware_suspension_waits_for_child_device_and_resumes_its_waiters() {
    let display = crate::Display::default();
    let c = Context::new(Backend::new().with_display(display.clone()));
    let mut m = memory();
    let (_, [_, child, _]) = devices(&c, &mut m);
    let call = c.prepare_job(child);
    let lease = call.try_lock().unwrap();
    let host = display.clone();
    let (send, recv) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        host.set_suspended(true);
        send.send(()).unwrap();
    });
    assert!(recv
        .recv_timeout(std::time::Duration::from_millis(20))
        .is_err());
    drop(lease);
    recv.recv_timeout(std::time::Duration::from_secs(2))
        .unwrap();
    worker.join().unwrap();
    assert!(call.try_lock().is_none());
    display.set_suspended(false);
    assert!(call.try_lock().is_some());
}

#[test]
#[ignore = "requires original native Vulkan driver"]
fn hardware_retiring_busy_child_defers_without_blocking_another_device() {
    let c = Context::new(Backend::new());
    let mut m = memory();
    let (_, [_, d1, d2]) = devices(&c, &mut m);
    let child = c.prepare_job(d1);
    let other = c.prepare_job(d2);
    let lease = child.try_lock().unwrap();
    c.retire();
    assert!(child.context.0.retirement.lock().unwrap().is_some());
    assert!(other.try_lock().is_some());
    drop(lease);
    assert!(child.context.0.retirement.lock().unwrap().is_none());
}

#[test]
#[ignore = "requires original native Vulkan driver"]
fn hardware_same_device_recorders_share_resources_but_not_pool_admission() {
    let c = Context::new(Backend::new());
    let mut m = memory();
    let (_instance, [device, _, _]) = devices(&c, &mut m);
    let count = u32::from_le_bytes(m.read_array(0x2100).unwrap());
    let family = (0..count)
        .find(|i| u32::from_le_bytes(m.read_array(0x2200 + u64::from(*i) * 24).unwrap()) & 2 != 0)
        .unwrap();
    let commands: [u64; 2] = std::array::from_fn(|_| {
        let pool = ok(&c, &mut m, 34, &[device, family as u64, 2, OUT]);
        let command = ok(&c, &mut m, 36, &[device, pool, OUT]);
        ok(&c, &mut m, 38, &[device, command, 0]);
        command
    });
    let arena = c.0.backend.read().unwrap();
    arena.0.with_recording_pool_locked(commands[0], || {
        let mut own = memory();
        for (i, f) in [0f32, 0., 32., 32., 0., 1.].into_iter().enumerate() {
            own.write_array(0x2400 + i as u64 * 4, f.to_le_bytes())
                .unwrap();
        }
        words(&mut own, &[device, commands[0], 0x2400]);
        assert!(matches!(
            c.prepare(&own, 75, AT, 24).unwrap().try_recording(&mut own),
            RecordingAdmission::Busy
        ));
        assert!(
            c.try_lock().is_none(),
            "resource control must exclude active recording"
        );
        struct Wake;
        impl trames_shared::IoWake for Wake {
            fn wake_io(&self, _: &Arc<trames_shared::IoSignal>) {}
        }
        let wake: Arc<dyn trames_shared::IoWake> = Arc::new(Wake);
        let signal = trames_shared::IoSignal::new(23, Arc::downgrade(&wake));
        let waiting = c.prepare(&own, 75, AT, 24).unwrap();
        let subscription = waiting.subscribe(&signal);
        assert!(matches!(
            waiting.try_recording(&mut own),
            RecordingAdmission::Busy
        ));
        assert!(
            !signal.ready(),
            "a failed pool admission must not wake itself"
        );
        drop(subscription);

        let peer = c.clone();
        let (send, recv) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let mut own = memory();
            for (i, f) in [0f32, 0., 32., 32., 0., 1.].into_iter().enumerate() {
                own.write_array(0x2400 + i as u64 * 4, f.to_le_bytes())
                    .unwrap();
            }
            ok(&peer, &mut own, 75, &[device, commands[1], 0x2400]);
            // End also belongs to this pool, not an unrelated completion scan.
            ok(&peer, &mut own, 39, &[device, commands[1]]);
            send.send(()).unwrap();
        });
        assert!(
            recv.recv_timeout(std::time::Duration::from_secs(2)).is_ok(),
            "another pool's native body was serialized"
        );
        worker.join().unwrap();
    });
    drop(arena);
    ok(&c, &mut m, 39, &[device, commands[0]]);
    assert!(c.try_lock().is_some());
}
