// SPDX-License-Identifier: GPL-3.0-or-later
//! Immutable guest policy revisions. A reader borrows one stable revision
//! from its task, with no writer guard or refcount traffic on ordinary entry.
use super::{Filter, Verdict};
use crate::files::Errno;
use alloc::{boxed::Box, sync::Arc};
use core::sync::atomic::{AtomicPtr, Ordering};

const MAX_PATH: usize = 32768;

#[derive(Default, Clone)]
pub struct Version {
    strict: bool,
    filters: Option<Arc<Chain>>,
}
struct Chain {
    filter: Arc<Filter>,
    parent: Option<Arc<Chain>>,
    count: usize,
    path: usize,
}
impl Drop for Chain {
    fn drop(&mut self) {
        // A fork can own a long suffix with no intermediate revision owners.
        // Even concurrent parent drops must not recurse on the vCPU stack.
        let mut parent = self.parent.take();
        while let Some(mut node) = parent.and_then(Arc::into_inner) {
            parent = node.parent.take();
        }
    }
}

impl Version {
    pub fn mode(&self) -> u32 {
        if self.strict {
            1
        } else if self.filters.is_some() {
            2
        } else {
            0
        }
    }
    pub fn count(&self) -> usize {
        self.filters.as_ref().map_or(0, |chain| chain.count)
    }
    fn path(&self) -> usize {
        self.filters.as_ref().map_or(0, |chain| chain.path)
    }
    pub fn check_append(&self, filter: &Filter) -> Result<(), Errno> {
        if self.strict {
            return Err(Errno(22));
        }
        if self.path() + filter.instructions() > MAX_PATH {
            return Err(Errno(12));
        }
        Ok(())
    }
    fn append(&self, filter: &Arc<Filter>) -> Result<Self, Errno> {
        self.check_append(filter)?;
        Ok(Self {
            strict: false,
            filters: Some(Arc::new(Chain {
                count: self.count() + 1,
                path: self.path() + filter.instructions() + 4,
                parent: self.filters.clone(),
                filter: filter.clone(),
            })),
        })
    }
    pub fn ancestor_of(&self, other: &Self) -> bool {
        if self.strict {
            return false;
        }
        let mut node = other.filters.as_ref();
        let count = self.count();
        while node.is_some_and(|chain| chain.count > count) {
            node = node.unwrap().parent.as_ref();
        }
        match (&self.filters, node) {
            (None, None) => true,
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }
    pub fn evaluate(&self, number: u32, pc: u64, args: [u64; 6]) -> Verdict {
        let chain = core::iter::successors(self.filters.as_deref(), |node| node.parent.as_deref());
        super::evaluate(
            self.strict,
            number,
            pc,
            args,
            chain.map(|node| node.filter.as_ref()),
        )
    }
}

struct Revision {
    version: Version,
    previous: *mut Revision,
}

/// Revisions never move or retire while the policy is borrowed. Each node
/// owns its predecessor only after a successful publication. The task group
/// still serializes membership checks and multi-task installation.
pub struct Published(AtomicPtr<Revision>);
impl Published {
    pub fn new(initial: Version) -> Self {
        Self(AtomicPtr::new(Box::into_raw(Box::new(Revision {
            version: initial,
            previous: core::ptr::null_mut(),
        }))))
    }
    pub fn current(&self) -> &Version {
        let ptr = self.0.load(Ordering::Acquire);
        // SAFETY: every head is an immutable, initialized Box. Only exclusive
        // Drop can reclaim a revision, and this borrow keeps the owner alive.
        unsafe { &(*ptr).version }
    }
    /// Changes are pure. A concurrent winner invalidates only the candidate,
    /// never an accepted entry or a peer's installed chain.
    fn update(&self, change: impl Fn(&Version) -> Result<Version, Errno>) -> Result<(), Errno> {
        let mut previous = self.0.load(Ordering::Acquire);
        loop {
            // SAFETY: the loaded revision is retained as in current().
            let version = change(unsafe { &(*previous).version })?;
            let next = Box::into_raw(Box::new(Revision { version, previous }));
            match self
                .0
                .compare_exchange(previous, next, Ordering::Release, Ordering::Acquire)
            {
                Ok(_) => return Ok(()),
                Err(latest) => {
                    // SAFETY: the candidate was never visible. Its raw link
                    // borrows the live list and has no recursive destructor.
                    drop(unsafe { Box::from_raw(next) });
                    previous = latest;
                }
            }
        }
    }
    pub fn install(&self, filter: &Arc<Filter>) -> Result<(), Errno> {
        self.update(|version| version.append(filter))
    }
    pub fn set_strict(&self) -> Result<(), Errno> {
        self.update(|version| {
            if version.mode() != 0 {
                return Err(Errno(22));
            }
            Ok(Version {
                strict: true,
                filters: None,
            })
        })
    }
    /// The caller owns birth or a validated group transition.
    pub fn inherit(&self, version: &Version) {
        self.update(|_| Ok(version.clone()))
            .expect("infallible inheritance");
    }
}
impl Drop for Published {
    fn drop(&mut self) {
        let mut current = *self.0.get_mut();
        while !current.is_null() {
            // SAFETY: exclusive access excludes readers and installers. Each
            // published address occurs once, and the initial node ends at null.
            let revision = unsafe { Box::from_raw(current) };
            current = revision.previous;
        }
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use crate::seccomp::{Instruction, ALLOW};
    use alloc::vec;
    use std::{sync::Barrier, thread};

    fn program(count: usize) -> Arc<Filter> {
        let op = Instruction {
            code: 6,
            yes: 0,
            no: 0,
            value: ALLOW,
        };
        Arc::new(Filter::validate(vec![op; count]).unwrap())
    }

    #[test]
    fn paused_writer_never_blocks_readers_or_another_installer() {
        let policy = Published::new(Version::default());
        let before = policy.current();
        let filter = program(1);
        let barrier = Barrier::new(2);
        thread::scope(|scope| {
            let pending = scope.spawn(|| {
                policy
                    .update(|version| {
                        if version.count() == 0 {
                            barrier.wait();
                            barrier.wait();
                        }
                        version.append(&filter)
                    })
                    .unwrap();
            });
            barrier.wait();
            assert_eq!(policy.current().mode(), 0);
            policy.install(&filter).unwrap();
            let one = policy.current();
            barrier.wait();
            pending.join().unwrap();
            assert_eq!(one.count(), 1);
            assert!(one.ancestor_of(policy.current()));
        });
        assert_eq!(before.count(), 0);
        assert_eq!(policy.current().count(), 2);
        drop(policy);
        assert_eq!(Arc::strong_count(&filter), 1);
    }

    #[test]
    fn shared_lineage_requires_original_nodes_and_exact_path_limit() {
        let policy = Published::new(Version::default());
        let full = program(4096);
        for _ in 0..7 {
            policy.install(&full).unwrap();
        }
        let fork = Published::new(policy.current().clone());
        let last = program(MAX_PATH - 7 * (4096 + 4));
        policy.install(&last).unwrap();
        assert!(fork.current().ancestor_of(policy.current()));
        let previous = policy.current();
        assert_eq!(policy.install(&program(1)), Err(Errno(12)));
        assert!(core::ptr::eq(previous, policy.current()));
        fork.install(&last).unwrap();
        assert!(!fork.current().ancestor_of(policy.current()));
        drop(policy);
        assert_eq!(fork.current().count(), 8);
        assert!(fork.current().evaluate(17, 0, [0; 6]).allowed());
    }

    #[test]
    fn strict_and_filtered_transitions_are_mutually_exclusive() {
        let strict = Published::new(Version::default());
        strict.set_strict().unwrap();
        assert_eq!(strict.install(&program(1)), Err(Errno(22)));
        assert_eq!(strict.set_strict(), Err(Errno(22)));
        let filtered = Published::new(Version::default());
        filtered.install(&program(1)).unwrap();
        assert_eq!(filtered.set_strict(), Err(Errno(22)));
        assert_eq!(filtered.current().mode(), 2);
    }
}
