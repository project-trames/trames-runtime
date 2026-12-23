// SPDX-License-Identifier: GPL-3.0-or-later
//! Original resources retained through guest output, without a Files backref.
use super::*;
use alloc::rc::Rc;
use core::marker::PhantomData;
#[cfg(test)]
#[path = "output_resources_tests.rs"]
mod tests;

type Leases = Vec<Box<dyn Send>>;
trames_shared::thread_local! {
    static OUTPUT: RefCell<Option<Leases>> = const { RefCell::new(None) };
}
/// The existing caller collects only the resources it actually resolves. The
/// frame never crosses a suspension; completed leases themselves are movable.
pub(crate) struct OutputScope {
    previous: Option<Leases>,
    _thread: PhantomData<Rc<()>>,
}
impl OutputScope {
    pub fn enter() -> Self {
        Self {
            previous: OUTPUT.with(|output| output.replace(Some(Vec::new()))),
            _thread: PhantomData,
        }
    }
    pub fn finish(self) -> FileResources {
        let leases = OUTPUT.with(|output| output.borrow_mut().take()).unwrap();
        if leases.is_empty() {
            FileResources::default()
        } else {
            FileResources::default().context(leases)
        }
    }
    pub fn retain<T: Send + 'static>(resource: impl FnOnce() -> T) {
        OUTPUT.with(|output| {
            if let Some(leases) = &mut *output.borrow_mut() {
                leases.push(Box::new(resource()));
            }
        });
    }
    pub fn path(path: &ResolvedPath) {
        Self::retain(|| {
            (
                path.clone(),
                path.mount
                    .as_ref()
                    .map(|mount| mounts::MountUse::new(mount.identity.clone())),
            )
        });
    }
}
impl Drop for OutputScope {
    fn drop(&mut self) {
        let retired = OUTPUT.with(|output| output.replace(self.previous.take()));
        // Resource destructors may enter file operations, so no TLS borrow
        // remains while releasing a cancelled or failed operation's graph.
        drop(retired);
    }
}

/// Returning read/link/xattr bytes does not finish a syscall whose destination
/// page is waiting. Hold its OFD/path until copyout finishes or drops. stat and
/// statfs have already released their source after taking a metadata snapshot.
/// The common FD case is inline; cold pathname calls may retain their accepted
/// graph, without retaining the whole VFS, Files, active work or layout lock.
#[derive(Default)]
pub struct FileResources(Option<Retained>);
enum Retained {
    Files {
        _file: SharedFd,
        _other: Option<SharedFd>,
    },
    Context {
        _context: Box<dyn Send>,
    },
}
impl FileResources {
    pub(crate) fn append(self, other: Self) -> Self {
        match (self.0, other.0) {
            (None, value) | (value, None) => Self(value),
            (Some(a), Some(b)) => Self::default().context((a, b)),
        }
    }
    pub fn file(target: &FileTarget) -> Self {
        Self::descriptions(target.0.clone(), None)
    }
    pub(crate) fn descriptions(file: SharedFd, other: Option<SharedFd>) -> Self {
        Self(Some(Retained::Files {
            _file: file,
            _other: other,
        }))
    }
    pub(crate) fn context<T: Send + 'static>(self, context: T) -> Self {
        let kept: Box<dyn Send> = match self.0 {
            Some(previous) => Box::new((previous, context)),
            None => Box::new(context),
        };
        Self(Some(Retained::Context { _context: kept }))
    }
    pub(crate) fn retain_file(&mut self, original: Option<SharedFd>) {
        if let Some(file) = original {
            *self = core::mem::take(self).append(Self::descriptions(file, None));
        }
    }
    pub(crate) fn needed(result: &Result<FileValue>) -> bool {
        matches!(result, Ok(FileValue::Bytes(bytes)) if !bytes.is_empty())
            || matches!(result, Ok(FileValue::Read(reply)) if reply.needs_file())
            || matches!(result, Ok(FileValue::Transfer { .. }))
    }
}
impl FileReply {
    /// Owner fallbacks use the same resolved-resource collection as FileWork.
    pub fn capture(operation: impl FnOnce() -> Result<FileValue>) -> Self {
        Self::capture_optional(|| Some(operation())).unwrap()
    }
    pub fn capture_optional(operation: impl FnOnce() -> Option<Result<FileValue>>) -> Option<Self> {
        let scope = OutputScope::enter();
        let result = operation()?;
        Some(
            Self {
                result,
                resources: FileResources::default(),
                file_size_signal: false,
                scratch: None,
            }
            .retain_output(scope.finish()),
        )
    }
    pub(crate) fn retain_output(mut self, resources: FileResources) -> Self {
        if FileResources::needed(&self.result) {
            self.resources = self.resources.append(resources);
        }
        self
    }
    pub(crate) fn retain_file(mut self, file: Option<SharedFd>) -> Self {
        if FileResources::needed(&self.result) {
            self.resources.retain_file(file);
        }
        self
    }
}
impl FileOutcome {
    pub(crate) fn retain_output(self, resources: FileResources) -> Self {
        match self {
            Self::Complete(reply) => Self::Complete(reply.retain_output(resources)),
            outcome => outcome,
        }
    }
    pub(crate) fn retain_file(self, file: Option<SharedFd>) -> Self {
        match self {
            Self::Complete(reply) => Self::Complete(reply.retain_file(file)),
            outcome => outcome,
        }
    }
}
