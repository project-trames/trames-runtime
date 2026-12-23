// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use alloc::alloc::{alloc_zeroed, dealloc, Layout as Allocation};

struct Grant(usize, Allocation);
impl Drop for Grant {
    fn drop(&mut self) {
        // SAFETY: test holds the grant until the NIC and emulated device stop.
        unsafe { dealloc(self.0 as *mut u8, self.1) }
    }
}
fn device(count: usize, test: impl FnOnce(&mut Nic)) {
    let layout = Layout::new(count, 2048).unwrap();
    let alloc = Allocation::from_size_align(layout.bytes(), 4096).unwrap();
    // SAFETY: fresh aligned memory, released by Grant.
    let grant = Grant(unsafe { alloc_zeroed(alloc) } as usize, alloc);
    assert_ne!(grant.0, 0);
    // SAFETY: this test is the only device accessing the grant, synchronously.
    let mut nic = unsafe { Nic::new(grant.0, 0x200000, layout, Arc::default(), |_| {}) }.unwrap();
    test(&mut nic);
}

fn complete(q: &Queue, id: u32, len: u32) {
    let idx = q.word(q.layout.used + 2);
    let seq = idx.load(Relaxed);
    let at = q.base + q.layout.used + 4 + 8 * usize::from(seq & (q.layout.count - 1));
    // SAFETY: the fake device writes one element inside the used ring.
    unsafe {
        (at as *mut u32).write(id);
        ((at + 4) as *mut u32).write(len);
    }
    idx.store(seq.wrapping_add(1), Release);
}
fn frame(n: u8) -> EthernetFrame {
    EthernetFrame::build([2, 0, 0, 0, 0, 2], [2, 0, 0, 0, 0, 1], 0x88b5, &[n])
}
#[test]
fn grant_layout_is_checked_before_touching_memory() {
    for count in [0, 3, 65536, usize::MAX] {
        assert!(Layout::new(count, 2048).is_none());
    }
    assert!(Layout::new(8, 1500).is_none());
    assert!(Layout::new(32768, 2048).is_some());
    let layout = Layout::new(16, 2048).unwrap();
    // SAFETY: unusable grants are rejected before publishing an RX descriptor.
    for (base, dma) in [(1, 0), (4096, u64::MAX - 4095), (usize::MAX - 4095, 0)] {
        assert!(unsafe { Nic::new(base, dma, layout, Arc::default(), |_| panic!()) }.is_none());
    }
}
#[test]
fn completion_validation_and_receive_ownership() {
    device(2, |nic| {
        let mut out = Vec::new();
        let frame = frame(17);
        let slot = nic.rx.base + nic.rx.slot(1);
        // SAFETY: both RX descriptors have been offered to the fake device.
        unsafe {
            (slot as *mut u8)
                .add(HEADER)
                .copy_from_nonoverlapping(frame.0.as_ptr(), frame.0.len());
        }
        complete(&nic.rx, 1, (HEADER + frame.0.len()) as u32);
        complete(&nic.rx, 0, u32::MAX);
        nic.receive(2, &mut out);
        assert_eq!(out.len(), 1);
        unsafe {
            (slot as *mut u8).add(HEADER).write(0);
        }
        assert_eq!(out[0].1 .0, frame.0);
        assert!(!nic.has_pending());
        complete(&nic.rx, 2, 42);
        nic.receive(2, &mut out);
        assert!(nic.events.is_none());
        assert!(!nic.has_pending());
        assert_eq!(nic.send(None, frame), 1);
        nic.close();
    });
}
#[test]
fn completed_descriptors_are_not_reused_before_publication() {
    device(2, |nic| {
        for n in 0..4 {
            assert_eq!(nic.send(None, frame(n)), 0);
        }
        assert_eq!(nic.send(None, frame(5)), 1);
        nic.flush();
        assert!(!nic.has_pending());
        complete(&nic.tx, 1, 0);
        assert!(nic.has_pending());
        nic.flush();
        assert_eq!(nic.backlog.len(), 1);
        assert_eq!(nic.tx.published, 3);
        complete(&nic.tx, 0, 0);
        complete(&nic.tx, 0, 0);
        nic.flush();
        assert!(nic.events.is_none());
    });
}
#[test]
fn split_indices_roll_over_and_notification_suppression_is_respected() {
    device(1, |nic| {
        let f = frame(1);
        for i in 0..=65536 {
            nic.tx.post(Some(&f));
            nic.tx
                .word(nic.tx.layout.used)
                .store((i % 2) as u16, Release);
            assert_eq!(nic.tx.publish(), i % 2 == 0);
            assert!(!nic.tx.publish());
            complete(&nic.tx, 0, 0);
            nic.drain_tx();
            assert!(nic.events.is_some());
        }
        assert_eq!(nic.tx.retired.load(Relaxed), 1);
        assert!(!nic.has_pending());
    });
}

#[test]
fn duplicate_rx_and_overrun_stop_the_device_without_republishing_slots() {
    device(2, |nic| {
        complete(&nic.rx, 0, 0);
        complete(&nic.rx, 0, 0);
        nic.receive(2, &mut Vec::new());
        assert!(nic.events.is_none());
        assert_eq!(nic.rx.published, 2);
    });
    device(2, |nic| {
        nic.rx.word(nic.rx.layout.used + 2).store(3, Release);
        nic.receive(2, &mut Vec::new());
        assert!(nic.events.is_none());
        assert_eq!(nic.rx.retired.load(Relaxed), 0);
    });
}

#[test]
fn shared_irq_only_observes_outstanding_rx_or_tx() {
    device(2, |nic| {
        let events = nic.completions();
        // SAFETY: device holds the DMA grant throughout this test.
        let irq = || {
            events
                .upgrade()
                .is_some_and(|active| unsafe { active.interrupt() })
        };
        assert!(!irq());
        complete(&nic.rx, 0, 0);
        assert!(irq());
        assert_eq!(nic.rx.take(), Ok(Some((0, 0))));
        assert!(!irq());
        nic.tx.post(Some(&frame(1)));
        nic.tx.publish();
        complete(&nic.tx, 0, 0);
        assert!(irq());
        nic.drain_tx();
        assert!(!irq());
        nic.rx.retired.store(u16::MAX, Relaxed);
        nic.rx.word(nic.rx.layout.used + 2).store(0, Release);
        assert!(irq());
        nic.close();
        assert!(!irq());
        assert!(events.upgrade().is_none());
    });
}
