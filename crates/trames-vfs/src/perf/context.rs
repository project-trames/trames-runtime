// SPDX-License-Identifier: GPL-3.0-or-later
//! Actual execution resources; CPU/cgroup observers retain no task or Files.
use super::*;
use core::sync::atomic::AtomicU32;
use core::time::Duration;
use trames_shared::time::Instant;

#[derive(Clone)]
pub struct Scope(pub(crate) crate::cgroup::PerfGroup);
pub(super) struct CpuContext {
    pub(super) clock: Clock,
    pub(super) groups: Catalog<Vec<(Scope, alloc::sync::Weak<ClockData>)>>,
    quota: Arc<quota::Quota>,
}
#[derive(Clone, Default)]
pub struct Domain {
    pub(super) active: Arc<core::sync::atomic::AtomicUsize>,
    used: Arc<core::sync::atomic::AtomicBool>,
    cpus: Arc<resources::Cpus<CpuContext>>,
    origin: Arc<trames_shared::Published<Instant>>,
}
impl CpuContext {
    // Resolve cgroup membership only after releasing the observer directory.
    pub(super) fn matching(&self, task: Option<&CgroupTask>) -> Vec<Clock> {
        let (clocks, stale) = self.groups.with_snapshot(|groups| {
            let mut clocks = Vec::new();
            let mut stale = false;
            for (scope, clock) in groups {
                if clock.strong_count() == 0 {
                    stale = true;
                } else if task.is_some_and(|task| scope.0.contains(task)) {
                    if let Some(clock) = clock.upgrade() {
                        clocks.push(Clock(clock));
                    } else {
                        stale = true;
                    }
                }
            }
            (clocks, stale)
        });
        if stale {
            // A scope retains the original cgroup node. Reclaim it after
            // publication and never remove a concurrent replacement.
            let removed = self.groups.edit(|groups| {
                groups
                    .extract_if(.., |(_, clock)| clock.strong_count() == 0)
                    .collect::<Vec<_>>()
            });
            drop(removed);
        }
        clocks
    }
    fn discover(&self, task: Option<&CgroupTask>, clocks: &mut Vec<(Clock, bool)>) {
        if self.clock.0.active.load(Ordering::Relaxed) {
            clocks.push((self.clock.clone(), false));
        }
        clocks.extend(
            self.matching(task)
                .into_iter()
                .filter(|clock| clock.0.active.load(Ordering::Relaxed))
                .map(|clock| (clock, true)),
        );
    }
}
impl Domain {
    /// A cold, monotonic hint. Before the first observer, a worker needs only
    /// this word; active resource/CPU checks remain authoritative afterwards.
    #[inline]
    pub fn observed(&self) -> bool {
        self.used.load(Ordering::Relaxed)
    }
    pub fn observe_events(&self) {
        self.used.store(true, Ordering::Relaxed);
    }
    /// An unused perf facility adds no timestamps, TLS scopes or allocations.
    pub fn observing(&self, task: &ProcessView, cpu: u32) -> bool {
        if task.perf_observing() {
            return true;
        }
        self.active.load(Ordering::Relaxed) != 0
            && self.existing_cpu(cpu).is_some_and(|context| {
                context.clock.observing()
                    || context.groups.inspect(|groups| {
                        groups.iter().any(|(_, clock)| {
                            clock
                                .upgrade()
                                .is_some_and(|clock| Clock(clock).observing())
                        })
                    })
            })
    }
    pub(super) fn existing_cpu(&self, cpu: u32) -> Option<Arc<CpuContext>> {
        self.cpus.get(cpu)
    }
    fn ensure_cpu(&self, cpu: u32) -> Arc<CpuContext> {
        self.cpus.get_or_insert(cpu, || CpuContext {
            clock: Clock::execution(Some(cpu), true, Some(self.active.clone())),
            groups: Default::default(),
            quota: Arc::default(),
        })
    }
    pub fn bind_origin(&self, origin: Instant) {
        self.origin.get_or_publish(|| origin);
    }
    pub fn time(&self) -> u64 {
        self.origin
            .get_or_publish(Instant::now)
            .elapsed()
            .as_nanos()
            .min(u64::MAX as u128) as u64
    }
    pub fn cpu(&self, cpu: u32, scope: Option<Scope>) -> Clock {
        self.observe_events();
        let entry = self.ensure_cpu(cpu);
        let Some(scope) = scope else {
            return entry.clock.clone();
        };
        let (clock, retired) = entry.groups.edit(|groups| {
            let retired = groups
                .extract_if(.., |(_, clock)| clock.strong_count() == 0)
                .collect::<Vec<_>>();
            if let Some(clock) = groups
                .iter()
                .find(|(old, _)| old.0.same(&scope.0))
                .and_then(|(_, clock)| clock.upgrade())
            {
                return (Clock(clock), retired);
            }
            let clock = Clock::execution(Some(cpu), false, Some(self.active.clone()));
            groups.push((scope.clone(), Arc::downgrade(&clock.0)));
            (clock, retired)
        });
        drop(retired);
        clock
    }
    pub fn enter(
        &self,
        task: &ProcessView,
        group: Option<&CgroupTask>,
        context: Sample,
    ) -> Option<Execution> {
        let existing = task.perf_existing();
        if !self.observing(task, context.cpu) {
            return None;
        }
        let base = existing.unwrap_or_else(|| task.perf_clock());
        let previous = base.0.cpu.swap(context.cpu, Ordering::Relaxed);
        let migrated = previous != u32::MAX && previous != context.cpu;
        let mut clocks = vec![(base.clone(), false)];
        if let Some(filtered) = base.filter(context.cpu) {
            clocks.push((filtered, true));
        }
        let cpu = self.ensure_cpu(context.cpu);
        if self.active.load(Ordering::Relaxed) != 0 {
            cpu.discover(group, &mut clocks);
        }
        let began = Instant::now();
        for (clock, own_time) in &clocks {
            if *own_time && !clock.0.time.running() {
                clock.0.time.begin(began);
            }
            if migrated {
                clock.record(4, 1, &context, true, 0);
            }
        }
        let faults = clocks
            .iter()
            .any(|(clock, _)| clock.0.active.load(Ordering::Relaxed))
            .then(|| Arc::new(trames_memory::FaultCounts::default()));
        let fault_scope = trames_memory::FaultScope::enter(faults.clone());
        Some(Execution {
            clocks,
            began,
            faults,
            _fault_scope: fault_scope,
            context,
            domain: self.clone(),
            group: group.cloned(),
            _quota: quota::Guard::enter(cpu.quota.clone()),
            cpu,
            image: task.perf_image_source(),
        })
    }
}
pub struct Execution {
    cpu: Arc<CpuContext>,
    clocks: Vec<(Clock, bool)>,
    began: Instant,
    faults: Option<Arc<trames_memory::FaultCounts>>,
    domain: Domain,
    group: Option<CgroupTask>,
    _fault_scope: trames_memory::FaultScope,
    context: Sample,
    _quota: quota::Guard,
    image: metadata::ImageSource,
}
impl Execution {
    pub fn kernel(&self, kernel: bool) {
        if let Some(faults) = &self.faults {
            faults.kernel(kernel);
        }
    }
    fn refresh(&mut self) {
        let mut discovered = Vec::new();
        if let Some(clock) = self.clocks[0].0.filter(self.context.cpu) {
            discovered.push((clock, true));
        }
        if self.domain.active.load(Ordering::Relaxed) != 0 {
            self.cpu.discover(self.group.as_ref(), &mut discovered);
        }
        for (clock, own_time) in discovered {
            if !self.clocks.iter().any(|(old, _)| old.same(&clock)) {
                if own_time && !clock.0.time.running() {
                    clock.0.time.begin(Instant::now());
                }
                self.clocks.push((clock, own_time));
            }
        }
        if self.faults.is_none()
            && self
                .clocks
                .iter()
                .any(|(clock, _)| clock.0.active.load(Ordering::Relaxed))
        {
            let faults = Arc::new(trames_memory::FaultCounts::default());
            self._fault_scope.install(faults.clone());
            self.faults = Some(faults);
        }
    }
    pub fn boundary(&mut self, ip: u64, time: u64, kernel: bool) {
        self.refresh();
        let context = Sample {
            ip: if kernel { 0 } else { ip },
            time,
            ..self.context
        };
        let _sampling_work = self
            .clocks
            .iter()
            .any(|(clock, _)| {
                clock.0.sampling.load(Ordering::Relaxed) || clock.0.metadata.load(Ordering::Relaxed)
            })
            .then(quota::measure);
        let faults = self.faults.as_ref().map_or([0; 4], |faults| faults.take());
        let image = self
            .clocks
            .iter()
            .any(|(clock, _)| {
                clock.0.metadata.load(Ordering::Relaxed) && clock.0.active.load(Ordering::Relaxed)
            })
            .then(|| self.image.current())
            .flatten();
        for (clock, _) in &self.clocks {
            if let Some(image) = &image {
                clock.metadata(image, &context);
            }
            for (index, count) in faults.into_iter().enumerate().filter(|(_, n)| *n != 0) {
                let major = index & 1 != 0;
                let in_kernel = index >= 2;
                clock.record(2, count, &context, in_kernel, 0);
                clock.record(if major { 6 } else { 5 }, count, &context, in_kernel, 0);
            }
            clock.sample_mode(&context, kernel);
        }
    }
    pub fn budget(&mut self) -> Option<Duration> {
        let _sampling_work = self
            .clocks
            .iter()
            .any(|(clock, _)| clock.0.sampling.load(Ordering::Relaxed))
            .then(quota::measure);
        self.refresh();
        self.clocks
            .iter()
            .filter_map(|(clock, _)| clock.budget())
            .min()
    }
}
impl Drop for Execution {
    fn drop(&mut self) {
        let context = Sample {
            time: self
                .context
                .time
                .saturating_add(self.began.elapsed().as_nanos().min(u64::MAX as u128) as u64),
            ip: 0,
            ..self.context
        };
        self.boundary(0, context.time, true);
        for (clock, own_time) in &self.clocks {
            clock.record(3, 1, &context, true, 0);
            if *own_time {
                clock.0.time.finish(self.began, self.began.elapsed());
            }
        }
    }
}
impl Clock {
    pub(super) fn deactivate(&self) {
        if self.0.active.swap(false, Ordering::Relaxed) {
            if let Some(domain) = &self.0.wake_domain {
                domain.fetch_sub(1, Ordering::Relaxed);
            }
        }
    }
    pub(crate) fn observing(&self) -> bool {
        self.0.active.load(Ordering::Relaxed)
            || self
                .0
                .filters
                .inspect(|filters| filters.iter().any(|(_, clock)| clock.observing()))
    }
    fn execution(
        cpu: Option<u32>,
        wall: bool,
        wake_domain: Option<Arc<core::sync::atomic::AtomicUsize>>,
    ) -> Self {
        Self(Arc::new(ClockData {
            time: Arc::default(),
            terminal: Default::default(),
            enabled_time: None,
            groups: Default::default(),
            revision: Default::default(),
            sampling: Default::default(),
            active: Default::default(),
            metadata: Default::default(),
            history: Default::default(),
            cpu: AtomicU32::new(u32::MAX),
            filters: Default::default(),
            wall: wall.then(Instant::now),
            filter: cpu,
            wake_domain,
        }))
    }
    pub(super) fn filter(&self, cpu: u32) -> Option<Self> {
        self.0.filters.inspect(|filters| filters.get(&cpu).cloned())
    }
    pub(super) fn filters(&self) -> Vec<Self> {
        self.0
            .filters
            .inspect(|filters| filters.iter().map(|(_, clock)| clock.clone()).collect())
    }
    pub fn for_cpu(&self, cpu: u32) -> Self {
        if let Some(clock) = self.filter(cpu) {
            return clock;
        }
        let clock = self.0.filters.edit(|filters| {
            if let Some(clock) = filters.get(&cpu) {
                return clock.clone();
            }
            let mut clock = Self::execution(Some(cpu), false, None);
            Arc::get_mut(&mut clock.0).unwrap().enabled_time = Some(self.0.time.clone());
            if let Some(terminal) = self.0.terminal.get() {
                clock.0.terminal.replace(Some(Stamp {
                    cpu: 0,
                    enabled: terminal.enabled,
                }));
            }
            filters.insert(cpu, clock.clone());
            clock
        });
        // Publication must precede the second check: retirement either sees
        // this filter, or the filter observes the frozen parent itself.
        if let Some(terminal) = self.0.terminal.get() {
            clock.0.terminal.with(|slot| {
                slot.get_or_insert(Stamp {
                    cpu: 0,
                    enabled: terminal.enabled,
                });
            });
        }
        clock
    }
    pub(super) fn output_compatible(&self, other: &Self) -> bool {
        self.same(other) || self.0.filter.is_some() && self.0.filter == other.0.filter
    }
    pub(super) fn groups(&self) -> Vec<Arc<parking_lot::Mutex<Group>>> {
        let (groups, stale) = self.0.groups.inspect(|registry| {
            let groups: Vec<_> = registry
                .groups
                .iter()
                .filter_map(alloc::sync::Weak::upgrade)
                .collect();
            let stale = groups.len() != registry.groups.len();
            (groups, stale)
        });
        if stale {
            self.0
                .groups
                .edit(|registry| registry.groups.retain(|entry| entry.strong_count() != 0));
        }
        groups
    }
    pub(super) fn record(
        &self,
        config: u64,
        count: u64,
        context: &Sample,
        kernel: bool,
        address: u64,
    ) {
        if !self.0.active.load(Ordering::Relaxed) {
            return;
        }
        let context = Sample {
            ip: if kernel { 0 } else { context.ip },
            ..*context
        };
        let revision = self.0.revision.get();
        let source = self.read();
        let mut notifications = Vec::new();
        let mut active = false;
        for group in self.groups() {
            let mut group = group.lock();
            group.settle(source);
            for counter in group.members.values_mut() {
                if counter.running
                    && counter.config == config
                    && !(if kernel {
                        counter.attr.exclude_kernel
                    } else {
                        counter.attr.exclude_user
                    })
                {
                    counter.value = counter.value.wrapping_add(count);
                    if counter.attr.period != 0 {
                        counter.remaining = counter.remaining.saturating_sub(count);
                    }
                    counter.publish_branch();
                }
                active |= counter.running;
            }
            notifications.extend(group.sample_mode(source, &context, kernel, address));
        }
        if !active {
            self.if_current(revision, || self.deactivate());
        }
        for changed in notifications {
            changed.notify_atomic();
        }
    }
    fn sample_mode(&self, context: &Sample, kernel: bool) {
        if !self.0.sampling.load(Ordering::Relaxed) {
            return;
        }
        let revision = self.0.revision.get();
        let source = self.read();
        let mut notifications = Vec::new();
        let mut sampling = false;
        for group in self.groups() {
            let mut group = group.lock();
            notifications.extend(group.sample_mode(source, context, kernel, 0));
            sampling |= group
                .members
                .values()
                .any(|counter| counter.running && counter.attr.period != 0);
        }
        self.if_current(revision, || {
            self.0.sampling.store(sampling, Ordering::Relaxed)
        });
        for changed in notifications {
            changed.notify_atomic();
        }
    }
    fn budget(&self) -> Option<Duration> {
        if !self.0.sampling.load(Ordering::Relaxed) {
            return None;
        }
        let source = self.read();
        let mut remaining = None;
        for group in self.groups() {
            let mut group = group.lock();
            group.settle(source);
            for counter in group.members.values().filter(|counter| {
                counter.running && matches!(counter.config, 0 | 1) && counter.attr.period != 0
            }) {
                let duration = Duration::from_nanos(counter.remaining.max(1000));
                remaining = Some(remaining.map_or(duration, |old: Duration| old.min(duration)));
            }
        }
        remaining
    }
}
