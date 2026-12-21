// SPDX-License-Identifier: GPL-3.0-or-later
//! A completed device operation can still owe stores to Linux memory.
use super::{record, Vec};
use crate::{Buffers, TransferMetrics};
use trames_memory::{MemoryError, PageFault};

pub(super) struct Reply {
    data: Vec<u8>,
    cursor: usize,
    result: Option<u64>,
    wait: Option<PageFault>,
    publication: Option<super::fences::Publication>,
}

impl Reply {
    pub(super) fn suspend(&mut self, facts: &super::fences::Facts, device: u64) {
        if self.publication.is_none() {
            self.publication = facts.publishing(device);
        }
    }
    pub(super) fn bytes(&self) -> &[u8] {
        &self.data
    }

    pub(super) fn new(data: Vec<u8>, result: Option<u64>, metrics: &mut TransferMetrics) -> Self {
        metrics.download_bytes += data.len() as u64;
        Self {
            data,
            cursor: 0,
            result,
            wait: None,
            publication: None,
        }
    }

    // A task store can suspend only before its first byte. Advance the
    // record cursor after each successful store, including overlapping
    // outputs. No user borrow or device lease survives a scheduling point.
    pub(super) fn copy(&mut self, memory: &mut dyn Buffers) -> Result<Option<u64>, MemoryError> {
        if let Some(page) = &self.wait {
            if !page.wait.ready() {
                return Err(MemoryError::Pending(page.clone()));
            }
            self.wait = None;
        }
        while self.cursor < self.data.len() {
            let (address, bytes, tail) =
                record(&self.data[self.cursor..]).ok_or(MemoryError::InvalidRange)?;
            match memory.write(address, bytes) {
                Ok(()) => self.cursor = self.data.len() - tail.len(),
                Err(MemoryError::Pending(page)) => {
                    self.wait = Some(page.clone());
                    return Err(MemoryError::Pending(page));
                }
                Err(e) => return Err(e),
            }
        }
        Ok(self.result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::append;
    use alloc::sync::Arc;
    use trames_memory::{Access, PageWait};

    #[derive(Default)]
    struct Output {
        stores: Vec<(u64, u8)>,
        block: Option<(u64, Arc<PageWait>)>,
        attempts: usize,
    }
    impl Buffers for Output {
        fn read(&self, _: u64, _: &mut [u8]) -> Result<(), MemoryError> {
            unreachable!()
        }
        fn check(&self, _: u64, _: usize, _: Access) -> Result<(), MemoryError> {
            unreachable!()
        }
        fn write(&mut self, address: u64, bytes: &[u8]) -> Result<(), MemoryError> {
            self.attempts += 1;
            if let Some((at, wait)) = &self.block {
                if address == *at && !wait.ready() {
                    return Err(wait.fault(address));
                }
            }
            if address == 0 {
                return Err(MemoryError::Unmapped(address));
            }
            self.stores.push((address, bytes[0]));
            Ok(())
        }
    }
    fn records(addresses: &[u64]) -> Vec<u8> {
        let mut data = Vec::new();
        for (i, addr) in addresses.iter().enumerate() {
            append(&mut data, usize::MAX, *addr, 1).unwrap()[0] = i as u8;
        }
        data
    }

    #[test]
    fn copy_resumes_each_record_once_and_keeps_the_original_result() {
        for result in [None, Some(0), Some(5)] {
            let mut metrics = TransferMetrics::default();
            let mut reply = Reply::new(records(&[1, 2, 3, 1]), result, &mut metrics);
            let mut memory = Output::default();
            for (at, expected) in [(2, 2), (3, 4)] {
                let wait = Arc::new(PageWait::default());
                memory.block = Some((at, wait.clone()));
                for _ in 0..2 {
                    assert_eq!(reply.copy(&mut memory), Err(wait.fault(at)));
                    assert_eq!(memory.attempts, expected);
                }
                wait.finish();
            }
            assert_eq!(reply.copy(&mut memory), Ok(result));
            assert_eq!(memory.stores, [(1, 0), (2, 1), (3, 2), (1, 3)]);
            assert_eq!(metrics.download_bytes, 68);
        }
    }
    #[test]
    fn suspended_stores_hold_off_other_queries_until_the_last_publication() {
        use super::super::{fences::Facts, Packet, DONE, FENCE_FACTS};
        let facts = Facts::new(FENCE_FACTS);
        let mut args = [0; 16];
        args[..2].copy_from_slice(&[7, 1]);
        let mut created = Vec::new();
        append(&mut created, 128, 10, 8)
            .unwrap()
            .copy_from_slice(&9u64.to_le_bytes());
        let done = Packet {
            status: DONE,
            deadline_ns: 7,
            ..Default::default()
        };
        facts.response((48, &args), &done, &[], &created, &[], true);
        args[1] = 9;
        assert_eq!(facts.local(51, &args, &[]), Some(0));
        let wait = Arc::new(PageWait::default());
        let mut memory = Output {
            block: Some((2, wait.clone())),
            ..Default::default()
        };
        let mut reply = Reply::new(records(&[1, 2]), Some(0), &mut TransferMetrics::default());
        assert_eq!(reply.copy(&mut memory), Err(wait.fault(2)));
        assert!(!reply.bytes().is_empty());
        reply.suspend(&facts, 7);
        reply.suspend(&facts, 7);
        assert_eq!(facts.local(51, &args, &[]), None);
        wait.finish();
        assert_eq!(reply.copy(&mut memory), Ok(Some(0)));
        drop(reply);
        assert_eq!(facts.local(51, &args, &[]), Some(0));
        assert_eq!(memory.stores, [(1, 0), (2, 1)]);
    }

    #[test]
    fn cancellation_releases_the_page_and_terminal_faults_remain_faults() {
        let mut memory = Output::default();
        let wait = Arc::new(PageWait::default());
        memory.block = Some((7, wait.clone()));
        let mut metrics = TransferMetrics::default();
        let mut reply = Reply::new(records(&[7]), Some(0), &mut metrics);
        assert_eq!(reply.copy(&mut memory), Err(wait.fault(7)));
        memory.block = None;
        drop(reply);
        assert_eq!(Arc::strong_count(&wait), 1);
        assert!(memory.stores.is_empty());
        let mut bad = Reply::new(records(&[0]), Some(0), &mut metrics);
        assert_eq!(bad.copy(&mut memory), Err(MemoryError::Unmapped(0)));
        let mut truncated = Reply::new(alloc::vec![0;8], None, &mut metrics);
        assert_eq!(truncated.copy(&mut memory), Err(MemoryError::InvalidRange));
    }
}
