// SPDX-License-Identifier: GPL-3.0-or-later
//! The existing bounded I/O workers consume one original shared work queue.
//! A blocked host operation cannot hide later work in that worker's private inbox.
use alloc::sync::Arc;
use core::{sync::atomic::AtomicUsize, sync::atomic::Ordering::Relaxed};
use std::{sync::mpsc, sync::Mutex, thread};
use trames_shared::prelude::*;
pub(crate) trait Work: Send + 'static {
    fn run(self);
    fn fail(self);
    fn may_run_inline(&self) -> bool;
}
struct Queued<J> {
    job: Option<J>,
    outstanding: Arc<AtomicUsize>,
}
impl<J> Drop for Queued<J> {
    fn drop(&mut self) {
        self.outstanding.fetch_sub(1, Relaxed);
    }
}
struct Workers<J> {
    send: Option<mpsc::Sender<Queued<J>>>,
    receive: Arc<Mutex<mpsc::Receiver<Queued<J>>>>,
    joins: Vec<thread::JoinHandle<()>>,
}
pub(crate) struct Queue<J: Work> {
    workers: Mutex<Workers<J>>,
    limit: usize,
    outstanding: Arc<AtomicUsize>,
}
impl<J: Work> Queue<J> {
    pub(crate) fn new(limit: usize) -> Self {
        assert!((1..=5).contains(&limit));
        let (send, receive) = mpsc::channel();
        Self {
            workers: Mutex::new(Workers {
                send: Some(send),
                receive: Arc::new(Mutex::new(receive)),
                joins: Vec::new(),
            }),
            limit,
            outstanding: Arc::new(AtomicUsize::new(0)),
        }
    }
    pub(crate) fn submit(&self, job: J) {
        let mut workers = self.workers.lock().unwrap();
        if workers.send.is_none() {
            drop(workers);
            job.fail();
            return;
        }
        let count = self.outstanding.fetch_add(1, Relaxed) + 1;
        let queued = Queued {
            job: Some(job),
            outstanding: self.outstanding.clone(),
        };
        if workers.joins.len() < self.limit.min(count) {
            let receive = workers.receive.clone();
            if let Ok(join) = thread::Builder::new()
                .name("trames-disk".into())
                .spawn(move || {
                    loop {
                        let job = receive.lock().unwrap().recv();
                        let Ok(mut queued) = job else { break };
                        let job = queued.job.take().unwrap();
                        // No queue mutex spans host I/O. A panic in an embedding
                        // also must not strand the remaining accepted queue.
                        let _ =
                            std::panic::catch_unwind(core::panic::AssertUnwindSafe(|| job.run()));
                    }
                })
            {
                workers.joins.push(join);
            }
        }
        let send = (!workers.joins.is_empty()).then(|| workers.send.as_ref().unwrap().clone());
        drop(workers);
        let job = if let Some(send) = send {
            match send.send(queued) {
                Ok(()) => return,
                Err(error) => error.0,
            }
        } else {
            queued
        };
        let mut queued = job;
        let job = queued.job.take().unwrap();
        drop(queued);
        // Preserve the original finite-file fallback on thread creation failure.
        // Native host transports never block the submitting executor instead.
        if job.may_run_inline() {
            job.run();
        } else {
            job.fail();
        }
    }
    pub(crate) fn shutdown(&self) {
        let (send, joins) = {
            let mut workers = self.workers.lock().unwrap();
            (workers.send.take(), core::mem::take(&mut workers.joins))
        };
        drop(send);
        for join in joins {
            let _ = join.join();
        }
    }
}
impl<J: Work> Drop for Queue<J> {
    fn drop(&mut self) {
        self.shutdown();
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use core::time::Duration;
    enum Job {
        Block(mpsc::Sender<()>, mpsc::Receiver<()>),
        Finish(u32, mpsc::Sender<u32>),
        Panic,
    }
    impl Work for Job {
        fn run(self) {
            match self {
                Self::Block(started, end) => {
                    started.send(()).unwrap();
                    let _ = end.recv();
                }
                Self::Finish(tag, done) => {
                    done.send(tag).unwrap();
                }
                Self::Panic => panic!("test embedding panic"),
            }
        }
        fn fail(self) {
            if let Self::Finish(_, done) = self {
                done.send(u32::MAX).unwrap();
            }
        }
        fn may_run_inline(&self) -> bool {
            false
        }
    }
    #[test]
    fn a_blocked_original_worker_does_not_hide_later_work_and_close_rejects_new_jobs() {
        let queue = Queue::new(2);
        let (started, ready) = mpsc::channel();
        let (release, end) = mpsc::channel();
        struct Release(Option<mpsc::Sender<()>>);
        impl Drop for Release {
            fn drop(&mut self) {
                if let Some(send) = self.0.take() {
                    let _ = send.send(());
                }
            }
        }
        let release = Release(Some(release));
        queue.submit(Job::Block(started, end));
        ready.recv_timeout(Duration::from_secs(2)).unwrap();
        let (done, completed) = mpsc::channel();
        queue.submit(Job::Finish(2, done.clone()));
        queue.submit(Job::Finish(3, done.clone()));
        assert_eq!(completed.recv_timeout(Duration::from_secs(2)).unwrap(), 2);
        assert_eq!(completed.recv_timeout(Duration::from_secs(2)).unwrap(), 3);
        drop(release);
        queue.shutdown();
        queue.submit(Job::Finish(4, done));
        assert_eq!(
            completed.recv_timeout(Duration::from_secs(2)).unwrap(),
            u32::MAX
        );
    }
    #[test]
    fn three_waiting_standard_streams_leave_original_file_work_capacity() {
        let queue = Queue::new(5);
        let mut releases = Vec::new();
        for _ in 0..3 {
            let (started, ready) = mpsc::channel();
            let (release, end) = mpsc::channel();
            releases.push(release);
            queue.submit(Job::Block(started, end));
            ready.recv_timeout(Duration::from_secs(2)).unwrap();
        }
        let (done, completed) = mpsc::channel();
        queue.submit(Job::Finish(4, done.clone()));
        queue.submit(Job::Finish(5, done));
        let mut tags = [
            completed.recv_timeout(Duration::from_secs(2)).unwrap(),
            completed.recv_timeout(Duration::from_secs(2)).unwrap(),
        ];
        tags.sort_unstable();
        assert_eq!(tags, [4, 5]);
        drop(releases);
    }
    #[test]
    fn an_embedding_panic_does_not_remove_the_original_io_worker() {
        let queue = Queue::new(1);
        queue.submit(Job::Panic);
        let (done, completed) = mpsc::channel();
        queue.submit(Job::Finish(7, done));
        assert_eq!(completed.recv_timeout(Duration::from_secs(2)).unwrap(), 7);
    }
}
