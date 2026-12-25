// SPDX-License-Identifier: GPL-3.0-or-later
//! Original session memory stalls, observed through existing resource deadlines.
//! No timer, polling bus or pressure-service thread belongs to this resource.
use crate::*;
use alloc::sync::Weak;
use core::time::Duration;
use core::{sync::atomic::AtomicBool, sync::atomic::AtomicUsize};
use trames_shared::collections::CatalogMap;
use trames_shared::load::{Activity, Pressure};
use trames_shared::state::{Catalog, Slot};
use trames_shared::time::Instant;

pub use trames_shared::memory::{MemoryInfo as PressureMemory, MemorySource as PressureSource};
mod physical;
pub(super) use physical::ForkView;
pub struct MemoryPressure {
    physical: Option<physical::Physical>,
    tracking: AtomicBool,
    monitors: AtomicUsize,
    bounded: bool,
    active_stalls: AtomicBool,
    changed: Arc<trames_shared::Readiness>,
    state: Catalog<State>,
    source: PressureSource,
    reports: Catalog<CatalogMap<usize, Weak<report::Report>>>,
    scans: AtomicU64,
    evicted: AtomicU64,
    refaults: AtomicU64,
}
#[derive(Default, Clone, Copy)]
struct CpuState {
    running: usize,
    stalled: usize,
    productive: usize,
}
#[derive(Clone, Copy)]
struct Admission {
    since: Instant,
    generation: u64,
    retried: bool,
    waiters: usize,
}
#[derive(Clone)]
struct TaskState {
    schedule: Arc<Schedule>,
    running: bool,
    depth: usize,
    admission: Option<Admission>,
    cpu: usize,
}
#[derive(Clone)]
struct State {
    tracking: bool,
    monitors: BTreeMap<u64, Monitor>,
    last: Instant,
    tasks: BTreeMap<u64, TaskState>,
    cpus: BTreeMap<usize, CpuState>,
    stalled: usize,
    total: [u64; 2], // nanoseconds, rendered as microseconds only at the ABI
    average: Pressure,
    // Only trigger windows need individual intervals. Index by end so
    // sampling skips expired spans and publication shares unchanged paths.
    history: CatalogMap<Instant, (Instant, Activity)>,
    guards: BTreeMap<u64, (u64, Option<Instant>)>,
    deadlines: BTreeMap<(Instant, u64), u64>,
}
pub struct PressureTask {
    domain: Arc<MemoryPressure>,
    id: u64,
    schedule: Arc<Schedule>,
    registered: AtomicBool,
    admitting: AtomicBool,
    protected: Slot<Option<Arc<dyn Fn() -> bool + Send + Sync>>>,
}
struct Schedule {
    runnable: AtomicBool,
    cpu: AtomicUsize,
}
pub struct PressureStall {
    task: Arc<PressureTask>,
    id: u64,
}
/// One successful trigger registration per open file. Parsing may race,
/// but only a validated winner can add a monitor to a domain. Readers never
/// hold a file lock while sampling the domain or delivering a wakeup.
#[derive(Default)]
pub struct MonitorSlot {
    claimed: AtomicBool,
    value: trames_shared::Published<Arc<PressureMonitor>>,
}
impl MonitorSlot {
    pub fn get(&self) -> Option<&Arc<PressureMonitor>> {
        self.value.get()
    }
    pub fn install(
        &self,
        domain: &Arc<MemoryPressure>,
        bytes: &[u8],
        privileged: bool,
    ) -> Result<(), u32> {
        if self.claimed.load(Ordering::Relaxed) {
            return Err(16);
        }
        let trigger = Trigger::parse(bytes, privileged)?;
        // Ownership only. Published supplies the acquire/release edge.
        if self.claimed.swap(true, Ordering::Relaxed) {
            return Err(16);
        }
        let monitor = domain.register_monitor(trigger);
        assert!(self.value.set(monitor).is_ok());
        domain.changed.notify_atomic();
        Ok(())
    }
}
pub struct PressureMonitor {
    domain: Arc<MemoryPressure>,
    id: u64,
}
#[derive(Clone, Copy)]
struct Monitor {
    kind: usize,
    threshold: Duration,
    window: Duration,
    since: Instant,
    last_event: Option<Instant>,
    epoch: u64,
    pending: bool,
    next_poll: Option<Instant>,
}
struct Trigger {
    kind: usize,
    threshold: Duration,
    window: Duration,
}
impl Trigger {
    fn parse(bytes: &[u8], privileged: bool) -> Result<Self, u32> {
        let text = core::str::from_utf8(bytes.split(|b| *b == 0).next().unwrap_or_default())
            .map_err(|_| 22u32)?;
        let mut parts = text.split_whitespace();
        let kind = match parts.next() {
            Some("some") => 0,
            Some("full") => 1,
            _ => return Err(22),
        };
        let threshold: u64 = parts.next().ok_or(22u32)?.parse().map_err(|_| 22u32)?;
        let window: u64 = parts.next().ok_or(22u32)?.parse().map_err(|_| 22u32)?;
        if threshold == 0
            || threshold > window
            || window > 10_000_000
            || (!privileged && !window.is_multiple_of(2_000_000))
        {
            return Err(22);
        }
        Ok(Self {
            kind,
            threshold: Duration::from_micros(threshold),
            window: Duration::from_micros(window),
        })
    }
    fn activate(&self) -> Monitor {
        Monitor {
            kind: self.kind,
            threshold: self.threshold,
            window: self.window,
            since: Instant::now(),
            last_event: None,
            epoch: 0,
            pending: false,
            next_poll: None,
        }
    }
}
impl Default for State {
    fn default() -> Self {
        Self {
            tracking: false,
            last: Instant::now(),
            monitors: BTreeMap::new(),
            tasks: BTreeMap::new(),
            cpus: BTreeMap::new(),
            stalled: 0,
            total: [0; 2],
            average: Pressure::default(),
            history: CatalogMap::default(),
            guards: BTreeMap::new(),
            deadlines: BTreeMap::new(),
        }
    }
}
impl State {
    fn track(&mut self) {
        if !self.tracking {
            self.tracking = true;
            self.last = Instant::now();
            self.refresh_schedules();
        }
    }
    fn active(&self) -> Activity {
        let mut rate = Activity::default();
        if self.stalled != 0 {
            for cpu in self.cpus.values() {
                rate.busy += usize::from(cpu.running != 0 || cpu.stalled != 0);
                rate.stalled[0] += usize::from(cpu.stalled != 0);
                rate.stalled[1] += usize::from(cpu.stalled != 0 && cpu.productive == 0);
            }
        }
        rate
    }
    fn advance(&mut self, now: Instant) {
        while self
            .deadlines
            .first_key_value()
            .is_some_and(|((at, _), _)| *at <= now)
        {
            let ((at, id), task) = self.deadlines.pop_first().unwrap();
            self.advance_time(at);
            if self.guards.remove(&id).is_some() {
                self.transition(task, None, -1, None, None);
            }
        }
        self.advance_time(now);
        self.refresh_schedules();
    }
    fn refresh_schedules(&mut self) {
        // The hint only avoids idle bookkeeping; it is not a publication
        // barrier. Every stall/observation reconciles the live atomic metadata,
        // including a dispatch racing the first stall. Metadata owns no task
        // or retirement callback, so refreshing cannot retire under this lock.
        // Retain allocations across ordinary transitions. CPU identifiers
        // can be sparse and must never be folded into another CPU.
        for cpu in self.cpus.values_mut() {
            *cpu = CpuState::default();
        }
        for task in self.tasks.values_mut() {
            task.running = task.schedule.runnable.load(Ordering::Relaxed);
            task.cpu = task.schedule.cpu.load(Ordering::Relaxed);
            let stalled = task.depth != 0 || task.admission.is_some();
            if !task.running && !stalled {
                continue;
            }
            let cpu = self.cpus.entry(task.cpu).or_default();
            cpu.running += usize::from(task.running);
            cpu.stalled += usize::from(stalled);
            cpu.productive += usize::from(task.running && !stalled);
        }
        self.cpus
            .retain(|_, cpu| cpu.running != 0 || cpu.stalled != 0);
    }
    fn advance_time(&mut self, now: Instant) {
        let elapsed = now.saturating_duration_since(self.last);
        if elapsed.is_zero() {
            return;
        }
        let active = self.active();
        let nanos = elapsed.as_nanos().min(u64::MAX as u128) as u64;
        self.average.account(nanos, active);
        for (kind, total) in self.total.iter_mut().enumerate() {
            *total = total.saturating_add(active.weighted(nanos, kind));
        }
        if self.monitors.is_empty() {
            self.last = now;
            return;
        }
        if active.stalled[0] != 0 {
            let start = if let Some((&end, &(start, _))) = self
                .history
                .last_key_value()
                .filter(|(end, (_, old))| **end == self.last && *old == active)
            {
                self.history.remove(&end);
                start
            } else {
                self.last
            };
            self.history.insert(now, (start, active));
        }
        self.last = now;
        while let Some((&end, _)) = self.history.first_key_value() {
            if now.saturating_duration_since(end) <= Duration::from_secs(10) {
                break;
            }
            self.history.remove(&end);
        }
    }
    fn transition(
        &mut self,
        id: u64,
        runnable: Option<bool>,
        stall: i32,
        cpu: Option<usize>,
        admission: Option<Option<Admission>>,
    ) {
        let Some(task) = self.tasks.get_mut(&id) else {
            return;
        };
        let stalled = task.depth != 0 || task.admission.is_some();
        self.stalled -= usize::from(stalled);
        let previous = task.cpu;
        if task.running || stalled {
            let old = self.cpus.get_mut(&previous).unwrap();
            old.running -= usize::from(task.running);
            old.stalled -= usize::from(stalled);
            old.productive -= usize::from(task.running && !stalled);
        }
        if let Some(value) = runnable {
            task.running = value;
        }
        if let Some(cpu) = cpu {
            task.cpu = cpu;
        }
        task.depth = task.depth.saturating_add_signed(stall as isize);
        if let Some(admission) = admission {
            task.admission = admission;
        }
        let stalled = task.depth != 0 || task.admission.is_some();
        self.stalled += usize::from(stalled);
        if task.running || stalled {
            let new = self.cpus.entry(task.cpu).or_default();
            new.running += usize::from(task.running);
            new.stalled += usize::from(stalled);
            new.productive += usize::from(task.running && !stalled);
        }
        if self
            .cpus
            .get(&previous)
            .is_some_and(|cpu| cpu.running == 0 && cpu.stalled == 0)
        {
            self.cpus.remove(&previous);
        }
    }
    fn in_window(&self, kind: usize, now: Instant, window: Duration) -> Duration {
        let start = now.checked_sub(window).unwrap_or(now);
        self.history
            .range(start..)
            .filter(|(_, (_, a))| a.stalled[kind] != 0)
            .fold(Duration::ZERO, |sum, (b, (a, active))| {
                let span = b.min(&now).saturating_duration_since((*a).max(start));
                // Monitor windows are at most ten seconds.
                sum + Duration::from_nanos(active.weighted(span.as_nanos() as u64, kind))
            })
    }
}
impl MemoryPressure {
    pub fn new(source: PressureSource) -> Arc<Self> {
        Self::with_source(source, true, None)
    }
    /// Host availability remains a hint. Actual pager waits provide PSI, and
    /// the host's own allocator continues to decide physical admission.
    pub fn host(source: PressureSource) -> Arc<Self> {
        Self::with_source(source, false, None)
    }
    fn with_source(
        source: PressureSource,
        bounded: bool,
        physical: Option<physical::Physical>,
    ) -> Arc<Self> {
        Arc::new(Self {
            tracking: AtomicBool::new(false),
            monitors: AtomicUsize::new(0),
            bounded,
            physical,
            active_stalls: AtomicBool::new(false),
            changed: Arc::default(),
            source,
            reports: Default::default(),
            scans: AtomicU64::new(0),
            evicted: AtomicU64::new(0),
            refaults: AtomicU64::new(0),
            state: Catalog::new(State::default()),
        })
    }
    // Guest edits can replay. Only the winning state publishes scheduling
    // hints, after the clock, deadline queue and task transitions agree.
    fn edit<R>(&self, apply: impl Fn(&mut State) -> R) -> R {
        self.state
            .edit_and_publish(apply, |state| self.publish(state))
    }
    fn publish(&self, state: &State) {
        self.active_stalls
            .store(state.stalled != 0, Ordering::Relaxed);
        self.tracking.store(state.tracking, Ordering::Relaxed);
        self.monitors.store(state.monitors.len(), Ordering::Relaxed);
    }
    pub fn tracking(&self) -> bool {
        self.tracking.load(Ordering::Relaxed)
    }
    pub fn monitored(&self) -> bool {
        self.monitors.load(Ordering::Relaxed) != 0
    }
    /// Speculation may consume only real free space above the current
    /// pressure watermark. Ordinary faults still use normal admission.
    pub(super) fn can_prefault(&self, bytes: usize) -> bool {
        if let Some(zone) = &self.physical {
            let memory = self.memory();
            let [_, low, _] = Self::watermarks_for(memory.total);
            zone.available(memory.free).saturating_sub(low) >= bytes
        } else {
            !self.bounded || !self.monitored() || self.memory().available >= bytes
        }
    }
    pub(super) fn allocation_waits_possible(&self) -> bool {
        self.physical.is_some() || self.bounded && self.monitored()
    }
    pub fn memory(&self) -> PressureMemory {
        (self.source)()
    }
    pub fn watermarks(&self) -> [usize; 3] {
        Self::watermarks_for(self.memory().total)
    }
    fn watermarks_for(total: usize) -> [usize; 3] {
        let high = (total / 16).clamp(PAGE_SIZE as usize * 16, 64 * 1024 * 1024);
        [high / 4, high / 2, high]
    }
    pub fn task(self: &Arc<Self>) -> Arc<PressureTask> {
        self.prepare_task().registered().clone()
    }
    // Competing initializers may discard a candidate. Only the published
    // candidate can register a task or change the domain's PSI clock.
    pub(super) fn prepare_task(self: &Arc<Self>) -> Arc<PressureTask> {
        Arc::new(PressureTask {
            domain: self.clone(),
            id: new_backing_identity(),
            schedule: Arc::new(Schedule {
                runnable: AtomicBool::new(true),
                cpu: AtomicUsize::new(0),
            }),
            registered: AtomicBool::new(false),
            admitting: AtomicBool::new(false),
            protected: Default::default(),
        })
    }
    pub fn subscribe(
        &self,
        signal: &Arc<trames_shared::IoSignal>,
    ) -> trames_shared::IoSubscription {
        self.changed.subscribe(signal)
    }
    pub fn format(&self) -> Vec<u8> {
        let (totals, averages) = self.edit(|state| {
            state.track();
            state.advance(Instant::now());
            (
                state.total,
                [state.average.hundredths(0), state.average.hundredths(1)],
            )
        });
        let mut text = String::new();
        for (kind, name) in ["some", "full"].iter().enumerate() {
            let [a, b, c] = averages[kind];
            text.push_str(&format!(
                "{name} avg10={}.{:02} avg60={}.{:02} avg300={}.{:02} total={}\n",
                a / 100,
                a % 100,
                b / 100,
                b % 100,
                c / 100,
                c % 100,
                totals[kind] / 1000
            ));
        }
        text.into_bytes()
    }
    fn physical_reclaimed(&self) -> u64 {
        self.physical
            .as_ref()
            .map_or(0, physical::Physical::reclaimed_pages)
    }
    pub fn scanned_pages(&self) -> u64 {
        // Include the provider's successful page selections in addition to
        // original-mm scans, just as for hosted page-out notifications.
        self.scans
            .load(Ordering::Relaxed)
            .wrapping_add(self.physical_reclaimed())
    }
    pub fn reclaimed(&self) -> u64 {
        self.evicted
            .load(Ordering::Relaxed)
            .wrapping_add(self.physical_reclaimed())
    }
    pub fn anonymous_refaults(&self) -> u64 {
        self.refaults.load(Ordering::Relaxed)
    }
    pub fn source_changed(&self) {
        self.changed.notify_atomic();
    }
    pub fn reclaimed_pages(&self, pages: u64) {
        self.scans.fetch_add(pages, Ordering::Relaxed);
        self.evicted.fetch_add(pages, Ordering::Relaxed);
        self.changed.notify_atomic();
    }
    pub(super) fn register_report(&self, report: &MemoryReport) {
        // A reopened mm can have the same numerical identity as an older
        // report retained by proc. Each weak slot owns its allocation key
        // until retirement, including across concurrent scans.
        let key = Arc::as_ptr(&report.0) as usize;
        if self.reports.inspect(|reports| reports.contains_key(&key)) {
            return;
        }
        self.reports.edit(|reports| {
            if report.alive() {
                reports.insert(key, Arc::downgrade(&report.0));
            }
        });
    }
    pub(super) fn unregister_report(&self, report: &report::Report) {
        let key = core::ptr::from_ref(report) as usize;
        self.reports.edit(|reports| {
            reports.remove(&key);
        });
    }
    fn scans(&self) -> Vec<Arc<MmControl>> {
        let reports: Vec<_> = self.reports.inspect(|reports| {
            reports
                .values()
                .filter_map(|report| report.upgrade())
                .map(MemoryReport)
                .collect()
        });
        reports
            .into_iter()
            .filter_map(|report| {
                report
                    .submit_control(|memory| {
                        Ok(memory.scan_pressure_pages().to_le_bytes().to_vec())
                    })
                    .ok()
            })
            .collect()
    }
    pub fn monitor(
        self: &Arc<Self>,
        bytes: &[u8],
        privileged: bool,
    ) -> Result<Arc<PressureMonitor>, u32> {
        let monitor = self.register_monitor(Trigger::parse(bytes, privileged)?);
        self.changed.notify_atomic();
        Ok(monitor)
    }
    fn register_monitor(self: &Arc<Self>, trigger: Trigger) -> Arc<PressureMonitor> {
        let id = new_backing_identity();
        self.edit(|state| {
            state.track();
            // Parsing can precede admission or be preempted. Do not charge
            // pressure from before the monitor actually joins the domain.
            state.monitors.insert(id, trigger.activate());
        });
        Arc::new(PressureMonitor {
            domain: self.clone(),
            id,
        })
    }
    pub(super) fn allocation(self: &Arc<Self>, bytes: usize) -> Result<(), MemoryError> {
        if !self.bounded || !self.monitored() {
            if self.bounded {
                CgroupMemoryTarget::pressure_admitted();
            }
            return Ok(());
        }
        let memory = self.memory();
        // PSI watermarks describe the reported zone, not an extra reserve
        // against a session's budget. Even the last page can be charged.
        // Impossible requests go straight to the authoritative budget check.
        if memory.available >= bytes || bytes > memory.total {
            CgroupMemoryTarget::pressure_admitted();
            return Ok(());
        }
        let Some(task) = CgroupMemoryTarget::pressure_task() else {
            return Ok(());
        };
        if task.protected.load().is_some_and(|check| check()) {
            task.admitted();
            return Ok(());
        }
        let now = Instant::now();
        let (deadline, generation) = task.begin_admission(now)?;
        let scans = self.scans();
        Err(PageWait::resource(Arc::new(AllocationWait {
            domain: self.clone(),
            bytes,
            deadline,
            scans,
            actor: task,
            generation,
        }))
        .fault(0))
    }
    pub(super) fn released(&self) {
        if self.bounded && self.monitored()
            || self
                .physical
                .as_ref()
                .is_some_and(physical::Physical::waiting)
        {
            self.changed.notify_atomic();
        }
    }
}
impl PressureTask {
    pub(super) fn registered(self: &Arc<Self>) -> &Arc<Self> {
        if !self.registered.load(Ordering::Acquire) {
            self.domain.state.edit_and_publish(
                |state| {
                    if self.registered.load(Ordering::Acquire) {
                        return;
                    }
                    state.advance(Instant::now());
                    state.tasks.insert(
                        self.id,
                        TaskState {
                            schedule: self.schedule.clone(),
                            running: true,
                            depth: 0,
                            admission: None,
                            cpu: 0,
                        },
                    );
                    let cpu = state.cpus.entry(0).or_default();
                    cpu.running += 1;
                    cpu.productive += 1;
                },
                |state| {
                    self.domain.publish(state);
                    self.registered.store(true, Ordering::Release);
                },
            );
        }
        self
    }
    // Keep the generation, waiter count and stall transition in one
    // transaction. A late drop from an earlier fault cannot cancel a peer.
    fn edit_admission<R>(&self, apply: impl Fn(&mut State) -> R) -> R {
        let active = core::cell::Cell::new(false);
        self.domain.state.edit_and_publish(
            |state| {
                let result = apply(state);
                active.set(
                    state
                        .tasks
                        .get(&self.id)
                        .is_some_and(|t| t.admission.is_some()),
                );
                result
            },
            |state| {
                self.domain.publish(state);
                self.admitting.store(active.get(), Ordering::Relaxed);
            },
        )
    }
    pub fn set_protected(&self, check: Arc<dyn Fn() -> bool + Send + Sync>) {
        drop(self.protected.replace(Some(check)));
    }
    pub(crate) fn admitted(&self) {
        self.clear_admission(None, false);
    }
    pub(crate) fn execution_finished(&self) {
        self.clear_admission(None, true);
    }
    fn clear_admission(&self, generation: Option<u64>, only_idle: bool) {
        if !self.admitting.load(Ordering::Relaxed) {
            return;
        }
        self.edit_admission(|state| {
            let Some(a) = state.tasks.get(&self.id).and_then(|t| t.admission) else {
                return;
            };
            if generation.is_some_and(|id| a.generation != id) || only_idle && a.waiters != 0 {
                return;
            }
            state.advance(Instant::now());
            state.transition(self.id, None, 0, None, Some(None));
        });
    }
    fn retry_admission(&self, generation: u64) {
        self.domain.edit(|state| {
            if let Some(a) = state
                .tasks
                .get_mut(&self.id)
                .and_then(|t| t.admission.as_mut())
                .filter(|a| a.generation == generation)
            {
                a.retried = true;
            }
        });
    }
    fn release_admission(&self, generation: u64) {
        self.edit_admission(|state| {
            let Some(a) = state
                .tasks
                .get_mut(&self.id)
                .and_then(|t| t.admission.as_mut())
                .filter(|a| a.generation == generation)
            else {
                return;
            };
            a.waiters -= 1;
            if a.waiters == 0 && !a.retried {
                state.advance(Instant::now());
                state.transition(self.id, None, 0, None, Some(None));
            }
        });
    }
    fn begin_admission(&self, now: Instant) -> Result<(Instant, u64), MemoryError> {
        let id = new_backing_identity();
        let (deadline, generation, fresh) = self.edit_admission(|state| {
            let task = state.tasks.get_mut(&self.id).ok_or(MemoryError::Limit)?;
            let fresh = task.admission.is_none();
            let mut a = task.admission.unwrap_or(Admission {
                since: now,
                generation: id,
                retried: false,
                waiters: 0,
            });
            let deadline = a.since + Duration::from_secs(2);
            if now >= deadline {
                state.advance(Instant::now());
                state.transition(self.id, None, 0, None, Some(None));
                return Err(MemoryError::Limit);
            }
            a.waiters += 1;
            if fresh {
                state.advance(now);
                state.transition(self.id, None, 0, None, Some(Some(a)));
            } else {
                task.admission = Some(a);
            }
            Ok((deadline, a.generation, fresh))
        })?;
        if fresh {
            self.domain.changed.notify_atomic();
        }
        Ok((deadline, generation))
    }
    pub fn runnable(&self, value: bool) {
        if self.schedule.runnable.swap(value, Ordering::Relaxed) == value {
            return;
        }
        if self.domain.active_stalls.load(Ordering::Relaxed) {
            self.domain.edit(|state| state.advance(Instant::now()));
        }
    }
    pub fn dispatched(&self, cpu: usize) {
        if self.schedule.cpu.swap(cpu, Ordering::Relaxed) == cpu {
            return;
        }
        if self.domain.active_stalls.load(Ordering::Relaxed) {
            self.domain.edit(|state| state.advance(Instant::now()));
        }
    }
    pub fn stall(self: &Arc<Self>) -> PressureStall {
        self.stall_until(None)
    }
    pub fn stall_until(self: &Arc<Self>, deadline: Option<Instant>) -> PressureStall {
        let id = new_backing_identity();
        self.domain.edit(|state| {
            state.track();
            state.advance(Instant::now());
            state.transition(self.id, None, 1, None, None);
            state.guards.insert(id, (self.id, deadline));
            if let Some(at) = deadline {
                state.deadlines.insert((at, id), self.id);
            }
        });
        self.domain.changed.notify_atomic();
        PressureStall {
            task: self.clone(),
            id,
        }
    }
    pub fn memory_wait(
        self: &Arc<Self>,
        resource: Arc<dyn trames_shared::ResourceWait>,
    ) -> Arc<dyn trames_shared::ResourceWait> {
        if resource.ready() {
            return resource;
        }
        self.domain.refaults.fetch_add(1, Ordering::Relaxed);
        self.reclaim_wait(resource)
    }
    pub fn reclaim_wait(
        self: &Arc<Self>,
        resource: Arc<dyn trames_shared::ResourceWait>,
    ) -> Arc<dyn trames_shared::ResourceWait> {
        if resource.ready() {
            return resource;
        }
        Arc::new(MemoryWait {
            resource,
            stalled: self.stall(),
        })
    }
    pub fn hardware_wait(self: &Arc<Self>, resource: Arc<HardwareWait>) -> Arc<HardwareWait> {
        if resource.ready() {
            return resource;
        }
        self.domain.refaults.fetch_add(1, Ordering::Relaxed);
        resource.retaining(self.stall())
    }
    pub fn retire(&self) {
        if !self.registered.load(Ordering::Acquire) {
            return;
        }
        self.edit_admission(|state| {
            state.advance(Instant::now());
            state.transition(self.id, Some(false), i32::MIN, None, Some(None));
            state.tasks.remove(&self.id);
        });
    }
}
impl Drop for PressureTask {
    fn drop(&mut self) {
        self.retire();
    }
}
impl PressureStall {
    pub fn finish(&self) {
        self.task.domain.edit(|state| {
            state.advance(Instant::now());
            if let Some((task, deadline)) = state.guards.remove(&self.id) {
                if let Some(at) = deadline {
                    state.deadlines.remove(&(at, self.id));
                }
                state.transition(task, None, -1, None, None);
            }
        });
    }
}
impl Drop for PressureStall {
    fn drop(&mut self) {
        self.finish();
    }
}
impl PressureMonitor {
    pub fn epoch(&self) -> [u64; 2] {
        self.domain
            .state
            .inspect(|s| [s.monitors[&self.id].epoch, 0])
    }
    pub fn poll(&self, events: u16) -> (u16, [u64; 2]) {
        self.observe(events, true)
    }
    pub fn peek(&self, events: u16) -> (u16, [u64; 2]) {
        self.observe(events, false)
    }
    pub fn acknowledge(&self, epoch: [u64; 2]) {
        self.domain.edit(|s| {
            let monitor = s.monitors.get_mut(&self.id).unwrap();
            if monitor.epoch == epoch[0] {
                monitor.pending = false;
            }
        });
    }
    fn sample<R>(&self, apply: impl Fn(&State, &mut Monitor, Instant) -> R) -> R {
        self.domain.edit(|state| {
            let now = Instant::now();
            state.advance(now);
            let mut monitor = state.monitors[&self.id];
            let result = apply(state, &mut monitor, now);
            *state.monitors.get_mut(&self.id).unwrap() = monitor;
            result
        })
    }
    fn observe(&self, events: u16, consume: bool) -> (u16, [u64; 2]) {
        self.sample(|state, monitor, now| {
            if monitor.next_poll.is_some_and(|at| at <= now) {
                monitor.next_poll = None;
            }
            let window = monitor
                .window
                .min(now.saturating_duration_since(monitor.since));
            let fire = monitor
                .last_event
                .is_none_or(|last| now.saturating_duration_since(last) >= monitor.window)
                && state.in_window(monitor.kind, now, window) >= monitor.threshold;
            let mut ready = events & 0x145;
            if fire {
                monitor.next_poll = None;
                monitor.last_event = Some(now);
                monitor.epoch = monitor.epoch.wrapping_add(1);
                monitor.pending = true;
            }
            if monitor.pending {
                ready |= events & 2;
                if consume {
                    monitor.pending = false;
                }
            }
            (ready, [monitor.epoch, 0])
        })
    }
    pub fn deadline(&self) -> Option<Instant> {
        self.sample(|state, monitor, now| {
            let window = monitor
                .window
                .min(now.saturating_duration_since(monitor.since));
            let accumulated = state.in_window(monitor.kind, now, window);
            if state.stalled == 0 && accumulated < monitor.threshold {
                monitor.next_poll = None;
                return None;
            }
            // Scheduling transitions and ready() may run under the original run
            // queue lock; they update clocks without invoking scheduler callbacks.
            // Use the earliest possible crossing at PSI's window/10 resolution so
            // CPU state changes cannot strand a monitor with a stale zero ratio.
            let missing = monitor
                .threshold
                .saturating_sub(accumulated)
                .max((monitor.window / 10).max(Duration::from_millis(1)));
            let at = monitor.last_event.map_or(now + missing, |last| {
                (last + monitor.window).max(now + missing)
            });
            // Re-evaluating other readiness sources must never slide this timer
            // into the future and starve an already accepted PSI observation.
            let at = monitor.next_poll.map_or(at, |old| old.min(at));
            monitor.next_poll = Some(at);
            Some(at)
        })
    }
}
impl Drop for PressureMonitor {
    fn drop(&mut self) {
        self.domain.edit(|s| {
            s.monitors.remove(&self.id);
            if s.monitors.is_empty() {
                s.history = CatalogMap::default();
            }
        });
        self.domain.changed.notify_atomic();
    }
}
struct AllocationWait {
    domain: Arc<MemoryPressure>,
    bytes: usize,
    deadline: Instant,
    scans: Vec<Arc<MmControl>>,
    actor: Arc<PressureTask>,
    generation: u64,
}
impl trames_shared::ResourceWait for AllocationWait {
    fn ready(&self) -> bool {
        let m = self.domain.memory();
        let admitted = if let Some(zone) = &self.domain.physical {
            zone.available(m.free) >= self.bytes
        } else {
            m.total == 0
                || !self.domain.monitored()
                || self.bytes > m.total
                || m.available >= self.bytes
        };
        // Free physical pages observed here are not reserved for this
        // waiter. Another CPU or even dispatch metadata can consume them
        // before the fault retries. Only physical_page confirms admission.
        let physical_retry = admitted && self.domain.physical.is_some();
        if admitted && !physical_retry {
            self.actor.clear_admission(Some(self.generation), false);
        }
        let retry = physical_retry || Instant::now() >= self.deadline || !self.scans.is_empty()
            // Retry only after a real original-mm scan completed. This is
            // bounded direct reclaim work, not a timer or readiness spin.
                && self.scans.iter().all(|scan| scan.result().is_some())
                && self.scans.iter().any(|scan| {
                    matches!(scan.result(), Some(Ok(bytes)) if bytes.as_slice().try_into().map(u64::from_le_bytes).unwrap_or(0) != 0)
                });
        if retry {
            self.actor.retry_admission(self.generation);
        }
        admitted || retry
    }
    fn subscribe(
        &self,
        signal: &Arc<trames_shared::IoSignal>,
    ) -> Vec<trames_shared::IoSubscription> {
        let mut subscriptions = vec![self.domain.subscribe(signal)];
        for scan in &self.scans {
            subscriptions.extend(scan.subscribe(signal));
        }
        subscriptions
    }
    fn deadline(&self) -> Option<Instant> {
        Some(self.deadline)
    }
}
impl Drop for AllocationWait {
    fn drop(&mut self) {
        if let Some(zone) = &self.domain.physical {
            zone.waiters.fetch_sub(1, Ordering::Relaxed);
        }
        self.actor.release_admission(self.generation);
    }
}
struct MemoryWait {
    resource: Arc<dyn trames_shared::ResourceWait>,
    stalled: PressureStall,
}
impl trames_shared::ResourceWait for MemoryWait {
    fn event_only(&self) -> bool {
        self.resource.event_only()
    }
    fn ready(&self) -> bool {
        let ready = self.resource.ready();
        if ready {
            self.stalled.finish();
        }
        ready
    }
    fn subscribe(
        &self,
        signal: &Arc<trames_shared::IoSignal>,
    ) -> Vec<trames_shared::IoSubscription> {
        self.resource.subscribe(signal)
    }
    fn deadline(&self) -> Option<Instant> {
        self.resource.deadline()
    }
}
impl Memory {
    pub fn memory_pressure(&self, host: Option<PressureSource>) -> Arc<MemoryPressure> {
        if let Some(shared) = self.owner.shared() {
            return shared.borrow().memory_pressure(host);
        }
        let total = self
            .owner
            .mm
            .account
            .total
            .as_ref()
            .expect("session aggregate memory budget");
        let pressure = total
            .pressure
            .get_or_publish(|| {
                if let Some(host) = host {
                    // A freestanding session owns the physical allocator. Hosted
                    // continues to rely on the host pager even with PSI enabled.
                    return if cfg!(target_os = "none") {
                        MemoryPressure::physical(host)
                    } else {
                        MemoryPressure::host(host)
                    };
                }
                let weak = Arc::downgrade(total);
                MemoryPressure::new(Arc::new(move || {
                    let Some(total) = weak.upgrade() else {
                        return PressureMemory::default();
                    };
                    let limit = total.limit.load(Ordering::Relaxed);
                    let free = limit.saturating_sub(total.used.load(Ordering::Relaxed));
                    PressureMemory {
                        total: limit,
                        free,
                        available: free,
                    }
                }))
            })
            .clone();
        pressure.register_report(&self.memory_report());
        pressure
    }
    pub(super) fn record_pressure_scan(&self, inspected: u64) {
        if let Some(pressure) = self
            .owner
            .mm
            .account
            .total
            .as_ref()
            .and_then(|total| total.pressure.get())
        {
            pressure.scans.fetch_add(inspected, Ordering::Relaxed);
        }
    }
    pub(super) fn scan_pressure_pages(&self) -> u64 {
        let Some(pressure) = self
            .owner
            .mm
            .account
            .total
            .as_ref()
            .and_then(|total| total.pressure.get())
        else {
            return 0;
        };
        // An existing worker doing the original mm's reclaim scan is itself
        // reclaiming, rather than productive application work in PSI FULL.
        let _reclaim = CgroupMemoryTarget::pressure_task().map(|task| task.stall());
        let frames = self
            .owner
            .frames
            .iter()
            .flatten()
            .filter(|page| page.charge.resident())
            .count();
        let anonymous = self.owner.anonymous.resident_count();
        let inspected = (frames + anonymous) as u64;
        pressure.scans.fetch_add(inspected, Ordering::Relaxed);
        inspected
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn constant() -> PressureSource {
        Arc::new(|| PressureMemory {
            total: 128 << 20,
            free: 64 << 20,
            available: 64 << 20,
        })
    }
    #[test]
    fn monitoring_cannot_reserve_the_last_page_or_stall_an_impossible_charge() {
        let mut memory = Memory::new(4 * PAGE_SIZE as usize);
        memory.set_total_limit(PAGE_SIZE as usize).unwrap();
        memory.map(0x10000, 4 * PAGE_SIZE, Permissions::RW).unwrap();
        let domain = memory.memory_pressure(None);
        let _monitor = domain.monitor(b"some 1 1000000", true).unwrap();
        let actor = Arc::new(CgroupMemoryTarget::default());
        actor.bind_pressure(&domain);
        let _scope = actor.scope();

        memory.write(0x10000, &[1]).unwrap();
        assert_eq!(domain.memory().available, 0);
        let MemoryError::Pending(fault) = memory.write(0x10000 + PAGE_SIZE, &[2]).unwrap_err()
        else {
            panic!("quota exhausted")
        };
        assert!(!fault.wait.ready());
        memory.unmap(0x10000, PAGE_SIZE).unwrap();
        assert!(fault.wait.ready());
        assert_eq!(domain.memory().available, PAGE_SIZE as usize);
        // The PSI layer must decline to wait. The budget still enforces
        // its exact byte cap when the caller attempts the reservation.
        domain.allocation(2 * PAGE_SIZE as usize).unwrap();
        assert_eq!(domain.state.inspect(|s| s.stalled), 0);
        memory.write(0x10000 + PAGE_SIZE, &[2]).unwrap();
        assert_eq!(domain.memory().available, 0);
    }

    #[test]
    fn stale_waiters_do_not_keep_a_new_generation_stalled() {
        let domain = MemoryPressure::new(constant());
        let task = domain.task();
        let now = Instant::now();
        let (_, old) = task.begin_admission(now).unwrap();
        task.admitted();
        let (_, new) = task.begin_admission(now).unwrap();
        assert_ne!(old, new);
        let (_, peer) = task.begin_admission(now).unwrap();
        assert_eq!(new, peer);
        task.release_admission(new);
        assert_eq!(domain.state.inspect(|s| s.stalled), 1);
        task.release_admission(peer);
        assert_eq!(domain.state.inspect(|s| s.stalled), 0);
        let (_, third) = task.begin_admission(now).unwrap();
        task.retry_admission(old);
        task.clear_admission(Some(old), false);
        task.release_admission(old);
        assert_eq!(domain.state.inspect(|s| s.stalled), 1);
        task.release_admission(third);
        assert_eq!(domain.state.inspect(|s| s.stalled), 0);
    }

    #[test]
    fn discarded_binding_and_replaced_delay_leave_no_phantom_tasks_or_guards() {
        let domain = MemoryPressure::host(constant());
        drop(domain.prepare_task());
        assert!(domain.state.inspect(|s| s.tasks.is_empty()));
        let target = CgroupMemoryTarget::default();
        target.bind_pressure(&domain);
        let end = Instant::now() + Duration::from_secs(30);
        target.pressure_delay_until(end);
        target.pressure_delay_until(end);
        assert_eq!(
            domain
                .state
                .inspect(|s| (s.guards.len(), s.deadlines.len(), s.stalled)),
            (1, 1, 1)
        );
        drop(target);
        assert!(domain.state.inspect(|s| s.tasks.is_empty()
            && s.guards.is_empty()
            && s.deadlines.is_empty()
            && s.stalled == 0));
    }
    #[test]
    fn concurrent_first_binding_registers_one_task_in_one_domain() {
        let target = CgroupMemoryTarget::default();
        let domains = [
            MemoryPressure::host(constant()),
            MemoryPressure::host(constant()),
        ];
        let start = std::sync::Barrier::new(8);
        std::thread::scope(|scope| {
            let mut workers = Vec::new();
            for i in 0..8 {
                let (domain, target, start) = (&domains[i % 2], &target, &start);
                workers.push(scope.spawn(move || {
                    start.wait();
                    target.bind_pressure(domain)
                }));
            }
            for worker in workers {
                let task = worker.join().unwrap();
                assert!(Arc::ptr_eq(&target.memory_pressure_task().unwrap(), &task));
            }
        });
        let count = || {
            domains
                .iter()
                .map(|d| d.state.inspect(|s| s.tasks.len()))
                .sum::<usize>()
        };
        assert_eq!(count(), 1);
        drop(target);
        assert_eq!(count(), 0);
    }
    #[test]
    fn repeated_readiness_checks_cannot_postpone_the_original_psi_deadline() {
        let domain = MemoryPressure::host(constant());
        let a = domain.task();
        let _productive = domain.task();
        let monitor = domain.monitor(b"full 300000 1000000", true).unwrap();
        let stall = a.stall(); // Productive peer on this CPU keeps FULL at zero.
        let first = monitor.deadline().unwrap();
        for _ in 0..32 {
            assert_eq!(monitor.peek(2).0, 0);
            assert_eq!(monitor.deadline(), Some(first));
        }
        domain.edit(|s| {
            s.monitors.get_mut(&monitor.id).unwrap().next_poll =
                Some(Instant::now() - Duration::from_millis(1))
        });
        assert_eq!(monitor.peek(2).0, 0);
        assert!(monitor.deadline().unwrap() > Instant::now());
        drop(stall);
        assert_eq!(monitor.deadline(), None);
    }
    #[test]
    fn ordinary_host_releases_do_not_wake_psi_but_bounded_quota_release_does() {
        struct Wake;
        impl trames_shared::IoWake for Wake {
            fn wake_io(&self, _: &Arc<trames_shared::IoSignal>) {}
        }
        for bounded in [false, true] {
            let domain = if bounded {
                MemoryPressure::new(constant())
            } else {
                MemoryPressure::host(constant())
            };
            let _monitor = domain.monitor(b"some 1 2000000", true).unwrap();
            let target: Arc<dyn trames_shared::IoWake> = Arc::new(Wake);
            let signal = trames_shared::IoSignal::new(1, Arc::downgrade(&target));
            let _subscription = domain.subscribe(&signal);
            domain.released();
            assert_eq!(signal.ready(), bounded);
            signal.reset();
            domain.source_changed();
            assert!(
                signal.ready(),
                "real native pressure events still wake the observer"
            );
        }
    }
    #[test]
    fn idle_scheduling_never_locks_psi_and_first_stall_uses_the_live_cpu_state() {
        let domain = MemoryPressure::host(constant());
        let monitor = domain.monitor(b"full 1 2000000", true).unwrap();
        let a = domain.task();
        let b = domain.task();
        domain.edit(|_| {
            a.dispatched(1);
            b.runnable(false);
        });
        let stall = a.stall();
        assert_eq!(
            domain.state.inspect(|s| s.active()),
            Activity {
                busy: 1,
                stalled: [1, 1]
            }
        );
        assert!(monitor.deadline().is_some());
        b.runnable(true);
        assert_eq!(
            domain.state.inspect(|s| s.active()),
            Activity {
                busy: 2,
                stalled: [1, 1]
            }
        );
        drop(stall);
        assert!(!domain.active_stalls.load(Ordering::Relaxed));
        domain.edit(|_| {
            a.runnable(false);
            b.dispatched(1);
        });
    }
    #[test]
    fn interval_history_exists_only_for_live_monitors() {
        let domain = MemoryPressure::new(constant());
        let task = domain.task();
        let _stall = task.stall();
        domain.edit(|s| {
            s.advance_time(s.last + Duration::from_secs(1));
            assert!(s.history.is_empty());
            assert_eq!(s.total, [1_000_000_000; 2]);
        });
        let first = domain.monitor(b"some 1 2000000", false).unwrap();
        let second = domain.monitor(b"full 1 2000000", false).unwrap();
        domain.edit(|s| {
            s.advance_time(s.last + Duration::from_secs(1));
            s.advance_time(s.last + Duration::from_secs(1));
            assert_eq!(s.history.len(), 1);
            assert_eq!(
                s.in_window(1, s.last, Duration::from_secs(10)),
                Duration::from_secs(2)
            );
        });
        drop(first);
        assert_eq!(domain.state.inspect(|s| s.history.len()), 1);
        drop(second);
        assert!(domain.state.inspect(|s| s.history.is_empty()));
    }
    #[test]
    fn sparse_cpu_ids_preserve_some_full_windows_and_retire() {
        let domain = MemoryPressure::new(constant());
        let _monitor = domain.monitor(b"some 1 2000000", false).unwrap();
        let a = domain.task();
        let b = domain.task();
        a.dispatched(31);
        b.dispatched(usize::MAX);
        let stall = a.stall();
        domain.edit(|state| {
            assert_eq!(
                state.active(),
                Activity {
                    busy: 2,
                    stalled: [1, 1]
                }
            );
            let start = state.last;
            state.advance_time(start + Duration::from_secs(1));
            state.transition(b.id, None, 0, Some(31), None);
            assert_eq!(
                state.active(),
                Activity {
                    busy: 1,
                    stalled: [1, 0]
                }
            );
            let end = start + Duration::from_secs(2);
            state.advance_time(end);
            assert_eq!(state.total, [1_500_000_000, 500_000_000]);
            assert_eq!(
                state.in_window(0, end, Duration::from_millis(1500)),
                Duration::from_millis(1250)
            );
            assert_eq!(
                state.in_window(1, end, Duration::from_millis(1500)),
                Duration::from_millis(250)
            );
        });
        drop(stall);
        drop((a, b));
        assert!(domain.state.inspect(|s| s.cpus.is_empty()));
    }
    #[test]
    fn host_monitor_keeps_ordinary_imports_direct_but_still_observes_native_stalls() {
        for bounded in [false, true] {
            let mut memory = Memory::default();
            memory.set_total_limit(128 << 20).unwrap();
            let domain = memory.memory_pressure((!bounded).then(constant));
            let monitor = domain.monitor(b"some 1 2000000", true).unwrap();
            assert_eq!(memory.async_faults_possible(), bounded);
            // Both task handles must observe the original allocation domain.
            let sibling = memory.share();
            assert_eq!(memory.async_faults_possible(), bounded);
            assert_eq!(sibling.async_faults_possible(), bounded);
            let mut registry = parallel::Registry::default();
            let view = memory.parallel_view(&mut registry).unwrap();
            assert_eq!(view.async_faults_possible(), bounded);
            drop(view);
            let task = domain.task();
            let original = Arc::new(PageWait::default());
            let wait = task.memory_wait(original.clone());
            assert_eq!(domain.state.inspect(|s| s.stalled), 1);
            original.finish();
            assert!(wait.ready());
            assert_eq!(domain.state.inspect(|s| s.stalled), 0);
            drop(monitor);
            assert!(!memory.async_faults_possible());
        }
    }
    #[test]
    fn scan_retry_preserves_the_stall_and_cancellation_clears_it_at_the_original_actor() {
        let mut memory = Memory::new(1 << 20);
        memory.set_total_limit(240 * PAGE_SIZE as usize).unwrap();
        memory.map(0x10000, 1 << 20, Permissions::RW).unwrap();
        memory.memory_report().bind_read_waker(Arc::new(|_| {}));
        let domain = memory.memory_pressure(None);
        let _monitor = domain.monitor(b"full 1 1000000", true).unwrap();
        let actor = Arc::new(CgroupMemoryTarget::default());
        let task = actor.bind_pressure(&domain);
        let scope = actor.scope();
        for page in 0..240 {
            memory.write(0x10000 + page * PAGE_SIZE, &[1]).unwrap();
        }
        let address = 0x10000 + 240 * PAGE_SIZE;
        let MemoryError::Pending(fault) = memory.write(address, &[1]).unwrap_err() else {
            panic!("pressure wait")
        };
        let generation = domain
            .state
            .inspect(|s| s.tasks[&task.id].admission.unwrap().generation);
        assert!(memory.activate_proc_reads());
        assert!(fault.wait.ready());
        drop(fault);
        assert_eq!(domain.state.inspect(|s| s.stalled), 1);
        drop(actor.scope()); // Nested same-actor metadata work cannot end the fault.
        assert_eq!(domain.state.inspect(|s| s.stalled), 1);
        let MemoryError::Pending(probe) = memory.write(address, &[1]).unwrap_err() else {
            panic!("retry preflight")
        };
        drop(probe); // A preflight rejection cannot restart an existing fault.
        assert_eq!(domain.state.inspect(|s| s.stalled), 1);
        let MemoryError::Pending(retry) = memory.write(address, &[1]).unwrap_err() else {
            panic!("retry")
        };
        assert_eq!(
            domain
                .state
                .inspect(|s| s.tasks[&task.id].admission.unwrap().generation),
            generation
        );
        assert!(memory.activate_proc_reads());
        assert!(retry.wait.ready());
        drop(retry);
        assert_eq!(domain.state.inspect(|s| s.stalled), 1);
        task.execution_finished(); // The interrupted turn made real guest progress.
        drop(scope);
        assert_eq!(domain.state.inspect(|s| s.stalled), 0);
        let scope = actor.scope();
        let MemoryError::Pending(cancelled) = memory.write(address, &[1]).unwrap_err() else {
            panic!("cancelled wait")
        };
        drop(cancelled);
        assert_eq!(domain.state.inspect(|s| s.stalled), 0);
        drop(scope);
    }
    #[test]
    fn a_scan_wakeup_does_not_restart_the_original_admission_deadline() {
        let domain = MemoryPressure::new(constant());
        let _monitor = domain.monitor(b"full 1 1000000", true).unwrap();
        let task = domain.task();
        let (deadline, generation) = task
            .begin_admission(Instant::now() - Duration::from_secs(3))
            .unwrap();
        let wait = AllocationWait {
            domain: domain.clone(),
            bytes: 128 << 20,
            deadline,
            generation,
            actor: task.clone(),
            scans: Vec::new(),
        };
        assert!(trames_shared::ResourceWait::ready(&wait));
        assert!(task.admitting.load(Ordering::Relaxed));
        assert!(matches!(
            task.begin_admission(Instant::now()),
            Err(MemoryError::Limit)
        ));
        assert_eq!(domain.state.inspect(|s| s.stalled), 0);
    }
    #[test]
    fn report_index_releases_original_slots_on_reap_drop_and_budget_rebind() {
        let mut parent = Memory::default();
        parent.set_total_limit(128 << 20).unwrap();
        let pressure = parent.memory_pressure(None);
        let count = || pressure.reports.inspect(|reports| reports.len());
        assert_eq!(count(), 1);
        let mut children: Vec<_> = (0..512).map(|_| parent.try_fork().unwrap()).collect();
        for child in &children {
            let _ = child.memory_report();
            assert!(Arc::ptr_eq(&child.memory_pressure(None), &pressure));
        }
        assert_eq!(count(), 513);
        let mut survivor = children.pop().unwrap();
        let retained = children[0].memory_report();
        children[0].retire_memory_report();
        assert!(!retained.alive());
        assert_eq!(count(), 512);
        drop(children);
        assert_eq!(count(), 2);
        survivor.set_total_limit(64 << 20).unwrap();
        let new_pressure = survivor.memory_pressure(None);
        assert_eq!(count(), 1);
        assert_eq!(new_pressure.reports.inspect(|reports| reports.len()), 1);
        drop(survivor);
        assert_eq!(new_pressure.reports.inspect(|reports| reports.len()), 0);
        drop(parent);
        assert_eq!(count(), 0);
    }
    #[test]
    fn an_empty_original_mm_scan_does_not_create_a_ready_retry_loop() {
        let mut memory = Memory::default();
        let report = memory.memory_report();
        report.bind_read_waker(Arc::new(|_| {}));
        let domain = MemoryPressure::new(Arc::new(|| PressureMemory {
            total: 1 << 20,
            free: 0,
            available: 0,
        }));
        domain.register_report(&report);
        let monitor = domain.monitor(b"some 1 1000000", true).unwrap();
        let actor = Arc::new(CgroupMemoryTarget::default());
        actor.bind_pressure(&domain);
        let _scope = actor.scope();
        let MemoryError::Pending(fault) = domain.allocation(PAGE_SIZE as usize).unwrap_err() else {
            panic!("expected retained pressure wait")
        };
        assert!(memory.activate_proc_reads());
        assert_eq!(domain.scanned_pages(), 0);
        assert!(!fault.wait.ready());
        drop(monitor);
        assert!(fault.wait.ready());
    }
    #[test]
    fn sparse_pressure_scan_counts_only_live_populated_pages_in_split_ranges() {
        let mut memory = Memory::new(1 << 20);
        memory.set_total_limit(1 << 20).unwrap();
        let domain = memory.memory_pressure(None);
        let base = 0x10000;
        let end = base + (1u64 << 32);
        memory.map_anonymous_live(base, end - base).unwrap();
        assert_eq!(memory.scan_pressure_pages(), 0);
        let mut registry = crate::parallel::Registry::default();
        let mut view = memory.parallel_view(&mut registry).unwrap();
        for at in [base, base + PAGE_SIZE, end - PAGE_SIZE] {
            view.write_array(at, [7u8]).unwrap();
        }
        drop(view);
        memory.publish_joined().unwrap();
        assert_eq!(memory.scan_pressure_pages(), 3);
        memory.unmap(base + PAGE_SIZE, PAGE_SIZE).unwrap();
        assert_eq!(memory.scan_pressure_pages(), 2);
        assert_eq!(domain.scanned_pages(), 5);
    }

    #[test]
    fn original_budget_stalls_without_charging_then_resumes_after_real_release() {
        let mut memory = Memory::new(1 << 20);
        memory.set_total_limit(240 * PAGE_SIZE as usize).unwrap();
        memory.map(0x10000, 1 << 20, Permissions::RW).unwrap();
        let domain = memory.memory_pressure(None);
        memory.memory_report().bind_read_waker(Arc::new(|_| {}));
        let monitor = domain.monitor(b"some 1000 1000000", true).unwrap();
        let target = Arc::new(CgroupMemoryTarget::default());
        let task = target.bind_pressure(&domain);
        let _scope = target.scope();
        for page in 0..240 {
            memory.write(0x10000 + page * PAGE_SIZE, &[42]).unwrap();
        }
        let before = memory.resident_bytes();
        let MemoryError::Pending(fault) =
            memory.write(0x10000 + 240 * PAGE_SIZE, &[17]).unwrap_err()
        else {
            panic!("bounded allocation must retain its wait")
        };
        assert_eq!(memory.resident_bytes(), before);
        assert!(!fault.wait.ready());
        assert!(monitor.deadline().is_some());
        assert!(memory.activate_proc_reads());
        assert!(domain.scanned_pages() >= 240);
        memory.unmap(0x10000, 16 * PAGE_SIZE).unwrap();
        assert!(fault.wait.ready());
        memory.write(0x10000 + 240 * PAGE_SIZE, &[17]).unwrap();
        assert_eq!(
            memory.read_array::<1>(0x10000 + 240 * PAGE_SIZE).unwrap(),
            [17]
        );
        for page in 241..256 {
            memory.write(0x10000 + page * PAGE_SIZE, &[42]).unwrap();
        }
        memory.map(0x10000, PAGE_SIZE, Permissions::RW).unwrap();
        let MemoryError::Pending(second) = memory.write(0x10000, &[1]).unwrap_err() else {
            panic!("the budget is exhausted again")
        };
        assert!(!second.wait.ready());
        memory.unmap(0x10000 + 16 * PAGE_SIZE, PAGE_SIZE).unwrap();
        assert!(second.wait.ready());
        drop(monitor);
        memory.write(0x10000, &[1]).unwrap();
        task.retire();
        assert_eq!(domain.state.inspect(|s| s.stalled), 0);
    }
    #[test]
    fn native_waits_keep_per_cpu_some_full_time_and_cancel_without_retaining_tasks() {
        let domain = MemoryPressure::host(constant());
        let a = domain.task();
        let b = domain.task();
        b.dispatched(1);
        let monitor = domain.monitor(b"full 1 1000000", true).unwrap();
        let original = Arc::new(PageWait::default());
        let wait = a.memory_wait(original.clone());
        assert_eq!(
            domain.state.inspect(|s| s.active()),
            Activity {
                busy: 2,
                stalled: [1, 1]
            }
        );
        b.dispatched(0);
        assert_eq!(
            domain.state.inspect(|s| s.active()),
            Activity {
                busy: 1,
                stalled: [1, 0]
            }
        );
        b.runnable(false);
        assert_eq!(
            domain.state.inspect(|s| s.active()),
            Activity {
                busy: 1,
                stalled: [1, 1]
            }
        );
        assert!(monitor.deadline().is_some());
        let _text = domain.format();
        original.finish();
        assert!(wait.ready());
        assert_eq!(domain.state.inspect(|s| s.active()), Activity::default());
        assert_eq!(domain.anonymous_refaults(), 1);
        let weak = Arc::downgrade(&a);
        drop(a);
        assert!(weak.upgrade().is_some());
        drop(wait);
        assert!(weak.upgrade().is_none());
    }
    #[test]
    fn scheduling_and_ready_checks_never_reenter_scheduler_notification() {
        struct Wake {
            locked: AtomicBool,
            calls: AtomicUsize,
        }
        impl trames_shared::IoWake for Wake {
            fn wake_io(&self, _: &Arc<trames_shared::IoSignal>) {
                assert!(
                    !self.locked.load(Ordering::Relaxed),
                    "reentered original run queue"
                );
                self.calls.fetch_add(1, Ordering::Relaxed);
            }
        }
        let domain = MemoryPressure::host(constant());
        let a = domain.task();
        let b = domain.task();
        let monitor = domain.monitor(b"full 1 1000000", true).unwrap();
        let wake = Arc::new(Wake {
            locked: AtomicBool::new(false),
            calls: AtomicUsize::new(0),
        });
        let target: Arc<dyn trames_shared::IoWake> = wake.clone();
        let signal = trames_shared::IoSignal::new(1, Arc::downgrade(&target));
        let _subscription = domain.subscribe(&signal);
        let source = Arc::new(PageWait::default());
        let resource = a.memory_wait(source.clone());
        assert_eq!(wake.calls.load(Ordering::Relaxed), 1);
        signal.reset();
        assert!(monitor.deadline().is_some()); // full is currently zero
        wake.locked.store(true, Ordering::Relaxed);
        b.runnable(false);
        b.dispatched(1);
        source.finish();
        assert!(resource.ready());
        b.retire();
        wake.locked.store(false, Ordering::Relaxed);
        assert_eq!(wake.calls.load(Ordering::Relaxed), 1);
    }
    #[test]
    fn hardware_completion_and_cancellation_release_original_stall_leases() {
        let domain = MemoryPressure::host(constant());
        let task = domain.task();
        let original = Arc::new(HardwareWait::default());
        let wrapper = task.hardware_wait(original.clone());
        assert_eq!(domain.state.inspect(|s| s.stalled), 1);
        original.fire();
        assert!(wrapper.ready());
        assert_eq!(domain.state.inspect(|s| s.stalled), 0);
        let pending = Arc::new(HardwareWait::default());
        let cancelled = task.hardware_wait(pending.clone());
        assert_eq!(domain.state.inspect(|s| s.stalled), 1);
        drop(cancelled);
        assert_eq!(domain.state.inspect(|s| s.stalled), 0);
        let retried = task.hardware_wait(pending.clone());
        assert_eq!(domain.state.inspect(|s| s.stalled), 1);
        pending.fire();
        assert!(retried.ready());
        assert_eq!(domain.state.inspect(|s| s.stalled), 0);
    }
    #[test]
    fn host_availability_is_not_a_quota() {
        let mut memory = Memory::new(ADDRESS_LIMIT as usize);
        memory.set_total_limit(ADDRESS_LIMIT as usize).unwrap();
        memory.map(0x10000, PAGE_SIZE, Permissions::RW).unwrap();
        let domain = memory.memory_pressure(Some(Arc::new(|| PressureMemory {
            total: 1 << 20,
            free: 0,
            available: 0,
        })));
        let monitor = domain.monitor(b"some 1 1000000", true).unwrap();
        let actor = Arc::new(CgroupMemoryTarget::default());
        actor.bind_pressure(&domain);
        let _scope = actor.scope();
        memory.write(0x10000, b"host still admits").unwrap();
        assert_eq!(
            memory.read_array::<17>(0x10000).unwrap(),
            *b"host still admits"
        );
        drop(monitor);
        assert!(!domain.monitored());
    }
    #[test]
    fn trigger_window_begins_at_registration_after_validation() {
        let domain = MemoryPressure::host(constant());
        let trigger = Trigger::parse(b"some 1 2000000", false).unwrap();
        let admitted = Instant::now();
        let monitor = domain.register_monitor(trigger);
        assert!(domain
            .state
            .inspect(|s| s.monitors[&monitor.id].since >= admitted));
    }
    #[test]
    fn trigger_credentials_windows_rate_limit_and_timed_stalls_follow_original_resources() {
        let domain = MemoryPressure::new(constant());
        assert!(matches!(domain.monitor(b"some 1 1000000", false), Err(22)));
        assert!(domain.monitor(b"some 0 2000000", false).is_err());
        assert!(domain.monitor(b"full 3000000 2000000", true).is_err());
        let monitor = domain.monitor(b"full 1 2000000\0", false).unwrap();
        let task = domain.task();
        let guard = task.stall_until(Some(Instant::now() + Duration::from_millis(2)));
        std::thread::sleep(Duration::from_millis(4));
        let _stats = domain.format();
        assert_eq!(domain.state.inspect(|s| s.stalled), 0);
        assert_eq!(monitor.poll(2).0, 2);
        let epoch = monitor.epoch();
        assert_eq!(monitor.poll(2).0, 0);
        assert_eq!(monitor.epoch(), epoch);
        drop(guard);
        assert_eq!(domain.state.inspect(|s| s.stalled), 0);
    }
}
