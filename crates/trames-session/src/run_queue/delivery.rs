// SPDX-License-Identifier: GPL-3.0-or-later
//! A selected signal owns interrupted output through the original handler
//! entry. It never returns to a competing reader while a user copy is parked.
use super::{IoCall, WaitState};
use alloc::sync::Arc;
use core::time::Duration;
use trames_kernel::signal::{Action, Interrupted, IoWait, RetainedInfo};
use trames_kernel::sync::receipt::{Receipt, Source};
use trames_kernel::{clock::sleep::Remainder, user_access::Failure};
use trames_memory::{CpuMemory, MemoryError, PageFault};
use trames_shared::prelude::*;
use trames_shared::sync::ControlMutex;
use trames_shared::time::Instant;
use trames_vfs::{Errno, IoSignal, IoSubscription};

pub(crate) struct Delivery {
    // Only receipt transitions run here. User copies and page waits
    // run after taking the operation out of its slot.
    state: ControlMutex<Slot>,
}
type Slot = Receipt<State, Watch, core::convert::Infallible>;
#[derive(PartialEq)]
struct Watch(Option<PageFault>);
impl Source for Watch {
    type Target = Arc<IoSignal>;
    type Subscription = Option<Arc<Vec<IoSubscription>>>;
    fn subscribe(&self, signal: &Self::Target) -> (Self::Subscription, bool) {
        let Some(page) = &self.0 else {
            return (None, false);
        };
        let subs = page.wait.subscribe(signal);
        (Some(Arc::new(subs)), page.wait.ready())
    }
    fn notify(signal: &Self::Target) {
        signal.notify();
    }
}
struct State {
    pending: Option<PageFault>,
    sig: u32,
    info: RetainedInfo,
    action: Action,
    finish: Finish,
}
enum Finish {
    Io(Box<IoCall>),
    Child(Box<trames_kernel::children::WaitCall>),
    Remainder(Remainder),
    Futex {
        timed: bool,
        result: Result<u64, u32>,
    },
    Interrupted,
    Continue,
}
pub(crate) struct Delivered {
    pub sig: u32,
    pub info: RetainedInfo,
    pub action: Action,
    pub completion: Option<Interrupted>,
}
impl State {
    fn watch(&self) -> Watch {
        Watch(self.pending.clone())
    }
    fn cancel(self) {
        if let Finish::Io(io) = self.finish {
            if let Some(binder) = &io.held.binder {
                binder.cancel();
            }
            if let Some(uring) = &io.held.uring {
                uring.cancel();
            }
            if let Some(aio) = &io.held.aio {
                aio.cancel();
            }
            if let Some(file) = &io.held.file {
                file.cancel_import();
            }
            if let Some(call) = &io.held.file_checkpoint {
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
            (
                slot.subscription().cloned().flatten(),
                slot.pending().and_then(|state| state.pending.clone()),
            )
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
                Some(WaitState::Futex { wait, deadline }) => Finish::Futex {
                    timed: deadline.is_some(),
                    result: wait.interrupt(),
                },
                Some(WaitState::Cgroup(_)) | None => Finish::Continue,
                Some(_) => Finish::Interrupted,
            }
        };
        Arc::new(Self {
            state: ControlMutex::new(Slot::new(State {
                pending: None,
                sig,
                info,
                action,
                finish,
            })),
        })
    }
    pub fn ready(&self) -> bool {
        let pending = {
            let slot = self.state.lock().unwrap();
            let Some(state) = slot.pending() else {
                return false;
            };
            state.pending.clone()
        };
        pending.is_none_or(|fault| fault.wait.ready())
    }
    pub fn external(&self) -> bool {
        self.state
            .lock()
            .unwrap()
            .pending()
            .is_some_and(|state| state.pending.is_some())
    }

    pub fn cancel(&self) {
        if let Some(state) = Slot::retire(&self.state) {
            state.cancel();
        }
    }

    pub fn bind(&self, signal: &Arc<IoSignal>) {
        let _ = Slot::bind_pending(&self.state, signal.clone(), State::watch);
    }

    pub fn progress(&self, memory: &mut impl CpuMemory) -> Option<Delivered> {
        let (state, completion) = Slot::consume(
            &self.state,
            State::watch,
            |state| state.progress(memory),
            State::cancel,
        )
        .ok()??;
        Some(Delivered {
            sig: state.sig,
            info: state.info,
            action: state.action,
            completion,
        })
    }
}
impl State {
    // None suspends the copy. Some(None) delivers without a syscall result.
    fn progress(&mut self, memory: &mut impl CpuMemory) -> Option<Option<Interrupted>> {
        let mut fault = None;
        let completion = match &mut self.finish {
            Finish::Io(io) => {
                if let Some(binder) = &io.held.binder {
                    let result = binder.interrupted(memory);
                    fault = binder.copy_fault();
                    result.map(|result| {
                        Interrupted::io(self.action, io.number, io.args, result, IoWait::Binder)
                    })
                } else {
                    let result = if let Some(wait) = &io.held.poll {
                        wait.finish(memory, Err(Errno(4)))
                    } else if let Some(result) = io
                        .held
                        .file
                        .as_mut()
                        .and_then(|file| file.interrupted(memory))
                    {
                        match result {
                            Ok(value) => value,
                            Err(page) => {
                                self.pending = Some(page);
                                return None;
                            }
                        }
                    } else {
                        io.held
                            .uring
                            .as_ref()
                            .map(trames_linux::UringEnter::interrupted)
                            .or_else(|| {
                                io.held
                                    .aio
                                    .as_ref()
                                    .map(trames_linux::RetainedAio::interrupted)
                            })
                            .or_else(|| io.held.byte.as_ref()?.interrupted(memory))
                            .or_else(|| io.held.socket.as_ref()?.interrupted(memory))
                            .unwrap_or(Err(Errno(4)))
                    };
                    fault = trames_linux::DirectSyscalls::interrupted_copy_fault(
                        io.held.byte.as_ref(),
                        io.held.socket.as_ref(),
                        io.held.poll.as_ref(),
                    );
                    let wait = if io.deadline.is_some() {
                        IoWait::Timed
                    } else {
                        IoWait::Untimed
                    };
                    Some(Interrupted::io(
                        self.action,
                        io.number,
                        io.args,
                        result,
                        wait,
                    ))
                }
            }
            Finish::Child(wait) => {
                let result = wait.interrupt(memory);
                fault = wait.fault();
                result.map(|result| Interrupted::child(self.action, wait.arguments(), result))
            }
            Finish::Remainder(left) => {
                let result = left.progress(|at, part| {
                    memory.write(at, part).map_err(|error| match error {
                        MemoryError::Pending(page) => Failure::Page(page),
                        _ => Failure::Error(14),
                    })
                });
                match result {
                    Ok(errno) => Some(Interrupted::error(errno)),
                    Err(page) => {
                        fault = Some(page);
                        None
                    }
                }
            }
            Finish::Futex { timed, result } => {
                Some(Interrupted::futex(self.action, *timed, *result))
            }
            Finish::Interrupted => Some(Interrupted::error(4)),
            Finish::Continue => None,
        };
        self.pending = fault;
        self.pending.is_none().then_some(completion)
    }
}

fn remainder(address: u64, left: Duration) -> Finish {
    Remainder::new(address, left).map_or(Finish::Interrupted, Finish::Remainder)
}

impl Delivered {
    pub fn finish_call<C: crate::profile::Cpu>(
        &self,
        task: &trames_kernel::signal::IoTask,
        cpu: &mut C,
        trace: &mut crate::syscall_trace::Trace,
    ) {
        let Some(completion) = &self.completion else {
            return;
        };
        if let Some(args) = completion
            .restart_args(|| (crate::profile::number(cpu), crate::profile::arguments(cpu)))
        {
            trace.restart();
            for (index, value) in args.into_iter().enumerate() {
                crate::profile::restore_argument(cpu, index, value);
            }
            crate::profile::restart(cpu);
        } else {
            if let Some(number) = completion.io {
                task.io
                    .complete(number, completion.args[3], completion.result);
            }
            trace.finish(
                cpu,
                completion
                    .result
                    .unwrap_or_else(|error| 0u64.wrapping_sub(error.0 as u64)),
            );
        }
    }
}
