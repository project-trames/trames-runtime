// SPDX-License-Identifier: GPL-3.0-or-later
//! Capture each VFS resource wait at its original operation boundary.
use super::*;
use trames_kernel_files::staging::{self, Completion, Pending};

// The unpublished file is the only owner of this stream. Keep the original
// writable description through partial writes, waits and the final sync.
// Publishing the file must not pin a native handle for the inode lifetime.
struct File {
    _lease: Option<storage::DiskLease>,
    data: Arc<file_data::PlainFile>,
}
type Wait = Arc<trames_memory::PageWait>;
struct Provider<'a>(&'a FsHandle, u64, &'a RefCell<storage::Creation>);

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
        capture(|| {
            let storage::FileData::Plain(data) =
                Vfs::filesystem_empty_data(&mut self.0.borrow_mut(), &mut self.2.borrow_mut())?
            else {
                return Err(Errno(5));
            };
            data.prepare_import(self.1)?;
            Ok(File {
                _lease: data.private_lease(true)?,
                data,
            })
        })
    }
    fn read(&self, reader: &mut R, buf: &mut [u8]) -> Completion<usize, Wait> {
        capture(|| reader.read(buf).map_err(storage::host_errno))
    }
    fn write(&self, file: &File, offset: u64, bytes: &[u8]) -> Completion<usize, Wait> {
        capture(|| file.data.write_at(offset, bytes))
    }
    fn sync(&self, file: &File) -> Completion<(), Wait> {
        capture(|| file.data.sync(false))
    }
}
pub(crate) struct StagedImport<R> {
    work: staging::StagedImport<R, File, Wait>,
    pub(super) expected: Option<u64>,
    creation: RefCell<storage::Creation>,
}
impl<R: Read> StagedImport<R> {
    pub(crate) fn new(reader: R) -> Self {
        Self {
            work: staging::StagedImport::new(reader),
            expected: None,
            creation: Default::default(),
        }
    }
    pub(crate) fn wait(&self) -> Option<&Wait> {
        self.work.wait()
    }
    pub(crate) fn file(&self) -> storage::FileData {
        storage::FileData::Plain(self.work.file().data.clone())
    }
    pub(crate) fn bytes(&self) -> u64 {
        self.work.bytes()
    }
    pub(crate) fn discard(&mut self) {
        *self.creation.get_mut() = Default::default();
        self.work.discard()
    }
    pub(crate) fn run(&mut self, fs: &FsHandle, cancelled: &impl Fn() -> bool) -> Result<bool> {
        let complete = self.work.run(
            &Provider(fs, self.expected.unwrap_or(0), &self.creation),
            cancelled,
        )?;
        if complete && self.expected.is_some_and(|size| size != self.work.bytes()) {
            // A short indexed read cannot publish an incomplete inode.
            return Err(Errno(5));
        }
        Ok(complete)
    }
}
