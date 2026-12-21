// SPDX-License-Identifier: GPL-3.0-or-later
//! A successful driver operation can outlive a fault on its output pointer.
//! Retry only the output store. Never repeat the native operation.
use super::*;
use std::result::Result as StoreResult;
use trames_memory::PageFault;

#[derive(Clone, Copy)]
pub(super) enum Delivery {
    Image {
        chain: u64,
        index: u32,
        suboptimal: bool,
    },
    Pipeline(u64),
}

pub(super) struct Unpublished {
    pub(super) value: Delivery,
    address: u64,
    wait: PageFault,
}

impl Backend {
    pub(crate) fn retains_page_wait(&self, job: u64) -> bool {
        if let Some(graph) = self.graphs.get(&(job >> 32)) {
            return graph.retains_page_wait(job);
        }
        self.unpublished.contains_key(&job) || self.acquires.contains_key(&job)
    }

    pub(super) fn discard_delivery(&mut self, value: Delivery) {
        match value {
            Delivery::Image { chain, .. } => self.wsi.retire_unpublished(chain),
            Delivery::Pipeline(id) => {
                self.objects.remove(&id);
            }
        }
    }

    pub(super) fn cancel_deliveries(&mut self) {
        for entry in std::mem::take(&mut self.unpublished).into_values() {
            self.discard_delivery(entry.value);
        }
    }

    pub(super) fn deliver(
        &mut self,
        m: &mut impl CpuMemory,
        job: Option<u64>,
        address: u64,
        value: Delivery,
    ) -> StoreResult<Invocation, MemoryError> {
        self.publish_output(job, address, value, |bytes| m.write(address, bytes))
    }

    fn publish_output(
        &mut self,
        job: Option<u64>,
        address: u64,
        value: Delivery,
        store: impl FnOnce(&[u8]) -> StoreResult<(), MemoryError>,
    ) -> StoreResult<Invocation, MemoryError> {
        let result = match value {
            Delivery::Image {
                index, suboptimal, ..
            } => store(&index.to_le_bytes()).map(|()| {
                if suboptimal {
                    vk::Result::SUBOPTIMAL_KHR.as_raw() as i64 as u64
                } else {
                    0
                }
            }),
            Delivery::Pipeline(id) => store(&id.to_le_bytes()).map(|()| 0),
        };
        match result {
            Ok(code) => Ok(Invocation::Complete(code)),
            Err(MemoryError::Pending(wait)) => {
                let id = job.unwrap_or_else(|| self.id());
                self.unpublished.insert(
                    id,
                    Unpublished {
                        address,
                        value,
                        wait: wait.clone(),
                    },
                );
                if job.is_some() {
                    Err(MemoryError::Pending(wait))
                } else {
                    Ok(Invocation::Pending(id))
                }
            }
            Err(error) => {
                self.discard_delivery(value);
                Err(error)
            }
        }
    }

    pub(super) fn finish_delivery(
        &mut self,
        m: &mut impl CpuMemory,
        job: u64,
        address: u64,
        value: Delivery,
    ) -> StoreResult<Option<u64>, MemoryError> {
        match self.deliver(m, Some(job), address, value)? {
            Invocation::Complete(code) => Ok(Some(code)),
            _ => unreachable!("existing job retains the page wait"),
        }
    }

    pub(super) fn resume_delivery(
        &mut self,
        m: &mut impl CpuMemory,
        job: u64,
    ) -> StoreResult<Option<u64>, MemoryError> {
        let entry = &self.unpublished[&job];
        if !entry.wait.wait.ready() {
            return Err(MemoryError::Pending(entry.wait.clone()));
        }
        let entry = self.unpublished.remove(&job).unwrap();
        self.finish_delivery(m, job, entry.address, entry.value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use trames_memory::{Memory, PageWait, Permissions};

    #[test]
    fn resume_output_only_after_page_ready() {
        let mut b = Backend::new();
        let mut m = Memory::default();
        m.map(4096, 4096, Permissions::RW).unwrap();
        let wait = Arc::new(PageWait::default());
        let value = Delivery::Image {
            chain: 1,
            index: 17,
            suboptimal: true,
        };
        let Invocation::Pending(job) = b
            .publish_output(None, 4096, value, |bytes| {
                assert_eq!(bytes, 17u32.to_le_bytes());
                Err(wait.fault(4096))
            })
            .unwrap()
        else {
            panic!()
        };
        assert!(b.retains_page_wait(job));
        assert!(matches!(b.poll(&mut m, job), Err(MemoryError::Pending(_))));
        assert_eq!(m.read_u64(4096).unwrap(), 0);
        wait.finish();
        assert_eq!(
            b.poll(&mut m, job).unwrap(),
            Some(vk::Result::SUBOPTIMAL_KHR.as_raw() as u64)
        );
        assert_eq!(m.read_u64(4096).unwrap(), 17);
        assert!(!b.retains_page_wait(job));
    }

    #[test]
    fn suspended_pipeline_output_preserves_job_and_can_be_cancelled() {
        let mut b = Backend::new();
        for job in 1..=3 {
            let wait = Arc::new(PageWait::default());
            assert!(matches!(
                b.publish_output(Some(job), 4096, Delivery::Pipeline(31), |_| Err(
                    wait.fault(4096)
                )),
                Err(MemoryError::Pending(_))
            ));
            assert!(b.retains_page_wait(job));
            match job {
                1 => b.abandon(job),
                2 => b.retire_jobs(),
                _ => {
                    wait.finish();
                    assert!(b.poll(&mut Memory::default(), job).is_err());
                }
            }
            assert!(!b.retains_page_wait(job));
        }
    }
}
