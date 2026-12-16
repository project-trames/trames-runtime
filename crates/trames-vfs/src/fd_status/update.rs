// SPDX-License-Identifier: GPL-3.0-or-later
//! F_SETFL and FIOASYNC share one publication point. No permission lookup,
//! subscription, allocation or observer destruction may run under the slot.
use super::{Errno, Result, Status, O_ASYNC, O_NOATIME};
use alloc::sync::Arc;
use trames_shared::state::Slot;

#[derive(Clone, Copy)]
pub(super) enum Request {
    Flags(u32),
    Async(bool),
}

pub(super) struct Publication<T> {
    pub(super) bits: Status,
    observer: Slot<Option<Arc<T>>>,
}

impl<T> Publication<T> {
    pub(super) fn new(flags: u32) -> Self {
        Self {
            bits: Status::new(flags),
            observer: Slot::default(),
        }
    }

    pub(super) fn current(&self) -> Option<Arc<T>> {
        self.observer.load()
    }

    /// Return only a newly installed subscription, for an initial readiness
    /// check after publication. A concurrent install wins without replacing
    /// the FD recorded for SIGIO. Each preparation runs at most once.
    pub(super) fn apply(
        &self,
        mut request: Request,
        authorize: impl FnOnce() -> Result<()>,
        prepare: impl FnOnce() -> Result<Option<Arc<T>>>,
    ) -> Result<Option<Arc<T>>> {
        if self.bits.path_only() {
            return Err(Errno(9));
        }
        enum Step<T> {
            Check,
            Prepare,
            Done(Option<Arc<T>>, Option<Arc<T>>),
        }
        let mut authorize = Some(authorize);
        let mut prepare = Some(prepare);
        let mut candidate = None;
        loop {
            let step = self.observer.with(|current| {
                let enable = match request {
                    Request::Flags(flags) => {
                        // Another writer may clear O_NOATIME during subscribe.
                        if flags & O_NOATIME != 0
                            && authorize.is_some()
                            && self.bits.get() & O_NOATIME == 0
                        {
                            return Step::Check;
                        }
                        flags & O_ASYNC != 0
                    }
                    Request::Async(on) => on,
                };
                let change = if !enable {
                    Step::Done(None, current.take())
                } else if current.is_some() {
                    Step::Done(None, None)
                } else if let Some(observer) = candidate.take() {
                    *current = Some(Arc::clone(&observer));
                    Step::Done(Some(observer), None)
                } else {
                    return Step::Prepare;
                };
                match request {
                    Request::Flags(flags) => self.bits.replace(flags),
                    Request::Async(on) => self.bits.set_async(on),
                }
                change
            });
            match step {
                Step::Check => authorize.take().unwrap()()?,
                Step::Prepare => match prepare.take().unwrap()()? {
                    Some(observer) => candidate = Some(observer),
                    None => match &mut request {
                        Request::Flags(flags) => *flags &= !O_ASYNC,
                        Request::Async(_) => return Err(Errno(25)),
                    },
                },
                Step::Done(installed, retired) => {
                    drop(retired);
                    return Ok(installed);
                }
            }
        }
    }
}
