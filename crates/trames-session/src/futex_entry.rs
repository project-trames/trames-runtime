// SPDX-License-Identifier: GPL-3.0-or-later
//! Hosted futex memory, clock and delivery adapters.
use crate::{futex, run_queue::WaitState};
use std::{
    sync::Weak,
    time::{Instant, SystemTime, UNIX_EPOCH},
};
use trames_kernel::{
    futex::entry::{self, legacy},
    user_access::Failure,
};
use trames_memory::{CpuMemory, MemoryError, PageFault};
use trames_vfs::Errno;

pub(super) enum Error {
    Page(PageFault),
    Errno(Errno),
}

impl From<Failure<PageFault>> for Error {
    fn from(error: Failure<PageFault>) -> Self {
        match error {
            Failure::Page(fault) => Self::Page(fault),
            Failure::Error(errno) => Self::Errno(Errno(errno)),
        }
    }
}
impl Error {
    pub fn errno(self) -> Errno {
        match self {
            Self::Errno(error) => error,
            Self::Page(_) => Errno(14),
        }
    }
}
pub(super) enum Ready {
    Wait(WaitState),
    Queue(futex::Effect),
}

fn fault(error: MemoryError) -> Failure<PageFault> {
    match error {
        MemoryError::Pending(fault) => Failure::Page(fault),
        _ => Failure::Error(14),
    }
}
pub(super) struct View<T>(pub(super) T);
impl<T: std::ops::Deref<Target: CpuMemory>> entry::Access for View<T> {
    type Fault = PageFault;
    fn read(&self, address: u64, out: &mut [u8]) -> Result<(), Failure<PageFault>> {
        self.0.read(address, out).map_err(fault)
    }
    fn word(&self, address: u64) -> Result<u32, Failure<PageFault>> {
        self.0
            .read_array(address)
            .map(u32::from_le_bytes)
            .map_err(fault)
    }
    fn shared_key(&self, address: u64) -> Result<Option<futex::Key>, Failure<PageFault>> {
        self.0.shared_futex_key(address).map_err(fault)
    }
}

impl<T: std::ops::Deref<Target: CpuMemory>> legacy::Checked for View<T> {
    fn check(&self, address: u64, write: bool) -> Result<(), Failure<PageFault>> {
        use trames_memory::Access;
        self.0
            .check(address, 4, if write { Access::Write } else { Access::Read })
            .map_err(fault)
    }
}
impl<M: CpuMemory> legacy::Modify for View<&mut M> {
    fn update(&mut self, address: u64, op: legacy::Update) -> Result<u32, Failure<PageFault>> {
        use legacy::Update;
        use trames_memory::AtomicOp;
        let operation = match op {
            Update::Set(n) => AtomicOp::Swap(n.into()),
            Update::Add(n) => AtomicOp::Add(n.into()),
            Update::Or(n) => AtomicOp::Set(n.into()),
            Update::AndNot(n) => AtomicOp::Clear(n.into()),
            Update::Xor(n) => AtomicOp::Xor(n.into()),
        };
        self.0
            .atomic_op(address, 4, operation)
            .map(|n| n as u32)
            .map_err(fault)
    }
}
impl<M: trames_memory::CpuMemory> trames_kernel::futex::queue::Words for View<&mut M> {
    type Error = Failure<PageFault>;
    fn error(errno: u32) -> Self::Error {
        Failure::Error(errno)
    }
    fn read<const N: usize>(&self, address: u64) -> Result<[u8; N], Self::Error> {
        self.0.read_array(address).map_err(fault)
    }
    fn compare_exchange(
        &mut self,
        address: u64,
        expected: u32,
        next: u32,
    ) -> Result<u32, Self::Error> {
        self.0
            .atomic_op(
                address,
                4,
                trames_memory::AtomicOp::CompareExchange {
                    expected: expected as u128,
                    replacement: next as u128,
                },
            )
            .map(|old| old as u32)
            .map_err(fault)
    }
    fn fence(&mut self, order: std::sync::atomic::Ordering) {
        self.0.fence(order);
    }
    fn key(&self, vm: u64, address: u64) -> Result<futex::Key, u32> {
        crate::worker_syscalls::futex_key(self.0, vm, address, false).map_err(|error| error.0)
    }
}

pub(super) struct Call(entry::Call<futex::Deadline>);
impl Call {
    pub fn new(number: u32, args: [u64; 6]) -> Self {
        Self(entry::Call::new(number, args))
    }
    pub fn requeues(&self) -> bool {
        self.0.requeues()
    }
    pub fn result(&self, effect: &futex::Effect) -> u64 {
        if self.0.is_pi() {
            0
        } else {
            effect.total()
        }
    }
    pub fn pi(
        &mut self,
        table: &futex::Futexes,
        memory: &mut impl CpuMemory,
        identity: (u64, u32, u32),
        target: Option<Weak<dyn futex::Wake>>,
    ) -> Result<Ready, Error> {
        let result = self.0.pi(
            table.kernel(),
            &mut View(memory),
            identity,
            target,
            |absolute| {
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_err(|_| 5u32)?;
                Instant::now()
                    .checked_add(absolute.saturating_sub(now))
                    .map(Into::into)
                    .ok_or(22)
            },
        )?;
        Ok(match result {
            entry::Ready::Wait(wait, deadline) => Ready::Wait(WaitState::Futex { wait, deadline }),
            entry::Ready::Queue(selection) => Ready::Queue(table.publish(selection)),
        })
    }
    pub fn run(
        &mut self,
        table: &futex::Futexes,
        memory: &mut impl CpuMemory,
        identity: (u64, u32, u32),
        started: Instant,
        monotonic: &trames_shared::monotonic::Monotonic,
        target: impl FnOnce() -> Weak<dyn futex::Wake>,
    ) -> Result<Ready, Error> {
        if self.0.is_pi() {
            return self.pi(table, memory, identity, self.0.is_wait().then(target));
        }
        let caller = (identity.0, identity.1);
        if !self.0.is_legacy() {
            return self.progress(
                table,
                memory,
                caller,
                started,
                self.0.is_wait().then(target),
            );
        }
        if self.0.is_wait() {
            self.legacy_wait(table, memory, caller, started, monotonic, Some(target()))
        } else {
            self.legacy_queue(table, memory, caller.0)
        }
    }
    pub fn legacy_queue(
        &self,
        table: &futex::Futexes,
        memory: &mut impl CpuMemory,
        vm: u64,
    ) -> Result<Ready, Error> {
        let result = self.0.legacy_queue(table.kernel(), &mut View(memory), vm)?;
        let entry::Ready::Queue(selected) = result else {
            unreachable!()
        };
        Ok(Ready::Queue(table.publish(selected)))
    }
    pub fn legacy_wait(
        &mut self,
        table: &futex::Futexes,
        memory: &impl CpuMemory,
        caller: (u64, u32),
        started: Instant,
        monotonic: &trames_shared::monotonic::Monotonic,
        target: Option<Weak<dyn futex::Wake>>,
    ) -> Result<Ready, Error> {
        let result = self.0.legacy_wait(
            table.kernel(),
            &View(memory),
            caller,
            target,
            |realtime| {
                if realtime {
                    SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map_err(|_| 5u32)
                } else {
                    Ok(monotonic
                        .now()
                        .saturating_duration_since(monotonic.epoch(started)))
                }
            },
            |realtime, delay| {
                let host = Default::default();
                let clock = if realtime { &host } else { monotonic };
                Ok(futex::Deadline::new(
                    clock.now().checked_add(delay).ok_or(22u32)?,
                    clock,
                ))
            },
        )?;
        let entry::Ready::Wait(wait, deadline) = result else {
            unreachable!()
        };
        Ok(Ready::Wait(WaitState::Futex { wait, deadline }))
    }
    pub fn progress(
        &mut self,
        table: &futex::Futexes,
        memory: &impl CpuMemory,
        caller: (u64, u32),
        started: Instant,
        target: Option<Weak<dyn futex::Wake>>,
    ) -> Result<Ready, Error> {
        let result = self.0.progress(
            table.kernel(),
            &View(memory),
            caller,
            target,
            |realtime, duration| {
                let monotonic = table.clock();
                let host = Default::default();
                let clock = if realtime { &host } else { monotonic };
                let instant = clock.now();
                let now = if realtime {
                    SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map_err(|_| 5u32)?
                } else {
                    instant.saturating_duration_since(monotonic.epoch(started))
                };
                Ok(futex::Deadline::new(
                    instant
                        .checked_add(duration.saturating_sub(now))
                        .ok_or(22u32)?,
                    clock,
                ))
            },
        )?;
        Ok(match result {
            entry::Ready::Wait(wait, deadline) => Ready::Wait(WaitState::Futex { wait, deadline }),
            entry::Ready::Queue(selection) => Ready::Queue(table.publish(selection)),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::Arc, time::Duration};
    use trames_memory::{Access, Memory, PageWait, Permissions, PAGE_SIZE};
    struct Faults {
        memory: Memory,
        at: u64,
        wait: Arc<PageWait>,
    }
    impl CpuMemory for Faults {
        fn async_faults_possible(&self) -> bool {
            true
        }
        fn mapped_at_or_after(&self, a: u64) -> bool {
            self.memory.mapped_at_or_after(a)
        }
        fn read(&self, a: u64, out: &mut [u8]) -> Result<(), MemoryError> {
            if a <= self.at && self.at < a + out.len() as u64 && !self.wait.ready() {
                return Err(self.wait.fault(self.at));
            }
            self.memory.read(a, out)
        }
        fn write(&mut self, a: u64, bytes: &[u8]) -> Result<(), MemoryError> {
            self.memory.write(a, bytes)
        }
        fn check(&self, a: u64, n: usize, access: Access) -> Result<(), MemoryError> {
            self.memory.check(a, n, access)
        }
        fn check_translation(&self, a: u64) -> Result<(), MemoryError> {
            self.memory.check_translation(a)
        }
        fn fetch_u32(&self, a: u64) -> Result<u32, MemoryError> {
            self.memory.fetch_u32(a)
        }
        fn instruction_identity(&self) -> (u64, u64, u64) {
            self.memory.instruction_identity()
        }
        fn instruction_page_identity(&self, a: u64) -> Result<(u64, u64, u64), MemoryError> {
            self.memory.instruction_page_identity(a)
        }
        fn atomic_update<T>(
            &mut self,
            a: u64,
            n: usize,
            update: impl FnOnce(&mut [u8]) -> (T, bool),
        ) -> Result<T, MemoryError> {
            self.memory.atomic_update(a, n, update)
        }
        fn exclusive_read(&mut self, a: u64, out: &mut [u8]) -> Result<u128, MemoryError> {
            self.memory.exclusive_read(a, out)
        }
        fn exclusive_write(
            &mut self,
            a: u64,
            bytes: &[u8],
            token: Option<u128>,
        ) -> Result<bool, MemoryError> {
            self.memory.exclusive_write(a, bytes, token)
        }
    }
    fn memory() -> Memory {
        let mut memory = Memory::default();
        memory.map(0x1000, PAGE_SIZE * 4, Permissions::RW).unwrap();
        memory
    }
    fn woken(state: &WaitState) -> bool {
        matches!(state, WaitState::Futex { wait, .. } if wait.woken())
    }
    fn word(memory: &mut Memory, at: u64, address: u64, private: bool) {
        memory.write_array(at, 0u64.to_le_bytes()).unwrap();
        memory.write_array(at + 8, address.to_le_bytes()).unwrap();
        memory
            .write_array(
                at + 16,
                (2u32 | if private { 128 } else { 0 }).to_le_bytes(),
            )
            .unwrap();
        memory.write_array(at + 20, 0u32.to_le_bytes()).unwrap();
    }
    fn waiter(
        table: &futex::Futexes,
        memory: &impl CpuMemory,
        address: u64,
        private: bool,
    ) -> WaitState {
        match Call::new(
            455,
            [address, 0, 1, 2 | if private { 128 } else { 0 }, 0, 0],
        )
        .progress(table, memory, (7, 1), Instant::now(), None)
        {
            Ok(Ready::Wait(wait)) => wait,
            _ => panic!("resident futex_wait"),
        }
    }
    #[test]
    fn requeue_rejects_mixed_flags_without_consuming_a_waiter() {
        for source_private in [false, true] {
            let table = futex::Futexes::default();
            let mut memory = memory();
            word(&mut memory, 0x1000, 0x3000, source_private);
            word(&mut memory, 0x1018, 0x3004, !source_private);
            let wait = waiter(&table, &memory, 0x3000, source_private);
            assert!(matches!(
                Call::new(456, [0x1000, 0, 0, 1, 0, 0]).progress(
                    &table,
                    &memory,
                    (7, 2),
                    Instant::now(),
                    None
                ),
                Err(Error::Errno(Errno(22)))
            ));
            assert!(!woken(&wait));
            let source =
                crate::worker_syscalls::futex_key(&memory, 7, 0x3000, source_private).unwrap();
            let destination =
                crate::worker_syscalls::futex_key(&memory, 7, 0x3004, !source_private).unwrap();
            assert_eq!(table.wake(destination, 1, 1), 0);
            assert_eq!(table.wake(source, 1, 1), 1);
            assert!(woken(&wait));
        }
    }
    #[test]
    fn strict_zero_and_negative_wake_counts_follow_linux_selection() {
        let table = futex::Futexes::default();
        let memory = memory();
        let first = waiter(&table, &memory, 0x3000, true);
        let second = waiter(&table, &memory, 0x3000, true);
        for (count, expected) in [(0, 0), (u64::MAX, 1), (u64::MAX, 1), (u64::MAX, 0)] {
            let Ok(Ready::Queue(effect)) = Call::new(454, [0x3000, 1, count, 130, 0, 0]).progress(
                &table,
                &memory,
                (7, 2),
                Instant::now(),
                None,
            ) else {
                panic!("strict futex wake");
            };
            assert_eq!(effect.total(), expected);
        }
        assert!(woken(&first) && woken(&second));
    }
    #[test]
    fn vector_record_prefix_survives_a_backing_page_wait_without_early_publication() {
        let table = futex::Futexes::default();
        let mut m = memory();
        word(&mut m, 0x1ff8, 0x3000, true);
        let memory = Faults {
            memory: m,
            at: 0x2000,
            wait: Arc::new(PageWait::default()),
        };
        let mut call = Call::new(449, [0x1ff8, 1, 0, 0, 1, 0]);
        assert!(matches!(
            call.progress(&table, &memory, (7, 1), Instant::now(), None),
            Err(Error::Page(_))
        ));
        assert_eq!(table.wake((0, 7, 0x3000), 1, 1), 0);
        let mut memory = memory;
        memory
            .memory
            .write_array(0x1ff8, 99u64.to_le_bytes())
            .unwrap();
        memory.wait.finish();
        let Ok(Ready::Wait(wait)) = call.progress(&table, &memory, (7, 1), Instant::now(), None)
        else {
            panic!("original copied value must remain zero");
        };
        assert_eq!(table.wake((0, 7, 0x3000), 1, 1), 1);
        assert!(woken(&wait));
    }
    #[test]
    fn live_value_fault_retains_vector_identity_and_absolute_timeout() {
        let table = futex::Futexes::default();
        let mut m = memory();
        word(&mut m, 0x1000, 0x3000, true);
        m.write_array(0x1100, 10u64.to_le_bytes()).unwrap();
        let mut memory = Faults {
            memory: m,
            at: 0x3000,
            wait: Arc::new(PageWait::default()),
        };
        let started = Instant::now();
        let mut call = Call::new(449, [0x1000, 1, 0, 0x1100, 1, 0]);
        assert!(matches!(
            call.progress(&table, &memory, (7, 1), started, None),
            Err(Error::Page(_))
        ));
        word(&mut memory.memory, 0x1000, 0x3004, true);
        memory
            .memory
            .write_array(0x1100, 1000u64.to_le_bytes())
            .unwrap();
        memory.wait.finish();
        let Ok(Ready::Wait(wait)) = call.progress(&table, &memory, (7, 1), started, None) else {
            panic!("original vector");
        };
        assert!(
            matches!(&wait, WaitState::Futex { deadline: Some(deadline), .. } if deadline.host().unwrap() < started + Duration::from_secs(11))
        );
        assert_eq!(table.wake((0, 7, 0x3004), 1, 1), 0);
        assert_eq!(table.wake((0, 7, 0x3000), 1, 1), 1);
        assert!(woken(&wait));
    }
    #[test]
    fn requeue_metadata_wait_keeps_the_original_source_but_comparison_stays_live() {
        for changed in [false, true] {
            let table = futex::Futexes::default();
            let mut m = memory();
            word(&mut m, 0x1000, 0x3000, true);
            word(&mut m, 0x1018, 0x3004, true);
            let mut memory = Faults {
                memory: m,
                at: 0x1018,
                wait: Arc::new(PageWait::default()),
            };
            let original = waiter(&table, &memory, 0x3000, true);
            let mut call = Call::new(456, [0x1000, 0, 0, 1, 0, 0]);
            assert!(matches!(
                call.progress(&table, &memory, (7, 2), Instant::now(), None),
                Err(Error::Page(_))
            ));
            assert!(!woken(&original));
            word(&mut memory.memory, 0x1000, 0x3010, true);
            if changed {
                memory
                    .memory
                    .write_array(0x3000, 1u32.to_le_bytes())
                    .unwrap();
            }
            memory.wait.finish();
            let result = call.progress(&table, &memory, (7, 2), Instant::now(), None);
            if changed {
                assert!(matches!(result, Err(Error::Errno(Errno(11)))));
                assert_eq!(table.wake((0, 7, 0x3004), 1, 1), 0);
                assert_eq!(table.wake((0, 7, 0x3000), 1, 1), 1);
            } else {
                assert!(matches!(result, Ok(Ready::Queue(effect)) if effect.total() == 1));
                assert_eq!(table.wake((0, 7, 0x3000), 1, 1), 0);
                assert_eq!(table.wake((0, 7, 0x3004), 1, 1), 1);
            }
            assert!(woken(&original));
        }
    }

    #[test]
    fn pi_page_wait_preserves_deadline_and_unlock_returns_zero_after_delivery() {
        let table = futex::Futexes::default();
        let mut memory = Faults {
            memory: memory(),
            at: 0x3000,
            wait: Arc::default(),
        };
        memory
            .memory
            .write_array(0x3000, 1u32.to_le_bytes())
            .unwrap();
        let absolute = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 30;
        memory
            .memory
            .write_array(0x1000, absolute.to_le_bytes())
            .unwrap();
        let mut lock = Call::new(98, [0x3000, 134, 0, 0x1000, 0, 0]);
        assert!(matches!(
            lock.pi(&table, &mut memory, (7, 2, 2), None),
            Err(Error::Page(_))
        ));
        assert!(table.kernel().is_empty());
        memory
            .memory
            .write_array(0x1000, (absolute + 1000).to_le_bytes())
            .unwrap();
        memory.wait.finish();
        let Ok(Ready::Wait(WaitState::Futex {
            wait,
            deadline: Some(deadline),
        })) = lock.pi(&table, &mut memory, (7, 2, 2), None)
        else {
            panic!("contended lock")
        };
        assert!(deadline.host().unwrap() < Instant::now() + Duration::from_secs(31));
        let mut attempt = Call::new(98, [0x3000, 136, 0, u64::MAX, 0, 0]);
        assert!(matches!(
            attempt.pi(&table, &mut memory, (7, 3, 3), None),
            Err(Error::Errno(Errno(11)))
        ));
        let mut unlock = Call::new(98, [0x3000, 135, 0, 0, 0, 0]);
        let Ok(Ready::Queue(effect)) = unlock.pi(&table, &mut memory, (7, 1, 1), None) else {
            panic!("unlock")
        };
        assert_eq!(effect.woken, 1);
        assert_eq!(unlock.result(&effect), 0);
        assert!(wait.woken());
        assert_eq!(
            memory.memory.read_array::<4>(0x3000).unwrap(),
            0x8000_0002u32.to_le_bytes()
        );
        assert!(table.kernel().is_empty());
    }
}
