// SPDX-License-Identifier: GPL-3.0-or-later
//! A single physical read. The page owns publication, the device owns
//! completion. A cancelled fault need not retain a task or a kernel stack.
use super::*;
use crate::{cgroup, resource_io, storage::DiskBacking};
use trames_shared::{state::Slot, IoSignal, IoSubscription, Readiness, ResourceWait};

pub struct PageRead {
    _source: Arc<DiskBacking>,
    state: Slot<State>,
    signal: Arc<Readiness>,
    len: usize,
}
enum State {
    Issued(Vec<u8>, Option<cgroup::IoPermit>),
    Completing,
    Done(Result<Vec<u8>>),
    Consumed,
}
impl ResourceWait for PageRead {
    fn ready(&self) -> bool {
        self.state
            .with(|s| matches!(s, State::Done(_) | State::Consumed))
    }
    fn subscribe(&self, signal: &Arc<IoSignal>) -> Vec<IoSubscription> {
        alloc::vec![self.signal.subscribe(signal)]
    }
}
impl PageRead {
    pub fn length(&self) -> usize {
        self.len
    }
    fn new(source: Arc<DiskBacking>, len: usize) -> Result<Arc<Self>> {
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(len).map_err(|_| Errno(12))?;
        let permit = if len == 0 {
            None
        } else {
            cgroup::admit_io(len as u64, false).map_err(resource_io::host_errno)?
        };
        Ok(Arc::new(Self {
            _source: source,
            state: Slot::new(State::Issued(bytes, permit)),
            signal: Arc::default(),
            len,
        }))
    }
    pub(crate) fn submit(
        source: &Arc<DiskBacking>,
        channel: &dyn Channel,
        offset: u64,
        len: usize,
    ) -> Result<Arc<Self>> {
        let read = Self::new(source.clone(), len)?;
        let mut request = Request::key(READ_ONCE, Key::Data(source.inode));
        request.args[0] = offset;
        channel
            .submit_page(request, read.clone())
            .map_err(|busy| busy.wait())?;
        Ok(read)
    }
    pub(crate) fn barrier(
        source: &Arc<DiskBacking>,
        channel: &dyn Channel,
        data_only: bool,
    ) -> Result<Arc<Self>> {
        let barrier = Self::new(source.clone(), 0)?;
        let mut request = Request::key(SYNC_ONCE, Key::Data(source.inode));
        request.args[0] = u64::from(data_only);
        channel
            .submit_page(request, barrier.clone())
            .map_err(|busy| busy.wait())?;
        Ok(barrier)
    }
    // Consume only the reply to this lane's one outstanding request.
    // Never turn an unexpected short device read into a zero-filled tail.
    #[cfg(test)]
    pub fn finish(&self, packet: Packet, bytes: &[u8]) {
        if self.complete(packet, bytes) {
            self.wake();
        }
    }
    pub fn complete(&self, packet: Packet, bytes: &[u8]) -> bool {
        let Some((mut buffer, permit)) = self.state.with(|s| {
            if !matches!(s, State::Issued(..)) {
                return None;
            }
            let State::Issued(buffer, permit) = core::mem::replace(s, State::Completing) else {
                unreachable!()
            };
            Some((buffer, permit))
        }) else {
            return false;
        };
        let result = if packet.error != 0 {
            Err(Errno(u32::try_from(packet.error).unwrap_or(5)))
        } else if packet.reply != [self.len as u64, 0, 0] || self.len > bytes.len() {
            Err(Errno(5))
        } else {
            buffer.extend_from_slice(&bytes[..self.len]);
            Ok(buffer)
        };
        if let Some(permit) = permit {
            permit.complete(result.as_ref().map_or(0, |b| b.len() as u64));
        }
        drop(self.state.replace(State::Done(result)));
        true
    }
    /// The board has released the DMA grant and may accept a new request.
    pub fn wake(&self) {
        self.signal.notify_atomic();
    }
    fn wait(self: Arc<Self>) -> Errno {
        resource_io::memory_error(trames_memory::PageWait::resource(self).fault(0))
    }
    pub(crate) fn take(self: &Arc<Self>) -> Option<Result<Vec<u8>>> {
        self.state.with(|s| {
            if !matches!(s, State::Done(_)) {
                return None;
            }
            let State::Done(result) = core::mem::replace(s, State::Consumed) else {
                unreachable!()
            };
            Some(result)
        })
    }
    pub(crate) fn pending(self: &Arc<Self>) -> Errno {
        self.clone().wait()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file_cache::Cache;
    fn source() -> Arc<DiskBacking> {
        Arc::new(DiskBacking {
            remove_on_drop: Default::default(),
            _store: None,
            #[cfg(all(feature = "hostfs", unix))]
            host: None,
            inode: 7,
            files: Default::default(),
            charge: Default::default(),
            preallocated_on_load: 0,
            dirty: Default::default(),
        })
    }
    #[test]
    fn barrier_is_published_once_and_has_no_byte_payload() {
        let barrier = PageRead::new(source(), 0).unwrap();
        assert!(!barrier.ready());
        barrier.finish(reply(0), &[]);
        barrier.finish(reply(1), &[]);
        assert!(barrier.ready());
        assert!(barrier.take().unwrap().unwrap().is_empty());
        assert!(barrier.take().is_none());
        let invalid = PageRead::new(source(), 0).unwrap();
        invalid.finish(reply(1), &[1]);
        assert!(matches!(invalid.take(), Some(Err(Errno(5)))));
    }
    fn reply(n: u64) -> Packet {
        Packet {
            reply: [n, 0, 0],
            ..Packet::default()
        }
    }
    #[test]
    fn page_completion_before_wait_and_after_cancel() {
        let file = source();
        let cache = Arc::new(Cache::default());
        let read = PageRead::new(file.clone(), 3).unwrap();
        let wait = || {
            let scope = resource_io::Scope::enter();
            assert!(matches!(
                cache.fault(0, || Ok(read.clone())),
                Err(Errno(11))
            ));
            scope.finish().unwrap().wait
        };
        drop(wait());
        let other = wait();
        assert!(!other.ready());
        read.finish(reply(3), b"abc");
        read.finish(reply(3), b"xyz");
        let loaded = cache.fault(0, || panic!("resubmitted")).unwrap();
        assert!(other.ready());
        let mut got = [1; 4];
        loaded.bytes.copy_read(0, &mut got);
        assert_eq!(&got, b"abc\0");
        let early = PageRead::new(file, 1).unwrap();
        early.finish(reply(1), b"d");
        assert_eq!(cache.fault(4096, || Ok(early)).unwrap().valid, 1);
    }
    #[test]
    fn writer_and_truncate_retire_outstanding_reads() {
        let file = source();
        for op in 0..4 {
            let cache = Arc::new(Cache::default());
            let old = PageRead::new(file.clone(), 3).unwrap();
            let scope = resource_io::Scope::enter();
            assert!(cache.fault(0, || Ok(old.clone())).is_err());
            let pending = scope.finish().unwrap();
            match op {
                0 => cache.written(0, b"new"),
                1 => cache.truncated(0),
                2 => cache.truncated(2),
                _ => cache.extended(3, 4),
            }
            let fresh = PageRead::new(file.clone(), 3).unwrap();
            fresh.finish(reply(3), b"new");
            let page = cache.fault(0, || Ok(fresh)).unwrap();
            old.finish(reply(3), b"old");
            assert!(pending.wait.ready());
            let mut got = [0; 3];
            page.bytes.copy_read(0, &mut got);
            assert_eq!(&got, b"new");
        }
    }
    #[test]
    fn late_device_error_or_short_read_cannot_publish() {
        let cache = Arc::new(Cache::default());
        for (packet, expected) in [
            (reply(2), 5),
            (reply(4), 5),
            (
                Packet {
                    error: 28,
                    ..reply(0)
                },
                28,
            ),
        ] {
            let read = PageRead::new(source(), 3).unwrap();
            read.finish(packet, b"abc");
            assert_eq!(cache.fault(0, || Ok(read)).err(), Some(Errno(expected)));
            assert!(!cache.resident(0));
        }
    }
}
