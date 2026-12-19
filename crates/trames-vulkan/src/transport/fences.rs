// SPDX-License-Identifier: GPL-3.0-or-later
//! Facts from accepted device replies. The graph lease orders ordinary
//! requests. A pending wait owns the original generations, never user pointers.
use super::{record, word, Packet, DONE, FENCE_FACTS, FENCE_WAITS, LOST, PENDING};
use alloc::{sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering::Relaxed};
use trames_shared::{collections::CatalogMap, state::Catalog};

const IDLE: u8 = 0;
const IN_FLIGHT: u8 = 1;
const SIGNALED: u8 = 2;
pub(super) type Generation = Arc<AtomicU8>;

#[derive(Default)]
struct Device {
    clean: AtomicBool,
    publishing: AtomicUsize,
    fences: Catalog<CatalogMap<u64, Generation>>,
}
// Keep previously certified results out of reach while a device reply
// is still suspended on a Guest page. No mapping or graph lease is held.
pub(super) struct Publication(Arc<Device>);
impl Drop for Publication {
    fn drop(&mut self) {
        self.0.publishing.fetch_sub(1, Relaxed);
    }
}
impl Device {
    fn readable(&self) -> bool {
        self.clean.load(Relaxed) && self.publishing.load(Relaxed) == 0
    }
    fn get(&self, id: u64) -> Option<Generation> {
        self.fences.inspect(|fences| fences.get(&id).cloned())
    }
}

pub(super) struct Facts {
    flags: u64,
    devices: Catalog<CatalogMap<u64, Arc<Device>>>,
}

// The list is the first record in the *original* submission snapshot.
// Mapping records can follow it. Never reread mutable user data on rearm.
fn list<'a>(a: &[u64; 16], input: &'a [u8]) -> Option<&'a [u8]> {
    let (base, bytes, _) = record(input)?;
    (base == a[1] && a[2] != 0 && a[2].checked_mul(8)? == bytes.len() as u64).then_some(bytes)
}
fn ids(bytes: &[u8]) -> impl Iterator<Item = u64> + '_ {
    bytes
        .chunks_exact(8)
        .map(|b| u64::from_le_bytes(b.try_into().unwrap()))
}

impl Facts {
    pub(super) fn new(flags: u64) -> Self {
        Self {
            flags,
            devices: Catalog::default(),
        }
    }
    fn device(&self, id: u64) -> Option<Arc<Device>> {
        self.devices.inspect(|devices| devices.get(&id).cloned())
    }
    pub(super) fn local(&self, op: u64, a: &[u64; 16], input: &[u8]) -> Option<u64> {
        if !matches!(op, 51 | 201) || self.flags & FENCE_FACTS == 0 {
            return None;
        }
        let device = self.device(a[0])?;
        if op == 51 {
            return match device.get(a[1])?.load(Relaxed) {
                IDLE => Some(1), // VK_NOT_READY, no producer has received this generation.
                SIGNALED if device.readable() => Some(0),
                _ => None,
            };
        }
        if self.flags & FENCE_WAITS == 0 || a[3] > 1 {
            return None;
        }
        let all = a[3] == 1;
        let mut satisfied = all;
        let mut idle = !all;
        for id in ids(list(a, input)?) {
            let state = device.get(id)?.load(Relaxed);
            if all {
                satisfied &= state == SIGNALED;
                idle |= state == IDLE;
            } else {
                satisfied |= state == SIGNALED;
                idle &= state == IDLE;
            }
        }
        if satisfied && device.readable() {
            Some(0)
        } else if idle && a[4] == 0 {
            Some(2) // VK_TIMEOUT
        } else {
            None
        }
    }

    pub(super) fn is_clean(&self, device: u64) -> bool {
        self.flags & FENCE_FACTS != 0 && self.device(device).is_some_and(|d| d.readable())
    }
    pub(super) fn can_batch_destroy(&self, device: u64, fence: u64) -> bool {
        self.flags & FENCE_FACTS != 0 && self.device(device).and_then(|d| d.get(fence)).is_some()
    }
    pub(super) fn defer_destroy(&self, device: u64, fence: u64) {
        if let Some(device) = self.device(device) {
            device.fences.edit(|f| {
                f.remove(&fence);
            });
        }
    }
    pub(super) fn can_batch_reset(&self, a: &[u64; 16], input: &[u8]) -> bool {
        if self.flags & FENCE_FACTS == 0 || a[2] > 65536 {
            return false;
        }
        let Some(device) = self.device(a[0]) else {
            return false;
        };
        if a[2] == 0 {
            return device
                .get(a[1])
                .is_some_and(|f| f.load(Relaxed) != IN_FLIGHT);
        }
        let Some(bytes) = list(a, input) else {
            return false;
        };
        ids(bytes).all(|id| device.get(id).is_some_and(|f| f.load(Relaxed) != IN_FLIGHT))
    }
    pub(super) fn defer_reset(&self, a: &[u64; 16], input: &[u8]) {
        let Some(device) = self.device(a[0]) else {
            return;
        };
        device.fences.edit(|f| {
            if a[2] == 0 {
                f.insert(a[1], Arc::new(AtomicU8::new(IDLE)));
            } else if let Some(bytes) = list(a, input) {
                for id in ids(bytes) {
                    f.insert(id, Arc::new(AtomicU8::new(IDLE)));
                }
            }
        });
    }
    pub(super) fn publishing(&self, device: u64) -> Option<Publication> {
        let device = self.device(device)?;
        device.publishing.fetch_add(1, Relaxed);
        Some(Publication(device))
    }
    pub(super) fn forget(&self, device: u64) {
        self.devices.edit(|devices| devices.remove(&device));
    }
    // Mark handoff even for a suspended acquisition. Only the host can
    // report completion after this point. NOT_READY is never sticky.
    pub(super) fn begin(&self, op: u64, a: &[u64; 16], input: &[u8]) -> Vec<Generation> {
        let mut targets = Vec::new();
        if self.flags & FENCE_FACTS == 0 || !matches!(op, 52 | 56 | 120 | 271 | 90 | 201 | 251) {
            return targets;
        }
        let Some(device) = self.device(a[0]) else {
            return targets;
        };
        let handoff = match op {
            52 | 56 | 120 | 271 => a[4],
            90 | 251 => a[3],
            _ => 0,
        };
        if handoff != 0 {
            if let Some(fence) = device.get(handoff) {
                fence.store(IN_FLIGHT, Relaxed);
                if op == 251 {
                    targets.push(fence);
                }
            }
        }
        if op == 201 && (a[2] == 1 || a[3] == 1) {
            if let Some(bytes) = list(a, input) {
                targets.extend(ids(bytes).filter_map(|id| device.get(id)));
            }
        }
        targets
    }

    pub(super) fn response(
        &self,
        request: (u64, &[u64; 16]),
        p: &Packet,
        input: &[u8],
        reply: &[u8],
        targets: &[Generation],
        delivered: bool,
    ) {
        let (op, a) = request;
        if self.flags & FENCE_FACTS == 0
            || crate::protocol::records_only(op)
            || matches!(op, 39 | 276 | 277)
        {
            return;
        }
        if op == 2 && p.status == DONE {
            // Instance teardown may also retire its primary device.
            self.devices.edit(|devices| {
                let primary = devices
                    .iter()
                    .find_map(|(&id, _)| (id >> 32 == a[0] >> 32).then_some(id));
                if let Some(id) = primary {
                    devices.remove(&id);
                }
            });
            return;
        }
        if (op == 9 && p.status == DONE) || p.value == LOST {
            self.forget(a[0]);
            return;
        }
        let success = p.status == DONE && p.value == 0;
        let device = match self.device(a[0]) {
            Some(device) => device,
            None if (op == 48 && success)
                || (delivered
                    && p.status == DONE
                    && p.deadline_ns == a[0]
                    && a[0] != 0
                    && a[0] != u64::MAX) =>
            {
                let device = Arc::new(Device::default());
                self.devices
                    .edit(|devices| devices.insert(a[0], device.clone()));
                device
            }
            None => return,
        };
        // A completed reply attests only for its own device. A later map,
        // submission or descriptor update can reintroduce pending writes.
        // Keep the slow path on partial replies and failed writeback.
        if p.status != PENDING {
            device.clean.store(
                delivered && p.status == DONE && p.deadline_ns == a[0] && a[0] != u64::MAX,
                Relaxed,
            );
        }
        if !success {
            return;
        }
        match op {
            48 => {
                if let Some(id) = record(reply).and_then(|(_, bytes, _)| word(bytes, 0)) {
                    let state = if a[1] & 1 != 0 { SIGNALED } else { IDLE };
                    device
                        .fences
                        .edit(|f| f.insert(id, Arc::new(AtomicU8::new(state))));
                }
            }
            49 => {
                device.fences.edit(|f| f.remove(&a[1]));
            }
            50 => {
                device.fences.edit(|f| {
                    if a[2] == 0 {
                        f.insert(a[1], Arc::new(AtomicU8::new(IDLE)));
                    } else if let Some(bytes) = list(a, input) {
                        for id in ids(bytes) {
                            f.insert(id, Arc::new(AtomicU8::new(IDLE)));
                        }
                    } else {
                        *f = CatalogMap::default();
                    }
                });
            }
            51 if delivered => {
                if let Some(fence) = device.get(a[1]) {
                    fence.store(SIGNALED, Relaxed);
                }
            }
            201 | 251 if delivered => {
                for fence in targets {
                    fence.store(SIGNALED, Relaxed);
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::append;
    fn args(fields: &[u64]) -> [u64; 16] {
        let mut a = [0; 16];
        a[..fields.len()].copy_from_slice(fields);
        a
    }
    fn array(data: &[u64]) -> Vec<u8> {
        let mut buf = Vec::new();
        let bytes = append(&mut buf, usize::MAX, 0x1000, 8 * data.len()).unwrap();
        for (dst, word) in bytes.chunks_exact_mut(8).zip(data) {
            dst.copy_from_slice(&word.to_le_bytes());
        }
        buf
    }
    fn reply(device: u64) -> Packet {
        Packet {
            status: DONE,
            deadline_ns: device,
            ..Default::default()
        }
    }
    fn create(f: &Facts, dev: u64, fence: u64, signaled: bool) {
        let a = args(&[dev, u64::from(signaled), 0x1000]);
        f.response((48, &a), &reply(dev), &[], &array(&[fence]), &[], true);
    }
    #[test]
    fn status_requires_an_unbound_generation_or_a_delivered_clean_result() {
        let f = Facts::new(FENCE_FACTS);
        let a = args(&[10, 41]);
        create(&f, 10, 41, false);
        assert_eq!(f.local(51, &a, &[]), Some(1));
        assert_eq!(f.local(51, &args(&[11, 41]), &[]), None);
        for op in [52, 56, 120, 271, 90, 251] {
            let submit = args(&[10, 0, 0, 41, 41]);
            f.begin(op, &submit, &[]);
            assert_eq!(f.local(51, &a, &[]), None);
            let mut pending = reply(10);
            pending.value = 1;
            f.response((51, &a), &pending, &[], &[], &[], true);
            assert_eq!(f.local(51, &a, &[]), None);
            f.response((51, &a), &reply(10), &[], &[], &[], false);
            assert_eq!(f.local(51, &a, &[]), None);
            f.response((51, &a), &reply(10), &[], &[], &[], true);
            assert_eq!(f.local(51, &a, &[]), Some(0));
            f.response((50, &a), &reply(10), &[], &[], &[], true);
            assert_eq!(f.local(51, &a, &[]), Some(1));
        }
        f.response((49, &a), &reply(10), &[], &[], &[], true);
        assert_eq!(f.local(51, &a, &[]), None);
    }
    #[test]
    fn later_producers_revoke_an_older_fence_until_readback_and_page_publication() {
        let f = Facts::new(FENCE_FACTS);
        let a = args(&[12, 1]);
        create(&f, 12, 1, true);
        for op in [17, 33, 52, 56, 120, 216, 250, 271] {
            assert_eq!(f.local(51, &a, &[]), Some(0));
            f.response((op, &a), &reply(u64::MAX), &[], &[], &[], true);
            assert_eq!(f.local(51, &a, &[]), None);
            f.response((51, &a), &reply(13), &[], &[], &[], true);
            assert_eq!(f.local(51, &a, &[]), None);
            let copy1 = f.publishing(12).unwrap();
            let copy2 = f.publishing(12).unwrap();
            f.response((51, &a), &reply(12), &[], &[], &[], true);
            drop(copy1);
            assert_eq!(f.local(51, &a, &[]), None);
            drop(copy2);
        }
        assert_eq!(f.local(51, &a, &[]), Some(0));
        f.response((9, &a), &reply(12), &[], &[], &[], true);
        assert_eq!(f.local(51, &a, &[]), None);
    }
    #[test]
    fn waits_use_captured_members_and_do_not_resurrect_reset_or_reused_fences() {
        let f = Facts::new(FENCE_FACTS | FENCE_WAITS);
        create(&f, 5, 11, true);
        create(&f, 5, 12, false);
        let pair = array(&[11, 12]);
        let any = args(&[5, 0x1000, 2, 0, 0]);
        let all = args(&[5, 0x1000, 2, 1, 0]);
        assert_eq!(f.local(201, &any, &pair), Some(0));
        assert_eq!(f.local(201, &all, &pair), Some(2));
        assert_eq!(f.local(201, &any, &array(&[11, 23])), None);
        assert_eq!(f.local(201, &all, &array(&[11])), None);
        assert!(f.begin(201, &any, &pair).is_empty());
        let targets = f.begin(201, &all, &pair);
        f.response((50, &all), &reply(5), &pair, &[], &[], true);
        f.response((201, &all), &reply(5), &[], &[], &targets, true);
        assert_eq!(f.local(201, &any, &pair), Some(2));
        let targets = f.begin(201, &all, &pair);
        f.response((201, &all), &reply(5), &[], &[], &targets, true);
        assert_eq!(f.local(201, &all, &pair), Some(0));
        create(&f, 5, 12, false);
        f.response((201, &all), &reply(5), &[], &[], &targets, true);
        assert_eq!(f.local(51, &args(&[5, 12]), &[]), Some(1));
    }
    #[test]
    fn older_peers_unsupported_waits_and_device_loss_require_the_monitor() {
        let a = args(&[7, 9]);
        for caps in [0, FENCE_FACTS] {
            let f = Facts::new(caps);
            create(&f, 7, 9, true);
            assert_eq!(f.local(201, &args(&[7, 0x1000, 1, 1]), &array(&[9])), None);
            if caps == 0 {
                assert_eq!(f.local(51, &a, &[]), None);
            }
            let mut lost = reply(7);
            lost.value = LOST;
            f.response((51, &a), &lost, &[], &[], &[], true);
            assert_eq!(f.local(51, &a, &[]), None);
        }
    }
    #[test]
    fn deferred_fence_reset_destroy_and_clean_device_tracking() {
        let f = Facts::new(FENCE_FACTS | FENCE_WAITS);
        // Timeline-only device without any vkCreateFence still tracks clean_device.
        assert!(!f.is_clean(42));
        f.response((54, &args(&[42])), &reply(42), &[], &[], &[], true);
        assert!(f.is_clean(42));
        f.response((56, &args(&[42])), &reply(u64::MAX), &[], &[], &[], true);
        assert!(!f.is_clean(42));
        f.response((202, &args(&[42])), &reply(42), &[], &[], &[], true);
        assert!(f.is_clean(42));

        // Deferred reset/destroy require known non-in-flight fences.
        create(&f, 42, 10, true);
        create(&f, 42, 11, false);
        assert!(f.can_batch_destroy(42, 10));
        assert!(!f.can_batch_destroy(42, 99));
        let pair = array(&[10, 11]);
        let batch_reset = args(&[42, 0x1000, 2]);
        assert!(f.can_batch_reset(&batch_reset, &pair));
        assert!(f.can_batch_reset(&args(&[42, 10]), &[]));
        assert!(!f.can_batch_reset(&args(&[42, 99]), &[]));

        // In-flight fence cannot be deferred for reset.
        let targets = f.begin(56, &args(&[42, 0, 0, 0, 11]), &[]);
        assert!(targets.is_empty());
        assert!(!f.can_batch_reset(&args(&[42, 11]), &[]));
        assert!(!f.can_batch_reset(&batch_reset, &pair));

        // Deferred single reset updates local status to NOT_READY and swaps generation.
        let old_targets = f.begin(201, &args(&[42, 0x1000, 1, 1]), &array(&[10]));
        f.defer_reset(&args(&[42, 10]), &[]);
        assert_eq!(f.local(51, &args(&[42, 10]), &[]), Some(1));
        f.response(
            (201, &args(&[42, 0x1000, 1, 1])),
            &reply(42),
            &[],
            &[],
            &old_targets,
            true,
        );
        assert_eq!(f.local(51, &args(&[42, 10]), &[]), Some(1));

        // Deferred destroy removes local status so queries flush to monitor.
        f.defer_destroy(42, 10);
        assert!(!f.can_batch_destroy(42, 10));
        assert_eq!(f.local(51, &args(&[42, 10]), &[]), None);
    }
}
