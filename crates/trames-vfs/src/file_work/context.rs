// SPDX-License-Identifier: GPL-3.0-or-later
//! The authority of accepted data work ends at the two original descriptions.
//! Path continuations and control files may independently need a resolver.
use super::*;

pub(super) enum Context {
    Data(DataResources),
    Paths(Box<PathQueries>),
}

impl FileTarget {
    pub(super) fn open_handle(&self) -> OpenHandle {
        OpenHandle::Shared(self.0.open.clone())
    }
    pub(crate) fn local_data(&self) -> bool {
        let open = &self.0.open;
        if !self.regular_file()
            || self.daemon_backed()
            || open.control.is_some()
            || open.runtime_file.is_some()
            || open.mount_file.is_some()
            || open.console.get().is_some()
            || open.proc_control()
            || open
                .mount_resource
                .get()
                .is_some_and(|m| m.fs.fuse.is_some())
        {
            return false;
        }
        let handle = OpenHandle::Shared(open.clone());
        let description = handle.borrow();
        Vfs::ordinary_file(&description, false).is_some()
    }
    fn data_command(&self, command: &FileCommand) -> bool {
        match command {
            FileCommand::Transfer(transfer) => transfer.local_data(),
            FileCommand::Copy { input, .. } => self.local_data() && input.local_data(),
            FileCommand::ReadDirectory { .. }
            | FileCommand::TruncateOpen
            | FileCommand::SyncAll => false,
            _ => self.local_data(),
        }
    }
}
impl Context {
    pub(super) fn capture(v: &Vfs, target: &FileTarget, command: &FileCommand) -> Self {
        if target.data_command(command) {
            Self::Data(v.file_access().retain())
        } else {
            Self::Paths(Box::new(v.path_queries()))
        }
    }
    pub(super) fn resolver(&self) -> Option<&PathQueries> {
        match self {
            Self::Paths(paths) => Some(paths),
            Self::Data(_) => None,
        }
    }
    pub(super) fn paths(&self) -> &PathQueries {
        self.resolver().expect("pathname or control operation")
    }
    pub(super) fn into_paths(self) -> Box<PathQueries> {
        match self {
            Self::Paths(paths) => paths,
            Self::Data(_) => unreachable!("path revalidation requires the original resolver"),
        }
    }
    pub(super) fn limit(&self) -> u64 {
        match self {
            Self::Data(resources) => resources.limit(),
            Self::Paths(paths) => paths.view.borrow().file_size_limit.get(),
        }
    }
    pub(super) fn file_operation(
        &self,
        exclusive: bool,
        operation: impl FnOnce(DataAccess<'_>) -> Result<FileValue>,
    ) -> Option<(Result<FileValue>, bool)> {
        match self {
            Self::Data(resources) => resources.run(exclusive, operation),
            Self::Paths(paths) => paths.file_operation(exclusive, |v| operation(v.file_access())),
        }
    }
    pub(super) fn file_command(
        &self,
        target: &FileTarget,
        command: &mut FileCommand,
        exclusive: bool,
    ) -> Option<(Result<FileValue>, bool)> {
        match self {
            Self::Data(resources) => resources.run(exclusive, |data| {
                command.execute_target(&mut transfer_io::Session::Data(data), target)
            }),
            Self::Paths(paths) => paths.file_command(target, command, exclusive),
        }
    }
    pub(super) fn filesystem(&self) -> FsHandle {
        match self {
            Self::Data(resources) => resources.fs.clone(),
            Self::Paths(paths) => paths.view.borrow().fs.clone(),
        }
    }
}

/// Borrow the original caller until a command needs a continuation. A resolved
/// work item enters its own accounting and output scopes exactly once.
pub(super) enum Caller<'a> {
    Owner(&'a mut Vfs),
    Worker(&'a PathQueries),
}
impl Caller<'_> {
    fn work(self, target: FileTarget, command: FileCommand) -> FileWork {
        match self {
            Self::Owner(vfs) => FileWork::from_vfs(vfs, target, command),
            Self::Worker(paths) => FileWork::new(paths, target, command),
        }
    }
    pub(super) fn start(mut self, target: FileTarget, mut command: FileCommand) -> FileOutcome {
        let joined = matches!(self, Self::Owner(_));
        let data = matches!(command, FileCommand::Copy { .. } | FileCommand::Transfer(_))
            || target.memory_control(&command)
            || target.cursor_read(&command)
            || target.regular_file()
                && !target.daemon_backed()
                && matches!(
                    command,
                    FileCommand::Write { .. }
                        | FileCommand::WriteSync { .. }
                        | FileCommand::Sync { .. }
                        | FileCommand::SyncRange { .. }
                        | FileCommand::Truncate(_)
                        | FileCommand::TruncateOpen
                        | FileCommand::Allocate { .. }
                        | FileCommand::Seals(Some(_))
                );
        if data
            || cfg!(any(target_os = "none", test))
                && matches!(command, FileCommand::Stat)
                && target.local_data()
            || target.proc_memory_command(&command)
            || target.position_busy(&command)
            || target.daemon_backed()
            || command.daemon_backed()
            || joined && matches!(command, FileCommand::SyncAll | FileCommand::SyncFilesystem)
        {
            let work = self.work(target, command);
            return if data && joined {
                work.exclusive()
            } else {
                work
            }
            .run();
        }

        let memory = trames_memory::CgroupMemoryContext::capture();
        let _memory = memory.enter();
        let io = cgroup::IoContext::capture();
        let _io = io.enter();
        let scope = crate::output_resources::OutputScope::enter();
        let original = target.0.clone();
        let outcome = if let Some(result) = target.proc_read(&command) {
            FileWork::proc_outcome(result, || self.work(target, command))
        } else {
            let resources = resource_io::Scope::enter();
            let reply = match &mut self {
                Self::Owner(vfs) => {
                    let result =
                        command.execute_target(&mut transfer_io::Session::Task(vfs), &target);
                    Some((result, false))
                }
                Self::Worker(paths) => paths.file_command(&target, &mut command, false),
            };
            if let Some(pending) = resources.finish() {
                let mut work = self.work(target, command);
                work.resource_wait = Some(pending.wait);
                return FileOutcome::Waiting(work);
            }
            match reply {
                Some((Err(Errno(11)), _)) if target.waits(&command) => {
                    FileOutcome::Waiting(self.work(target, command))
                }
                Some((result, signal)) => {
                    let mut reply = FileWork::descriptor_result(result, &mut command);
                    reply.file_size_signal = match self {
                        Self::Owner(vfs) => vfs.take_file_size_signal(),
                        Self::Worker(_) => signal,
                    };
                    FileOutcome::Complete(reply)
                }
                None => self.work(target, command).defer_operation(),
            }
        };
        outcome
            .retain_file(Some(original))
            .retain_output(scope.finish())
    }
}
