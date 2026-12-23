// SPDX-License-Identifier: GPL-3.0-or-later
//! One control byte orders run admission against requests. It carries no guest
//! data except for TLB generation publication. The scheduler hands off task state.
use core::sync::atomic::{AtomicU8, Ordering::Relaxed};
pub const ORDINARY: u8 = 1;
pub const MEMORY: u8 = 2;
const RUNNING: u8 = 128;
pub const TLB: u8 = 4;
#[derive(Default)]
pub struct Requests(AtomicU8);
impl Requests {
    /// Publish first, even if the same bit has already interrupted this run.
    /// Every TLB request orders its own PTE and generation writes.
    fn publish(&self, reason: u8) -> u8 {
        let order = if reason & TLB != 0 {
            core::sync::atomic::Ordering::Release
        } else {
            Relaxed
        };
        self.0.fetch_or(reason, order)
    }
    /// Whether the request met an admitted hardware run. A stopped CPU keeps
    /// the bit without issuing an idle native cancellation.
    pub fn request(&self, reason: u8) -> bool {
        self.publish(reason) & RUNNING != 0
    }
    /// For transports which cancel a whole run, signal once per outstanding
    /// reason. The owner consumes these bits only outside Running. A second
    /// writer still needs to wait for its own generation on a running CPU.
    pub fn interrupt_once<E>(
        &self,
        reason: u8,
        interrupt: impl FnOnce() -> Result<(), E>,
    ) -> Result<bool, E> {
        let before = self.publish(reason);
        if before & RUNNING == 0 {
            return Ok(false);
        }
        if before & reason != reason {
            interrupt()?;
        }
        Ok(true)
    }
    pub fn take(&self) -> u8 {
        self.0
            .fetch_and(RUNNING, core::sync::atomic::Ordering::Acquire)
            & !RUNNING
    }
    /// Consume scheduler reasons without losing an independent TLB barrier.
    pub fn take_scheduler(&self) -> u8 {
        self.0
            .fetch_and(!(ORDINARY | MEMORY), core::sync::atomic::Ordering::Acquire)
            & (ORDINARY | MEMORY)
    }
    pub fn request_tlb(&self) -> bool {
        self.request(TLB)
    }
    pub fn take_tlb(&self) -> bool {
        self.0
            .fetch_and(!TLB, core::sync::atomic::Ordering::Acquire)
            & TLB
            != 0
    }
    pub fn running(&self) -> bool {
        self.0.load(Relaxed) & RUNNING != 0
    }
    pub fn peek(&self) -> u8 {
        self.0.load(Relaxed) & !RUNNING
    }
    pub fn ordinary(&self) -> bool {
        self.0.load(Relaxed) & ORDINARY != 0
    }
    pub fn enter(&self) -> Option<Running<'_>> {
        // Either a prior request prevents entry, or its fetch_or sees RUNNING
        // and must kick this run. No separate flag/store-load handshake.
        self.0.compare_exchange(0, RUNNING, Relaxed, Relaxed).ok()?;
        Some(Running(self))
    }
}
pub struct Running<'a>(&'a Requests);
impl Drop for Running<'_> {
    fn drop(&mut self) {
        self.0 .0.fetch_and(!RUNNING, Relaxed);
    }
}
#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    #[test]
    fn scheduler_consumption_preserves_a_mandatory_tlb_barrier() {
        let r = Requests::default();
        r.request_tlb();
        r.request(ORDINARY | MEMORY);
        assert_eq!(r.take_scheduler(), ORDINARY | MEMORY);
        assert_eq!(r.peek(), TLB);
        assert!(r.enter().is_none());
        assert!(r.take_tlb());
        assert!(r.enter().is_some());
    }
    #[test]
    fn stopped_memory_request_blocks_entry_without_a_native_kick() {
        let r = Requests::default();
        assert!(!r.request(MEMORY));
        assert_eq!(r.peek(), MEMORY);
        assert!(r.enter().is_none());
        assert_eq!(r.take(), MEMORY);
        assert_eq!(r.peek(), 0);
        assert!(r.enter().is_some());
    }
    #[test]
    fn repeated_interrupts_retain_every_barrier_without_recancelling_the_run() {
        let r = Requests::default();
        let mut kicks = 0;
        let mut request = |why| {
            r.interrupt_once(why, || {
                kicks += 1;
                Ok::<(), ()>(())
            })
            .unwrap()
        };
        assert!(!request(TLB));
        assert!(r.enter().is_none());
        assert!(r.take_tlb());
        for _ in 0..2 {
            let run = r.enter().unwrap();
            for _ in 0..16 {
                assert!(request(TLB));
                assert!(request(ORDINARY));
            }
            assert!(request(MEMORY));
            drop(run);
            assert_eq!(r.take(), ORDINARY | MEMORY | TLB);
        }
        assert_eq!(kicks, 6);
    }
    #[test]
    fn failed_native_kick_does_not_clear_a_published_barrier() {
        let r = Requests::default();
        let run = r.enter().unwrap();
        assert_eq!(r.interrupt_once(TLB, || Err(7)), Err(7));
        drop(run);
        assert!(r.enter().is_none());
        assert!(r.take_tlb());
    }
    #[test]
    fn running_requests_coalesce_without_losing_the_control_upgrade() {
        let r = Requests::default();
        let run = r.enter().unwrap();
        assert!(r.request(MEMORY));
        assert!(r.request(ORDINARY));
        assert!(r.ordinary());
        drop(run);
        assert_eq!(r.take(), MEMORY | ORDINARY);
        assert!(!r.ordinary());
        assert!(r.enter().is_some());
    }
    #[test]
    fn stopped_tlb_request_blocks_entry_until_the_flush_bit_is_consumed() {
        let r = Requests::default();
        assert!(!r.request_tlb());
        assert!(!r.running());
        assert!(r.enter().is_none());
        assert!(r.take_tlb());
        assert!(!r.take_tlb());
        assert!(r.enter().is_some());
    }
    #[test]
    fn tlb_completion_preserves_an_independent_scheduler_request() {
        let r = Requests::default();
        let run = r.enter().unwrap();
        assert!(r.request_tlb());
        assert!(r.request(MEMORY));
        drop(run);
        assert!(r.take_tlb());
        assert_eq!(r.peek(), MEMORY);
        assert!(r.enter().is_none());
        assert_eq!(r.take(), MEMORY);
        assert!(r.enter().is_some());
    }
    #[test]
    fn request_racing_entry_is_either_latched_or_kicks_the_original_run() {
        use alloc::sync::Arc;
        use std::sync::Barrier;
        for _ in 0..256 {
            let r = Arc::new(Requests::default());
            let barrier = Arc::new(Barrier::new(2));
            let done = Arc::new(Barrier::new(2));
            let peer = {
                let r = r.clone();
                let barrier = barrier.clone();
                let done = done.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    let kick = r.request(MEMORY);
                    done.wait();
                    kick
                })
            };
            barrier.wait();
            let run = r.enter();
            done.wait();
            let kick = peer.join().unwrap();
            assert_eq!(kick, run.is_some());
            drop(run);
            assert_eq!(r.take(), MEMORY);
        }
    }
}
