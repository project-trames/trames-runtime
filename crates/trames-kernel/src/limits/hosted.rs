// SPDX-License-Identifier: GPL-3.0-or-later
//! Original process limits, callable by any executor. No CPU/VFS owner crosses.
use alloc::{collections::BTreeMap, sync::Arc, sync::Weak};
use trames_memory::CpuMemory;
#[cfg(test)]
use trames_shared::prelude::*;
use trames_shared::sync::ControlRwLock as RwLock;
mod call;
use super::{MutableLimits, Pair, Policy, Transfer};
pub use call::Call;
use trames_vfs::{
    capabilities, Credentials, DescriptorLimit, Errno, FileSizeLimit, PidNamespace, Vfs,
};
pub struct Limits {
    owner: trames_shared::Published<Weak<crate::task_control::Group>>,
    policy: Policy<crate::sync::TaskLocks>,
    file_size: FileSizeLimit,
    nofile: DescriptorLimit,
    nr_open: trames_vfs::DescriptorCeiling,
    vm: trames_vfs::MemoryResourceLimits,
}
impl Limits {
    pub fn new(vfs: &Vfs) -> Arc<Self> {
        Arc::new(Self {
            owner: trames_shared::Published::new(),
            policy: Policy::initial(
                vfs.file_size_limit_handle().get(),
                (
                    vfs.descriptor_limit() as u64,
                    vfs.descriptor_ceiling().get() as u64,
                ),
                vfs.memory_resource_limits(),
                trames_vfs::posix_mq::DEFAULT_BYTES,
            ),
            file_size: vfs.file_size_limit_handle(),
            nofile: vfs.descriptor_limit_handle(),
            nr_open: vfs.descriptor_ceiling(),
            vm: vfs.memory_resource_limits().clone(),
        })
    }
    /// Configure an unpublished task. Validate the entire list through the
    /// same policy as prlimit before changing any of the enforcement handles.
    pub fn initialize(&self, pairs: &[(u64, Pair)], fixed: Fixed) -> Result<(), Errno> {
        if pairs.is_empty() {
            return Ok(());
        }
        let checked = Policy::<crate::sync::TaskLocks>::new(self.snapshot());
        let nr_open = self.nr_open.get() as u64;
        for (index, &(resource, pair)) in pairs.iter().enumerate() {
            if pairs[..index].iter().any(|&(other, _)| other == resource) {
                return Err(Errno(22));
            }
            checked
                .exchange(resource, Some(pair), fixed.into(), nr_open, |_| {}, true)
                .map_err(Errno)?;
        }
        for &(resource, pair) in pairs {
            if MutableLimits::index(resource).is_some() {
                self.set(resource, pair);
            }
        }
        Ok(())
    }
    pub fn fork(&self, vfs: &Vfs) -> Arc<Self> {
        let values = self.policy.snapshot().0;
        let child = Self::new(vfs);
        for (resource, value) in [1, 4, 7, 13, 2, 9, 8, 12, 0, 3, 6].into_iter().zip(values) {
            child.set(resource, value);
        }
        child
    }
    pub fn bind(&self, vfs: &mut Vfs) {
        vfs.bind_resource_limits(self.file_size.clone(), self.nofile.clone());
        vfs.bind_memory_resource_limits(self.vm.clone());
    }
    pub(crate) fn bind_group(&self, group: &Arc<crate::task_control::Group>) {
        self.owner.get_or_publish(|| Arc::downgrade(group));
    }
    fn notify_cpu_limit(&self, resource: u64) {
        if resource == 0 && self.cpu_limited() {
            if let Some(group) = self.owner.get().and_then(Weak::upgrade) {
                // prlimit can target another group.
                group.cpu_deadline_changed(None);
            }
        }
    }
    pub fn stack_policy(&self) -> Arc<trames_memory::regions::MemoryPolicy> {
        self.vm.stack_policy()
    }
    pub fn stack_limit(&self) -> u64 {
        self.vm.stack()
    }
    pub fn snapshot(&self) -> MutableLimits {
        self.policy.snapshot()
    }
    pub fn get(&self, resource: u64) -> Pair {
        self.policy.get(resource)
    }
    pub fn set(&self, resource: u64, value: Pair) {
        self.policy
            .set(resource, value, |soft| self.enforce(resource, soft));
        self.notify_cpu_limit(resource);
    }
    fn enforce(&self, resource: u64, soft: u64) {
        match resource {
            1 => self.file_size.set(soft),
            7 => self.nofile.set(soft as u32),
            2 | 3 | 8 | 9 | 12 => self.vm.set(resource, soft),
            _ => {}
        }
    }
    pub(crate) fn cpu_limited(&self) -> bool {
        self.policy.cpu_limited()
    }
    pub(crate) fn cpu_signal(&self, elapsed: impl FnOnce() -> core::time::Duration) -> Option<u32> {
        self.policy.cpu_signal(elapsed)
    }
    pub fn call(
        &self,
        number: u32,
        a: [u64; 6],
        memory: &mut impl CpuMemory,
        fixed: Fixed,
        privileged: bool,
    ) -> Result<u64, Errno> {
        call::immediate(number, a, memory, |resource, next| {
            self.exchange(resource, next, fixed, privileged)
        })
    }
    fn exchange(
        &self,
        resource: u64,
        next: Option<Pair>,
        fixed: Fixed,
        privileged: bool,
    ) -> Result<Pair, Errno> {
        let ceiling = if resource == 7 {
            self.nr_open.get() as u64
        } else {
            0
        };
        let previous = self
            .policy
            .exchange(
                resource,
                next,
                fixed.into(),
                ceiling,
                |soft| self.enforce(resource, soft),
                privileged,
            )
            .map_err(Errno)?;
        if next.is_some() {
            self.notify_cpu_limit(resource);
        }
        Ok(previous)
    }
}
pub use trames_vfs::FixedLimits as Fixed;
struct Target {
    presence: crate::task::Visibility,
    limits: Weak<Limits>,
    identity: Arc<trames_vfs::CredentialState>,
}
// The family transaction may enter this directory, never the reverse.
// Resolve a stable identity and take a strong reference before exchange.
// Concurrent retirements and births can belong to different families.
#[derive(Default)]
pub struct Directory(RwLock<BTreeMap<u32, Target>>);
impl Directory {
    /// Called inside the existing family birth transaction before publication.
    /// A lowered per-user limit counts live tasks (including threads) by real uid.
    pub fn check_birth(&self, limits: &Limits, credentials: &Credentials) -> Result<(), Errno> {
        limits
            .policy
            .check_birth(credentials, |uid, soft| {
                let entries = self.0.read().unwrap();
                entries.len() as u64 >= soft
                    && entries
                        .values()
                        .filter(|task| task.presence.present() && task.identity.read().uid == uid)
                        .nth(soft as usize - 1)
                        .is_some()
            })
            .map_err(Errno)
    }
    pub fn retire(&self, pid: u32, original: &crate::task::Visibility) {
        let removed = {
            let mut entries = self.0.write().unwrap();
            if !entries
                .get(&pid)
                .is_some_and(|t| t.presence.identity() == original.identity())
            {
                return;
            }
            entries.remove(&pid)
        };
        drop(removed);
    }
    pub fn prune(&self) {
        self.0.write().unwrap().retain(|_, t| t.presence.present());
    }
    pub fn publish(
        &self,
        pid: u32,
        presence: &Arc<crate::task::Presence>,
        limits: &Arc<Limits>,
        credentials: &Arc<trames_vfs::CredentialState>,
    ) {
        let mut entries = self.0.write().unwrap();
        // Publication is a lifecycle/authority boundary, never a syscall hot path.
        entries.insert(
            pid,
            Target {
                presence: presence.visibility(),
                limits: Arc::downgrade(limits),
                identity: credentials.clone(),
            },
        );
    }
}
#[derive(Clone)]
pub struct Authority {
    pub directory: Arc<Directory>,
    pub limits: Arc<Limits>,
    pub namespace: PidNamespace,
    pub pid: u32,
    pub credentials: Credentials,
    pub fixed: Fixed,
}
impl Authority {
    pub fn call(
        &self,
        number: u32,
        a: [u64; 6],
        memory: &mut impl CpuMemory,
    ) -> Result<u64, Errno> {
        call::immediate(number, a, memory, |resource, next| {
            self.apply(self.resolve_pid(number, a)?, resource, next)
        })
    }
    fn resolve_pid(&self, number: u32, a: [u64; 6]) -> Result<u32, Errno> {
        if number == 261 && a[0] as u32 != 0 {
            self.namespace.global(a[0] as u32).ok_or(Errno(3))
        } else {
            Ok(self.pid)
        }
    }
    /// The trusted owner has already resolved this global target.
    pub fn call_resolved(
        &self,
        pid: u32,
        number: u32,
        a: [u64; 6],
        memory: &mut impl CpuMemory,
    ) -> Result<u64, Errno> {
        call::immediate(number, a, memory, |resource, next| {
            self.apply(pid, resource, next)
        })
    }
    fn apply(&self, pid: u32, resource: u64, next: Option<Pair>) -> Result<Pair, Errno> {
        self.target(pid)?.exchange(
            resource,
            next,
            self.fixed,
            self.credentials.has_cap(capabilities::SYS_RESOURCE),
        )
    }
    fn target(&self, pid: u32) -> Result<Arc<Limits>, Errno> {
        if pid == self.pid {
            return Ok(self.limits.clone());
        }
        let target = {
            let entries = self.directory.0.read().unwrap();
            let target = entries
                .get(&pid)
                .filter(|t| t.presence.present())
                .ok_or(Errno(3))?;
            let credentials = target.identity.read();
            super::authorize(&self.credentials, &credentials).map_err(Errno)?;
            target.limits.upgrade().ok_or(Errno(3))?
        };
        Ok(target)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use trames_memory::{Memory, Permissions, PAGE_SIZE};
    fn memory() -> Memory {
        let mut m = Memory::default();
        m.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        m
    }
    fn fixed() -> Fixed {
        Fixed {
            address_space: u64::MAX,
            stack: 8 << 20,
            tasks: 1024,
        }
    }
    fn pair(m: &mut Memory, v: Pair) {
        let mut b = [0; 16];
        b[..8].copy_from_slice(&v.0.to_le_bytes());
        b[8..].copy_from_slice(&v.1.to_le_bytes());
        m.write_array(0x1000, b).unwrap();
    }
    #[test]
    fn initialize_checks_all_limits_before_publication() {
        let v = Vfs::default();
        let limits = Limits::new(&v);
        let before = limits.get(7);
        let nofile = (7, (19, 31));
        for invalid in [nofile, (7, (0, u64::MAX)), (4, (2, 1)), (99, (0, 0))] {
            assert!(limits.initialize(&[nofile, invalid], fixed()).is_err());
            assert_eq!(limits.get(7), before);
            assert_eq!(v.descriptor_limit() as u64, before.0);
        }
        assert!(limits.initialize(&[(7, (0, u64::MAX))], fixed()).is_err());
        limits
            .initialize(&[nofile, (1, (4096, 8192))], fixed())
            .unwrap();
        assert_eq!(limits.get(7), nofile.1);
        assert_eq!(v.descriptor_limit(), 19);
        assert_eq!(v.file_size_limit_handle().get(), 4096);
        let nproc = (4_194_304, 4_194_304);
        limits.initialize(&[(6, nproc)], fixed()).unwrap();
        let child = limits.fork(&Vfs::default());
        assert_eq!(child.get(6), nproc);
        assert_eq!(child.get(7), nofile.1);
        assert_eq!(
            child.exchange(6, Some((1, nproc.1 + 1)), fixed(), false),
            Err(Errno(1))
        );
    }
    #[test]
    fn nproc_counts_live_real_uids_and_preserves_privileged_birth() {
        let directory = Directory::default();
        let vfs = Vfs::default();
        let limits = Limits::new(&vfs);
        let user = Credentials::user(42, 42);
        let life = Arc::new(crate::task::Presence::default());
        let identity = Arc::new(trames_vfs::CredentialState::new(user.clone()));
        directory.publish(1, &life, &limits, &identity);
        assert_eq!(limits.exchange(6, None, fixed(), false), Ok((1024, 1024)));
        limits.exchange(6, Some((1, 1)), fixed(), false).unwrap();
        let child = limits.fork(&Vfs::default());
        assert_eq!(directory.check_birth(&child, &user), Err(Errno(11)));
        assert_eq!(
            directory.check_birth(&child, &Credentials::user(43, 42)),
            Ok(())
        );
        drop(life);
        assert_eq!(directory.check_birth(&child, &user), Ok(()));
        child.exchange(6, Some((0, 0)), fixed(), false).unwrap();
        assert_eq!(directory.check_birth(&child, &user), Err(Errno(11)));
        assert_eq!(
            directory.check_birth(&child, &Credentials::default()),
            Ok(())
        );
    }
    #[test]
    fn stack_limit_is_inherited_and_cannot_be_raised_past_the_hard_limit() {
        let vfs = Vfs::default();
        let parent = Limits::new(&vfs);
        parent
            .exchange(3, Some((102400, 102400)), fixed(), false)
            .unwrap();
        assert_eq!(vfs.memory_resource_limits().stack(), 102400);
        let child_vfs = Vfs::default();
        let child = parent.fork(&child_vfs);
        assert_eq!(child.snapshot().get(3), Some((102400, 102400)));
        assert_eq!(
            child.exchange(3, Some((102400, 102401)), fixed(), false),
            Err(Errno(1))
        );
        child
            .exchange(3, Some((65536, 102400)), fixed(), false)
            .unwrap();
        assert_eq!(child_vfs.memory_resource_limits().stack(), 65536);
        assert_eq!(vfs.memory_resource_limits().stack(), 102400);
    }
    #[test]
    fn cpu_limit_uses_process_seconds_and_claims_each_soft_threshold_once() {
        let v = Vfs::default();
        let limits = Limits::new(&v);
        assert_eq!(
            limits.cpu_signal(|| panic!("unlimited CPU time sampled")),
            None
        );
        let signals = crate::signal::IoTask::default();
        signals.bind_proc_limits(&limits);
        assert!(!signals.has_cpu_deadline());
        limits.set(0, (0, 3));
        assert!(signals.has_cpu_deadline());
        let child = limits.fork(&v);
        let at = |seconds| move || core::time::Duration::from_secs(seconds);
        assert_eq!(limits.cpu_signal(at(0)), Some(24));
        assert_eq!(limits.cpu_signal(at(0)), None);
        assert_eq!(child.get(0), (0, 3));
        std::thread::scope(|scope| {
            let a = scope.spawn(|| limits.cpu_signal(at(1)));
            let b = scope.spawn(|| limits.cpu_signal(at(1)));
            let signals = [a.join().unwrap(), b.join().unwrap()];
            assert_eq!(signals.into_iter().flatten().collect::<Vec<_>>(), [24]);
        });
        assert_eq!(limits.get(0), (2, 3));
        assert_eq!(limits.cpu_signal(at(3)), Some(9));
        limits.set(0, (u64::MAX, u64::MAX));
        assert_eq!(
            limits.cpu_signal(|| panic!("disabled CPU limit sampled")),
            None
        );
    }
    #[test]
    fn concurrent_alias_transactions_keep_pairs_and_original_fd_enforcement_together() {
        let v = Vfs::default();
        let limits = Limits::new(&v);
        limits.set(7, (64, 128));
        std::thread::scope(|scope| {
            for worker in 0..4 {
                let limits = &limits;
                scope.spawn(move || {
                    let mut m = memory();
                    for i in 0..1000 {
                        let n = 64 + ((i + worker) % 16);
                        pair(&mut m, (n, n * 2));
                        assert_eq!(
                            limits.call(261, [0, 7, 0x1000, 0x1000, 0, 0], &mut m, fixed(), true),
                            Ok(0)
                        );
                        let b = m.read_array::<16>(0x1000).unwrap();
                        let soft = u64::from_le_bytes(b[..8].try_into().unwrap());
                        let hard = u64::from_le_bytes(b[8..].try_into().unwrap());
                        assert_eq!(hard, soft * 2);
                    }
                });
            }
        });
        assert_eq!(v.descriptor_limit() as u64, limits.get(7).0);
    }
    #[test]
    fn initial_nofile_is_independent_of_nr_open_and_can_be_raised_unprivileged() {
        let mut v = Vfs::default();
        let limits = Limits::new(&v);
        let hard = trames_vfs::DEFAULT_MAX_FDS as u64;
        assert_eq!(limits.get(7), (1024, hard));
        assert_eq!(v.descriptor_ceiling().get() as u64, hard);
        let fd = v.eventfd(0, 0).unwrap();
        assert_eq!(v.dup3(fd, 1024, 0), Err(Errno(9)));
        assert_eq!(
            limits.exchange(7, Some((hard, hard)), fixed(), false),
            Ok((1024, hard))
        );
        assert_eq!(v.dup3(fd, 1024, 0), Ok(1024));
        let fork = v.clone_with_files(true);
        let child = limits.fork(&fork);
        assert_eq!(child.get(7), (hard, hard));
        assert_eq!(fork.descriptor_limit() as u64, hard);
    }
    #[test]
    fn shared_thread_limits_update_live_handles_but_forks_remain_independent() {
        let v = Vfs::default();
        let limits = Limits::new(&v);
        let mut thread = v.clone_with_files(false);
        limits.bind(&mut thread);
        thread.unshare_descriptors();
        let fork = v.clone_with_files(true);
        let child = limits.fork(&fork);
        limits.set(1, (9, 18));
        limits.set(7, (8, 16));
        assert_eq!(thread.file_size_limit_handle().get(), 9);
        assert_eq!(thread.descriptor_limit(), 8);
        assert_eq!(fork.file_size_limit_handle().get(), u64::MAX);
        assert_eq!(child.get(7).0, trames_vfs::DEFAULT_NOFILE_SOFT as u64);
        child.set(1, (3, 6));
        assert_eq!(v.file_size_limit_handle().get(), 9);
    }
    #[test]
    fn retained_old_limit_object_cannot_keep_a_reaped_pid_visible_or_retarget_reuse() {
        let v = Vfs::default();
        let directory = Arc::new(Directory::default());
        let own = Limits::new(&v);
        let old = Limits::new(&v);
        let life = Arc::new(crate::task::Presence::default());
        directory.publish(42, &life, &old, &Arc::default());
        let a = Authority {
            directory: directory.clone(),
            limits: own,
            namespace: v.pid_namespace().clone(),
            pid: 1,
            credentials: Credentials::default(),
            fixed: fixed(),
        };
        let mut m = memory();
        assert_eq!(a.call(261, [42, 7, 0, 0x1000, 0, 0], &mut m), Ok(0));
        drop(life);
        assert_eq!(a.call(261, [42, 7, 0, 0x1000, 0, 0], &mut m), Err(Errno(3)));
        let replacement = Limits::new(&v);
        let life = Arc::new(crate::task::Presence::default());
        directory.publish(42, &life, &replacement, &Arc::default());
        pair(&mut m, (8, 16));
        assert_eq!(a.call(261, [42, 7, 0x1000, 0, 0, 0], &mut m), Ok(0));
        assert_eq!(replacement.get(7), (8, 16));
        assert_eq!(old.get(7).0, trames_vfs::DEFAULT_NOFILE_SOFT as u64);
    }
}

#[cfg(test)]
mod gvisor_regressions {
    use super::*;
    #[test]
    fn source_sysctl_write_updates_preexisting_limits_and_fresh_path_captures() {
        let mut v = Vfs::default();
        v.set_runtime_info(1, Default::default());
        let limits = Limits::new(&v);
        let paths = v.path_queries();
        let mut epoch = trames_vfs::FileEpoch::default();
        let files = epoch.capture(&v, true);
        let fd = paths
            .open_at_resolve(
                trames_vfs::AT_FDCWD,
                b"/proc/sys/fs/nr_open",
                1,
                0,
                0,
                &files,
            )
            .unwrap()
            .unwrap();
        assert_eq!(v.write(fd, b"4194304"), Ok(7));
        let mut memory = trames_memory::Memory::default();
        memory
            .map(0x1000, 4096, trames_memory::Permissions::RW)
            .unwrap();
        memory
            .write_array(0x1000, 4194304u64.to_le_bytes())
            .unwrap();
        memory
            .write_array(0x1008, 4194304u64.to_le_bytes())
            .unwrap();
        assert_eq!(
            limits.call(
                164,
                [7, 0x1000, 0, 0, 0, 0],
                &mut memory,
                Fixed {
                    address_space: 8192,
                    stack: 4096,
                    tasks: 8192
                },
                true
            ),
            Ok(0)
        );
        assert_eq!(v.descriptor_limit(), 4194304);
        let other = v.clone();
        assert_eq!(other.descriptor_ceiling().get(), 4194304);
        assert_eq!(limits.nr_open.get(), 4194304);
    }
}
