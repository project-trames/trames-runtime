// SPDX-License-Identifier: GPL-3.0-or-later
//! Hosted bindings for accepted child, signal and control calls.
use alloc::sync::Arc;
use trames_kernel::{
    children::{Children, WaitCall as ChildCall},
    completion::Completion,
    signal::IoTask,
    sync::receipt::{Receipt, Source},
};
use trames_memory::PageFault;
use trames_shared::prelude::*;
use trames_shared::sync::ControlMutex;
use trames_shared::time::Instant;
use trames_vfs::{Errno, IoSignal, IoSubscription, PidNamespace};

#[derive(Clone)]
struct Target {
    signal: Arc<IoSignal>,
    task: Arc<IoTask>,
    family: Option<Arc<Children>>,
}
struct Interest {
    fault: Option<PageFault>,
    completion: Option<Arc<Completion>>,
    family: Option<Arc<Children>>,
}
fn same<T>(a: &Option<Arc<T>>, b: &Option<Arc<T>>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => Arc::ptr_eq(a, b),
        _ => false,
    }
}
impl PartialEq for Interest {
    fn eq(&self, other: &Self) -> bool {
        self.fault == other.fault
            && same(&self.completion, &other.completion)
            && same(&self.family, &other.family)
    }
}
impl Source for Interest {
    type Target = Target;
    type Subscription = Arc<Vec<IoSubscription>>;
    fn subscribe(&self, target: &Target) -> (Self::Subscription, bool) {
        let signal = &target.signal;
        let mut subs = target.task.subscribe(signal);
        // A faulting child wait already owns its result. A later child
        // event cannot advance the copy, including after executor rebinding.
        if self.fault.is_none() {
            if let Some(family) = self.family.as_ref().or(target.family.as_ref()) {
                subs.push(family.subscribe(signal));
            }
        }
        if let Some(fault) = &self.fault {
            subs.extend(fault.wait.subscribe(signal));
        }
        let completed = self.completion.as_ref().is_some_and(|event| {
            if let Some(sub) = event.listen(signal) {
                subs.push(sub);
                false
            } else {
                true
            }
        });
        let ready = completed || self.fault.as_ref().is_some_and(|fault| fault.wait.ready());
        (Arc::new(subs), ready)
    }
    fn notify(target: &Target) {
        target.signal.notify();
    }
}
type Slot<C> = Receipt<C, Interest, Result<u64, Errno>>;
fn deadline(subs: Option<Arc<Vec<IoSubscription>>>) -> Option<Instant> {
    subs?.iter().filter_map(IoSubscription::deadline).min()
}

pub(crate) struct ChildWait {
    // Receipt moves the call out for execution. Only its phase and
    // subscription race with cancellation and readiness checks.
    call: ControlMutex<Slot<ChildCall>>,
}
impl ChildWait {
    #[cfg(all(test, trames_interpreter_conformance))]
    pub fn available(&self) -> bool {
        self.call.try_lock().is_ok()
    }
    pub(super) fn deadline(&self) -> Option<Instant> {
        let subs = self.call.lock().unwrap().subscription().cloned();
        deadline(subs)
    }
    #[cfg(all(test, trames_interpreter_conformance))]
    pub fn new(request: trames_kernel::children::Wait) -> Arc<Self> {
        Self::accepted(ChildCall::accepted(request))
    }
    pub fn accepted(call: ChildCall) -> Arc<Self> {
        Arc::new(Self {
            call: ControlMutex::new(Slot::new(call)),
        })
    }
    /// Complete local waits before allocating a receipt or touching any
    /// subscriptions. Recheck only a pending child lookup after registration.
    /// A selected result waiting for a page has its own subscribe/recheck.
    pub fn start(
        mut call: ChildCall,
        family: &Arc<Children>,
        task: &Arc<IoTask>,
        namespace: &PidNamespace,
        group: u32,
        memory: &mut impl trames_memory::CpuMemory,
        wake: impl FnOnce() -> Arc<IoSignal>,
    ) -> core::ops::ControlFlow<Arc<Self>, Result<u64, Errno>> {
        use core::ops::ControlFlow::{Break, Continue};
        if let Some(result) = call.check(family, namespace, group, memory) {
            return Continue(result);
        }
        let retry = call.interruptible();
        let signal = wake();
        let wait = Self::accepted(call);
        wait.bind(family, task, &signal);
        if retry {
            if let Some(result) = wait.check(family, task, namespace, group, memory, Some(&signal))
            {
                return Continue(result);
            }
        }
        Break(wait)
    }
    fn interest(call: &ChildCall) -> Interest {
        Interest {
            fault: call.fault(),
            completion: None,
            family: call.family(),
        }
    }
    pub fn bind(&self, family: &Arc<Children>, task: &Arc<IoTask>, signal: &Arc<IoSignal>) {
        Slot::bind(
            &self.call,
            Target {
                task: task.clone(),
                signal: signal.clone(),
                family: Some(family.clone()),
            },
            Self::interest,
        )
    }
    pub fn ready(&self, family: &Arc<Children>, namespace: &PidNamespace, group: u32) -> bool {
        let check = {
            let slot = self.call.lock().unwrap();
            let Some(call) = slot.pending() else {
                return slot.terminal();
            };
            call.readiness(family, namespace, group)
        };
        check()
    }
    pub fn interruptible(&self) -> bool {
        self.call
            .lock()
            .unwrap()
            .pending()
            .is_some_and(ChildCall::interruptible)
    }
    pub fn external(&self) -> bool {
        self.call
            .lock()
            .unwrap()
            .pending()
            .is_some_and(|c| c.fault().is_some())
    }
    // A selected signal becomes the sole owner of interrupted output and
    // its next page subscriptions. Retire the old observer before copying.
    pub(super) fn take_for_delivery(&self) -> Option<ChildCall> {
        Slot::retire(&self.call)
    }
    pub fn check(
        &self,
        family: &Arc<Children>,
        task: &Arc<IoTask>,
        namespace: &PidNamespace,
        group: u32,
        memory: &mut impl trames_memory::CpuMemory,
        signal: Option<&Arc<IoSignal>>,
    ) -> Option<Result<u64, Errno>> {
        let target = signal.map(|signal| Target {
            signal: signal.clone(),
            task: task.clone(),
            family: Some(family.clone()),
        });
        Slot::run(&self.call, Self::interest, target, |call| {
            call.check(family, namespace, group, memory)
        })
        .unwrap_or(Some(Err(Errno(4))))
    }
}

pub(crate) struct SignalWait {
    call: ControlMutex<Slot<SignalCall>>,
}
enum SignalCall {
    Wait(trames_kernel::signal::WaitCall),
    Control(crate::profile::ControlCall),
    Limit(Box<trames_kernel::limits::Call>),
    Timer(Box<trames_kernel::timers::Call>),
    Query(Box<trames_kernel::query::Call>),
    Scheduling(Box<trames_kernel::signal::SchedulingCall>),
    Send(Box<trames_kernel::signal::SendCall>),
    Perf(Box<trames_kernel::perf::OpenCall>),
    FdControl(Box<trames_kernel::signal::FdControlCall>),
    TaskCopy(Box<trames_linux::TaskCopyCall>),
}
impl SignalCall {
    fn completion(&self) -> Option<Arc<trames_kernel::completion::Completion>> {
        match self {
            Self::Scheduling(call) => call.completion(),
            _ => None,
        }
    }
    fn fault(&self) -> Option<trames_memory::PageFault> {
        match self {
            Self::Wait(call) => call.fault(),
            Self::Control(call) => call.fault(),
            Self::Limit(call) => call.fault(),
            Self::Timer(call) => call.fault(),
            Self::Query(call) => call.fault(),
            Self::Scheduling(call) => call.fault(),
            Self::Send(call) => call.fault(),
            Self::Perf(call) => call.fault(),
            Self::FdControl(call) => call.fault(),
            Self::TaskCopy(call) => call.fault(),
        }
    }
    fn deadline(&self) -> Option<Instant> {
        match self {
            Self::Wait(call) => call.deadline(),
            Self::Control(_)
            | Self::Limit(_)
            | Self::Timer(_)
            | Self::Query(_)
            | Self::Scheduling(_)
            | Self::Send(_)
            | Self::Perf(_)
            | Self::FdControl(_)
            | Self::TaskCopy(_) => None,
        }
    }
    fn interruptible(&self) -> bool {
        match self {
            Self::Wait(call) => call.interruptible(),
            Self::Control(_)
            | Self::Limit(_)
            | Self::Timer(_)
            | Self::Query(_)
            | Self::Scheduling(_)
            | Self::Send(_)
            | Self::Perf(_)
            | Self::FdControl(_)
            | Self::TaskCopy(_) => false,
        }
    }
    fn interest(&self) -> Interest {
        Interest {
            fault: self.fault(),
            completion: self.completion(),
            family: None,
        }
    }
    fn check(
        &mut self,
        task: &Arc<trames_kernel::signal::IoTask>,
        memory: &mut impl trames_memory::CpuMemory,
        namespace: &trames_vfs::PidNamespace,
    ) -> Option<Result<u64, trames_vfs::Errno>> {
        match self {
            Self::Wait(call) => call.check(task, memory, namespace),
            Self::Control(call) => call.check(task, memory),
            Self::Limit(call) => call.check(memory),
            Self::Timer(call) => call.check(memory),
            Self::Query(call) => call.check(memory),
            Self::Scheduling(call) => call.check(memory),
            Self::Send(call) => call.check(memory),
            Self::Perf(call) => call.check(memory),
            Self::FdControl(call) => call.check(memory),
            Self::TaskCopy(call) => call.check(memory),
        }
    }
}
impl SignalWait {
    #[cfg(all(test, trames_interpreter_conformance))]
    pub fn available(&self) -> bool {
        self.call.try_lock().is_ok()
    }

    #[cfg(all(test, trames_interpreter_conformance))]
    pub fn new(request: trames_kernel::signal::SignalWait) -> Arc<Self> {
        Self::accepted(trames_kernel::signal::WaitCall::accepted(request))
    }
    pub fn accepted(call: trames_kernel::signal::WaitCall) -> Arc<Self> {
        Self::from_call(SignalCall::Wait(call))
    }
    pub fn control(call: crate::profile::ControlCall) -> Arc<Self> {
        Self::from_call(SignalCall::Control(call))
    }
    pub fn limit(call: trames_kernel::limits::Call) -> Arc<Self> {
        Self::from_call(SignalCall::Limit(Box::new(call)))
    }
    pub fn timer(call: trames_kernel::timers::Call) -> Arc<Self> {
        Self::from_call(SignalCall::Timer(Box::new(call)))
    }
    pub fn query(call: trames_kernel::query::Call) -> Arc<Self> {
        Self::from_call(SignalCall::Query(Box::new(call)))
    }
    pub fn scheduling(call: trames_kernel::signal::SchedulingCall) -> Arc<Self> {
        Self::from_call(SignalCall::Scheduling(Box::new(call)))
    }
    pub fn send(call: trames_kernel::signal::SendCall) -> Arc<Self> {
        Self::from_call(SignalCall::Send(Box::new(call)))
    }
    pub fn perf(call: trames_kernel::perf::OpenCall) -> Arc<Self> {
        Self::from_call(SignalCall::Perf(Box::new(call)))
    }
    pub fn fd_control(call: trames_kernel::signal::FdControlCall) -> Arc<Self> {
        Self::from_call(SignalCall::FdControl(Box::new(call)))
    }
    pub fn task_copy(call: trames_linux::TaskCopyCall) -> Arc<Self> {
        Self::from_call(SignalCall::TaskCopy(Box::new(call)))
    }
    fn from_call(call: SignalCall) -> Arc<Self> {
        Arc::new(Self {
            call: ControlMutex::new(Slot::new(call)),
        })
    }
    pub fn cancel(&self) {
        Slot::retire(&self.call);
    }
    pub fn bind(&self, task: &Arc<IoTask>, signal: &Arc<IoSignal>) {
        Slot::bind(
            &self.call,
            Target {
                signal: signal.clone(),
                task: task.clone(),
                family: None,
            },
            SignalCall::interest,
        )
    }
    pub fn deadline(&self) -> Option<Instant> {
        let (when, subs) = {
            let slot = self.call.lock().unwrap();
            (
                slot.pending().and_then(SignalCall::deadline),
                slot.subscription().cloned(),
            )
        };
        when.into_iter().chain(deadline(subs)).min()
    }
    pub fn ready(&self, task: &IoTask) -> bool {
        let (source, request) = {
            let slot = self.call.lock().unwrap();
            let Some(call) = slot.pending() else {
                return slot.terminal();
            };
            let request = match call {
                SignalCall::Wait(wait) => wait.pending_request(),
                _ => None,
            };
            (call.interest(), request)
        };
        source.fault.is_none_or(|fault| fault.wait.ready())
            && source.completion.is_none_or(|event| event.finished())
            && request.is_none_or(|request| request.ready(task))
    }
    pub fn interruptible(&self) -> bool {
        self.call
            .lock()
            .unwrap()
            .pending()
            .is_some_and(SignalCall::interruptible)
    }
    pub fn external(&self) -> bool {
        self.call
            .lock()
            .unwrap()
            .pending()
            .is_some_and(|call| call.fault().is_some())
    }
    pub fn check(
        &self,
        task: &Arc<IoTask>,
        memory: &mut impl trames_memory::CpuMemory,
        namespace: &PidNamespace,
        signal: Option<&Arc<IoSignal>>,
    ) -> Option<Result<u64, Errno>> {
        let target = signal.map(|signal| Target {
            signal: signal.clone(),
            task: task.clone(),
            family: None,
        });
        Slot::run(&self.call, SignalCall::interest, target, |call| {
            call.check(task, memory, namespace)
        })
        .unwrap_or(Some(Err(Errno(4))))
    }
}
