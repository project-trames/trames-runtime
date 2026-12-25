// SPDX-License-Identifier: GPL-3.0-or-later
//! Run the production Guest connector and job table with controlled device replies.
use super::*;
use crate::resident::{Backend, Display, Jobs};
use crate::Invocation;
use trames_memory::{Access, Memory as AddressSpace, PageWait};

#[derive(Default)]
struct DeviceLane {
    again: bool,
    during_poll: Slot<Option<(Arc<Jobs>, u64)>>,
    actions: Slot<Vec<u64>>,
}
impl Channel for DeviceLane {
    fn capacity(&self) -> usize {
        4096
    }
    fn exchange(&self, p: &mut Packet, _: &[u8]) -> Result<Vec<u8>, i32> {
        self.actions.with(|log| log.push(p.action));
        let mut data = Vec::new();
        p.status = DONE;
        match p.action {
            OPEN => p.context = 8,
            CALL => {
                p.job = 77;
                p.value = 1;
                p.status = PENDING;
            }
            POLL => {
                assert_eq!(p.job, 77);
                if let Some((jobs, id)) = self.during_poll.take() {
                    jobs.abandon(id);
                }
                if self.again {
                    p.status = PENDING;
                    p.deadline_ns = u64::MAX;
                }
                for at in [0x1000, 0x2000] {
                    append(&mut data, self.capacity(), at, 1).unwrap()[0] = 23;
                }
            }
            CANCEL => assert_eq!(p.job, 77),
            CLOSE => (),
            _ => unreachable!(),
        }
        Ok(data)
    }
}
fn start(again: bool) -> (Backend, Arc<DeviceLane>, u64) {
    let lane = Arc::new(DeviceLane {
        again,
        ..Default::default()
    });
    let device = Arc::new(Connector::new(lane.clone(), true));
    let mut backend =
        Backend::with_budget(Budget::default()).with_display(Display::with_device(device));
    let Invocation::Pending(job) = backend
        .invoke_graph(&mut AddressSpace::default(), 2, [0; 16], None, None, None)
        .unwrap()
    else {
        panic!("expected a registered job")
    };
    assert!(backend.is_compile(job));
    assert!(backend.job_deadline(job).is_some());
    (backend, lane, job)
}

#[test]
fn cancellation_during_poll_releases_only_a_rearmed_job() {
    for again in [true, false] {
        let (mut backend, lane, job) = start(again);
        lane.during_poll.replace(Some((backend.jobs.clone(), job)));
        let mut memory = AddressSpace::default();
        assert_eq!(backend.poll(&mut memory, job), Ok(Some(LOST)));
        assert_eq!(backend.poll(&mut memory, job), Ok(Some(LOST)));
        drop(backend);
        let mut expected = vec![OPEN, CALL, POLL];
        if again {
            expected.push(CANCEL);
        }
        expected.push(CLOSE);
        assert_eq!(lane.actions.with(core::mem::take), expected);
    }
}

#[derive(Default)]
struct Output {
    stored: Vec<u64>,
    wait: Arc<PageWait>,
    closing: Option<Arc<Jobs>>,
}
impl Buffers for Output {
    fn read(&self, _: u64, _: &mut [u8]) -> Result<(), MemoryError> {
        unreachable!()
    }
    fn check(&self, _: u64, _: usize, _: Access) -> Result<(), MemoryError> {
        unreachable!()
    }
    fn write(&mut self, at: u64, data: &[u8]) -> Result<(), MemoryError> {
        assert_eq!(data, [23]);
        if at == 0x2000 && !self.wait.ready() {
            if let Some(jobs) = self.closing.take() {
                jobs.close();
            }
            return Err(self.wait.fault(at));
        }
        self.stored.push(at);
        Ok(())
    }
}

#[test]
fn close_during_output_fault_cannot_restore_a_cancelled_reply() {
    for close in [false, true] {
        let (mut backend, lane, job) = start(false);
        let mut output = Output {
            closing: close.then(|| backend.jobs.clone()),
            ..Default::default()
        };
        let result = backend.poll(&mut output, job);
        if close {
            assert_eq!(result, Ok(Some(LOST)));
            assert_eq!(Arc::strong_count(&output.wait), 1);
        } else {
            assert_eq!(result, Err(output.wait.fault(0x2000)));
        }
        output.wait.finish();
        assert_eq!(
            backend.poll(&mut output, job),
            Ok(Some(if close { LOST } else { 0 }))
        );
        assert_eq!(backend.poll(&mut output, job), Ok(Some(LOST)));
        assert_eq!(
            output.stored,
            if close {
                vec![0x1000]
            } else {
                vec![0x1000, 0x2000]
            }
        );
        drop(backend);
        assert_eq!(
            lane.actions.with(core::mem::take),
            [OPEN, CALL, POLL, CLOSE]
        );
    }
}

#[test]
fn rearmed_wait_drops_the_old_deadline_and_releases_the_remote_job_once() {
    let (mut backend, lane, job) = start(true);
    let mut output = Output::default();
    output.wait.finish();
    assert_eq!(backend.poll(&mut output, job), Ok(None));
    assert!(backend.job_deadline(job).is_none());
    assert_eq!(backend.poll(&mut output, job), Ok(None));
    backend.jobs.abandon(job);
    backend.jobs.close();
    assert_eq!(backend.poll(&mut output, job), Ok(Some(LOST)));
    drop(backend);
    assert_eq!(output.stored, [0x1000, 0x2000]);
    assert_eq!(
        lane.actions.with(core::mem::take),
        [OPEN, CALL, POLL, CANCEL, CLOSE]
    );
}

#[test]
fn retained_ram_maps_the_offered_pages_and_discards_user_tokens() {
    #[repr(align(16384))]
    struct Pages([u8; 16384]);
    struct Lane {
        mapping: trames_memory::SharedMapping,
        batches: AtomicU64,
    }
    impl Channel for Lane {
        fn capacity(&self) -> usize {
            65536
        }
        fn offer(&self, len: usize) -> Option<(u64, u64, trames_memory::SharedMapping)> {
            assert_eq!(len, 16384);
            Some((22, 65536, self.mapping.clone()))
        }
        fn exchange(&self, p: &mut Packet, bytes: &[u8]) -> Result<Vec<u8>, i32> {
            if p.action != BATCH_CALL {
                assert!(bytes.is_empty());
            }
            let mut out = Vec::new();
            p.status = DONE;
            p.value = 0;
            match p.action {
                OPEN => {
                    p.context = 8;
                    p.args[0] = RETAINED_RAM | CALL_BATCH | MAPPING_PLAN;
                    p.args[2] = 65536
                }
                CLOSE => (),
                BATCH_CALL => {
                    assert_eq!(word(bytes, 0), Some(1));
                    let (unmap, rest) = next_batch_item(&bytes[8..]).unwrap();
                    assert_eq!((unmap.op, &unmap.args[..2]), (18, &[1, 5][..]));
                    assert!(unmap.payload.is_empty() && rest.is_empty());
                    assert_eq!((p.operation, p.args[8]), (17, 22));
                    self.batches.fetch_add(1, Ordering::Relaxed);
                }
                CALL => match p.operation {
                    14 => {
                        assert_eq!(p.args[8..10], [22, 65536]);
                        append(&mut out, self.capacity(), p.args[3], 8)
                            .unwrap()
                            .copy_from_slice(&5u64.to_le_bytes())
                    }
                    17 => assert_eq!(p.args[8], 22),
                    18 | 15 => (),
                    _ => unreachable!(),
                },
                _ => unreachable!(),
            }
            Ok(out)
        }
    }
    let mut bytes = alloc::boxed::Box::new(Pages([0; 16384]));
    bytes.0[4096] = 42;
    let ptr = bytes.0.as_mut_ptr();
    // SAFETY: initialized page-aligned heap storage stays with the mapping.
    let mapping = unsafe { trames_memory::SharedMapping::from_allocation(ptr, 16384, bytes) };
    let board = Arc::new(Lane {
        mapping,
        batches: AtomicU64::new(0),
    });
    let device = Arc::new(Connector::new(board.clone(), true));
    let mut backend =
        Backend::with_budget(Budget::default()).with_display(Display::with_device(device));
    let mut memory = AddressSpace::default();
    memory
        .map(0x10000, 0x8000, trames_memory::Permissions::RW)
        .unwrap();
    let mut call = |op, fields: &[u64]| {
        let mut args = [0; 16];
        args[..fields.len()].copy_from_slice(fields);
        args[8] = 99;
        args[9] = 1;
        assert!(matches!(
            backend.invoke_graph(&mut memory, op, args, None, None, None),
            Ok(Invocation::Complete(0))
        ));
    };
    call(14, &[1, 16384, 0, 0x10000, 0, 1, 77]);
    call(17, &[1, 5, 4096, 4096, 0x11000, MAP_SHARED]);
    call(18, &[1, 5]);
    call(17, &[1, 5, 4096, 4096, 0x12000, MAP_SHARED]);
    assert_eq!(board.batches.load(Ordering::Relaxed), 1);
    call(18, &[1, 5]);
    call(15, &[1, 5]);
    drop(backend);
    drop(board);
    let mut read = [0];
    memory.read(0x11000, &mut read).unwrap();
    assert_eq!(read, [42]);
    memory.write(0x11001, &[99]).unwrap();
    // SAFETY: the original mm retains the whole allocation.
    assert_eq!(unsafe { ptr.add(4097).read_volatile() }, 99);
    memory.unmap(0x11000, 4096).unwrap();
}

#[test]
fn video_import_uses_file_identity_and_consumes_only_successful_allocations() {
    use trames_graphics::{Image, ImageFds};
    use trames_shared::io;
    struct Plane;
    // SAFETY: this fixture has no memory or native handles.
    unsafe impl Image for Plane {
        fn info(&self) -> trames_graphics::ImageInfo {
            unreachable!()
        }
        fn video_plane(&self) -> Option<(u64, u32)> {
            Some((57, 1))
        }
    }
    #[derive(Default)]
    struct Files(Slot<Vec<u32>>);
    impl ImageFds for Files {
        fn lookup(&self, fd: u32) -> io::Result<Arc<dyn Image>> {
            if fd != 9 {
                return Err(io::Error::from_raw_os_error(9));
            }
            Ok(Arc::new(Plane))
        }
        fn insert(&self, _: Arc<dyn Image>) -> io::Result<u32> {
            unreachable!()
        }
        fn close(&self, fd: u32) {
            self.0.with(|log| log.push(fd));
        }
    }
    struct Lane;
    impl Channel for Lane {
        fn capacity(&self) -> usize {
            4096
        }
        fn exchange(&self, p: &mut Packet, _: &[u8]) -> Result<Vec<u8>, i32> {
            p.status = DONE;
            let mut out = Vec::new();
            match p.action {
                OPEN => p.context = 8,
                CLOSE => (),
                CALL => {
                    assert_eq!((p.job, p.args[15]), (57, 1));
                    match p.operation {
                        241 => assert_eq!(p.args[1], 0),
                        14 => {
                            assert_eq!((p.args[7], p.args[8]), (1, 512));
                            if p.args[1] == 0 {
                                p.value = OOM;
                            } else {
                                append(&mut out, self.capacity(), p.args[3], 8)
                                    .unwrap()
                                    .copy_from_slice(&8u64.to_le_bytes());
                            }
                        }
                        _ => unreachable!(),
                    }
                }
                _ => unreachable!(),
            }
            Ok(out)
        }
    }
    let device = Arc::new(Connector::new(Arc::new(Lane), true));
    let mut backend =
        Backend::with_budget(Budget::default()).with_display(Display::with_device(device));
    let files = Arc::new(Files::default());
    let images: Arc<dyn ImageFds> = files.clone();
    let mut memory = AddressSpace::default();
    memory
        .map(0x10000, 0x8000, trames_memory::Permissions::RW)
        .unwrap();
    let mut call = |op, fields: &[u64], expected| {
        let mut args = [0; 16];
        args[..fields.len()].copy_from_slice(fields);
        args[15] = 99;
        let result = backend.invoke_graph(&mut memory, op, args, None, Some(&images), None);
        assert!(matches!(result, Ok(Invocation::Complete(value)) if value == expected));
    };
    call(241, &[1, 10, 512, 0x10000], (-1000072003i64) as u64);
    call(241, &[1, 9, 512, 0x10000], 0);
    call(14, &[1, 0, 0, 0x10000, 0, 0, 7, 10, 512], OOM);
    assert!(files.0.with(|log| log.is_empty()));
    call(14, &[1, 4096, 0, 0x10000, 0, 0, 7, 10, 512], 0);
    assert_eq!(files.0.with(core::mem::take), [9]);
}
