// SPDX-License-Identifier: GPL-3.0-or-later
//! One accepted regular-file write, including its byte cursor and OFD position.
use super::*;
use trames_kernel_files::{io::WriteProgress, status::O_APPEND};
use trames_shared::FileTransactionLease;

#[derive(Clone, Copy)]
pub(crate) struct Policy<'a> {
    pub progress: &'a WriteProgress,
    pub end: &'a core::cell::Cell<Option<u64>>,
    #[cfg(any(target_os = "none", test))]
    pub issued: &'a core::cell::Cell<Option<file_data::Issued>>,
}
pub(super) struct CopyTail {
    from: u64,
    count: usize,
}
pub(super) struct Cursor {
    lease: Option<FileTransactionLease>,
    position: Option<Position>,
    progress: WriteProgress,
    #[cfg(any(target_os = "none", test))]
    issued: Option<file_data::Issued>,
    #[cfg(any(target_os = "none", test))]
    notice: Option<Arc<SharedOpenDescription>>,
    sync: Option<Sync>,
    signal: bool,
}
struct Position {
    file: SharedFd,
    original: u64,
    end: Option<u64>,
}
impl Position {
    fn begin(file: SharedFd) -> Result<Self> {
        let mut position = file.open.file_position.acquire()?;
        let original = position.reserve().ok_or(Errno(11))?;
        drop(position);
        Ok(Self {
            file,
            original,
            end: None,
        })
    }
}
impl Drop for Position {
    fn drop(&mut self) {
        self.file.open.file_position.finish(self.end);
    }
}
#[cfg(any(target_os = "none", test))]
fn notify_write(open: Option<Arc<SharedOpenDescription>>, changed: bool) {
    if let Some(open) = open.filter(|_| changed) {
        open.notify_file_io(open.node.as_ref().unwrap(), inotify::MODIFY);
    }
}
impl Drop for Cursor {
    fn drop(&mut self) {
        #[cfg(any(target_os = "none", test))]
        {
            let notice = self.notice.take();
            let changed = self.progress.done() != 0;
            if let Some(issued) = self.issued.take() {
                // A fatal exit need not wait on the device, but it cannot
                // return the OFD position to a dup while the result is unknown.
                let mut position = self.position.take();
                let prefix = self.progress.committed_end();
                let synchronous = self.sync.is_some();
                let offset = issued.offset;
                issued.request.abandon(Box::new(move |n, _| {
                    if let Some(p) = &mut position {
                        p.end = if synchronous {
                            None
                        } else if n != 0 {
                            Some(offset + n as u64)
                        } else {
                            prefix
                        };
                    }
                    notify_write(notice, changed || n != 0);
                }));
                return;
            }
            notify_write(notice, changed);
        }
        // Position releases after the data transaction on every exit path.
        if let Some(position) = &mut self.position {
            position.end = self.progress.committed_end();
        }
    }
}
pub(super) struct Sync {
    operation: mapped::SyncOperation,
    plan: Option<mapped::DataSync>,
    data_done: bool,
    checkpointed: bool,
}
impl Sync {
    fn new(data_only: bool) -> Self {
        Self {
            operation: mapped::SyncOperation::File(data_only),
            plan: None,
            data_done: false,
            checkpointed: false,
        }
    }
    fn step(&mut self, v: DataAccess<'_>, target: &FileTarget) -> Result<()> {
        let _writeback = trames_shared::FileTransactionScope::writeback();
        let open = &target.0.open;
        let node = open.node.as_ref().ok_or(Errno(22))?;
        if !self.data_done {
            if self.plan.is_none() {
                let n = node.state.read_for_io()?;
                let Content::File(data) = &n.content else {
                    #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
                    if let (Some(file), mapped::SyncOperation::File(data_only)) =
                        (&open.host_file, self.operation)
                    {
                        drop(n);
                        return file.sync(data_only);
                    }
                    return Err(Errno(22));
                };
                #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
                let backend = open.host_file.is_none();
                #[cfg(not(all(feature = "hostfs", any(unix, target_os = "none"))))]
                let backend = true;
                self.plan = Some(mapped::DataSync::capture_operation(
                    data,
                    self.operation,
                    backend,
                )?);
            }
            let plan = self.plan.as_mut().unwrap();
            let result = {
                let _node = node.state.read_for_io()?;
                plan.run()
            };
            plan.notify();
            result?;
            self.data_done = true;
            self.plan = None;
        }
        let mapped::SyncOperation::File(data_only) = self.operation else {
            #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
            if let (
                Some(file),
                mapped::SyncOperation::Range {
                    offset,
                    length,
                    flags,
                },
            ) = (&open.host_file, self.operation)
            {
                storage::sync_backing_range(&file.file, offset, length, flags)?;
            }
            return Ok(());
        };
        // Native durability belongs to the retained descriptor. The same
        // resumable page plan as msync must have drained its mapped writes.
        #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
        if let Some(file) = &open.host_file {
            return file.sync(data_only);
        }
        let n = node.state.read_for_io()?;
        let linked = n.links != 0;
        let filesystem = open
            .mount_resource
            .get()
            .map_or(v.fs, |mount| &mount.fs)
            .clone();
        drop(n);
        if linked || self.checkpointed {
            filesystem.borrow_for_io()?.sync_metadata_cursor(
                data_only,
                node,
                &mut self.checkpointed,
            )?;
        }
        Ok(())
    }
}
enum Start {
    Wait(Option<Arc<trames_memory::PageWait>>),
    Error(Errno),
}
impl Cursor {
    pub(super) fn interruptible(&self) -> bool {
        #[cfg(any(target_os = "none", test))]
        if self.issued.is_some() {
            return false;
        }
        self.progress.writing() && !self.signal
    }
    pub(super) fn progress(&self) -> usize {
        self.progress.done()
    }
    pub(super) fn file_size_signal(&self) -> bool {
        self.signal
    }
    fn begin(
        work: &mut FileWork,
        report: Option<&mut transfer_io::WriteReport>,
    ) -> core::result::Result<Self, Start> {
        let target = work.target.as_ref().unwrap();
        let (explicit, requested_sync) = match &work.command {
            FileCommand::Write { offset, .. } => (*offset, None),
            FileCommand::WriteSync {
                offset, data_only, ..
            } => (*offset, Some(*data_only)),
            _ => unreachable!("regular write cursor"),
        };
        let node = target.0.open.node.as_ref().unwrap();
        let node = match node.state.read_for_cursor() {
            Ok(node) => node,
            Err(wait) => return Err(Start::Wait(Some(trames_memory::PageWait::resource(wait)))),
        };
        let Content::File(data) = &node.content else {
            return Err(Start::Error(Errno(22)));
        };
        let lease = match data.begin_transaction() {
            Ok(Ok(lease)) => lease,
            Ok(Err(wait)) => {
                return Err(Start::Wait(Some(trames_memory::PageWait::resource(wait))))
            }
            Err(error) => return Err(Start::Error(error)),
        };
        let position = if explicit.is_none() {
            match Position::begin(target.0.clone()) {
                Ok(position) => Some(position),
                Err(Errno(11)) => return Err(Start::Wait(None)),
                Err(error) => return Err(Start::Error(error)),
            }
        } else {
            None
        };
        let range_offset = explicit.unwrap_or_else(|| position.as_ref().unwrap().original);
        let flags = target.0.open.flags.get();
        let append_eof = (flags & O_APPEND != 0).then(|| data.len());
        let sync = fd_status::write_sync(flags, requested_sync).map(Sync::new);
        let bytes = match &mut work.command {
            FileCommand::Write { bytes, .. } | FileCommand::WriteSync { bytes, .. } => bytes,
            _ => unreachable!(),
        };
        if let Some(tail) = &work.copy_tail {
            let offset = append_eof.unwrap_or(range_offset);
            if !bytes.is_empty()
                && offset == data.len()
                && tail.from.checked_add(bytes.len() as u64) == Some(offset)
                && tail.count > bytes.len()
            {
                *bytes = repeat_tail(bytes, tail.count);
            }
            if let Some(report) = report {
                report.offered = bytes.len().min(storage::MAX_TRANSFER);
            }
        }
        Ok(Self {
            lease,
            position,
            #[cfg(any(target_os = "none", test))]
            issued: None,
            #[cfg(any(target_os = "none", test))]
            notice: None,
            progress: WriteProgress::new(
                range_offset,
                bytes.len().min(crate::MAX_FILE_WRITE),
                work.context.limit(),
                append_eof,
            ),
            sync,
            signal: false,
        })
    }
    fn finish_data(&mut self) {
        self.progress.finish_data(self.sync.is_some());
        self.lease.take();
        #[cfg(any(target_os = "none", test))]
        notify_write(self.notice.take(), self.progress.done() != 0);
    }
}
impl FileWork {
    pub(crate) fn copy_tail(mut self, from: u64, count: usize) -> Self {
        self.copy_tail = Some(CopyTail { from, count });
        self
    }
    pub(crate) fn cancelled_write_progress(&self) -> usize {
        self.write.as_ref().map_or(0, |cursor| {
            let count = cursor.progress.visible_prefix();
            #[cfg(any(target_os = "none", test))]
            if let Some(issued) = &cursor.issued {
                return count + issued.request.confirmed();
            }
            count
        })
    }
    pub(super) fn cursor_sync(&self) -> bool {
        let valid = match self.command {
            FileCommand::Sync { .. } => true,
            FileCommand::SyncRange {
                offset,
                length,
                flags,
            } => flags != 0 && trames_kernel_files::io::sync_range(offset, length, flags).is_ok(),
            _ => false,
        };
        valid
            && self.target.as_ref().is_some_and(|target| {
                target.regular_file()
                    && !target.daemon_backed()
                    && target.status_flags() & O_PATH == 0
            })
    }
    pub(super) fn run_sync(mut self) -> FileOutcome {
        let operation = match self.command {
            FileCommand::Sync { data_only } => mapped::SyncOperation::File(data_only),
            FileCommand::SyncRange {
                offset,
                length,
                flags,
            } => mapped::SyncOperation::Range {
                offset,
                length,
                flags,
            },
            _ => unreachable!("retained file sync"),
        };
        let mut progress = Progress::resume(self.sync.take(), || Sync {
            operation,
            plan: None,
            data_done: false,
            checkpointed: false,
        });
        let scope = resource_io::Scope::enter();
        let reply = self.context.file_operation(self.exclusive, |v| {
            progress
                .current()
                .step(v, self.target.as_ref().unwrap())
                .map(|()| FileValue::Count(0))
        });
        if let Some(pending) = scope.finish() {
            self.sync = Some(progress.park());
            self.resource_wait = Some(pending.wait);
            return FileOutcome::Waiting(self);
        }
        match reply {
            Some((result, _)) => {
                FileOutcome::Complete(Self::descriptor_result(result, &mut self.command))
            }
            None => {
                self.sync = Some(progress.park());
                self.defer_operation()
            }
        }
    }
    pub(super) fn cursor_write(&self) -> bool {
        let valid = match &self.command {
            FileCommand::Write { bytes, offset } | FileCommand::WriteSync { bytes, offset, .. } => {
                !bytes.is_empty() && offset.is_none_or(|offset| offset <= i64::MAX as u64)
            }
            _ => false,
        };
        valid
            && self.target.as_ref().is_some_and(|target| {
                target.regular_file()
                    && !target.daemon_backed()
                    && fd_can_write(target.0.open.flags.get())
                    && target
                        .0
                        .open
                        .node
                        .as_ref()
                        .is_some_and(|node| node.text_users.load(Ordering::Relaxed) >= 0)
                    && target
                        .0
                        .open
                        .mount_resource
                        .get()
                        .is_none_or(|mount| !mount.readonly())
            })
    }
    pub(super) fn run_write(
        mut self,
        mut report: Option<&mut transfer_io::WriteReport>,
    ) -> FileOutcome {
        let mut state = if let Some(cursor) = self.write.take() {
            Progress::Saved(cursor)
        } else {
            match Cursor::begin(&mut self, report.as_deref_mut()) {
                Ok(cursor) => Progress::Local(cursor),
                Err(Start::Wait(wait)) => {
                    self.resource_wait = wait;
                    return FileOutcome::Waiting(self);
                }
                Err(Start::Error(error)) => return self.finish_write(Err(error), false),
            }
        };
        let target = self.target.as_ref().unwrap().clone();
        let cursor = state.current();
        #[cfg(any(target_os = "none", test))]
        if let Some(issued) = cursor.issued.take() {
            let Some(result) = issued.request.take() else {
                self.resource_wait =
                    Some(trames_memory::PageWait::resource(issued.request.clone()));
                cursor.issued = Some(issued);
                self.write = Some(state.park());
                return FileOutcome::Waiting(self);
            };
            let count = match result {
                Ok(bytes) => bytes.len(),
                Err(error) if cursor.progress.done() == 0 => {
                    return self.finish_write(Err(error), cursor.signal)
                }
                Err(_) => 0,
            };
            cursor
                .progress
                .record(count, Some(issued.offset + count as u64));
            if count != 0 {
                if let Some(report) = report.as_deref_mut() {
                    report.end = Some(cursor.progress.offset());
                }
            }
            if !issued.continues(count) {
                cursor.finish_data();
            }
        }
        if cursor.progress.writing() {
            let scope = resource_io::Scope::enter();
            let _transaction = cursor.lease.as_ref().map(FileTransactionLease::enter);
            let bytes = match &self.command {
                FileCommand::Write { bytes, .. } | FileCommand::WriteSync { bytes, .. } => bytes,
                _ => unreachable!(),
            };
            let end = core::cell::Cell::new(None);
            #[cfg(any(target_os = "none", test))]
            let issued = core::cell::Cell::new(None);
            let policy = Policy {
                #[cfg(any(target_os = "none", test))]
                issued: &issued,
                progress: &cursor.progress,
                end: &end,
            };
            let reply = self.context.file_operation(self.exclusive, |v| {
                let file = target.open_handle();
                v.file_write_description_inner::<false>(
                    &file,
                    &bytes[cursor.progress.remaining()],
                    Some(cursor.progress.offset()),
                    None,
                    (0, 0),
                    &mut 0,
                    Some(policy),
                )
                .map(|count| FileValue::Count(count as u64))
            });
            let pending = scope.finish();
            #[cfg(any(target_os = "none", test))]
            if let Some(accepted) = issued.into_inner() {
                cursor.issued = Some(accepted);
                cursor.notice = Some(target.0.open.clone());
            }
            if reply.is_none() && pending.is_none() {
                drop(_transaction);
                self.write = Some(state.park());
                return self.defer_operation();
            }
            let (result, signal) = reply.unwrap_or_else(|| {
                (
                    Ok(FileValue::Count(pending.as_ref().unwrap().progress as u64)),
                    false,
                )
            });
            cursor.signal |= signal;
            let count = match result {
                Ok(FileValue::Count(count)) => count as usize,
                Err(_) if pending.is_some() => pending.as_ref().unwrap().progress,
                Err(error) if cursor.progress.done() == 0 => {
                    return self.finish_write(Err(error), cursor.signal)
                }
                Err(_) => 0,
                _ => unreachable!("file write returns a byte count"),
            };
            cursor.progress.record(count, end.get());
            if count != 0 {
                if let Some(report) = report {
                    report.end = Some(cursor.progress.offset());
                }
            }
            drop(_transaction);
            if let Some(pending) = pending {
                self.write = Some(state.park());
                self.resource_wait = Some(pending.wait);
                return FileOutcome::Waiting(self);
            }
            cursor.finish_data();
        }
        if let Some(sync) = &mut cursor.sync {
            let scope = resource_io::Scope::enter();
            let reply = self.context.file_operation(self.exclusive, |v| {
                sync.step(v, &target).map(|()| FileValue::Count(0))
            });
            if let Some(pending) = scope.finish() {
                self.write = Some(state.park());
                self.resource_wait = Some(pending.wait);
                return FileOutcome::Waiting(self);
            }
            match reply {
                Some((Ok(_), _)) => {}
                Some((Err(error), _)) => return self.finish_write(Err(error), cursor.signal),
                None => {
                    self.write = Some(state.park());
                    return self.defer_operation();
                }
            }
            cursor.progress.synced();
        }
        let count = cursor.progress.done() as u64;
        self.finish_write(Ok(count), cursor.signal)
    }
    pub(super) fn fail_write(
        mut self,
        error: Errno,
        report: Option<&mut transfer_io::WriteReport>,
    ) -> FileOutcome {
        let cursor = self.write.as_mut().unwrap();
        if cursor.progress.done() == 0 || !cursor.progress.writing() {
            let signal = cursor.signal;
            return self.finish_write(Err(error), signal);
        }
        cursor.finish_data();
        self.run_write(report)
    }
    fn finish_write(mut self, result: Result<u64>, signal: bool) -> FileOutcome {
        let scratch = match &mut self.command {
            FileCommand::Write { bytes, .. } | FileCommand::WriteSync { bytes, .. } => {
                Some(core::mem::take(bytes))
            }
            _ => None,
        };
        FileOutcome::Complete(FileReply {
            result: result.map(FileValue::Count),
            resources: Default::default(),
            file_size_signal: signal,
            scratch,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::FileData;
    use core::sync::atomic::AtomicBool;
    use trames_memory::PageWait;
    use trames_shared::{SharedFile, SharedFileAccess, SharedFileAccounting, SharedFileCharge};

    struct Account {
        wait: Arc<PageWait>,
        boundary: usize,
        fail: AtomicBool,
    }
    struct Loan;
    impl SharedFileCharge for Loan {
        fn changed(&self) -> bool {
            true
        }
        fn commit(self: Box<Self>, _: usize) -> trames_shared::allocation::ChargePin {
            None
        }
    }
    impl SharedFileAccounting for Account {
        fn as_any(&self) -> &dyn core::any::Any {
            self
        }
        fn reserve(
            &self,
            offset: usize,
            _: usize,
            _: SharedFileAccess,
        ) -> trames_shared::io::Result<Box<dyn SharedFileCharge>> {
            if offset >= self.boundary {
                if !self.wait.ready() {
                    return Err(trames_shared::ResourcePending::io_error(self.wait.clone()));
                }
                if self.fail.load(Ordering::Relaxed) {
                    return Err(trames_shared::io::ErrorKind::PermissionDenied.into());
                }
            }
            Ok(Box::new(Loan))
        }
        fn truncate(&self, _: usize) {}
        fn write_chunk(&self, _: usize, length: usize) -> usize {
            length.min(2)
        }
    }
    fn target(v: &Vfs, fd: u32) -> FileTarget {
        v.shared_files()
            .lookup(fd)
            .unwrap()
            .unwrap()
            .file_target()
            .unwrap()
    }
    fn fixture(boundary: usize) -> (Vfs, u32, SharedFile, Arc<Account>) {
        fixture_in(Vfs::default(), boundary)
    }
    fn fixture_in(mut v: Vfs, boundary: usize) -> (Vfs, u32, SharedFile, Arc<Account>) {
        v.import_file(b"/original", b"base".to_vec()).unwrap();
        let fd = v.open_at(AT_FDCWD, b"/original", 2 | 0x400, 0).unwrap();
        v.seek(fd, 3, 0).unwrap();
        let file = SharedFile::anonymous().unwrap();
        file.write_at(0, b"base").unwrap();
        let account = Arc::new(Account {
            wait: Arc::default(),
            boundary,
            fail: AtomicBool::new(false),
        });
        file.set_accounting(account.clone()).unwrap();
        target(&v, fd)
            .0
            .open
            .node
            .as_ref()
            .unwrap()
            .borrow_mut()
            .content = Content::File(FileData::Shared(file.clone()));
        (v, fd, file, account)
    }
    fn waiting(outcome: FileOutcome) -> FileWork {
        let FileOutcome::Waiting(work) = outcome else {
            panic!("expected a retained resource wait");
        };
        assert!(work.waiting());
        assert!(!work.ready());
        assert!(!work.host_work());
        work
    }
    fn count(outcome: FileOutcome) -> u64 {
        let FileOutcome::Complete(reply) = outcome else {
            panic!("expected completed original write");
        };
        assert!(!reply.file_size_signal);
        let FileValue::Count(count) = reply.result.unwrap() else {
            panic!("expected byte count");
        };
        count
    }
    fn buffer(work: &FileWork) -> (*const u8, usize) {
        let FileCommand::Write { bytes, .. } = &work.command else {
            panic!("expected original write buffer");
        };
        (bytes.as_ptr(), bytes.len())
    }
    #[test]
    fn retained_append_keeps_buffer_position_and_inode_across_close_reuse_and_a_contender() {
        for owned in [false, true] {
            let (mut v, fd, file, account) = fixture(6);
            let original = target(&v, fd);
            let next_fd = v.open_at(AT_FDCWD, b"/original", 2 | 0x400, 0).unwrap();
            let work = FileWork::new(
                &v.path_queries(),
                original.clone(),
                FileCommand::Write {
                    bytes: b"abcd".to_vec(),
                    offset: None,
                },
            );
            let input = buffer(&work);
            assert!(work.cursor_write(), "regular retained write predicate");
            let work = waiting(work.exclusive().run());
            assert!(
                work.write.is_some(),
                "original cursor must survive suspension"
            );
            assert_eq!(
                buffer(&work),
                input,
                "parking must not remove or copy a Vec prefix"
            );
            assert_eq!(file.read_at(0, 20).unwrap(), b"baseab");
            assert_eq!(original.0.open.file_position.snapshot(), 3);
            assert!(original.0.open.file_position.busy());
            let next = target(&v, next_fd);
            let command = FileCommand::Write {
                bytes: b"next".to_vec(),
                offset: None,
            };
            let next = waiting(if owned {
                FileWork::run_owned(&mut v, next, command)
            } else {
                FileWork::run_inline(&v.path_queries(), next, command)
            });
            v.close(fd).unwrap();
            assert_eq!(v.eventfd(7, 0).unwrap(), fd);
            account.wait.finish();
            assert!(work.ready());
            assert!(
                !next.ready(),
                "an append contender waits for the original data transaction"
            );
            assert_eq!(count(work.run()), 4);
            assert_eq!(original.0.open.file_position.snapshot(), 8);
            assert!(next.ready());
            assert_eq!(count(next.run()), 4);
            assert_eq!(file.read_at(0, 20).unwrap(), b"baseabcdnext");
            assert_eq!(v.read(fd, 8).unwrap(), 7u64.to_le_bytes());
        }
    }
    #[test]
    fn interrupt_and_exit_keep_the_committed_prefix_without_replaying_it() {
        for interrupted in [false, true] {
            let (v, fd, file, _) = fixture(6);
            let original = target(&v, fd);
            let work = waiting(FileWork::run_inline(
                &v.path_queries(),
                original.clone(),
                FileCommand::Write {
                    bytes: b"abcd".to_vec(),
                    offset: None,
                },
            ));
            assert!(
                work.interruptible_wait(),
                "its own pending position must not block a resource signal"
            );
            if interrupted {
                let reply = work.interrupted();
                assert!(matches!(reply.result, Ok(FileValue::Count(2))));
                assert_eq!(reply.scratch.unwrap(), b"abcd");
            } else {
                drop(work);
            }
            assert_eq!(file.read_at(0, 20).unwrap(), b"baseab");
            assert_eq!(original.0.open.file_position.snapshot(), 6);
            assert!(!original.0.open.file_position.busy());
            assert!(
                file.begin_transaction().unwrap().is_some(),
                "cancellation releases only the original writer"
            );
        }
    }
    #[test]
    fn zero_progress_interrupt_does_not_jump_the_shared_position_to_append_eof() {
        let (v, fd, file, _) = fixture(4);
        let original = target(&v, fd);
        let work = waiting(FileWork::run_inline(
            &v.path_queries(),
            original.clone(),
            FileCommand::Write {
                bytes: b"abcd".to_vec(),
                offset: None,
            },
        ));
        assert_eq!(work.interrupted().result.err(), Some(Errno(4)));
        assert_eq!(original.0.open.file_position.snapshot(), 3);
        assert_eq!(file.read_at(0, 20).unwrap(), b"base");
    }
    #[test]
    fn explicit_append_and_a_real_error_after_the_prefix_preserve_original_position() {
        for explicit in [false, true] {
            let (mut v, fd, file, account) = fixture(6);
            let original = target(&v, fd);
            let work = waiting(FileWork::run_owned(
                &mut v,
                original.clone(),
                FileCommand::Write {
                    bytes: b"abcd".to_vec(),
                    offset: explicit.then_some(1),
                },
            ));
            account.fail.store(true, Ordering::Relaxed);
            account.wait.finish();
            assert_eq!(count(work.run()), 2);
            assert_eq!(file.read_at(0, 20).unwrap(), b"baseab");
            assert_eq!(
                original.0.open.file_position.snapshot(),
                if explicit { 3 } else { 6 }
            );
        }
    }
    #[test]
    fn sync_failure_after_resumed_append_preserves_bytes_and_rolls_back_the_original_position() {
        let directory = std::env::temp_dir().join(format!(
            "trames-cgroup-write-sync-{}-{}",
            std::process::id(),
            trames_memory::new_backing_identity()
        ));
        let v = Vfs::open_disk(&directory, Default::default()).unwrap();
        let (mut v, fd, file, account) = fixture_in(v, 6);
        let original = target(&v, fd);
        let disk = v.fs.borrow().disk.clone().unwrap();
        let work = waiting(FileWork::run_owned(
            &mut v,
            original.clone(),
            FileCommand::WriteSync {
                bytes: b"abcd".to_vec(),
                offset: None,
                data_only: false,
            },
        ));
        // Existing-file metadata now appends to the WAL instead of replacing
        // the manifest/directory. Fail that actual publication after data sync.
        disk.wal_failures.store(1, Ordering::Relaxed);
        account.wait.finish();
        let FileOutcome::Complete(reply) = work.run() else {
            panic!("resumed synchronous write must finish");
        };
        assert!(matches!(reply.result, Err(Errno(5))));
        assert_eq!(file.read_at(0, 20).unwrap(), b"baseabcd");
        assert_eq!(original.0.open.file_position.snapshot(), 3);
        assert!(!original.0.open.file_position.busy());
        assert!(
            file.begin_transaction().unwrap().is_some(),
            "sync never retains the foreground data transaction"
        );
        assert_eq!(disk.wal_failures.load(Ordering::Relaxed), 0);
        v.sync_fd(fd, false).unwrap();
        assert_eq!(original.0.open.file_position.snapshot(), 3);
        drop(reply);
        drop(original);
        drop(v);
        drop(disk);
        std::fs::remove_dir_all(directory).unwrap();
    }
    #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
    #[test]
    fn native_append_uses_the_actual_host_end_after_an_external_writer_changes_eof() {
        use trames_shared::io::Write;
        let directory = std::env::temp_dir().join(format!(
            "trames-cgroup-host-append-{}-{}",
            std::process::id(),
            trames_memory::new_backing_identity()
        ));
        std::fs::create_dir(&directory).unwrap();
        let path = directory.join("original");
        std::fs::write(&path, b"base").unwrap();
        let mut v = Vfs::default();
        v.mkdir_at(AT_FDCWD, b"/host", 0o700).unwrap();
        v.mount_host(b"/host", &directory, false).unwrap();
        let fd = v
            .open_at(AT_FDCWD, b"/host/original", 2 | 0x400, 0)
            .unwrap();
        let original = target(&v, fd);
        let mut work = FileWork::new(
            &v.path_queries(),
            original.clone(),
            FileCommand::Write {
                bytes: b"abcd".to_vec(),
                offset: None,
            },
        );
        let Ok(cursor) = Cursor::begin(&mut work, None) else {
            panic!("original append admission");
        };
        assert_eq!(cursor.progress.offset(), 4);
        work.write = Some(Box::new(cursor));
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"TAIL")
            .unwrap();
        assert_eq!(count(work.run()), 4);
        assert_eq!(std::fs::read(&path).unwrap(), b"baseTAILabcd");
        assert_eq!(original.0.open.file_position.snapshot(), 12);
        drop(original);
        drop(v);
        std::fs::remove_dir_all(directory).unwrap();
    }
    #[test]
    fn controlled_direct_io_falls_back_before_bytes_or_shared_position_are_changed() {
        use trames_memory::{CgroupMemoryTarget, MemoryCgroup};
        let mut v = Vfs::default();
        v.import_file(b"/direct", b"base".to_vec()).unwrap();
        let fd = v.open_at(AT_FDCWD, b"/direct", 2, 0).unwrap();
        let original = target(&v, fd);
        let mut epoch = FileEpoch::default();
        let direct = epoch.capture(&v, true).get(fd).unwrap();
        let actor = Arc::new(CgroupMemoryTarget::default());
        let group = MemoryCgroup::new(None);
        group.set_high(4096);
        actor.set(Some(group.clone()));
        let scope = actor.scope();
        let mut cache = DiskReadCache::default();
        assert!(direct.read_reply(1, None, &mut cache).is_none());
        assert!(direct.write(b"XX", None, &mut cache).is_none());
        assert_eq!(original.0.open.file_position.snapshot(), 0);
        assert!(!original.0.open.file_position.busy());
        assert_eq!(v.pread(fd, 4, 0).unwrap(), b"base");
        group.set_high(usize::MAX);
        assert_eq!(direct.read(1, None, &mut cache), Some(Ok(b"b".to_vec())));
        assert_eq!(original.0.open.file_position.snapshot(), 1);
        drop(scope);
    }
    fn transfer_count(outcome: FileOutcome) -> u64 {
        let FileOutcome::Complete(reply) = outcome else {
            panic!("accepted transfer must complete");
        };
        assert!(!reply.file_size_signal);
        let FileValue::Transfer { count, .. } = reply.result.unwrap() else {
            panic!("transfer count");
        };
        count
    }
    #[test]
    fn resident_data_uses_only_the_accepted_file_and_credential_identity() {
        let mut v = Vfs::default();
        v.credentials.groups = vec![7, 11, 13];
        v.import_file(b"/source", b"known".to_vec()).unwrap();
        v.import_file(b"/destination", Vec::new()).unwrap();
        let r = v.open_at(AT_FDCWD, b"/source", 0, 0).unwrap();
        let w = v.open_at(AT_FDCWD, b"/destination", 2, 0).unwrap();
        let source = target(&v, r);
        let dest = target(&v, w);
        let read = FileWork::from_vfs(
            &v,
            source.clone(),
            FileCommand::Read {
                count: 1,
                offset: Some(0),
            },
        );
        assert!(read.context.resolver().is_none());
        assert!(!read.host_work());
        let accepted_groups = v.credentials.groups.as_ptr();
        v.credentials.groups.clear();
        read.context
            .file_operation(false, |data| {
                assert_eq!(data.credentials.groups.as_ptr(), accepted_groups);
                assert_eq!(data.credentials.groups, [7, 11, 13]);
                Ok(FileValue::Count(0))
            })
            .unwrap()
            .0
            .unwrap();
        drop(read);
        let paths = v.path_queries();
        for n in [0, 1] {
            let copy = FileWork::new(
                &paths,
                dest.clone(),
                FileCommand::Copy {
                    input: source.clone(),
                    transfer: FileCopy::new(Some(0), Some(0), n, true),
                },
            );
            assert!(copy.context.resolver().is_none());
            assert!(!copy.host_work());
            assert_eq!(transfer_count(copy.run()), n);
        }
        assert_eq!(v.pread(w, 1, 0).unwrap(), b"k");
    }

    #[test]
    fn transfer_copyout_owns_each_accepted_description_once() {
        for owner in [false, true] {
            let mut v = Vfs::default();
            let input = v.memfd_create(b"input", 0).unwrap();
            let output = v.memfd_create(b"output", 0).unwrap();
            v.write(input, b"abc").unwrap();
            let source = target(&v, input);
            let dest = target(&v, output);
            let in_open = Arc::downgrade(&source.0.open);
            let out_open = Arc::downgrade(&dest.0.open);
            let command = FileCommand::Copy {
                input: source,
                transfer: FileCopy::new(Some(0), Some(0), 2, true),
            };
            assert!(command.transfer_io(|_| ()).is_none());
            let outcome = if owner {
                FileWork::run_owned(&mut v, dest, command)
            } else {
                FileWork::run_inline(&v.path_queries(), dest, command)
            };
            let FileOutcome::Complete(reply) = outcome else {
                panic!("resident copy suspended")
            };
            assert!(matches!(
                reply.result,
                Ok(FileValue::Transfer {
                    count: 2,
                    from: 2,
                    to: Some(2)
                })
            ));
            assert_eq!(v.pread(output, 2, 0).unwrap(), b"ab");
            v.close(input).unwrap();
            v.close(output).unwrap();
            assert_eq!((in_open.strong_count(), out_open.strong_count()), (1, 1));
            drop(reply.resources);
            assert_eq!((in_open.strong_count(), out_open.strong_count()), (0, 0));
        }
    }

    #[test]
    fn copy_keeps_original_input_and_fd_identity_without_freezing_either_shared_position() {
        for explicit in [false, true] {
            let (mut v, _, file, account) = fixture(2);
            v.import_file(b"/source", b"abcd".to_vec()).unwrap();
            let input = v.open_at(AT_FDCWD, b"/source", 2, 0).unwrap();
            let output = v.open_at(AT_FDCWD, b"/original", 2, 0).unwrap();
            let source = target(&v, input);
            let dest = target(&v, output);
            let transfer = FileCopy::new(explicit.then_some(0), explicit.then_some(0), 4, true);
            let FileOutcome::Waiting(work) = FileWork::run_owned(
                &mut v,
                dest.clone(),
                FileCommand::Copy {
                    input: source.clone(),
                    transfer,
                },
            ) else {
                panic!("copy retains partial output");
            };
            assert_eq!(file.read_at(0, 4).unwrap(), b"abse");
            assert!(!source.0.open.file_position.busy());
            assert!(!dest.0.open.file_position.busy());
            assert_eq!(v.seek(input, 3, 0), Ok(3));
            assert_eq!(v.seek(output, 3, 0), Ok(3));
            v.pwrite(input, b"wxyz", 0).unwrap();
            v.close(input).unwrap();
            assert_eq!(v.eventfd(17, 0).unwrap(), input);
            v.close(output).unwrap();
            assert_eq!(v.eventfd(19, 0).unwrap(), output);
            account.wait.finish();
            assert_eq!(transfer_count(work.run()), 4);
            assert_eq!(
                file.read_at(0, 4).unwrap(),
                b"abcd",
                "an accepted input is not re-read after the wait"
            );
            assert_eq!(
                source.0.open.file_position.snapshot(),
                if explicit { 3 } else { 4 }
            );
            assert_eq!(
                dest.0.open.file_position.snapshot(),
                if explicit { 3 } else { 4 }
            );
            assert!(!source.0.open.file_position.busy());
            assert!(!dest.0.open.file_position.busy());
            assert_eq!(v.read(input, 8).unwrap(), 17u64.to_le_bytes());
            assert_eq!(v.read(output, 8).unwrap(), 19u64.to_le_bytes());
        }
    }
    #[test]
    fn cancelled_copy_publishes_only_its_committed_prefix_even_with_an_external_request_snapshot() {
        let (mut v, _, file, _) = fixture(2);
        v.import_file(b"/source", b"abcd".to_vec()).unwrap();
        let input = v.open_at(AT_FDCWD, b"/source", 0, 0).unwrap();
        let output = v.open_at(AT_FDCWD, b"/original", 2, 0).unwrap();
        let source = target(&v, input);
        let dest = target(&v, output);
        let transfer = FileCopy::new(None, None, 4, true);
        let FileOutcome::Waiting(work) = FileWork::run_owned(
            &mut v,
            dest.clone(),
            FileCommand::Copy {
                input: source.clone(),
                transfer,
            },
        ) else {
            panic!("copy output wait");
        };
        drop(work);
        assert_eq!(file.read_at(0, 4).unwrap(), b"abse");
        assert_eq!(source.0.open.file_position.snapshot(), 2);
        assert_eq!(dest.0.open.file_position.snapshot(), 2);
        assert!(!source.0.open.file_position.busy());
        assert!(!dest.0.open.file_position.busy());
        assert!(file.begin_transaction().unwrap().is_some());
    }
    #[test]
    fn pipe_to_file_wait_keeps_the_prefix_and_cancel_or_short_write_consumes_it_once() {
        for completion in [0, 1, 2] {
            let (mut v, _, file, account) = fixture(2);
            let [input, producer] = v.pipe(O_NONBLOCK).unwrap();
            v.write(producer, b"abcdef").unwrap();
            let output = v.open_at(AT_FDCWD, b"/original", 2, 0).unwrap();
            let dest = target(&v, output);
            let source = v.shared_files().lookup(input).unwrap().unwrap();
            let transfer = StreamTransfer::new(source, dest.0.clone(), None, None, 4, true, 0);
            let FileOutcome::Waiting(work) =
                FileWork::run_owned(&mut v, dest.clone(), FileCommand::Transfer(transfer))
            else {
                panic!("splice output wait");
            };
            assert_eq!(
                v.read(input, 8),
                Err(Errno(11)),
                "the original pipe prefix remains reserved"
            );
            if completion == 0 {
                drop(work);
            } else {
                account.fail.store(completion == 2, Ordering::Relaxed);
                account.wait.finish();
                assert_eq!(
                    transfer_count(work.run()),
                    if completion == 1 { 4 } else { 2 }
                );
            }
            assert_eq!(
                v.read(input, 8).unwrap(),
                if completion == 1 {
                    b"ef".as_slice()
                } else {
                    b"cdef".as_slice()
                }
            );
            assert_eq!(
                file.read_at(0, 4).unwrap(),
                if completion == 1 {
                    b"abcd".as_slice()
                } else {
                    b"abse".as_slice()
                }
            );
            assert_eq!(
                dest.0.open.file_position.snapshot(),
                if completion == 1 { 4 } else { 2 }
            );
            assert_eq!(
                v.read(input, 8),
                Err(Errno(11)),
                "retiring the cursor cannot consume the prefix twice"
            );
        }
    }
    #[test]
    fn forward_self_sendfile_keeps_the_original_repeat_tail_and_actual_output_end() {
        let mut v = Vfs::default();
        v.import_file(b"/self", b"abc".to_vec()).unwrap();
        let fd = v.open_at(AT_FDCWD, b"/self", 2, 0).unwrap();
        v.seek(fd, 3, 0).unwrap();
        let original = target(&v, fd);
        let transfer = FileCopy::new(Some(0), None, 9, false);
        assert_eq!(
            transfer_count(FileWork::run_owned(
                &mut v,
                original.clone(),
                FileCommand::Copy {
                    input: original.clone(),
                    transfer
                }
            )),
            9
        );
        assert_eq!(v.pread(fd, 20, 0).unwrap(), b"abcabcabcabc");
        assert_eq!(original.0.open.file_position.snapshot(), 12);
    }
}
