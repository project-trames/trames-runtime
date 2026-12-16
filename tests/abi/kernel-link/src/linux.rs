// SPDX-License-Identifier: GPL-3.0-or-later
//! Call the production entry and descriptor table from the freestanding ELF.
use alloc::sync::Arc;
use core::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use trames_linux::{CapturedOutput, Linux, SyscallEntry, SyscallReturn};
use trames_memory::{Memory, Permissions, PAGE_SIZE};
use trames_shared::{
    io, time::Instant, with_embedding, EmbeddingDriver, EmbeddingWait, IoSignal, IoWake,
};

#[cfg(target_arch = "aarch64")]
type Abi = trames_linux::Aarch64Abi;
#[cfg(target_arch = "x86_64")]
type Abi = trames_linux::X86_64Abi;

// pipe2, read, write, close, openat, lseek, dup
#[cfg(target_arch = "aarch64")]
const NR: [u64; 7] = [59, 63, 64, 57, 56, 62, 23];
#[cfg(target_arch = "x86_64")]
const NR: [u64; 7] = [293, 0, 1, 3, 257, 8, 32];

struct Driver(AtomicUsize);
impl IoWake for Driver {
    fn wake_io(&self, _: &Arc<IoSignal>) {
        assert!(!super::PREEMPT.disabled());
        self.0.fetch_add(1, Relaxed);
    }
}
impl EmbeddingDriver for Driver {
    fn wait(&self, signal: &Arc<IoSignal>, deadline: Option<Instant>) -> io::Result<()> {
        assert!(!super::PREEMPT.disabled());
        assert!(!signal.ready() && deadline.is_none());
        signal.notify();
        Ok(())
    }
}

pub fn probe() {
    assert!(EmbeddingWait::new().is_err());
    let driver = Arc::new(Driver(AtomicUsize::new(0)));
    with_embedding(driver.clone(), || {
        let mut wait = EmbeddingWait::new().unwrap();
        wait.until(Instant::now());
        wait.wait().unwrap();
        wait.begin();
        wait.wait().unwrap();
        wait.wait().unwrap();
        assert_eq!(driver.0.load(Relaxed), 1);
        let nested = Arc::new(Driver(AtomicUsize::new(0)));
        with_embedding(nested.clone(), || {
            EmbeddingWait::new().unwrap().wake().notify()
        });
        assert_eq!(nested.0.load(Relaxed), 1);
        EmbeddingWait::new().unwrap().wake().notify();
        assert_eq!(driver.0.load(Relaxed), 2);
        let task = trames_kernel::signal::IoTask::default();
        wait.begin();
        let _inbox = task.inbox.subscribe(wait.signal());
        for _ in 0..2 {
            task.inbox.enqueue(10, Default::default()).unwrap();
            task.process().enqueue(34, Default::default()).unwrap();
        }
        assert!(wait.signal().ready());
        assert!(task.take(10, false).is_some() && task.take(10, false).is_none());
        assert!(task.take(34, true).is_some() && task.take(34, true).is_some());
        assert!(task.take(34, true).is_none());
        wait.begin();
        let group = task.lifecycle();
        let _exit = group.subscribe_exit(wait.signal());
        assert_eq!(group.request_exit(17), 17);
        assert!(wait.signal().ready());
        assert_eq!(group.request_exit(23), 17);
        wait.begin();
        let _late = group.subscribe_exit(wait.signal());
        assert!(wait.signal().ready());
        files();
    });
    assert!(EmbeddingWait::new().is_err());
}

#[inline(never)]
fn files() {
    let mut linux = Linux::new(0);
    let mut memory = Memory::default();
    memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
    memory.write(0x1100, b"kernel").unwrap();
    memory.write(0x1300, b"/probe\0").unwrap();
    let [pipe, read, write, close, open, seek, dup] = NR;
    let mut call = |memory: &mut Memory, nr, args| {
        let pc = 0x8000;
        let step = if cfg!(target_arch = "aarch64") { 4 } else { 2 };
        let entry = SyscallEntry::<Abi>::new(nr, args, pc, pc + step);
        match linux.dispatch_entry(7, entry, memory, &mut CapturedOutput::default()) {
            SyscallReturn::Return(value) => value,
            _ => panic!(),
        }
    };
    assert_eq!(call(&mut memory, pipe, [0x1000, 0x80800, 0, 0, 0, 0]), 0);
    let r = u32::from_le_bytes(memory.read_array(0x1000).unwrap()) as u64;
    let w = u32::from_le_bytes(memory.read_array(0x1004).unwrap()) as u64;
    let receive = [r, 0x1200, 6, 0, 0, 0];
    assert_eq!(call(&mut memory, read, receive), (-11i64) as u64);
    assert_eq!(call(&mut memory, write, [w, 0x1100, 6, 0, 0, 0]), 6);
    assert_eq!(call(&mut memory, close, [w, 0, 0, 0, 0, 0]), 0);
    assert_eq!(call(&mut memory, read, receive), 6);
    assert_eq!(memory.read_array::<6>(0x1200).unwrap(), *b"kernel");
    assert_eq!(call(&mut memory, read, receive), 0);
    assert_eq!(call(&mut memory, close, [r, 0, 0, 0, 0, 0]), 0);
    assert_eq!(call(&mut memory, read, receive), (-9i64) as u64);

    let fd = call(
        &mut memory,
        open,
        [(-100i64) as u64, 0x1300, 0x242, 0o600, 0, 0],
    );
    assert_eq!(fd, r);
    let alias = call(&mut memory, dup, [fd, 0, 0, 0, 0, 0]);
    assert_eq!(alias, w);
    assert_eq!(call(&mut memory, write, [fd, 0x1100, 6, 0, 0, 0]), 6);
    assert_eq!(call(&mut memory, seek, [alias, 2, 0, 0, 0, 0]), 2);
    assert_eq!(call(&mut memory, close, [alias, 0, 0, 0, 0, 0]), 0);
    assert_eq!(call(&mut memory, read, [fd, 0x1400, 6, 0, 0, 0]), 4);
    assert_eq!(memory.read_array::<4>(0x1400).unwrap(), *b"rnel");
    assert_eq!(call(&mut memory, close, [fd, 0, 0, 0, 0, 0]), 0);
}
