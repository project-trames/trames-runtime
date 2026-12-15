// SPDX-License-Identifier: GPL-3.0-or-later
//! Capture each VFS resource wait at its original operation boundary.
use super::*;
use trames_kernel_files::staging::{self, Completion, Pending};

type File = Arc<file_data::PlainFile>;
type Wait = Arc<trames_memory::PageWait>;
struct Provider<'a>(&'a Vfs);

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
        let (result, pending) = capture(|| self.0.empty_data());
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
pub(crate) struct StagedImport<R>(staging::StagedImport<R, File, Wait>);
impl<R: Read> StagedImport<R> {
    pub(crate) fn new(reader: R) -> Self {
        Self(staging::StagedImport::new(reader))
    }
    pub(crate) fn wait(&self) -> Option<&Wait> {
        self.0.wait()
    }
    pub(crate) fn file(&self) -> storage::FileData {
        storage::FileData::Plain(self.0.file().clone())
    }
    pub(crate) fn bytes(&self) -> u64 {
        self.0.bytes()
    }
    pub(crate) fn discard(&mut self) {
        self.0.discard()
    }
    pub(crate) fn run(&mut self, view: &Vfs, cancelled: &impl Fn() -> bool) -> Result<bool> {
        self.0.run(&Provider(view), cancelled)
    }
}
