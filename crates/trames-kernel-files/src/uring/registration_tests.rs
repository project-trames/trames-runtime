// SPDX-License-Identifier: GPL-3.0-or-later
use super::{
    buffers::{Allocation, Pools},
    control::{Access, Control},
    registered::{CloneBuffers, RingFiles, TaskFiles},
    registration::{Authority, Registry},
    replay::Journal,
    resources::{Failure, Import, Source, Table, Tables},
    Errno, Queue, Result,
};
use alloc::{rc::Rc, vec, vec::Vec};
use core::cell::RefCell;

type Slots = Rc<RefCell<RingFiles<u32>>>;
struct User {
    bytes: Vec<u8>,
    slots: Option<Slots>,
    wait: Option<(u64, bool)>,
    epoch: u32,
    pins: Vec<(u64, u64)>,
}
impl Default for User {
    fn default() -> Self {
        Self {
            bytes: vec![0; 8192],
            slots: Some(Slots::default()),
            wait: None,
            epoch: 0,
            pins: Vec::new(),
        }
    }
}
impl User {
    fn range(&mut self, at: u64, n: usize, write: bool) -> Import<&mut [u8]> {
        assert!((at as usize & 4095) + n <= 4096);
        if self.wait == Some((at, write)) {
            self.wait = None;
            return Err(Failure::Retry);
        }
        self.bytes
            .get_mut(at as usize..at as usize + n)
            .ok_or(Errno(14).into())
    }
    fn lookup(&self, i: u32) -> Result<u32> {
        self.slots.as_ref().unwrap().borrow().lookup(i).copied()
    }
}
impl Access for User {
    type File = u32;
    fn read(&mut self, at: u64, b: &mut [u8]) -> Import<()> {
        self.read_bytes(at, b)
    }
    fn write(&mut self, at: u64, b: &[u8]) -> Import<()> {
        self.write_bytes(at, b)
    }
    fn binding(&self, fd: u32) -> Result<u32> {
        Ok(self.epoch + fd)
    }
    fn slots<R>(&self, f: impl FnOnce(&mut RingFiles<u32>) -> R) -> Option<R> {
        Some(f(&mut self.slots.as_ref()?.borrow_mut()))
    }
    fn occupied(&self) -> bool {
        false
    }
    fn clone_buffers(&self, file: &u32, _: &CloneBuffers) -> Result<u64> {
        Ok((*file).into())
    }
}
impl Source for User {
    type File = u32;
    type Buffer = u64;
    fn read<const N: usize>(&mut self, _: u64) -> Import<[u8; N]> {
        unreachable!()
    }
    fn file(&mut self, fd: u32) -> Import<u32> {
        Ok(self.epoch + fd)
    }
    fn pin(&mut self, base: u64, len: u64) -> Import<u64> {
        self.pins.push((base, len));
        Ok(base)
    }
}
impl Authority for User {
    type Descriptors = ();
    fn read_bytes(&mut self, at: u64, b: &mut [u8]) -> Import<()> {
        b.copy_from_slice(self.range(at, b.len(), false)?);
        Ok(())
    }
    fn write_bytes(&mut self, at: u64, b: &[u8]) -> Import<()> {
        self.range(at, b.len(), true)?.copy_from_slice(b);
        Ok(())
    }
    fn is_event_file(&self, _: &u32) -> bool {
        false
    }
    fn descriptors(&mut self, _: Allocation) -> Import<()> {
        unreachable!()
    }
}

#[test]
fn writeback_keeps_original_binding_and_publishes_only_finished_records() {
    let mut user = User {
        wait: Some((4096, true)),
        ..Default::default()
    };
    for i in [4072, 4088] {
        user.bytes[i..i + 4].fill(255);
        user.bytes[i + 8] = 7;
    }
    let mut request = Control::new([9, 20, 4072, 2, 0, 0]).unwrap();
    assert!(matches!(request.progress(&mut user), Err(Failure::Retry)));
    assert_eq!(request.failure(Errno(14)), Ok(1));
    assert_eq!(user.lookup(0), Ok(7));
    assert_eq!(user.lookup(1), Err(Errno(9)));
    assert_eq!(user.bytes[4088], 1);
    user.epoch = 100;
    user.bytes[4088..4104].fill(77);
    assert!(matches!(request.progress(&mut user), Ok(2)));
    assert_eq!(user.bytes[4088], 77);
    assert_eq!(user.bytes[4096], 7);
    assert_eq!(user.lookup(1), Ok(7));
}

#[test]
fn context_detach_leaves_parked_handles_private_and_unregister_skips_missing_context() {
    let mut tasks = TaskFiles::<usize, Slots>::default();
    let old = tasks.slots(1, true).unwrap();
    old.borrow_mut().install(15, 42);
    assert!(tasks.slots(2, false).is_none());
    tasks.forget(1);
    assert_eq!(
        tasks.slots(1, true).unwrap().borrow().lookup(15),
        Err(Errno(9))
    );
    assert_eq!(old.borrow().lookup(15), Ok(&42));
    let mut user = User {
        slots: None,
        ..Default::default()
    };
    let mut remove = Control::new([9, 21, 8192, 1, 0, 0]).unwrap();
    assert!(matches!(remove.progress(&mut user), Ok(0)));
    user.slots = Some(old);
    user.bytes[8176] = 15;
    let mut remove = Control::new([9, 21, 8176, 2, 0, 0]).unwrap();
    assert!(matches!(remove.progress(&mut user), Ok(1)));
    assert_eq!(user.lookup(15), Err(Errno(9)));
}

#[test]
fn clone_resumes_from_the_copied_prefix() {
    let mut user = User {
        wait: Some((4096, false)),
        ..Default::default()
    };
    user.bytes[4080] = 7;
    let mut op = Control::new([9, 30, 4080, 1, 0, 0]).unwrap();
    assert!(matches!(op.progress(&mut user), Err(Failure::Retry)));
    user.bytes[4080..4096].fill(255);
    assert!(matches!(op.progress(&mut user), Ok(7)));
}

#[derive(Default)]
struct State {
    files: Option<Table<u32>>,
    buffers: Option<Table<u64>>,
    log: Journal<u32, u64>,
}
impl State {
    fn run(&mut self, user: &mut User, op: u64, at: u64, n: u64) -> Import<u64> {
        let registry = Registry {
            tables: Tables {
                queue: &mut Queue::default(),
                files: &mut self.files,
                buffers: &mut self.buffers,
            },
            provided: &mut Pools::default(),
            eventfd: &mut None,
        };
        self.log
            .register(registry, [5, op, at, n, 0, 0], 1024, 1, user)
            .0
    }
}

#[test]
fn cold_tail_does_not_repin_or_reread_imported_vectors() {
    let mut user = User {
        wait: Some((4096, false)),
        ..Default::default()
    };
    for (i, n) in [8192u64, 80, 16384, 96].into_iter().enumerate() {
        user.bytes[4072 + 8 * i..4080 + 8 * i].copy_from_slice(&n.to_le_bytes());
    }
    let mut state = State::default();
    assert!(matches!(
        state.run(&mut user, 0, 4072, 2),
        Err(Failure::Retry)
    ));
    assert!(state.buffers.is_none());
    user.bytes[4072..4096].fill(255);
    assert!(matches!(state.run(&mut user, 0, 4072, 2), Ok(0)));
    assert_eq!(user.pins, [(8192, 80), (16384, 96)]);
    assert_eq!(state.buffers.unwrap().get(1), Some(&16384));
}

#[test]
fn replay_retains_bound_files_but_observes_unread_tail() {
    let mut user = User {
        wait: Some((4096, false)),
        ..Default::default()
    };
    user.bytes[4092] = 8;
    let mut state = State::default();
    assert!(matches!(
        state.run(&mut user, 2, 4092, 2),
        Err(Failure::Retry)
    ));
    assert!(state.files.is_none());
    user.bytes[4092..4096].fill(255);
    user.epoch = 100;
    user.bytes[4096] = 9;
    assert!(matches!(state.run(&mut user, 2, 4092, 2), Ok(0)));
    let files = state.files.unwrap();
    assert_eq!(files.get(0), Some(&8));
    assert_eq!(files.get(1), Some(&109));
}

#[test]
fn probe_copyout_resumes_without_rewriting_the_first_page() {
    let mut state = State::default();
    let mut user = User {
        wait: Some((4096, true)),
        ..Default::default()
    };
    assert!(matches!(state.run(&mut user, 8, 4088, 2), Ok(0)));
    assert!(matches!(
        state.log.copy_out(|at, b| user.write_bytes(at, b)),
        Err(Failure::Retry)
    ));
    assert_eq!(user.bytes[4088], 62);
    user.bytes[4088..4120].fill(55);
    assert!(state.log.copy_out(|at, b| user.write_bytes(at, b)).is_ok());
    assert_eq!(user.bytes[4088], 55);
    assert_eq!(user.bytes[4096], 0);
}
