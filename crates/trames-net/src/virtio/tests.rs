// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use alloc::alloc::{alloc_zeroed, dealloc, Layout as Allocation};

impl Nic {
    fn first(&self) -> &Pair {
        self.pairs[0].as_deref().unwrap()
    }
    fn first_mut(&mut self) -> &mut Pair {
        self.pairs[0].as_deref_mut().unwrap()
    }
}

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
        let slot = nic.first().rx.base + nic.first().rx.slot(1);
        // SAFETY: both RX descriptors have been offered to the fake device.
        unsafe {
            (slot as *mut u8)
                .add(HEADER)
                .copy_from_nonoverlapping(frame.0.as_ptr(), frame.0.len());
        }
        complete(&nic.first().rx, 1, (HEADER + frame.0.len()) as u32);
        complete(&nic.first().rx, 0, u32::MAX);
        nic.receive(2, &mut out);
        assert_eq!(out.len(), 1);
        unsafe {
            (slot as *mut u8).add(HEADER).write(0);
        }
        assert_eq!(out[0].1 .0, frame.0);
        assert!(!nic.has_pending());
        complete(&nic.first().rx, 2, 42);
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
        complete(&nic.first().tx, 1, 0);
        assert!(nic.has_pending());
        nic.flush();
        assert_eq!(nic.first().backlog.len(), 1);
        assert_eq!(nic.first().tx.published, 3);
        complete(&nic.first().tx, 0, 0);
        complete(&nic.first().tx, 0, 0);
        nic.flush();
        assert!(nic.events.is_none());
    });
}
#[test]
fn split_indices_roll_over_and_notification_suppression_is_respected() {
    device(1, |nic| {
        let f = frame(1);
        for i in 0..=65536 {
            nic.first_mut()
                .tx
                .post(Some(Transmission::frame(&f, [0; HEADER])));
            nic.first()
                .tx
                .word(nic.first().tx.layout.used)
                .store((i % 2) as u16, Release);
            assert_eq!(nic.first_mut().tx.publish(), i % 2 == 0);
            assert!(!nic.first_mut().tx.publish());
            complete(&nic.first().tx, 0, 0);
            nic.first_mut().drain_tx();
            assert!(nic.events.is_some());
        }
        assert_eq!(nic.first().tx.retired.load(Relaxed), 1);
        assert!(!nic.has_pending());
    });
}

#[test]
fn duplicate_rx_and_overrun_stop_the_device_without_republishing_slots() {
    device(2, |nic| {
        complete(&nic.first().rx, 0, 0);
        complete(&nic.first().rx, 0, 0);
        nic.receive(2, &mut Vec::new());
        assert!(nic.events.is_none());
        assert_eq!(nic.first().rx.published, 2);
    });
    device(2, |nic| {
        nic.first()
            .rx
            .word(nic.first().rx.layout.used + 2)
            .store(3, Release);
        nic.receive(2, &mut Vec::new());
        assert!(nic.events.is_none());
        assert_eq!(nic.first().rx.retired.load(Relaxed), 0);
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
        complete(&nic.first().rx, 0, 0);
        assert!(irq());
        assert_eq!(nic.first_mut().rx.take(), Ok(Some((0, 0))));
        assert!(!irq());
        nic.first_mut()
            .tx
            .post(Some(Transmission::frame(&frame(1), [0; HEADER])));
        nic.first_mut().tx.publish();
        complete(&nic.first().tx, 0, 0);
        assert!(irq());
        nic.first_mut().drain_tx();
        assert!(!irq());
        nic.first().rx.retired.store(u16::MAX, Relaxed);
        nic.first()
            .rx
            .word(nic.first().rx.layout.used + 2)
            .store(0, Release);
        assert!(irq());
        nic.close();
        assert!(!irq());
        assert!(events.upgrade().is_none());
    });
}

#[cfg(not(target_os = "none"))]
#[test]
fn device_and_driver_exchange_frames_across_ring_and_index_wrap() {
    device(2, |nic| {
        // SAFETY: the fixture holds one aligned, exclusive device grant.
        let mut backend = unsafe {
            Device::new(
                nic.first().rx.base as *mut u8,
                nic.first().rx.dma,
                nic.first().rx.layout,
            )
        }
        .unwrap();
        let mut inbound = Vec::new();
        for seq in 0..=65536 {
            let f = frame(seq as u8);
            assert_eq!(nic.send(None, f.clone()), 0);
            assert!(backend.pop_tx().unwrap().is_none());
            nic.flush();
            assert_eq!(backend.pop_tx().unwrap().unwrap().0, f.0);
            assert!(backend.push_rx(&f).unwrap());
            nic.receive(2, &mut inbound);
            assert_eq!(inbound.pop().unwrap().1 .0, f.0);
        }
        for n in 0..2 {
            assert!(backend.push_rx(&frame(n)).unwrap());
        }
        assert!(!backend.push_rx(&frame(3)).unwrap());
        nic.receive(2, &mut inbound);
        assert_eq!(inbound.len(), 2);
        assert!(backend.push_rx(&frame(3)).unwrap());
    })
}

#[cfg(not(target_os = "none"))]
#[test]
fn device_requires_its_own_slot_and_negotiated_lengths() {
    device(2, |nic| {
        // SAFETY: fixture owns both ends, with no active driver during edits.
        let mut backend = unsafe {
            Device::new(
                nic.first().rx.base as *mut u8,
                nic.first().rx.dma,
                nic.first().rx.layout,
            )
        }
        .unwrap();
        let desc = nic.first().rx.base as *mut u64;
        let reserved = unsafe { desc.read() };
        unsafe { desc.write(reserved + nic.first().rx.layout.stride as u64) };
        assert!(backend.push_rx(&frame(1)).is_err());
        unsafe {
            desc.write(reserved);
            desc.add(1).write((u64::from(WRITE) << 32) | 0xffff);
        }
        assert!(backend.push_rx(&frame(2)).is_err());
        assert_eq!(nic.first().rx.pending(), 0);
    })
}

#[test]
fn private_gso_needs_both_an_offer_and_explicit_valid_tcp_metadata() {
    let layout = Layout::new(4, gso::GSO_STRIDE).unwrap();
    let packet = crate::conntrack::message(
        "10.0.0.2:4001".parse().unwrap(),
        "192.0.2.2:4002".parse().unwrap(),
        6,
        0x18,
        &[5; 4096],
    );
    let f = EthernetFrame::build([2, 0, 0, 0, 0, 2], [2, 0, 0, 0, 0, 1], 0x0800, &packet);
    let header = f.tcp_gso_header().unwrap();
    assert_eq!(header, [0, 1, 54, 0, 180, 5, 0, 0, 0, 0]);
    for offer in [false, true] {
        let alloc = Allocation::from_size_align(layout.bytes(), 4096).unwrap();
        // SAFETY: aligned zeroed storage remains exclusively owned by this test.
        let grant = Grant(unsafe { alloc_zeroed(alloc) } as usize, alloc);
        assert_ne!(grant.0, 0);
        let word = grant.0 + layout.span + layout.avail + 8 + 2 * layout.count as usize;
        // SAFETY: the two aligned negotiation words are in the unused tail
        // of this four-entry TX avail ring. No other thread accesses it.
        if offer {
            unsafe { (word as *mut u16).write(0x5453) }
        }
        // SAFETY: the caller owns the complete grant until Nic drops.
        let mut nic =
            unsafe { Nic::new(grant.0, 0x200000, layout, Arc::default(), |_| {}) }.unwrap();
        assert_eq!(nic.local_id(), 2);
        nic = nic.with_id(37);
        assert_eq!(nic.local_id(), 37);
        assert_eq!(nic.private_tcp_gso(), offer);
        assert_eq!(
            nic.first()
                .tx
                .word(word + 2 - nic.first().tx.base)
                .load(Acquire),
            if offer { 0x5347 } else { 0 }
        );
        assert_eq!(nic.send_tcp_batch(f.clone()), usize::from(!offer));
        let src = f.source();
        let dst = f.destination();
        assert_eq!(nic.send_tcp_parts(src, dst, 0x86dd, &packet), 1);
        assert_eq!(
            nic.send_tcp_parts(src, dst, 0x0800, &packet),
            usize::from(!offer)
        );
        if offer {
            assert_eq!(nic.send(None, f.clone()), 1, "no raw promotion");
            let start = nic.first().tx.base + nic.first().tx.slot(0);
            // SAFETY: the mock device inspects a slot after the driver filled it.
            assert_eq!(
                unsafe { core::slice::from_raw_parts(start as *const u8, HEADER) },
                header
            );
            // SAFETY: both descriptor slots have been filled, and the
            // device has not returned either. Check the complete record.
            let other = nic.first().tx.base + nic.first().tx.slot(1);
            let length = HEADER + f.0.len();
            unsafe {
                assert_eq!(
                    core::slice::from_raw_parts(start as *const u8, length),
                    core::slice::from_raw_parts(other as *const u8, length)
                );
            }
            for _ in 0..2 {
                assert_eq!(nic.send_tcp_parts(src, dst, 0x0800, &packet), 0);
            }
            assert!(nic.first().tx.free.is_empty());
            for _ in 0..layout.count {
                assert_eq!(nic.send_tcp_parts(src, dst, 0x0800, &packet), 0);
            }
            assert_eq!(nic.send_tcp_parts(src, dst, 0x0800, &packet), 1);
            for (frame, tag) in &nic.first().backlog {
                assert_eq!(frame.0, f.0);
                assert_eq!(*tag, header);
            }
        }
        let mut out = Vec::new();
        for (id, valid) in [false, true].into_iter().enumerate() {
            let mut h = header;
            if !valid {
                h[4] ^= 1;
            }
            let slot = (nic.first().rx.base + nic.first().rx.slot(id as u16)) as *mut u8;
            // SAFETY: the fake device owns both posted slots until completion.
            unsafe {
                slot.copy_from_nonoverlapping(h.as_ptr(), HEADER);
                slot.add(HEADER)
                    .copy_from_nonoverlapping(f.0.as_ptr(), f.0.len());
            }
            complete(&nic.first().rx, id as u32, (HEADER + f.0.len()) as u32);
        }
        nic.receive(4, &mut out);
        assert_eq!(out.len(), usize::from(offer));
    }
}
mod multiqueue;
mod scheduling;
