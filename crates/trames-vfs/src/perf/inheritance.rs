// SPDX-License-Identifier: GPL-3.0-or-later
//! Original event families keep resource identities, never tasks or FD graphs.
use super::*;
use alloc::sync::Weak;
use core::sync::atomic::AtomicBool;

#[derive(Clone, Copy, Default)]
struct Totals {
    value: u64,
    time: u64,
    enabled: u64,
    lost: u64,
}
impl Totals {
    fn add(&mut self, other: Self) {
        self.value = self.value.wrapping_add(other.value);
        self.time = self.time.saturating_add(other.time);
        self.enabled = self.enabled.saturating_add(other.enabled);
        self.lost = self.lost.saturating_add(other.lost);
    }
}
pub(super) struct Family {
    id: u64,
    state: Catalog<FamilyState>,
}
#[derive(Clone, Default)]
struct FamilyState {
    closed: bool,
    retired: Totals,
    branches: CatalogMap<u64, Member>,
}
#[derive(Clone)]
struct Member {
    branch: Arc<Branch>,
    commands: Vec<(Stamp, u32)>,
}
pub(super) struct Branch {
    id: u64,
    clock: Weak<ClockData>,
    group: Weak<parking_lot::Mutex<Group>>,
    closed_at: Arc<Slot<Option<Stamp>>>,
    connected: Arc<AtomicBool>,
    totals: Slot<Totals>,
}
impl Family {
    pub(super) fn new(id: u64) -> Self {
        Self {
            id,
            state: Default::default(),
        }
    }
    pub(super) fn live(&self) -> bool {
        self.state.inspect(|state| !state.branches.is_empty())
    }
    fn totals(&self) -> Totals {
        self.state.inspect(|state| {
            let mut totals = state.retired;
            for (_, member) in state.branches.iter() {
                totals.add(member.branch.totals.get());
            }
            totals
        })
    }
    fn refresh(&self) {
        let branches: Vec<_> = self.state.inspect(|state| {
            state
                .branches
                .iter()
                .map(|(_, m)| m.branch.clone())
                .collect()
        });
        for branch in branches {
            if let (Some(clock), Some(group)) = (branch.clock.upgrade(), branch.group.upgrade()) {
                // No parent/family lock is held while entering a child group.
                let clock = Clock(clock);
                let mut state = group.lock();
                state.settle(clock.read());
                drop(state);
            }
        }
    }
    pub(super) fn control(&self, request: u32) {
        // Branch admission and commands share one version. No timestamp from
        // a losing edit reaches a child. Retain the clocks until after commit
        // because dropping the last clock can retire a family member.
        let clocks = self.state.edit(|state| {
            let mut clocks = Vec::new();
            let ids: Vec<_> = state.branches.iter().map(|(&id, _)| id).collect();
            for id in ids {
                let member = state.branches.get_mut(&id).unwrap();
                if member.branch.connected.load(Ordering::Relaxed) {
                    if let Some(clock) = member.branch.clock.upgrade() {
                        clocks.push(Clock(clock));
                        member
                            .commands
                            .push((clocks.last().unwrap().read(), request));
                    }
                }
            }
            clocks
        });
        if request == 0x2400 {
            for clock in &clocks {
                clock.activate(true);
            }
        }
    }
    pub(super) fn close(&self) {
        let branches: Vec<_> = self.state.edit(|state| {
            state.closed = true;
            state
                .branches
                .iter()
                .map(|(_, m)| m.branch.clone())
                .collect()
        });
        for branch in branches {
            if let Some(clock) = branch.clock.upgrade() {
                branch.closed_at.replace(Some(Clock(clock).read()));
            }
        }
    }
    // Take queued controls on the actual intermediate parent while inserting
    // its child. Subsequent controls now reach both, including during fork.
    fn join(&self, parent: Option<&Arc<Branch>>, child: &Arc<Branch>) -> Option<Vec<(Stamp, u32)>> {
        self.state.edit(|state| {
            if state.closed {
                return None;
            }
            let commands = if let Some(parent) = parent {
                core::mem::take(&mut state.branches.get_mut(&parent.id)?.commands)
            } else {
                Vec::new()
            };
            state.branches.insert(
                child.id,
                Member {
                    branch: child.clone(),
                    commands: Vec::new(),
                },
            );
            Some(commands)
        })
    }
    pub(super) fn take_commands(&self, branch: &Branch) -> Vec<(Stamp, u32)> {
        if !self.state.inspect(|state| {
            state
                .branches
                .get(&branch.id)
                .is_some_and(|m| !m.commands.is_empty())
        }) {
            return Vec::new();
        }
        self.state.edit(|state| {
            state
                .branches
                .get_mut(&branch.id)
                .map(|member| core::mem::take(&mut member.commands))
                .unwrap_or_default()
        })
    }
    fn retire(&self, branch: &Arc<Branch>) {
        let totals = branch.totals.get();
        let removed = self.state.edit(|state| {
            let member = state.branches.remove(&branch.id)?;
            state.retired.add(totals);
            Some(member)
        });
        drop(removed);
    }
}
impl Counter {
    pub(super) fn primary_id(&self, id: u64) -> u64 {
        self.family.as_ref().map_or(id, |family| family.id)
    }
    pub(super) fn control(&mut self, request: u32) {
        match request {
            0x2400 => {
                self.enabled = true;
                self.exhausted = false;
                if self.refresh == Some(0) {
                    self.refresh = None;
                }
            }
            0x2401 => self.enabled = false,
            _ => self.value = 0,
        }
        self.publish_branch();
    }
    pub(super) fn totals(&self) -> (u64, u64, u64, u64) {
        let mut totals = Totals {
            value: self.value,
            time: self.time,
            enabled: self.enabled_time,
            lost: self.lost.load(Ordering::Relaxed),
        };
        if self.branch.is_none() {
            if let Some(family) = &self.family {
                totals.add(family.totals());
            }
        }
        (totals.value, totals.enabled, totals.time, totals.lost)
    }
    pub(super) fn publish_branch(&self) {
        if let Some(branch) = &self.branch {
            branch.totals.replace(Totals {
                value: self.value,
                time: self.time,
                enabled: self.enabled_time,
                lost: self.lost.load(Ordering::Relaxed),
            });
        }
    }
    pub(super) fn retire_branch(&self) {
        self.publish_branch();
        if let (Some(family), Some(branch)) = (&self.family, &self.branch) {
            family.retire(branch);
        }
    }
}
impl Event {
    pub(super) fn refresh_children(&self) {
        let families: Vec<_> = self
            .group
            .lock()
            .members
            .values()
            .filter(|counter| counter.branch.is_none())
            .filter_map(|counter| counter.family.clone())
            .collect();
        for family in families {
            family.refresh();
        }
    }
}
impl Group {
    pub(super) fn detach_all(&mut self) {
        for counter in self.members.values() {
            counter.connected.store(false, Ordering::Relaxed);
            counter.retire_branch();
        }
        self.sync();
    }
    fn detach(&mut self, id: u64) {
        if let Some(counter) = self.members.get(&id) {
            counter.connected.store(false, Ordering::Relaxed);
            counter.retire_branch();
        }
        for (&member, counter) in &mut self.members {
            if member == id || counter.leader == id {
                counter.leader = member;
            }
        }
        self.sync();
    }
}
impl Clock {
    pub(crate) fn revoke(&self) {
        let filters = self.filters();
        for clock in filters {
            clock.revoke();
        }
        let source = self.read();
        let mut changes = Vec::new();
        let groups = self.groups();
        for group in groups {
            let mut group = group.lock();
            group.settle(source);
            group.detach_all();
            group.publish_userpages();
            changes.extend(
                group
                    .members
                    .values()
                    .map(|counter| counter.changed.clone()),
            );
        }
        self.0.sampling.store(false, Ordering::Relaxed);
        self.deactivate();
        for changed in changes {
            changed.notify_atomic();
        }
    }
    pub(crate) fn exec(&self) {
        let filters = self.filters();
        for clock in filters {
            clock.exec();
        }
        let groups = self.groups();
        let source = self.read();
        let mut changes = Vec::new();
        let mut active = false;
        for group in groups {
            let mut group = group.lock();
            group.settle(source);
            let mut removed = Vec::new();
            for (&id, counter) in &mut group.members {
                if !counter.connected.load(Ordering::Relaxed) {
                    continue;
                }
                if counter.attr.enable_on_exec {
                    counter.attr.0.enable_on_exec = false;
                    if !counter.enabled {
                        counter.control(0x2400);
                    }
                }
                if counter.attr.remove_on_exec {
                    removed.push(id);
                    changes.push(counter.changed.clone());
                }
            }
            for id in removed {
                group.detach(id);
            }
            group.sync();
            group.publish_userpages();
            active |= group.members.values().any(|counter| counter.running);
        }
        if active {
            self.activate(true);
        }
        for changed in changes {
            changed.notify_atomic();
        }
    }
    pub(crate) fn inherit(&self, parent: &Self, threaded: bool) {
        for clock in parent.filters() {
            self.for_cpu(clock.0.filter.expect("CPU-filtered clock"))
                .inherit(&clock, threaded);
        }
        let groups = parent.groups();
        for source in groups {
            let mut source = source.lock();
            source.settle(parent.read());
            let leaders: Vec<_> = source
                .members
                .iter()
                .filter_map(|(&id, counter)| {
                    (counter.leader == id
                        && counter.attr.inherit
                        && (!counter.attr.inherit_thread || threaded)
                        && counter.connected.load(Ordering::Relaxed))
                    .then_some(id)
                })
                .collect();
            for leader in leaders {
                let group = Arc::new(parking_lot::Mutex::new(Group {
                    source: self.read(),
                    members: BTreeMap::new(),
                }));
                let mut children = BTreeMap::new();
                let mut new_leader = None;
                let mut sampling = false;
                let mut metadata = false;
                let ids: Vec<_> = source
                    .members
                    .iter()
                    .filter_map(|(&id, counter)| {
                        (counter.leader == leader && counter.connected.load(Ordering::Relaxed))
                            .then_some(id)
                    })
                    .collect();
                for original in ids {
                    // All descendants join the original family. Serialize its
                    // admission with parent controls and final OFD release.
                    let Some(family) = source.members[&original].family.clone() else {
                        continue;
                    };
                    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
                    let closed_at = Arc::new(Slot::new(None));
                    let connected = Arc::new(AtomicBool::new(true));
                    let branch = Arc::new(Branch {
                        id,
                        clock: Arc::downgrade(&self.0),
                        group: Arc::downgrade(&group),
                        closed_at: closed_at.clone(),
                        connected: connected.clone(),
                        totals: Default::default(),
                    });
                    let Some(commands) =
                        family.join(source.members[&original].branch.as_ref(), &branch)
                    else {
                        continue;
                    };
                    for (at, request) in commands {
                        source.advance(at);
                        source.members.get_mut(&original).unwrap().control(request);
                        source.sync();
                    }
                    let counter = &source.members[&original];
                    let inherited_leader = if original == leader {
                        new_leader = Some(id);
                        id
                    } else {
                        new_leader.unwrap_or(id)
                    };
                    sampling |= counter.attr.period != 0 && counter.enabled;
                    metadata |= counter.attr.metadata != 0;
                    children.insert(
                        id,
                        Counter {
                            leader: inherited_leader,
                            config: counter.config,
                            enabled: counter.enabled,
                            running: false,
                            value: 0,
                            time: 0,
                            enabled_time: 0,
                            attr: counter.attr.clone(),
                            remaining: counter.attr.period.max(
                                if matches!(counter.config, 0 | 1) {
                                    counter.settings.minimum_period()
                                } else {
                                    1
                                },
                            ),
                            refresh: None,
                            exhausted: false,
                            throttled: false,
                            sample_at: 0,
                            sample_value: 0,
                            lost: Arc::new(AtomicU64::new(0)),
                            output: counter.output.clone(),
                            namespace: counter.namespace.clone(),
                            changed: counter.changed.clone(),
                            closed_at,
                            connected,
                            family: Some(family.clone()),
                            branch: Some(branch),
                            settings: counter.settings.clone(),
                        },
                    );
                }
                if children.is_empty() {
                    continue;
                }
                {
                    let mut destination = group.lock();
                    destination.members = children;
                    destination.sync();
                }
                // An unexposed child context owns inherited counters even
                // though it has no additional descriptor for them.
                self.0.groups.edit(|registry| {
                    registry.groups.push(Arc::downgrade(&group));
                    registry.inherited.push(group.clone());
                });
                if metadata {
                    self.0.metadata.store(true, Ordering::Relaxed);
                }
                self.activate(sampling);
            }
        }
    }
}
impl Drop for ClockData {
    fn drop(&mut self) {
        if self.active.load(Ordering::Relaxed) {
            if let Some(domain) = &self.wake_domain {
                domain.fetch_sub(1, Ordering::Relaxed);
            }
        }
        // Also covers a failed, never-published birth. No worker or task body
        // is retained merely to finish a child's accounting.
        let source = Stamp {
            cpu: self
                .wall
                .map_or_else(|| self.time.read(), |origin| origin.elapsed())
                .as_nanos()
                .min((u64::MAX - 1) as u128) as u64,
            enabled: self
                .enabled_time
                .as_ref()
                .map_or_else(
                    || {
                        self.wall
                            .map_or_else(|| self.time.read(), |origin| origin.elapsed())
                    },
                    |time| time.read(),
                )
                .as_nanos()
                .min((u64::MAX - 1) as u128) as u64,
        };
        self.groups.with_snapshot(|registry| {
            for group in &registry.inherited {
                let mut group = group.lock();
                group.settle(source);
                group.detach_all();
            }
        });
        // Actual task exit notifies through Clock::retire. A weak observer can
        // be the last clock owner under another group's transaction; resource
        // destruction alone must not synchronously re-enter that caller.
    }
}
