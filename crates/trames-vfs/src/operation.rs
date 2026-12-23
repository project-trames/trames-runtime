// SPDX-License-Identifier: GPL-3.0-or-later
//! Operation ownership for epoll delivery, topology and Unix bind. A
//! permit is transferable and contains neither a borrow nor a stack address.
use super::*;

#[derive(Default)]
pub(crate) struct Gate {
    state: trames_kernel_files::operation::Admission,
    #[cfg(not(target_os = "none"))]
    blocking: std::sync::Mutex<()>,
    #[cfg(not(target_os = "none"))]
    available: std::sync::Condvar,
    changed: Arc<Readiness>,
}
pub(crate) struct Permit(Arc<Gate>);
impl Permit {
    pub(crate) fn gate(&self) -> Arc<Gate> {
        self.0.clone()
    }
}
impl Gate {
    pub(crate) fn try_enter(self: &Arc<Self>) -> Option<Permit> {
        self.state.enter().then(|| Permit(self.clone()))
    }
    pub(crate) fn ready(&self) -> bool {
        self.state.available()
    }
    pub(crate) fn subscribe(&self, signal: &Arc<IoSignal>) -> IoSubscription {
        let subscription = self.changed.subscribe(signal);
        if self.ready() {
            signal.notify();
        }
        subscription
    }
    /// Synchronous embedders have no executor to receive a parked call. Wait
    /// on this original object; source workers use enter/subscribe instead.
    #[cfg(not(target_os = "none"))]
    pub(crate) fn enter_blocking(self: &Arc<Self>) -> Permit {
        if let Some(permit) = self.try_enter() {
            return permit;
        }
        let mut lock = self.blocking.lock().unwrap();
        while !self.state.enter_or_park() {
            lock = self.available.wait(lock).unwrap();
        }
        Permit(self.clone())
    }
}
impl Drop for Permit {
    fn drop(&mut self) {
        let blocking = self.0.state.release();
        #[cfg(target_os = "none")]
        debug_assert!(!blocking);
        #[cfg(not(target_os = "none"))]
        if blocking {
            // Complete the handshake with the synchronous caller's wait.
            // An executor subscriber uses the separate readiness RMW below.
            let _lock = self.0.blocking.lock().unwrap();
            self.0.available.notify_one();
        }
        self.0.changed.notify_atomic();
    }
}
impl trames_shared::ResourceWait for Gate {
    fn event_only(&self) -> bool {
        true
    }
    fn ready(&self) -> bool {
        Gate::ready(self)
    }
    fn subscribe(&self, signal: &Arc<IoSignal>) -> Vec<IoSubscription> {
        vec![Gate::subscribe(self, signal)]
    }
}

/// Per-object admission. The common case stores only the ownership flag.
/// Allocate a wake source only for actual contention and retire it when
/// this owner leaves. No parked operation retains a stack borrow.
#[derive(Default)]
pub(crate) struct Exclusive(trames_shared::state::Slot<Ownership>);
#[derive(Default)]
enum Ownership {
    #[default]
    Free,
    Active,
    Contended(alloc::boxed::Box<Waiters>),
}
use trames_shared::queue::{Record, Records};
type Finalizer = alloc::boxed::Box<dyn FnOnce() + Send + Sync>;
struct Waiters {
    permit: Permit,
    closing: Records<Finalizer>,
}
fn run_finalizer(record: Arc<Record<Finalizer>>) {
    // A popped record has no other strong links. Never execute a destructor
    // under the short ownership slot or under the FIFO's link gate.
    let job = Arc::into_inner(record).expect("detached finalizer").target;
    job();
}
pub(crate) struct Claim<'a> {
    owner: &'a Exclusive,
}
impl Drop for Claim<'_> {
    fn drop(&mut self) {
        loop {
            let next = self.owner.0.with(|state| {
                if let Ownership::Contended(waiters) = state {
                    if let Some(job) = waiters.closing.pop() {
                        return Ok(job);
                    }
                }
                Err(core::mem::take(state))
            });
            match next {
                Ok(job) => run_finalizer(job),
                // Retire the permit outside the slot. A subscriber can
                // immediately acquire this same object from its wake callback.
                Err(owner) => return drop(owner),
            }
        }
    }
}
impl Exclusive {
    /// Last-close cleanup cannot return a wait to its caller. Preserve
    /// synchronous Hosted close. A resident owner completes pending finalizers
    /// in order before releasing the transaction to ordinary contenders.
    pub(crate) fn finish(&self, job: impl FnOnce() + Send + Sync + 'static) {
        #[cfg(not(target_os = "none"))]
        {
            let _owner = self.enter_blocking();
            job();
        }
        #[cfg(target_os = "none")]
        {
            if let Some(_owner) = self.try_enter() {
                return job();
            }
            let mut record = Some(Record::new(alloc::boxed::Box::new(job) as Finalizer));
            if let Ok(_owner) = self.acquire(&mut record) {
                run_finalizer(record.take().unwrap());
            }
        }
    }
    pub(crate) fn busy(&self) -> bool {
        self.0.with(|state| !matches!(state, Ownership::Free))
    }
    pub(crate) fn try_enter(&self) -> Option<Claim<'_>> {
        self.0.with(|state| {
            if matches!(state, Ownership::Free) {
                *state = Ownership::Active;
                Some(Claim { owner: self })
            } else {
                None
            }
        })
    }
    pub(crate) fn enter(&self) -> core::result::Result<Claim<'_>, Arc<Gate>> {
        self.acquire(&mut None)
    }
    fn acquire(
        &self,
        job: &mut Option<Arc<Record<Finalizer>>>,
    ) -> core::result::Result<Claim<'_>, Arc<Gate>> {
        let enqueue = |owner: &mut Waiters, job: &mut Option<Arc<Record<Finalizer>>>| {
            if let Some(record) = job.take() {
                owner.closing.push(record);
            }
            Err(owner.permit.gate())
        };
        if let Some(result) = self.0.with(|state| match state {
            Ownership::Free => {
                *state = Ownership::Active;
                Some(Ok(Claim { owner: self }))
            }
            Ownership::Contended(owner) => Some(enqueue(owner, job)),
            Ownership::Active => None,
        }) {
            return result;
        }
        let gate = Arc::new(Gate::default());
        let mut pending = Some(alloc::boxed::Box::new(Waiters {
            permit: gate.try_enter().unwrap(),
            closing: Records::default(),
        }));
        self.0.with(|state| match state {
            Ownership::Free => {
                *state = Ownership::Active;
                Ok(Claim { owner: self })
            }
            Ownership::Contended(owner) => enqueue(owner, job),
            Ownership::Active => {
                let mut owner = pending.take().unwrap();
                let wait = enqueue(&mut owner, job);
                *state = Ownership::Contended(owner);
                wait
            }
        })
    }
    #[cfg(not(target_os = "none"))]
    pub(crate) fn enter_blocking(&self) -> Claim<'_> {
        loop {
            match self.enter() {
                Ok(claim) => return claim,
                Err(gate) => drop(gate.enter_blocking()),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::sync::atomic::{AtomicBool, Ordering::Relaxed};

    #[test]
    fn executor_admission_does_not_enter_the_embedding_mutex() {
        let gate = Arc::new(Gate::default());
        let _locked = gate.blocking.lock().unwrap();
        let permit = gate.try_enter().unwrap();
        assert!(gate.try_enter().is_none());
        drop(permit);
        assert!(gate.try_enter().is_some());
    }

    #[test]
    fn blocking_callers_and_executor_subscribers_share_one_original_gate() {
        struct Wake;
        impl IoWake for Wake {
            fn wake_io(&self, _: &Arc<IoSignal>) {}
        }
        let gate = Arc::new(Gate::default());
        let inside = AtomicBool::new(false);
        let start = std::sync::Barrier::new(5);
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            for _ in 0..4 {
                let (gate, tx, inside, start) = (gate.clone(), tx.clone(), &inside, &start);
                scope.spawn(move || {
                    start.wait();
                    for _ in 0..2048 {
                        let _permit = gate.enter_blocking();
                        assert!(!inside.swap(true, Relaxed));
                        assert!(inside.swap(false, Relaxed));
                    }
                    tx.send(()).unwrap();
                });
            }
            start.wait();
            let target: Arc<dyn IoWake> = Arc::new(Wake);
            for _ in 0..4096 {
                if let Some(_permit) = gate.try_enter() {
                    assert!(!inside.swap(true, Relaxed));
                    assert!(inside.swap(false, Relaxed));
                } else {
                    let signal = IoSignal::new(1, Arc::downgrade(&target));
                    let _sub = gate.subscribe(&signal);
                    // A scheduler can also cancel and drop this registration.
                }
            }
            for _ in 0..4 {
                rx.recv_timeout(core::time::Duration::from_secs(10))
                    .unwrap();
            }
        });
        let permit = gate.try_enter().unwrap();
        let target: Arc<dyn IoWake> = Arc::new(Wake);
        let signal = IoSignal::new(1, Arc::downgrade(&target));
        let _sub = gate.subscribe(&signal);
        assert!(!signal.ready());
        drop(permit);
        assert!(signal.ready());
    }
}
