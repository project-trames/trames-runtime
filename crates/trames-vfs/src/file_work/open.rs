// SPDX-License-Identifier: GPL-3.0-or-later
//! The same FD reservation follows creation and copy-up. Only copy-up
//! has already acquired access to a specific inode.
use super::*;

pub(crate) enum Phase {
    New(storage::Creation),
    CopyUp {
        denied: u64,
        _access: Option<executable::WriteAccess>,
    },
}
pub(crate) struct Request {
    pub(crate) entry: ResolvedEntry,
    pub(crate) flags: u32,
    pub(crate) mode: u32,
    pub(crate) path_truncate: bool,
    pub(crate) phase: Phase,
    pub(crate) publication: Option<DirectFiles>,
    pub(crate) reservation: Option<fd_table::ReservedFd>,
}
pub(crate) struct Pending {
    pub(super) request: Request,
    pub(super) wait: Arc<trames_memory::PageWait>,
}
impl Request {
    pub(crate) fn park<T>(
        self,
        query: &path_queries::Authority,
        wait: Arc<trames_memory::PageWait>,
    ) -> Result<T> {
        query.prepare(
            |p| &mut p.opening,
            Some(Box::new(Pending {
                request: self,
                wait,
            })),
        );
        query.defer()
    }

    fn resume<const PATH_TRUNCATE: bool>(mut self, view: &mut Vfs) -> Result<u32> {
        if self.flags & tmpfile::BIT != 0 {
            if let Phase::New(creation) = self.phase {
                return view.open_tmpfile::<PATH_TRUNCATE>(
                    self.entry,
                    self.flags,
                    self.mode,
                    self.publication.as_ref(),
                    self.reservation.take().unwrap(),
                    creation,
                );
            }
        }
        view.open_reserved_phase::<PATH_TRUNCATE>(
            self.entry,
            self.flags,
            self.mode,
            self.publication.as_ref(),
            &mut self.reservation,
            self.phase,
        )
    }
}
impl Vfs {
    /// One wait scope covers the physical admission and the rollbackable
    /// namespace commit. Once published, only the original OFD can continue.
    pub(crate) fn create_file<T>(
        &mut self,
        path: &ResolvedPath,
        mut creation: storage::Creation,
        install: impl FnOnce(&mut Self, storage::FileData) -> Result<T>,
        resume: impl FnOnce(storage::Creation) -> Request,
    ) -> Result<T> {
        let scope = self.query.as_ref().map(|_| resource_io::Scope::enter());
        let result = self
            .empty_data_at(path, &mut creation)
            .and_then(|data| install(self, data));
        if let Some(pending) = scope.and_then(resource_io::Scope::finish) {
            return resume(creation).park(self.query.as_ref().unwrap(), pending.wait);
        }
        result
    }
    pub(crate) fn original_inode(p: &ResolvedPath, node: &NodeRef) -> ResolvedInode {
        ResolvedInode {
            node: node.clone(),
            label: p.key.clone(),
            mount: p.mount.clone(),
            file: None,
            #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
            host_file: None,
            _image: None,
            _directory: p
                .mount
                .as_ref()
                .map(|mount| Arc::new(mounts::MountUse::new(mount.identity.clone()))),
        }
    }
}
impl FileWork {
    pub(super) fn publish_open(&mut self, result: Result<FileValue>) -> Result<FileValue> {
        result.and_then(|value| match self.open.take() {
            Some(open) => open
                .publish(self.context.paths())
                .map(|fd| FileValue::Count(fd as u64)),
            None => Ok(value),
        })
    }
    pub(super) fn attach_open(mut self, pending: Pending) -> Self {
        self.continuation = Some(Box::new(Continuation::Open(pending.request)));
        self.resource_wait = Some(pending.wait);
        self
    }
    pub(super) fn run_resource_open(self, request: Request) -> FileOutcome {
        let (result, deferred, next) = {
            let mut view = self.context.paths().view.borrow_mut();
            view.query.as_ref().unwrap().clear_deferred();
            let result = if request.path_truncate {
                request.resume::<true>(&mut view)
            } else {
                request.resume::<false>(&mut view)
            };
            let query = view.query.as_ref().unwrap();
            let deferred = query.take_deferred();
            let next = if deferred {
                query.prepared.with(|p| p.opening.take())
            } else {
                None
            };
            (result, deferred, next)
        };
        if let Some(next) = next {
            return FileOutcome::Waiting(self.attach_open(*next));
        }
        if deferred {
            // Copy-up finished and O_TRUNC still needs the ordinary original
            // provider/layout boundary. The same reservation follows it.
            if let Some(work) = self.context.paths().take_open_work() {
                return work.run();
            }
        }
        FileOutcome::Complete(FileReply {
            result: if deferred {
                Err(Errno(5))
            } else {
                result.map(|fd| FileValue::Count(fd as u64))
            },
            resources: Default::default(),
            file_size_signal: false,
            scratch: None,
        })
    }
}
