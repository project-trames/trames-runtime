// SPDX-License-Identifier: GPL-3.0-or-later
//! Capture each VFS resource wait at its original operation boundary.
use super::*;
use trames_kernel_files::staging::{self, Completion, Pending};

type File = Arc<file_data::PlainFile>;
type Wait = Arc<trames_memory::PageWait>;
struct Provider<'a>(&'a Vfs, u64);

fn capture<T>(operation: impl FnOnce() -> Result<T>) -> Completion<T, Wait> {
    let scope = resource_io::Scope::enter();
    let result = operation();
    let pending = scope.finish().map(|p| Pending {
        wait: p.wait,
        progress: p.progress,
    });
    (result, pending)
}
impl<R: Read> staging::Backend<R, File, Wait> for Provider<'_> {
    fn ready(&self, wait: &Wait) -> bool {
        wait.ready()
    }
    fn create(&self) -> Completion<File, Wait> {
        let (result, pending) = capture(|| {
            let data = self.0.empty_data()?;
            if let storage::FileData::Plain(file) = &data {
                file.prepare_import(self.1)?;
            }
            Ok(data)
        });
        match result {
            Ok(storage::FileData::Plain(file)) => (Ok(file), pending),
            Ok(_) => (Err(Errno(5)), None),
            Err(error) => (Err(error), pending),
        }
    }
    fn read(&self, reader: &mut R, buf: &mut [u8]) -> Completion<usize, Wait> {
        capture(|| reader.read(buf).map_err(storage::host_errno))
    }
    fn write(&self, file: &File, offset: u64, bytes: &[u8]) -> Completion<usize, Wait> {
        capture(|| file.write_at(offset, bytes))
    }
    fn sync(&self, file: &File) -> Completion<(), Wait> {
        capture(|| file.sync(false))
    }
}
pub(crate) struct StagedImport<R> {
    work: staging::StagedImport<R, File, Wait>,
    pub(super) expected: Option<u64>,
}
impl<R: Read> StagedImport<R> {
    pub(crate) fn new(reader: R) -> Self {
        Self {
            work: staging::StagedImport::new(reader),
            expected: None,
        }
    }
    pub(crate) fn wait(&self) -> Option<&Wait> {
        self.work.wait()
    }
    pub(crate) fn file(&self) -> storage::FileData {
        storage::FileData::Plain(self.work.file().clone())
    }
    pub(crate) fn bytes(&self) -> u64 {
        self.work.bytes()
    }
    pub(crate) fn discard(&mut self) {
        self.work.discard()
    }
    pub(crate) fn run(&mut self, view: &Vfs, cancelled: &impl Fn() -> bool) -> Result<bool> {
        let complete = self
            .work
            .run(&Provider(view, self.expected.unwrap_or(0)), cancelled)?;
        if complete && self.expected.is_some_and(|size| size != self.work.bytes()) {
            // A short indexed read cannot publish an incomplete inode.
            return Err(Errno(5));
        }
        Ok(complete)
    }
}
