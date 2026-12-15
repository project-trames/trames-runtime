// SPDX-License-Identifier: GPL-3.0-or-later
//! Filter installation has two phases. Admission reads caller authority and
//! guest bytes exactly once. Commit runs with the original task group owned,
//! after any wait for membership access, and uses the current published chain.
use super::{supports, Filter, Published};
use crate::files::Errno;
use alloc::{
    sync::{Arc, Weak},
    vec::Vec,
};

pub enum Request {
    Complete(u64),
    Install(Change),
}
pub struct Change(Mode);
enum Mode {
    Strict,
    Filter {
        filter: Arc<Filter>,
        sync: bool,
        no_new_privs: bool,
    },
}

/// Shared syscall numbers have already been translated from the guest ABI.
pub fn local_entry(number: u32, a: [u64; 6]) -> bool {
    number == 277 || number == 167 && matches!(a[0] as u32, 21 | 22)
}

pub fn prepare(
    number: u32,
    args: [u64; 6],
    policy: &Published,
    no_new_privs: impl FnOnce() -> bool,
    privileged: impl FnOnce() -> bool,
    mut read: impl FnMut(u64, &mut [u8]) -> Result<(), Errno>,
) -> Result<Request, Errno> {
    let a = if number == 167 {
        match args[0] {
            21 => return Ok(Request::Complete(policy.current().mode() as u64)),
            22 => match args[1] {
                1 => [0; 6],
                2 => [1, 0, args[2], 0, 0, 0],
                _ => return Err(Errno(22)),
            },
            _ => return Err(Errno(22)),
        }
    } else {
        args
    };
    let change = match a[0] {
        0 if a[1] == 0 && a[2] == 0 => Mode::Strict,
        1 if a[1] & !1 == 0 && policy.current().mode() != 1 => {
            let no_new_privs = no_new_privs();
            if !no_new_privs && !privileged() {
                return Err(Errno(13));
            }
            Mode::Filter {
                filter: Arc::new(Filter::load(a[2], read)?),
                sync: a[1] & 1 != 0,
                no_new_privs,
            }
        }
        2 if a[1] == 0 => {
            let mut word = [0; 4];
            read(a[2], &mut word)?;
            return if supports(u32::from_le_bytes(word)) {
                Ok(Request::Complete(0))
            } else {
                Err(Errno(95))
            };
        }
        _ => return Err(Errno(22)),
    };
    Ok(Request::Install(Change(change)))
}

/// Task identity and status storage are supplied by the embedding. Resolve
/// only live peers and retain those same objects through publication.
pub trait Member {
    type Task;
    fn policy(&self) -> &Published;
    fn live_task(&self) -> Option<Self::Task>;
    fn set_no_new_privs(task: &Self::Task);
    fn refresh(self: &Arc<Self>, task: &Self::Task);
}
impl Change {
    pub fn synchronizes(&self) -> bool {
        matches!(self.0, Mode::Filter { sync: true, .. })
    }

    /// Reject the first incompatible live task before changing any policy.
    /// The caller maps that original task to its PID in the caller's namespace.
    pub fn commit<M: Member>(
        &self,
        owner: &Arc<M>,
        members: &mut Vec<Weak<M>>,
        visible_pid: impl FnOnce(&M) -> u32,
    ) -> Result<Option<u32>, Errno> {
        let policy = owner.policy();
        match &self.0 {
            Mode::Strict => policy.set_strict()?,
            Mode::Filter {
                filter,
                sync,
                no_new_privs,
            } => {
                let version = policy.current();
                version.check_append(filter)?;
                let mut peers = Vec::new();
                if *sync {
                    members.retain(|member| member.strong_count() != 0);
                    for member in members.iter().filter_map(Weak::upgrade) {
                        if Arc::ptr_eq(&member, owner) {
                            continue;
                        }
                        let Some(task) = member.live_task() else {
                            continue;
                        };
                        if !member.policy().current().ancestor_of(version) {
                            return Ok(Some(visible_pid(&member)));
                        }
                        peers.push((member, task));
                    }
                }
                policy.install(filter)?;
                let installed = policy.current();
                for (peer, task) in peers {
                    // Release of the new policy must also publish this flag.
                    if *no_new_privs {
                        M::set_no_new_privs(&task);
                    }
                    peer.policy().inherit(installed);
                    peer.refresh(&task);
                }
            }
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::seccomp::{Instruction, Version, ALLOW};
    use alloc::vec;
    use core::sync::atomic::{AtomicBool, Ordering::Relaxed};

    struct Policy {
        installed: Published,
        flag: Arc<AtomicBool>,
        refreshed: AtomicBool,
    }
    impl Policy {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                installed: Published::new(Version::default()),
                flag: Arc::new(AtomicBool::new(false)),
                refreshed: AtomicBool::new(false),
            })
        }
    }
    impl Member for Policy {
        type Task = Arc<AtomicBool>;
        fn policy(&self) -> &Published {
            &self.installed
        }
        fn live_task(&self) -> Option<Self::Task> {
            Some(self.flag.clone())
        }
        fn set_no_new_privs(task: &Self::Task) {
            task.store(true, Relaxed);
        }
        fn refresh(self: &Arc<Self>, task: &Self::Task) {
            assert!(task.load(Relaxed));
            assert_eq!(self.policy().current().count(), 1);
            self.refreshed.store(true, Relaxed);
        }
    }

    #[test]
    fn group_install_checks_all_peers_before_publication_and_keeps_imported_bytes() {
        let owner = Policy::new();
        let peer = Policy::new();
        let foreign = Policy::new();
        let initial = Arc::new(
            Filter::validate(vec![Instruction {
                code: 6,
                yes: 0,
                no: 0,
                value: ALLOW,
            }])
            .unwrap(),
        );
        foreign.installed.install(&initial).unwrap();
        let mut members = vec![
            Arc::downgrade(&owner),
            Arc::downgrade(&peer),
            Arc::downgrade(&foreign),
        ];
        let mut calls = 0;
        let request = prepare(
            277,
            [1, 1, 0x1000, 0, 0, 0],
            owner.policy(),
            || true,
            || unreachable!(),
            |at, out| {
                calls += 1;
                match at {
                    0x1000 => {
                        out[0] = 1;
                        out[8..].copy_from_slice(&0x2000u64.to_le_bytes());
                    }
                    0x2000 => {
                        out[0] = 6;
                        out[4..].copy_from_slice(&0x50003u32.to_le_bytes());
                    }
                    _ => unreachable!(),
                }
                Ok(())
            },
        )
        .unwrap();
        let Request::Install(change) = request else {
            panic!()
        };
        assert_eq!(
            change.commit(&owner, &mut members, |p| {
                assert!(core::ptr::eq(p, &*foreign));
                71
            }),
            Ok(Some(71))
        );
        assert_eq!(owner.policy().current().mode(), 0);
        assert_eq!(peer.policy().current().mode(), 0);
        assert!(!peer.flag.load(Relaxed) && !peer.refreshed.load(Relaxed));
        drop(foreign);
        assert_eq!(
            change.commit(&owner, &mut members, |_| unreachable!()),
            Ok(None)
        );
        assert_eq!(members.len(), 2);
        assert!(peer.refreshed.load(Relaxed));
        assert!(owner
            .policy()
            .current()
            .ancestor_of(peer.policy().current()));
        assert_eq!(
            peer.policy().current().evaluate(8, 0, [0; 6]).completed(),
            Some(0u64.wrapping_sub(3))
        );
        assert_eq!(calls, 2);
    }

    #[test]
    fn invalid_control_or_insufficient_authority_precedes_program_import() {
        let policy = Policy::new();
        let unused = |_: u64, _: &mut [u8]| unreachable!();
        assert!(matches!(
            prepare(
                277,
                [1, 2, 0, 0, 0, 0],
                policy.policy(),
                || unreachable!(),
                || unreachable!(),
                unused
            ),
            Err(Errno(22))
        ));
        assert!(matches!(
            prepare(
                167,
                [22, 2, 0, 0, 0, 0],
                policy.policy(),
                || false,
                || false,
                unused
            ),
            Err(Errno(13))
        ));
        assert!(matches!(
            prepare(
                167,
                [21, 0, 0, 0, 0, 0],
                policy.policy(),
                || unreachable!(),
                || unreachable!(),
                unused
            ),
            Ok(Request::Complete(0))
        ));
        assert!(matches!(
            prepare(
                277,
                [2, 0, 0, 0, 0, 0],
                policy.policy(),
                || unreachable!(),
                || unreachable!(),
                |_, out| {
                    out.copy_from_slice(&ALLOW.to_le_bytes());
                    Ok(())
                }
            ),
            Ok(Request::Complete(0))
        ));
    }
}
