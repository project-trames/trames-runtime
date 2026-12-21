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
