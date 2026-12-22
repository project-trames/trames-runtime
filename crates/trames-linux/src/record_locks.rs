// SPDX-License-Identifier: GPL-3.0-or-later
//! LP64 POSIX and OFD record locks. fdget precedes the input copy. A successful
//! query freezes its result before the first byte is returned to userspace.
use trames_kernel::{
    files::locks::abi,
    user_access::{Cursor, Failure},
};
use trames_memory::{CpuMemory, PageFault};
use trames_vfs::{Errno, RecordFile, RecordLockRequest};
#[cfg(test)]
use {crate::Linux, trames_shared::prelude::*};

type Result<T> = core::result::Result<T, Errno>;

pub(crate) struct Call {
    file: RecordFile,
    bytes: [u8; 32],
    cursor: Cursor,
    reporting: bool,
}

fn error(e: Errno) -> Failure<PageFault> {
    Failure::Error(e.0)
}

impl Call {
    pub(crate) fn new(file: RecordFile) -> Self {
        Self {
            file,
            bytes: [0; 32],
            cursor: Cursor::default(),
            reporting: false,
        }
    }

    /// The saved syscall owns the command and user address. Only SETLKW may
    /// hand a request to the lock waiter. No range has been set on a page wait.
    pub(crate) fn progress(
        &mut self,
        command: u64,
        address: u64,
        memory: &mut impl CpuMemory,
    ) -> core::result::Result<Option<RecordLockRequest>, Failure<PageFault>> {
        if !self.reporting {
            if self.file.flags() & trames_vfs::O_PATH != 0 {
                return Err(Failure::Error(9));
            }
            self.cursor.copy_from(memory, address, &mut self.bytes)?;
            let input = abi::decode(&self.bytes);
            let query = matches!(command, 5 | 36);
            // Only POSIX GETLK rejects F_UNLCK before range conversion.
            if command == 5 && input.kind > 1 {
                return Err(Failure::Error(22));
            }
            let mut requested = self
                .file
                .normalize(input.kind, input.whence, input.start, input.length)
                .map_err(error)?;
            if command >= 36 {
                if input.pid != 0 {
                    // fcntl_setlk checks f_mode before the OFD pid.
                    return Err(Failure::Error(
                        if !query && !requested.permitted(self.file.flags()) {
                            9
                        } else {
                            22
                        },
                    ));
                }
                requested = self.file.ofd(requested).map_err(error)?;
            }
            if matches!(command, 7 | 38) {
                return self.file.request(requested).map(Some).map_err(error);
            }
            if !query {
                self.file.set(requested).map_err(error)?;
                return Ok(None);
            }
            let conflict = self.file.conflict(requested).map_err(error)?;
            abi::report(&mut self.bytes, conflict, |owner| {
                self.file.visible_pid(owner)
            });
            self.reporting = true;
        }
        self.cursor.copy_to(memory, address, &self.bytes)?;
        Ok(None)
    }

    // The synchronous embedding has no page waiter. The Session executor
    // retains the call and uses progress() until the copy actually completes.
    pub(crate) fn synchronous(
        mut self,
        command: u64,
        address: u64,
        memory: &mut impl CpuMemory,
    ) -> Result<Option<RecordLockRequest>> {
        self.progress(command, address, memory)
            .map_err(|e| match e {
                Failure::Page(_) => Errno(14),
                Failure::Error(code) => Errno(code),
            })
    }
}

pub(crate) fn control(
    file: RecordFile,
    command: u64,
    address: u64,
    memory: &mut impl CpuMemory,
) -> Result<u64> {
    if let Some(request) = Call::new(file).synchronous(command, address, memory)? {
        request.try_lock()?;
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use trames_memory::{Memory, Permissions, PAGE_SIZE};
    use trames_vfs::{FileEpoch, AT_FDCWD, O_PATH};

    fn memory() -> Memory {
        let mut memory = Memory::new(8 * PAGE_SIZE as usize);
        memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        memory
    }
    fn flock(kind: u16, whence: u16, start: i64, length: i64) -> [u8; 32] {
        let mut bytes = [0x5a; 32];
        bytes[..2].copy_from_slice(&kind.to_le_bytes());
        bytes[2..4].copy_from_slice(&whence.to_le_bytes());
        bytes[8..16].copy_from_slice(&start.to_le_bytes());
        bytes[16..24].copy_from_slice(&length.to_le_bytes());
        bytes
    }
    #[test]
    fn maximum_byte_ofd_conflict_reports_eof_and_no_process_owner() {
        let mut linux = Linux::new(0x8000);
        let a = linux.vfs.open_at(AT_FDCWD, b"/locks", 0x42, 0o600).unwrap();
        let b = linux.vfs.open_at(AT_FDCWD, b"/locks", 2, 0).unwrap();
        let mut m = memory();
        let mut request = flock(1, 0, i64::MAX, 1);
        request[24..28].fill(0);
        m.write_array(0x1000, request).unwrap();
        let file = linux.vfs.record_file(a).unwrap();
        control(file, 37, 0x1000, &mut m).unwrap();
        let mut epoch = FileEpoch::default();
        let direct = crate::DirectSyscalls::new(linux.vfs.direct_descriptors())
            .with_files(epoch.capture(&linux.vfs, true))
            .with_lock_context(linux.vfs.record_lock_context(1));
        for command in [5, 36] {
            let mut query = flock(1, 0, 0, 0);
            query[24..28].fill(0);
            m.write_array(0x1000, query).unwrap();
            assert_eq!(
                direct.invoke_file(25, [b as u64, command, 0x1000, 0, 0, 0], &mut m),
                Some(Ok(0))
            );
            let result = m.read_array::<32>(0x1000).unwrap();
            assert_eq!(&result[8..16], &i64::MAX.to_le_bytes());
            assert_eq!(&result[16..24], &[0; 8]);
            assert_eq!(&result[24..28], &(-1i32).to_le_bytes());
        }
        epoch.finish();
    }
    #[test]
    fn owner_and_worker_share_flock_abi_access_errors_and_range_rules() {
        for (command, kind, whence, start, length, expected) in [
            (6, 1, 0, 4, 8, Ok(0)),
            (6, 0, 2, -4, -8, Ok(0)),
            (5, 1, 1, 0, 0, Ok(0)),
            (5, 2, 0, 0, 0, Err(Errno(22))),
            (6, 1, 0, -1, 0, Err(Errno(22))),
            (6, 1, 0, -4, 1, Err(Errno(22))),
            (6, 1, 2, i64::MAX - 23, -1, Err(Errno(75))),
            (6, 1, 0, i64::MAX, 2, Err(Errno(75))),
            (6, 1, 3, 0, 0, Err(Errno(22))),
            (6, 3, 0, 0, 0, Err(Errno(22))),
        ] {
            let mut outputs = Vec::new();
            for worker in [false, true] {
                let mut linux = Linux::new(0x8000);
                linux.vfs.import_file(b"/data", vec![0; 24]).unwrap();
                let fd = linux.vfs.open_at(AT_FDCWD, b"/data", 2, 0).unwrap();
                let mut m = memory();
                m.write_array(0x1000, flock(kind, whence, start, length))
                    .unwrap();
                let mut epoch = FileEpoch::default();
                let direct = crate::DirectSyscalls::new(linux.vfs.direct_descriptors())
                    .with_files(epoch.capture(&linux.vfs, true))
                    .with_lock_context(linux.vfs.record_lock_context(1));
                let result = if worker {
                    let mut registry = trames_memory::parallel::Registry::default();
                    let mut view = m.parallel_view(&mut registry).unwrap();
                    let result = direct
                        .invoke_file(25, [fd as u64, command, 0x1000, 0, 0, 0], &mut view)
                        .unwrap();
                    drop(view);
                    m.publish_joined().unwrap();
                    result
                } else {
                    control(linux.vfs.record_file(fd).unwrap(), command, 0x1000, &mut m)
                };
                assert_eq!(result, expected);
                outputs.push(m.read_array::<32>(0x1000).unwrap());
                epoch.finish();
            }
            assert_eq!(outputs[0], outputs[1]);
        }
    }
    #[test]
    fn worker_conflict_pid_and_faults_match_owner_without_partial_effects() {
        let mut linux = Linux::new(0x8000);
        let fd = linux.vfs.open_at(AT_FDCWD, b"/data", 0x42, 0o600).unwrap();
        let read_only = linux.vfs.open_at(AT_FDCWD, b"/data", 0, 0).unwrap();
        let path = linux.vfs.open_at(AT_FDCWD, b"/data", O_PATH, 0).unwrap();
        let mut epoch = FileEpoch::default();
        let direct = crate::DirectSyscalls::new(linux.vfs.direct_descriptors())
            .with_files(epoch.capture(&linux.vfs, true))
            .with_lock_context(linux.vfs.record_lock_context(2));
        let request = linux.vfs.normalize_lock(fd, 1, 0, 4, 8).unwrap();
        linux.vfs.record_lock_set(fd, request).unwrap();
        let mut m = memory();
        m.write_array(0x1000, flock(1, 0, 4, 8)).unwrap();
        assert_eq!(
            direct.invoke_file(25, [fd as u64, 5, 0x1000, 0, 0, 0], &mut m),
            Some(Ok(0))
        );
        let bytes = m.read_array::<32>(0x1000).unwrap();
        assert_eq!(u32::from_le_bytes(bytes[24..28].try_into().unwrap()), 1);
        assert_eq!(&bytes[4..8], &[0x5a; 4]);
        assert_eq!(&bytes[28..32], &[0x5a; 4]);
        assert_eq!(
            direct.invoke_file(25, [fd as u64, 6, 0x1000, 0, 0, 0], &mut m),
            Some(Err(Errno(11)))
        );
        assert_eq!(
            direct.invoke_file(25, [read_only as u64, 6, 0x1000, 0, 0, 0], &mut m),
            Some(Err(Errno(9)))
        );
        for command in [5, 6, 7, 36, 37, 38] {
            // A page can block any lock command. Only SETLKW waits on EAGAIN.
            assert!(direct.supports_call(25, [fd as u64, command, 0x1000, 0, 0, 0]));
        }
        for command in [5, 6, 36, 37] {
            assert_eq!(
                direct.invoke_file(25, [fd as u64, command, 0x1ff0, 0, 0, 0], &mut m),
                Some(Err(Errno(14)))
            );
            assert_eq!(
                direct.invoke_file(25, [path as u64, command, 0x2000, 0, 0, 0], &mut m),
                Some(Err(Errno(9)))
            );
        }
        assert_eq!(
            direct.invoke_file(25, [fd as u64, 7, 0x1000, 0, 0, 0], &mut m),
            None
        );
        assert!(direct.supports_call(25, [fd as u64, 7, 0, 0, 0, 0]));
        struct Wake;
        impl trames_vfs::IoWake for Wake {
            fn wake_io(&self, _: &alloc::sync::Arc<trames_vfs::IoSignal>) {}
        }
        let target: alloc::sync::Arc<dyn trames_vfs::IoWake> = alloc::sync::Arc::new(Wake);
        assert!(matches!(
            direct.start(
                25,
                [fd as u64, 7, 0, 0, 0, 0],
                &mut m,
                2,
                &alloc::sync::Arc::downgrade(&target),
                None
            ),
            Some(crate::IoAttempt::Complete(Err(Errno(14))))
        ));
        let Some(crate::IoAttempt::Blocked(wait)) = direct.start(
            25,
            [fd as u64, 7, 0x1000, 0, 0, 0],
            &mut m,
            2,
            &alloc::sync::Arc::downgrade(&target),
            None,
        ) else {
            panic!("the original conflicting lock must park")
        };
        assert!(wait.record_request().is_some());
        drop(wait);
        let missing = crate::DirectSyscalls::default()
            .with_resources(linux.vfs.descriptor_factory())
            .with_lock_context(Default::default());
        assert!(!missing.supports_call(25, [fd as u64, 7, 0x1000, 0, 0, 0]));
        assert!(missing
            .start(
                25,
                [fd as u64, 7, 0x1000, 0, 0, 0],
                &mut m,
                2,
                &alloc::sync::Arc::downgrade(&target),
                None
            )
            .is_none());
        assert_eq!(
            linux
                .vfs
                .record_lock_conflict(
                    fd,
                    trames_vfs::RecordLock {
                        owner: 2,
                        ..request
                    }
                )
                .unwrap(),
            Some(request)
        );
        epoch.finish();
    }
}
