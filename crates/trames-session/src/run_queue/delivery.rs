// SPDX-License-Identifier: GPL-3.0-or-later
//! A selected signal owns interrupted output through the original handler
//! entry. It never returns to a competing reader while a user copy is parked.
use super::{IoCall, WaitState};
use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use trames_kernel::signal::{Action, RetainedInfo};
use trames_kernel::{clock::sleep::Remainder, user_access::Failure};
use trames_memory::{CpuMemory, MemoryError, PageFault};
use trames_vfs::{Errno, IoSignal, IoSubscription};

pub(crate) struct Delivery {
    state: Mutex<Slot>,
}
#[derive(Default)]
struct Slot {
    work: Option<State>,
    retired: bool,
    pending: Option<PageFault>,
    signal: Option<Arc<IoSignal>>,
    subscriptions: Option<Arc<Vec<IoSubscription>>>,
}
impl Slot {
    fn retired() -> Self {
        Self {
            retired: true,
            ..Self::default()
        }
    }
}
struct State {
    sig: u32,
    info: RetainedInfo,
    action: Action,
    finish: Finish,
}
enum Finish {
    Io(Box<IoCall>),
    Child(Box<trames_kernel::children::WaitCall>),
    Remainder(Remainder),
    Interrupted,
    Continue,
}
pub(crate) struct Completion {
    pub number: Option<u32>,
    pub args: [u64; 6],
    pub result: Result<u64, Errno>,
    pub restart: bool,
    pub account_io: bool,
}
pub(crate) struct Delivered {
    pub sig: u32,
    pub info: RetainedInfo,
    pub action: Action,
    pub completion: Option<Completion>,
}
impl State {
    fn cancel(self) {
        if let Finish::Io(io) = self.finish {
            if let Some(binder) = &io.binder {
                binder.cancel();
            }
            if let Some(uring) = &io.uring {
                uring.cancel();
            }
            if let Some(aio) = &io.aio {
                aio.cancel();
            }
            if let Some(file) = &io.file {
                file.cancel_import();
            }
            if let Some(call) = &io.file_checkpoint {
                call.cancel();
            }
        }
    }
}
impl Delivery {
    #[cfg(all(test, trames_interpreter_conformance))]
    pub fn available(&self) -> bool {
        self.state.try_lock().is_ok()
    }

    pub fn deadline(&self) -> Option<Instant> {
        let (subscriptions, page) = {
            let slot = self.state.lock().unwrap();
            (slot.subscriptions.clone(), slot.pending.clone())
        };
        match subscriptions {
            Some(subs) => subs.iter().filter_map(IoSubscription::deadline).min(),
            None => page.and_then(|page| page.wait.deadline()),
        }
    }
    pub fn new(
        sig: u32,
        info: RetainedInfo,
        action: Action,
        waiting: Option<WaitState>,
        io: Option<IoCall>,
    ) -> Arc<Self> {
        let finish = if let Some(io) = io {
            Finish::Io(Box::new(io))
        } else {
            match waiting {
                Some(WaitState::Child(wait)) => wait
                    .take_for_delivery()
                    .map_or(Finish::Interrupted, |call| Finish::Child(Box::new(call))),
                Some(WaitState::Sleep {
                    deadline,
                    remaining,
                }) => remainder(
                    remaining,
                    deadline.saturating_duration_since(Instant::now()),
                ),
                Some(WaitState::ClockSleep(wait)) => {
                    let (address, left) = wait.interruption();
                    remainder(address, left)
                }
                Some(WaitState::Futex { wait, .. }) => {
                    wait.cancel();
                    Finish::Interrupted
                }
                Some(WaitState::Cgroup(_)) | None => Finish::Continue,
                Some(_) => Finish::Interrupted,
            }
        };
        Arc::new(Self {
            state: Mutex::new(Slot {
                work: Some(State {
                    sig,
                    info,
                    action,
                    finish,
                }),
                ..Slot::default()
            }),
        })
    }
    pub fn ready(&self) -> bool {
        let pending = {
            let slot = self.state.lock().unwrap();
            if slot.work.is_none() {
                return false;
            }
            slot.pending.clone()
        };
        pending.is_none_or(|fault| fault.wait.ready())
    }
    pub fn external(&self) -> bool {
        self.state.lock().unwrap().pending.is_some()
    }

    pub fn cancel(&self) {
        let retired = {
            let mut slot = self.state.lock().unwrap();
            core::mem::replace(&mut *slot, Slot::retired())
        };
        // An executor already inside an attempt observes retirement when
        // returning the state. Only the current owner cleans up the work.
        if let Some(state) = retired.work {
            state.cancel();
        }
    }

    pub fn bind(&self, signal: &Arc<IoSignal>) {
        let (previous, pending) = {
            let mut slot = self.state.lock().unwrap();
            if slot.retired {
                return;
            }
            (slot.signal.replace(signal.clone()), slot.pending.clone())
        };
        drop(previous);
        if let Some(fault) = pending {
            self.subscribe(signal, &fault);
        }
    }

    fn subscribe(&self, signal: &Arc<IoSignal>, fault: &PageFault) {
        let subscriptions = Arc::new(fault.wait.subscribe(signal));
        let previous = {
            let mut slot = self.state.lock().unwrap();
            if !slot
                .signal
                .as_ref()
                .is_some_and(|target| Arc::ptr_eq(target, signal))
                || !slot
                    .pending
                    .as_ref()
                    .is_some_and(|current| Arc::ptr_eq(&current.wait, &fault.wait))
            {
                return;
            }
            slot.subscriptions.replace(subscriptions)
        };
        drop(previous);
        if fault.wait.ready() {
            signal.notify();
        }
    }

    pub fn progress(&self, memory: &mut impl CpuMemory) -> Option<Delivered> {
        // The running attempt owns the entire accepted state. No delivery
        // lock spans an I/O provider, guest copy, subscription or callback.
        let mut state = self.state.lock().unwrap().work.take()?;
        let mut fault = None;
        let completion = match &mut state.finish {
            Finish::Io(io) => {
                if let Some(binder) = &io.binder {
                    let result = binder.interrupted(memory);
                    fault = binder.copy_fault();
                    // Binder's native wait returns EINTR rather than a
                    // restart errno, including with SA_RESTART installed.
                    result.map(|result| Completion {
                        number: Some(io.number),
                        args: io.args,
                        result,
                        restart: false,
                        account_io: true,
                    })
                } else {
                    let result = if let Some(wait) = &io.retained_poll {
                        wait.finish(memory, Err(Errno(4)))
                    } else {
                        io.uring
                            .as_ref()
                            .map(trames_linux::UringEnter::interrupted)
                            .or_else(|| io.aio.as_ref().map(trames_linux::RetainedAio::interrupted))
                            .or_else(|| io.file.as_ref()?.interrupted(memory))
                            .or_else(|| io.retained_byte.as_ref()?.interrupted(memory))
                            .or_else(|| io.retained_socket.as_ref()?.interrupted(memory))
                            .unwrap_or(Err(Errno(4)))
                    };
                    fault = trames_linux::DirectSyscalls::interrupted_copy_fault(
                        io.retained_byte.as_ref(),
                        io.retained_socket.as_ref(),
                        io.retained_poll.as_ref(),
                    );
                    Some(Completion {
                        number: Some(io.number),
                        args: io.args,
                        result,
                        restart: result == Err(Errno(4))
                            && io.deadline.is_none()
                            && restartable(io.number)
                            && state.action.flags & 0x1000_0000 != 0,
                        account_io: true,
                    })
                }
            }
            Finish::Child(wait) => {
                let result = wait.interrupt(memory);
                fault = wait.fault();
                result.map(|result| Completion {
                    number: Some(wait.number),
                    args: wait.args,
                    result,
                    restart: result == Err(Errno(4)) && state.action.flags & 0x1000_0000 != 0,
                    account_io: false,
                })
            }
            Finish::Remainder(left) => {
                let result = left.progress(|at, part| {
                    memory.write(at, part).map_err(|error| match error {
                        MemoryError::Pending(page) => Failure::Page(page),
                        _ => Failure::Error(14),
                    })
                });
                match result {
                    Ok(errno) => Some(Completion {
                        number: None,
                        args: [0; 6],
                        result: Err(Errno(errno)),
                        restart: false,
                        account_io: false,
                    }),
                    Err(page) => {
                        fault = Some(page);
                        None
                    }
                }
            }
            Finish::Interrupted => Some(Completion {
                number: None,
                args: [0; 6],
                result: Err(Errno(4)),
                restart: false,
                account_io: false,
            }),
            Finish::Continue => None,
        };
        let mut slot = self.state.lock().unwrap();
        if slot.retired {
            drop(slot);
            // A completed interrupt already finalized its resources. Only
            // suspended work still needs the provider's cancellation path.
            if fault.is_some() {
                state.cancel();
            }
            return None;
        }
        if let Some(fault) = fault {
            let target = slot.signal.clone();
            let previous = slot.pending.replace(fault.clone());
            let subscriptions = slot.subscriptions.take();
            slot.work = Some(state);
            drop(slot);
            drop((subscriptions, previous));
            if let Some(target) = target {
                self.subscribe(&target, &fault);
            }
            return None;
        }
        let retired = core::mem::replace(&mut *slot, Slot::retired());
        drop(slot);
        drop(retired);
        Some(Delivered {
            sig: state.sig,
            info: state.info,
            action: state.action,
            completion,
        })
    }
}

fn remainder(address: u64, left: Duration) -> Finish {
    Remainder::new(address, left).map_or(Finish::Interrupted, Finish::Remainder)
}
fn restartable(number: u32) -> bool {
    matches!(number, 25 | 29 | 32 | 56 | 63..=66 | 71 | 76..=77 | 95 | 260 | 202 | 242 | 206 | 207 | 211 | 212 | 243 | 269)
}
