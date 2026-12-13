// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use trames_memory::MemoryError;

impl Fault {
    /// The original thread inbox owns precise synchronous fault information.
    /// Keep the same forced-fault policy for solo and source executors.
    #[inline]
    pub fn queue(self, actions: &Actions, mask: u64, inbox: &Inbox) -> bool {
        self.queue_for::<crate::GuestAbi>(actions, mask, inbox)
    }
    pub fn queue_for<A: trames_execution::GuestAbi>(
        self,
        actions: &Actions,
        mask: u64,
        inbox: &Inbox,
    ) -> bool {
        let signal = self.signal;
        if !(1..32).contains(&signal) {
            return false;
        }
        let queued = actions.with_action(signal, |action| {
            let Some(info) = self.precise::<A>(action, mask) else {
                return false;
            };
            inbox.replace_fault_quiet(signal, info);
            true
        });
        if queued {
            inbox.changed();
        }
        queued
    }
    pub fn bad_frame(address: u64, memory: &impl CpuMemory) -> Self {
        // arm64_notify_segfault uses find_vma, so a hole below a later
        // mapping is ACCERR too. This metadata observation never loads pages.
        Self {
            signal: 11,
            code: if memory.mapped_at_or_after(address) {
                2
            } else {
                1
            },
            address: address & 0x00ff_ffff_ffff_ffff,
        }
    }
    pub fn memory(pc: u64, error: &MemoryError) -> Self {
        use MemoryError as M;
        let (signal, code, address) = match error {
            M::Limit => (9, 0, pc),
            M::Bus(address) => (7, 2, *address),
            M::BackingIo(_) => (7, 3, pc),
            M::Alignment(address) => (7, 1, *address),
            M::Permission { address, .. } => (11, 2, *address),
            M::Unmapped(address) | M::AddressRange(address) => (11, 1, *address),
            _ => (11, 1, pc),
        };
        Self {
            signal,
            code,
            address,
        }
    }
}
impl Signals {
    /// A synchronous fault cannot remain ignored/masked. Return false when the
    /// task group must terminate. Preserve precise fault info over an earlier
    /// asynchronous signal of the same number, as the existing runtime does.
    pub fn force_fault(&mut self, fault: Fault) -> bool {
        fault.queue(&self.actions, self.mask, &self.io.inbox)
    }
    pub fn force_fault_for<A: trames_execution::GuestAbi>(&mut self, fault: Fault) -> bool {
        fault.queue_for::<A>(&self.actions, self.mask, &self.io.inbox)
    }
    pub fn select(&self, stopped: bool, defer_handlers: bool) -> Option<(u32, bool)> {
        self.io.select_return(self.mask, stopped, || {
            if defer_handlers {
                self.actions.masks().1
            } else {
                0
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn original_fault_replaces_only_its_thread_info_and_has_delivery_priority() {
        let task = IoTask::default();
        let actions = Actions::default();
        actions.set(
            11,
            Action {
                handler: 0x1000,
                ..Default::default()
            },
        );
        task.inbox.enqueue(2, Info::default()).unwrap();
        task.inbox
            .enqueue(
                11,
                Info {
                    code: 99,
                    ..Default::default()
                },
            )
            .unwrap();
        task.process()
            .enqueue(
                11,
                Info {
                    code: 77,
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(Fault {
            signal: 11,
            code: 2,
            address: 0xab00000000003456
        }
        .queue(&actions, 0, &task.inbox));
        assert_eq!(task.next_delivery(u64::MAX), Some((11, false)));
        let info = task.inbox.peek(11).unwrap();
        #[cfg(not(feature = "guest-amd64"))]
        let expected_address = 0x3456;
        #[cfg(feature = "guest-amd64")]
        let expected_address = 0xab00000000003456;
        assert_eq!((info.code, info.fault), (2, Some(expected_address)));
        assert_eq!(task.process().peek(11).unwrap().code, 77);
        task.process().enqueue(9, Info::default()).unwrap();
        assert_eq!(task.next_delivery(u64::MAX), Some((9, true)));
        task.process().discard(9);
        task.inbox.discard(11);
        assert_eq!(task.next_delivery(u64::MAX), Some((2, false)));
        for (mask, handler) in [(1 << 10, 0x1000), (0, 1), (0, 0)] {
            actions.set(
                11,
                Action {
                    handler,
                    ..Default::default()
                },
            );
            assert!(!Fault {
                signal: 11,
                code: 1,
                address: 0x6789
            }
            .queue(&actions, mask, &task.inbox));
            assert!(task.inbox.peek(11).is_none());
            assert!(task.inbox.peek(2).is_some());
        }
    }
}
