// SPDX-License-Identifier: GPL-3.0-or-later
//! Guest OOM preferences used by procfs and guest cgroup victim selection.
use crate::*;
use trames_kernel_files::oom::Adjustment;

/// Task lifetime and signal-group preference are distinct: an open proc file
/// must not keep a dead task alive, even while another thread survives.
#[derive(Default)]
pub struct OomTask {
    score: Arc<Adjustment>,
}
impl OomTask {
    /// Set the initial preference and its privileged floor together, before
    /// the process becomes visible to procfs or a cgroup OOM selection.
    pub fn with_adjustment(value: i32) -> Result<Self> {
        let task = Self::default();
        task.write(value.to_string().as_bytes(), true)?;
        Ok(task)
    }
    pub(super) fn protected(&self) -> bool {
        self.score.snapshot().0 == -1000
    }
    pub fn fork(&self) -> Self {
        Self {
            score: Arc::new(self.score.fork()),
        }
    }
    pub fn thread(&self) -> Self {
        Self {
            score: self.score.clone(),
        }
    }
    pub(super) fn points(&self, resident: usize, capacity: usize) -> u32 {
        self.score.points(resident, capacity)
    }
    fn read(&self, offset: u64, count: usize) -> Vec<u8> {
        let value = format!("{}\n", self.score.snapshot().0).into_bytes();
        let start = usize::try_from(offset)
            .unwrap_or(usize::MAX)
            .min(value.len());
        value[start..start + count.min(value.len() - start)].to_vec()
    }
    fn write(&self, bytes: &[u8], privileged: bool) -> Result<usize> {
        self.score.write(bytes, privileged)
    }
}

impl OpenDescription {
    fn oom_target(&self, task: &alloc::sync::Weak<OomTask>) -> Result<Arc<OomTask>> {
        // Retirement may still own the task after waitpid has reaped its
        // PID. Consult the original proc binding, never a fresh numeric PID.
        if let Some(binding) = self
            .node
            .as_ref()
            .and_then(|node| node.proc_node.get())
            .and_then(|node| node.binding.as_ref())
        {
            if !binding.target.present() {
                return Err(Errno(3));
            }
        }
        task.upgrade().ok_or(Errno(3))
    }
}

impl Vfs {
    pub(super) fn oom_for_path(&self, at: &ResolvedPath) -> Option<alloc::sync::Weak<OomTask>> {
        if !self.uses_pseudo(at) || !self.pseudo.borrow().enabled {
            return None;
        }
        let rest = at.key.strip_prefix(b"/proc/")?;
        let parts: Vec<_> = rest.split(|b| *b == b'/').collect();
        let number = |s: &[u8]| core::str::from_utf8(s).ok()?.parse::<u32>().ok();
        let pid = number(parts[0])?;
        let pseudo = self.pseudo.borrow();
        let runtime = self.proc_runtime(at, &pseudo.runtime);
        let mut task = runtime.processes.iter().find(|p| p.pid == pid)?;
        match parts.as_slice() {
            [_, b"oom_score_adj"] => {}
            [_, b"task", tid, b"oom_score_adj"] => {
                let tid = number(tid)?;
                task = runtime
                    .processes
                    .iter()
                    .find(|p| p.pid == tid && p.tgid == task.tgid)?;
            }
            _ => return None,
        }
        Some(task.oom.clone())
    }
    pub(super) fn oom_read(
        o: &OpenDescription,
        offset: u64,
        count: usize,
    ) -> Result<Option<Vec<u8>>> {
        o.oom
            .as_ref()
            .map(|task| Ok(o.oom_target(task)?.read(offset, count)))
            .transpose()
    }
    pub(super) fn oom_write(&self, o: &OpenDescription, bytes: &[u8]) -> Result<Option<usize>> {
        o.oom
            .as_ref()
            .map(|task| {
                o.oom_target(task)?
                    .write(bytes, self.credentials.has_cap(capabilities::SYS_RESOURCE))
            })
            .transpose()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn points_use_resident_pages_and_group_adjustment() {
        let task = OomTask::default();
        let total = 8000 * 4096;
        assert_eq!(task.points(0, total), 666);
        assert_eq!(task.points(total / 2, total), 1000);
        task.thread().write(b"-500", true).unwrap();
        assert_eq!(task.points(total / 2, total), 666);
        task.write(b"-1000", true).unwrap();
        assert_eq!(task.points(total, total), 0);
    }

    #[test]
    fn concurrent_score_and_privilege_floor_updates_remain_one_atomic_state() {
        fn send_sync<T: Send + Sync>() {}
        send_sync::<OomTask>();
        let task = OomTask::default();
        let gate = Arc::new(std::sync::Barrier::new(4));
        std::thread::scope(|scope| {
            for rank in 0..4 {
                let task = task.thread();
                let gate = gate.clone();
                scope.spawn(move || {
                    gate.wait();
                    for i in 0..4096 {
                        if rank == 0 {
                            let values: [&[u8]; 3] = [b"500", b"-300", b"100"];
                            task.write(values[i % 3], true).unwrap();
                        } else {
                            let values: [&[u8]; 3] = [b"-299", b"499", b"1000"];
                            let result = task.write(values[(i + rank) % 3], false);
                            assert!(result.is_ok() || result == Err(Errno(13)));
                        }
                        let (score, minimum) = task.score.snapshot();
                        assert!(score >= minimum);
                        assert!((-1000..=1000).contains(&score));
                        // Fork snapshots the pair, not two racing scalar loads.
                        let child = task.fork();
                        let (score, minimum) = child.score.snapshot();
                        assert!(score >= minimum);
                    }
                });
            }
        });
        task.write(b"500", true).unwrap();
        assert_eq!(task.thread().write(b"499", false), Err(Errno(13)));
        assert_eq!(task.read(0, 32), b"500\n");
    }
    #[test]
    fn worker_final_task_release_does_not_wait_for_surviving_group_member() {
        let task = Arc::new(OomTask::default());
        let observer = Arc::downgrade(&task);
        let sibling = task.thread();
        std::thread::spawn(move || {
            task.write(b"-100", true).unwrap();
            // Actual final task identity dies on this worker; shared group
            // preference remains independently usable by another live task.
            drop(task);
        })
        .join()
        .unwrap();
        assert!(observer.upgrade().is_none());
        assert_eq!(sibling.read(0, 32), b"-100\n");
        assert_eq!(sibling.write(b"-101", false), Err(Errno(13)));
    }
    #[test]
    fn privilege_floor_fork_sharing_and_invalid_writes_are_atomic() {
        let parent = OomTask::default();
        assert_eq!(parent.write(b"-400", true), Ok(4));
        assert_eq!(parent.write(b"600", false), Ok(3));
        assert_eq!(parent.write(b"-400", false), Ok(4));
        assert_eq!(parent.write(b"-401", false), Err(Errno(13)));
        let child = parent.fork();
        let thread = parent.thread();
        thread.write(b"100", true).unwrap();
        assert_eq!(parent.read(0, 32), b"100\n");
        assert_eq!(child.read(0, 32), b"-400\n");
        assert_eq!(parent.write(b"99", false), Err(Errno(13)));
        for (input, errno) in [(b"1001".as_slice(), 22), (b"1x", 22), (b"2147483648", 34)] {
            assert_eq!(parent.write(input, true), Err(Errno(errno)));
            assert_eq!(parent.read(0, 32), b"100\n");
        }
    }
    #[test]
    fn proc_control_checks_dac_mount_and_retains_only_weak_task_identity() {
        let mut v = Vfs::default();
        let task = Arc::new(OomTask::default());
        v.set_runtime_info(
            1,
            RuntimeInfo {
                processes: vec![ProcessInfo {
                    pid: 1,
                    tgid: 1,
                    oom: Arc::downgrade(&task),
                    credentials: Credentials::user(1000, 1000),
                    ..Default::default()
                }],
                ..Default::default()
            },
        );
        v.credentials = Credentials::user(2000, 2000);
        assert_eq!(
            v.open_at(AT_FDCWD, b"/proc/1/oom_score_adj", 1, 0),
            Err(Errno(13))
        );
        v.credentials = Credentials::user(1000, 1000);
        let fd = v
            .open_at(AT_FDCWD, b"/proc/1/oom_score_adj", 2 | 0x200, 0)
            .unwrap();
        assert_eq!(v.write(fd, b"500"), Ok(3));
        assert_eq!(v.read(fd, 32).unwrap(), b"500\n");
        assert_eq!(
            v.mapping_pages(fd, 0, 4096, false, false).err(),
            Some(Errno(19))
        );
        v.credentials = Credentials::default();
        let mount = v
            .descriptor(fd)
            .unwrap()
            .open
            .borrow()
            .mount
            .clone()
            .unwrap();
        mount.flags.set(mount.flags.get() | mounts::MS_RDONLY);
        assert_eq!(v.write(fd, b"600"), Err(Errno(30)));
        assert_eq!(
            v.open_at(AT_FDCWD, b"/proc/1/oom_score_adj", 1, 0),
            Err(Errno(30))
        );
        mount.flags.set(mount.flags.get() & !mounts::MS_RDONLY);
        let stat = v.open_at(AT_FDCWD, b"/proc/stat", 1, 0).unwrap();
        assert_eq!(v.write(stat, b"x"), Err(Errno(5)));
        assert_eq!(
            v.open_at(AT_FDCWD, b"/proc/1/new", 0x41, 0o644),
            Err(Errno(2))
        );
        drop(task);
        assert_eq!(v.pread(fd, 32, 0), Err(Errno(3)));
        assert_eq!(v.write(fd, b"600"), Err(Errno(3)));
    }
    #[test]
    fn task_paths_use_thread_credentials_and_thread_lifetime() {
        let mut v = Vfs::default();
        let leader = Arc::new(OomTask::default());
        let thread = Arc::new(leader.thread());
        v.set_runtime_info(
            1,
            RuntimeInfo {
                processes: vec![
                    ProcessInfo {
                        pid: 1,
                        tgid: 1,
                        oom: Arc::downgrade(&leader),
                        credentials: Credentials::user(1000, 1000),
                        ..Default::default()
                    },
                    ProcessInfo {
                        pid: 2,
                        tgid: 1,
                        oom: Arc::downgrade(&thread),
                        credentials: Credentials::user(2000, 2000),
                        ..Default::default()
                    },
                ],
                ..Default::default()
            },
        );
        v.credentials = Credentials::user(1000, 1000);
        assert_eq!(
            v.open_at(AT_FDCWD, b"/proc/1/task/2/oom_score_adj", 1, 0),
            Err(Errno(13))
        );
        v.credentials = Credentials::user(2000, 2000);
        let fd = v
            .open_at(AT_FDCWD, b"/proc/1/task/2/oom_score_adj", 2, 0)
            .unwrap();
        v.write(fd, b"500").unwrap();
        assert_eq!(leader.read(0, 32), b"500\n");
        drop(thread);
        assert_eq!(v.pread(fd, 32, 0), Err(Errno(3)));
        assert_eq!(leader.read(0, 32), b"500\n");
    }
}
