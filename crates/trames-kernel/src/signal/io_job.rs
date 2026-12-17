// SPDX-License-Identifier: GPL-3.0-or-later
//! Job membership uses the original process group and family/index transactions.
//! No task CPU projection or owner service participates in these operations.
use super::*;
use crate::lifecycle::job::{Change, Membership};
impl IoTask {
    /// Self job queries need only the original packed IDs and PID translation.
    pub fn job_query(&self, namespace: &PidNamespace, session: bool) -> u64 {
        let (group, sid) = self.lifecycle().job_ids();
        namespace.local(if session { sid } else { group }) as u64
    }
}
impl IoRoutes {
    pub fn job_call(
        &self,
        source: &Arc<IoTask>,
        number: u32,
        a: [u64; 6],
    ) -> Option<Result<u64, Errno>> {
        if source.tgid() == 0 || !matches!(number, 154..=157) {
            return None;
        }
        let pid = a[0] as u32;
        let pgid = a[1] as u32;
        if matches!(number, 155 | 156) {
            return Some((|| {
                let id = if pid == 0 {
                    source.tgid()
                } else {
                    self.namespace.global(pid).ok_or(Errno(3))?
                };
                if id == source.tgid() {
                    return Ok(source.job_query(&self.namespace, number == 156));
                }
                let task = self
                    .directory
                    .tasks(0, id)
                    .into_iter()
                    .next()
                    .ok_or(Errno(3))?;
                Ok(task.job_query(&self.namespace, number == 156))
            })());
        }
        let family = source.family()?;
        let families = family.registry()?;
        Some(families.job_change(family, |graph| {
            let caller = source.tgid();
            let change = if number == 157 {
                Change::set_session(caller)
            } else {
                Change::set_group(caller, pid, pgid, |id| self.namespace.global(id))
                    .map_err(Errno)?
            };
            let target = change.target;
            let original = &graph.entries.get(&target).ok_or(Errno(3))?.family;
            if target == caller && !Arc::ptr_eq(family, original) {
                return Err(Errno(3));
            }
            // Family -> controlling reference -> job index. In particular a
            // source fork never waits for a reference whose writer wants Family.
            let controlling = (number == 157)
                .then(|| source.lifecycle().controlling())
                .flatten();
            let mut controlling = controlling.as_ref().map(|c| c.lock());
            // Actual job writes serialize on the existing membership index.
            let mut index = self.directory.groups.lock().unwrap();
            let targets: Vec<_> = index.get(&(1, target)).map_or_else(Vec::new, |g| {
                g.members
                    .read()
                    .unwrap()
                    .values()
                    .filter_map(Weak::upgrade)
                    // A delayed projection of a reused TGID cannot be
                    // selected as leader or receive new PID references.
                    .filter(|t| {
                        t.identifies(1, target)
                            && t.family().is_some_and(|f| Arc::ptr_eq(f, original))
                    })
                    .collect()
            });
            let task = if target == caller {
                source.clone()
            } else {
                targets
                    .iter()
                    .find(|t| t.pid.load(Ordering::Relaxed) == target)
                    .cloned()
                    .ok_or(Errno(3))?
            };
            let Membership {
                group,
                session: next_session,
                detach_terminal,
            } = change
                .resolve(
                    source.lifecycle().job_ids(),
                    original.parent(),
                    task.session(),
                    original.execed(),
                    |id| self.namespace.global(id),
                    |id, session| {
                        index.get(&(2, id)).is_some_and(|g| {
                            g.members
                                .read()
                                .unwrap()
                                .values()
                                .filter_map(Weak::upgrade)
                                .any(|t| {
                                    t.identifies(2, id)
                                        && session.is_none_or(|sid| t.session() == sid)
                                })
                        })
                    },
                )
                .map_err(Errno)?;
            for member in &targets {
                let namespace = member.inbox.namespace.get().unwrap_or(&self.namespace);
                member.retain_pid_references(
                    namespace,
                    [
                        member.pid.load(Ordering::Relaxed),
                        target,
                        group,
                        next_session,
                    ],
                );
            }
            if detach_terminal {
                if let Some(controlling) = &mut controlling {
                    controlling.replace(None);
                }
            }
            for member in &targets {
                let old = member.published_group.load(Ordering::Relaxed);
                if old != group {
                    IoDirectory::unlink(&mut index, (2, old), member);
                }
            }
            task.lifecycle().set_job_ids(group, next_session);
            let next = index.entry((2, group)).or_insert_with(|| {
                Arc::new(Group {
                    members: Default::default(),
                })
            });
            let mut members = next.members.write().unwrap();
            for member in targets {
                member.published_group.store(group, Ordering::Relaxed);
                member
                    .published_session
                    .store(next_session, Ordering::Relaxed);
                members.insert(member.proc_view.identity(), Arc::downgrade(&member));
            }
            Ok((
                original.clone(),
                group,
                if detach_terminal {
                    self.namespace.local(caller) as u64
                } else {
                    0
                },
            ))
        }))
    }
}
