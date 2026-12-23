// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use trames_shared::state::Slot;

pub(super) const PIDS: u8 = 1;
pub(super) const CPU: u8 = 2;
pub(super) const CPUSET: u8 = 4;
pub(super) const MEMORY: u8 = 8;
pub(super) const IO: u8 = 16;
pub(super) const CONTROLLERS: [(&str, u8); 5] = [
    ("cpuset", CPUSET),
    ("cpu", CPU),
    ("io", IO),
    ("memory", MEMORY),
    ("pids", PIDS),
];

const CPU_FILES: &[(&str, u32)] = &[("cpu.max", 0o644), ("cpu.weight", 0o644)];
const IO_FILES: &[(&str, u32)] = &[("io.max", 0o644), ("io.stat", 0o444)];
const CPUSET_FILES: &[(&str, u32)] = &[
    ("cpuset.cpus", 0o644),
    ("cpuset.cpus.effective", 0o444),
    ("cpuset.mems", 0o644),
    ("cpuset.mems.effective", 0o444),
];
const MEMORY_FILES: &[(&str, u32)] = &[
    ("memory.current", 0o444),
    ("memory.max", 0o644),
    ("memory.high", 0o644),
    ("memory.events", 0o444),
    ("memory.events.local", 0o444),
    ("memory.stat", 0o444),
    ("memory.reclaim", 0o200),
    ("memory.oom.group", 0o644),
];

#[derive(Default)]
pub(super) struct ControllerChange {
    pub events: Vec<Arc<ControlEvents>>,
    pub nodes: Vec<NodeRef>,
    pub reschedule: Vec<Arc<Member>>,
    pub io_retired: Vec<Arc<io::Group>>,
}

pub(super) struct CpuBandwidth(Slot<Bandwidth>);
struct Bandwidth {
    quota: core::time::Duration,
    period: core::time::Duration,
    expires: Option<trames_shared::time::Instant>,
    used: core::time::Duration,
}
impl CpuBandwidth {
    fn new(quota: u64, period: u64) -> Arc<Self> {
        Arc::new(Self(Slot::new(Bandwidth {
            quota: core::time::Duration::from_micros(quota),
            period: core::time::Duration::from_micros(period),
            expires: None,
            used: core::time::Duration::ZERO,
        })))
    }
    pub(super) fn charge(
        &self,
        now: trames_shared::time::Instant,
        elapsed: core::time::Duration,
    ) -> Option<trames_shared::time::Instant> {
        let start = now.checked_sub(elapsed).unwrap_or(now);
        self.0.with(|policy| {
            if policy.expires.is_none_or(|deadline| deadline <= now) {
                let first = policy.expires.map_or(start, |deadline| deadline.max(start));
                policy.used = now.saturating_duration_since(first).min(policy.period);
                policy.expires = Some(first + policy.period);
                if policy.expires.is_some_and(|deadline| deadline <= now) {
                    policy.expires = Some(now + policy.period);
                }
            } else {
                policy.used = policy.used.saturating_add(elapsed);
            }
            if policy.used >= policy.quota {
                policy.expires
            } else {
                None
            }
        })
    }
}

pub struct CpuShare {
    weight: AtomicU32,
    service: AtomicU64,
}
impl Default for CpuShare {
    fn default() -> Self {
        Self {
            weight: AtomicU32::new(100),
            service: AtomicU64::new(0),
        }
    }
}
impl CpuShare {
    pub fn service(&self) -> u64 {
        self.service.load(Ordering::Relaxed)
    }
    pub fn start(&self, floor: u64) {
        self.service.fetch_max(floor, Ordering::Relaxed);
    }
    pub fn account(&self, elapsed: core::time::Duration) {
        let service = elapsed.as_nanos() / u128::from(self.weight.load(Ordering::Relaxed));
        self.service
            .fetch_add(service.min(u64::MAX as u128) as u64, Ordering::Relaxed);
    }
}

pub(super) struct CpuSettings {
    pub quota: Option<u64>,
    pub period: u64,
    pub weight: u32,
    pub share: Arc<CpuShare>,
    pub bandwidth: Option<Arc<CpuBandwidth>>,
}
impl Default for CpuSettings {
    fn default() -> Self {
        Self {
            quota: None,
            period: 100_000,
            weight: 100,
            share: Arc::default(),
            bandwidth: None,
        }
    }
}
impl CpuSettings {
    pub fn set_limit(&mut self, text: &str) -> Result<()> {
        let mut fields = text.split_whitespace();
        let quota = match fields.next().ok_or(Errno(22))? {
            "max" => None,
            number => Some(
                number
                    .parse::<u64>()
                    .ok()
                    .filter(|&quota| quota >= 1_000)
                    .ok_or(Errno(22))?,
            ),
        };
        let period = fields
            .next()
            .map(|period| {
                period
                    .parse::<u64>()
                    .ok()
                    .filter(|period| (1_000..=1_000_000).contains(period))
                    .ok_or(Errno(22))
            })
            .transpose()?
            .unwrap_or(self.period);
        if fields.next().is_some() {
            return Err(Errno(22));
        }
        if self.quota != quota || self.period != period {
            self.bandwidth = quota.map(|quota| CpuBandwidth::new(quota, period));
            self.quota = quota;
            self.period = period;
        }
        Ok(())
    }
    pub fn set_weight(&mut self, text: &str) -> Result<()> {
        let weight = text.parse::<u32>().map_err(|_| Errno(22))?;
        if !(1..=10_000).contains(&weight) {
            return Err(Errno(34));
        }
        self.weight = weight;
        self.share.weight.store(weight, Ordering::Relaxed);
        Ok(())
    }
}

pub(super) fn list(mask: u8) -> String {
    let mut names = CONTROLLERS
        .iter()
        .filter_map(|(name, bit)| (mask & bit != 0).then_some(*name))
        .peekable();
    if names.peek().is_none() {
        return String::new();
    }
    let mut text = names.collect::<Vec<_>>().join(" ");
    text.push('\n');
    text
}

pub(super) fn parse_mask(text: &str, possible: usize) -> Result<CpuSet> {
    let mut mask = CpuSet::default();
    for part in text.split(',') {
        let (first, last) = part.split_once('-').unwrap_or((part, part));
        let first = first.parse::<usize>().map_err(|_| Errno(22))?;
        let last = last.parse::<usize>().map_err(|_| Errno(22))?;
        if first > last || last >= possible {
            return Err(Errno(34));
        }
        for cpu in first..=last {
            mask.insert(cpu);
        }
    }
    Ok(mask)
}
pub(super) fn format_mask(mask: Option<&CpuSet>) -> String {
    let mut list = mask.map_or_else(String::new, CpuSet::list);
    list.push('\n');
    list
}
pub(super) fn memory_limit(text: &str) -> Result<usize> {
    if text == "max" {
        return Ok(usize::MAX);
    }
    let shift = match text.as_bytes().last() {
        Some(b'k' | b'K') => 10,
        Some(b'm' | b'M') => 20,
        Some(b'g' | b'G') => 30,
        Some(b't' | b'T') => 40,
        _ => 0,
    };
    let number = if shift == 0 {
        text
    } else {
        &text[..text.len() - 1]
    };
    let bytes = if number.is_empty() {
        Ok(0)
    } else {
        number.parse::<usize>()
    }
    .map_err(|_| Errno(22))?
    .checked_mul(1usize << shift)
    .ok_or(Errno(34))?;
    Ok(bytes & !(trames_memory::PAGE_SIZE as usize - 1))
}

pub(super) fn limit_text(limit: usize) -> String {
    if limit == usize::MAX {
        "max\n".to_owned()
    } else {
        format!("{limit}\n")
    }
}

impl Cgroups {
    pub(super) fn available_controllers(&self, id: u64) -> u8 {
        self.groups[&id]
            .parent
            .map_or(PIDS | CPU | CPUSET | MEMORY | IO, |parent| {
                self.groups[&parent].subtree
            })
    }
    pub(super) fn memory_at(&self, id: u64) -> Option<Arc<trames_memory::MemoryCgroup>> {
        self.groups[&id]
            .location
            .ancestors
            .iter()
            .find_map(|id| self.groups[id].memory.clone())
    }
    pub(super) fn io_at(&self, id: u64) -> Arc<io::Group> {
        self.groups[&id]
            .location
            .ancestors
            .iter()
            .find_map(|id| self.groups[id].io.clone())
            .expect("original root IO account")
    }
    pub(super) fn effective_cpus(&self, id: u64) -> Option<CpuSet> {
        self.groups[&id]
            .location
            .ancestors
            .iter()
            .rev()
            .filter_map(|id| self.groups[id].cpus.clone())
            .reduce(|parent, child| {
                let eligible = parent.intersection(&child);
                if eligible.is_empty() {
                    parent
                } else {
                    eligible
                }
            })
    }
    pub(super) fn publish_bandwidth(&self, task: &Member) -> bool {
        let group = &self.groups[&task.group()];
        let cpu = group
            .location
            .ancestors
            .iter()
            .find(|&&id| self.available_controllers(id) & CPU != 0)
            .expect("root provides the CPU controller");
        let share = &self.groups[cpu].cpu.share;
        // Writers are serialized by the hierarchy. Readers only pin the
        // original owner, then charge or schedule without holding its slot.
        if !Arc::ptr_eq(&task.share.load(), share) {
            task.share.replace(share.clone());
        }
        let bandwidth: Vec<_> = self.groups[&task.group()]
            .location
            .ancestors
            .iter()
            .filter_map(|id| self.groups[id].cpu.bandwidth.clone())
            .collect();
        let limited = !bandwidth.is_empty();
        let previous = task.bandwidth.load();
        if previous.len() == bandwidth.len()
            && previous
                .iter()
                .zip(&bandwidth)
                .all(|(a, b)| Arc::ptr_eq(a, b))
        {
            return false;
        }
        task.bandwidth.replace(bandwidth.into());
        task.cpu_limited.store(limited, Ordering::Relaxed);
        true
    }

    pub(super) fn publish_cpuset(&self) -> Vec<Arc<Member>> {
        self.tasks
            .values()
            .filter_map(|task| {
                let cpus = self.effective_cpus(task.group());
                task.cpus.replace(cpus).then(|| task.clone())
            })
            .collect()
    }
    pub(super) fn cpu_usage(&self, id: u64) -> u64 {
        self.tasks
            .values()
            .filter(|task| self.groups[&task.group()].location.ancestors.contains(&id))
            .fold(self.groups[&id].cpu_usage, |used, task| {
                used.saturating_add(task.cpu_delta())
            })
    }
    pub(super) fn settle_cpu(&mut self, task: &Member) {
        let elapsed = task.cpu_clock();
        let delta = elapsed.saturating_sub(task.cpu_base.fetch_max(elapsed, Ordering::Relaxed));
        let location = self.groups[&task.group()].location.clone();
        for id in &location.ancestors {
            self.groups.get_mut(id).unwrap().cpu_usage += delta;
        }
    }
    pub(super) fn change_controllers(
        &mut self,
        id: u64,
        text: &str,
        owner: (u32, u32),
    ) -> Result<ControllerChange> {
        let old = self.groups[&id].subtree;
        let mut next = old;
        let available = self.available_controllers(id);
        for token in text.split_whitespace() {
            let (operator, name) = token.split_at_checked(1).ok_or(Errno(22))?;
            let bit = CONTROLLERS
                .iter()
                .find_map(|(ctrl, bit)| (*ctrl == name).then_some(*bit))
                .ok_or(Errno(22))?;
            match operator {
                "+" if available & bit != 0 => next |= bit,
                "+" => return Err(Errno(2)),
                "-" => next &= !bit,
                _ => return Err(Errno(22)),
            }
        }
        let changed = next ^ old;
        if changed == 0 {
            return Ok(ControllerChange::default());
        }
        let children: Vec<_> = self
            .groups
            .iter()
            .filter_map(|(&key, group)| (group.parent == Some(id)).then_some(key))
            .collect();
        if children
            .iter()
            .any(|child| self.groups[child].subtree & (old & !next) != 0)
            || id != ROOT && next & !old != 0 && self.tasks.values().any(|task| task.group() == id)
        {
            return Err(Errno(16));
        }
        self.groups.get_mut(&id).unwrap().subtree = next;
        let mut events = Vec::new();
        let mut nodes = Vec::new();
        let mut io_retired = Vec::new();
        for child in children {
            for (_, bit) in CONTROLLERS {
                if changed & bit != 0 {
                    if bit == IO {
                        io_retired.extend(self.groups[&child].io.iter().cloned());
                    }
                    let (retired, removed) =
                        self.install_controller(child, bit, next & bit != 0, owner);
                    events.extend(retired);
                    nodes.extend(removed);
                }
            }
        }
        let mut reschedule = if changed & CPUSET != 0 {
            self.publish_cpuset()
        } else {
            Vec::new()
        };
        if changed & MEMORY != 0 {
            reschedule.extend(
                self.tasks
                    .values()
                    .filter(|task| task.memory.set(self.memory_at(task.group())))
                    .cloned(),
            );
        }
        if changed & IO != 0 {
            reschedule.extend(
                self.tasks
                    .values()
                    .filter(|task| task.io.set(self.io_at(task.group())))
                    .cloned(),
            );
        }
        if changed & CPU != 0 {
            reschedule.extend(
                self.tasks
                    .values()
                    .filter(|task| self.publish_bandwidth(task))
                    .cloned(),
            );
        }
        Ok(ControllerChange {
            events,
            nodes,
            reschedule,
            io_retired,
        })
    }
    pub(super) fn install_controller(
        &mut self,
        id: u64,
        bit: u8,
        enable: bool,
        owner: (u32, u32),
    ) -> (Vec<Arc<ControlEvents>>, Vec<NodeRef>) {
        let files = match bit {
            PIDS => return self.install_pids(id, enable, owner),
            CPU => {
                self.groups.get_mut(&id).unwrap().cpu = CpuSettings::default();
                CPU_FILES
            }
            CPUSET => {
                let group = self.groups.get_mut(&id).unwrap();
                group.cpus = None;
                group.mems = None;
                CPUSET_FILES
            }
            MEMORY => {
                let parent = self.groups[&id].parent.expect("controllers below root");
                let memory = enable.then(|| {
                    trames_memory::MemoryCgroup::new(
                        self.memory_at(parent)
                            .or_else(|| self.physical_memory.clone()),
                    )
                });
                let group = self.groups.get_mut(&id).unwrap();
                if let Some(previous) = core::mem::replace(&mut group.memory, memory) {
                    group.retired.memory(&previous);
                }
                MEMORY_FILES
            }
            IO => {
                let parent = self.groups[&id].parent.expect("controllers below root");
                let next = enable.then(|| io::Group::new(Some(&self.io_at(parent))));
                let group = self.groups.get_mut(&id).unwrap();
                if let Some(previous) = core::mem::replace(&mut group.io, next) {
                    group.retired.io(&previous);
                    previous.retire_state();
                }
                IO_FILES
            }
            _ => unreachable!("known controller"),
        };
        let result = self.install_files(id, files, enable, owner);
        if bit == MEMORY && enable {
            let group = &self.groups[&id];
            if let Some(memory) = &group.memory {
                for (name, local) in [
                    (b"memory.events".as_slice(), false),
                    (b"memory.events.local".as_slice(), true),
                ] {
                    if let Some(event) = group.files.get(name) {
                        let observer: Arc<dyn trames_memory::CgroupMemoryEvents> = event.clone();
                        memory.observe_events(local, &observer);
                    }
                }
            }
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::time::Duration;
    use trames_shared::time::Instant;

    #[test]
    fn cpu_quota_is_shared_until_the_period_expires() {
        let quota = CpuBandwidth::new(1_000, 10_000);
        let start = Instant::now();
        let half = Duration::from_micros(500);
        let period = Duration::from_millis(10);
        assert_eq!(quota.charge(start + half, half), None);
        assert_eq!(quota.charge(start + half * 2, half), Some(start + period));
        assert_eq!(quota.charge(start + period, Duration::ZERO), None);
    }
}

#[test]
fn cpu_ranges_span_words_and_reject_only_out_of_topology_numbers() {
    let mask = parse_mask("0-2,62-67,256", 257).unwrap();
    assert_eq!(format_mask(Some(&mask)), "0-2,62-67,256\n");
    assert_eq!(parse_mask("63-257", 257), Err(Errno(34)));
    assert_eq!(format_mask(None), "\n");
}
