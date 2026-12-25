// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared inode policy. Only physical storage, descriptor transfer and
//! admission primitives depend on the deployment.
use crate::allocation::*;
use crate::prelude::*;
use crate::{
    io, FileTransaction, FileTransactionLease, LogicalSize, Published, ResourcePending,
    ResourceWait,
};
use alloc::sync::Arc;
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

#[cfg(feature = "hosted")]
mod native;
#[cfg(feature = "hosted")]
use native::{host_page, lock_error, Mutex, Physical, WINDOW};
#[cfg(feature = "hosted")]
pub use native::{ExportLease, Mapping};
#[cfg(not(feature = "hosted"))]
mod resident;
#[cfg(not(feature = "hosted"))]
use resident::{host_page, lock_error, Mutex, Physical, WINDOW};
#[cfg(not(feature = "hosted"))]
pub use resident::{Mapping, ResidentFrame, ResidentFrames, ResidentPage, ResidentStorage};

#[cfg(feature = "hosted")]
type ChargeGuard<'a> = std::sync::MutexGuard<'a, Charges>;
#[cfg(not(feature = "hosted"))]
type ChargeGuard<'a> = crate::sync::MutexGuard<'a, Charges>;

static NEXT_FILE: AtomicU64 = AtomicU64::new(1);
type Key = (u64, u64);
fn invalid() -> io::Error {
    io::Error::from(io::ErrorKind::InvalidInput)
}
fn round(value: usize, alignment: usize) -> io::Result<usize> {
    value
        .checked_add(alignment - 1)
        .map(|v| v & !(alignment - 1))
        .ok_or_else(invalid)
}
struct Inner {
    #[cfg(feature = "hosted")]
    allocation: SharedAllocation<Mutex<Charges>>,
    #[cfg(not(feature = "hosted"))]
    allocation: Arc<SharedAllocation<Mutex<Charges>>>,
    physical: Physical,
    key: Key,
    logical: AtomicUsize,
    logical_observer: Published<LogicalSize>,
    capacity: AtomicUsize,
    owned: bool,
    resize: Mutex<()>,
    attachment: Published<Arc<dyn core::any::Any + Send + Sync>>,
    accounting: Published<Arc<dyn SharedFileAccounting>>,
    default_context: Published<Arc<dyn SharedFileContext>>,
    transaction: Published<Arc<FileTransaction>>,
}
/// Cloneable inode capability, not a guest descriptor or a borrowed byte slice.
#[derive(Clone)]
pub struct SharedFile(Arc<Inner>, Option<Arc<dyn SharedFileContext>>);
impl core::fmt::Debug for SharedFile {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("SharedFile")
            .field("key", &self.0.key)
            .field("length", &self.len())
            .finish()
    }
}

impl SharedFile {
    fn new(
        physical: Physical,
        key: Key,
        size: usize,
        owned: bool,
        #[cfg(feature = "hosted")] budget: SharedBudget,
    ) -> Self {
        // File length fits signed loff_t, including a partly occupied final page.
        let capacity = round(size, host_page()).expect("validated shared inode size");
        Self(
            Arc::new(Inner {
                #[cfg(not(feature = "hosted"))]
                allocation: physical.allocation.clone(),
                physical,
                key,
                logical: AtomicUsize::new(size),
                #[cfg(feature = "hosted")]
                logical_observer: Published::new(),
                #[cfg(not(feature = "hosted"))]
                logical_observer: Published::from(LogicalSize::new(size as u64)),
                capacity: AtomicUsize::new(capacity),
                #[cfg(feature = "hosted")]
                allocation: SharedAllocation::native(budget, host_page()),
                owned,
                resize: Mutex::default(),
                attachment: Published::new(),
                accounting: Published::new(),
                default_context: Published::new(),
                transaction: Published::new(),
            }),
            None,
        )
    }
    /// Called under the original VFS inode admission; native consumers retain
    /// their existing byte/protocol synchronization responsibility.
    pub fn begin_transaction(&self) -> Result<Option<FileTransactionLease>, Arc<dyn ResourceWait>> {
        #[cfg(feature = "hosted")]
        let _charges = self.0.allocation.charged.lock().unwrap();
        #[cfg(not(feature = "hosted"))]
        let _charges = self.0.allocation.charged.lock()?;
        self.0
            .transaction
            .get_or_publish(Arc::default)
            .try_acquire()
    }
    pub fn transaction_available(&self) -> bool {
        self.0
            .transaction
            .get()
            .is_none_or(|transaction| transaction.available())
    }
    fn check_transaction(&self) -> io::Result<()> {
        if let Some(transaction) = self.0.transaction.get() {
            transaction.check()?;
        }
        Ok(())
    }
    pub fn key(&self) -> Key {
        self.0.key
    }
    /// Cold native-resource metadata follows this exact inode through the
    /// existing export/import lease. Ordinary byte IO never consults it.
    pub fn attach<T: Send + Sync + 'static>(&self, value: T) -> io::Result<()> {
        self.0
            .attachment
            .set(Arc::new(value))
            .map_err(|_| io::Error::from(io::ErrorKind::AlreadyExists))
    }
    pub fn attachment<T: Send + Sync + 'static>(&self) -> Option<&T> {
        self.0.attachment.get()?.downcast_ref()
    }
    pub fn set_accounting(&self, accounting: Arc<dyn SharedFileAccounting>) -> io::Result<()> {
        let context = accounting.context();
        let _allocation = self.0.allocation.charged.lock().map_err(lock_error)?;
        let _resize = self.0.resize.lock().map_err(lock_error)?;
        self.0
            .accounting
            .set(accounting)
            .map_err(|_| io::Error::from(io::ErrorKind::AlreadyExists))?;
        if let Some(context) = context {
            let _ = self.0.default_context.set(context);
        }
        Ok(())
    }
    pub fn accounting<T: SharedFileAccounting>(&self) -> Option<&T> {
        self.0.accounting.get()?.as_any().downcast_ref()
    }
    /// Register per-offset metadata under the allocation admission that
    /// already serializes reserve, rollback and truncate. The callback must
    /// not initiate file IO or enter this file's allocation admission again.
    pub fn with_accounting<T: SharedFileAccounting, R>(
        &self,
        apply: impl FnOnce(&T) -> R,
    ) -> io::Result<Option<R>> {
        let _allocation = self.0.allocation.charged.lock().map_err(lock_error)?;
        Ok(self.accounting::<T>().map(apply))
    }
    fn context_scope(&self) -> Option<Box<dyn core::any::Any>> {
        self.1
            .as_ref()
            .or_else(|| self.0.default_context.get())
            .map(|context| context.enter())
    }
    pub fn len(&self) -> usize {
        self.0.logical.load(Ordering::Acquire)
    }
    pub fn logical_size(&self) -> LogicalSize {
        if let Some(size) = self.0.logical_observer.get() {
            return size.clone();
        }
        #[cfg(feature = "hosted")]
        let _resize = self.0.resize.lock().unwrap();
        self.0
            .logical_observer
            .get_or_publish(|| LogicalSize::new(self.len() as u64))
            .clone()
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    pub fn required_capacity(length: u64) -> Option<u64> {
        usize::try_from(length)
            .ok()
            .and_then(|n| round(n, host_page()).ok())
            .map(|n| n as u64)
    }
    pub fn capacity(&self) -> usize {
        self.0.capacity.load(Ordering::Acquire)
    }
    /// Never turn one first touch into speculative quota consumption.
    pub fn can_prefault(&self) -> bool {
        self.0.allocation.can_prefault()
    }
    pub fn allocated(&self) -> usize {
        self.0.allocation.allocated()
    }
    /// Charge only ranges that are mapped, written or explicitly allocated.
    /// Merely extending a sparse memfd does not instantiate its holes.
    pub fn reserve_range(&self, offset: usize, length: usize) -> io::Result<()> {
        self.with_charge(offset, length, SharedFileAccess::Allocate, || Ok(()))
    }
    fn with_charge<T>(
        &self,
        offset: usize,
        length: usize,
        access: SharedFileAccess,
        operation: impl FnOnce() -> io::Result<T>,
    ) -> io::Result<T> {
        self.with_charge_and_pin(offset, length, access, |_| length, operation)
            .map(|(value, _pin)| value)
    }
    fn with_charge_and_pin<T>(
        &self,
        offset: usize,
        length: usize,
        access: SharedFileAccess,
        used: impl FnOnce(&T) -> usize,
        operation: impl FnOnce() -> io::Result<T>,
    ) -> io::Result<(T, Option<Arc<dyn Send + Sync>>)> {
        self.with_admission(
            offset,
            length,
            access,
            |value, _| used(value),
            |gate| {
                #[cfg(feature = "hosted")]
                drop(gate);
                #[cfg(not(feature = "hosted"))]
                let _pin_admission = gate;
                operation()
            },
        )
    }
    fn accounting_page(&self) -> usize {
        // Linux-visible inode allocations are 4 KiB even on a 16 KiB host.
        // Retain native granularity for standalone OS objects.
        if self.0.accounting.get().is_some() {
            4096
        } else {
            host_page()
        }
    }
    fn with_admission<T>(
        &self,
        offset: usize,
        length: usize,
        access: SharedFileAccess,
        used: impl FnOnce(&T, &mut Option<FileCharge<'_>>) -> usize,
        operation: impl FnOnce(Option<ChargeGuard<'_>>) -> io::Result<T>,
    ) -> io::Result<(T, Option<Arc<dyn Send + Sync>>)> {
        let _context = self.context_scope();
        self.0.allocation.charged_operation(
            offset,
            length,
            || self.accounting_page(),
            |lock| {
                let charges = lock.lock().map_err(lock_error)?;
                if access != SharedFileAccess::Map {
                    self.check_transaction()?;
                }
                let accounting = self
                    .0
                    .accounting
                    .get()
                    .map(|accounting| accounting.admit(offset, length, access))
                    .transpose()?;
                Ok((charges, accounting))
            },
            used,
            operation,
        )
    }
    /// KEEP_SIZE: discard fully covered pages (including reservations past
    /// EOF), zero both byte edges in place and leave all other offsets alone.
    pub fn punch_hole(&self, offset: usize, length: usize) -> io::Result<()> {
        let _context = self.context_scope();
        let end = offset
            .checked_add(length)
            .filter(|&e| e <= MAX_SHARED_LENGTH)
            .ok_or_else(invalid)?;
        if !self.0.owned || length == 0 {
            return Err(invalid());
        }
        let mut charges = self.0.allocation.charged.lock().map_err(lock_error)?;
        self.check_transaction()?;
        let _resize = self.0.resize.lock().map_err(lock_error)?;
        let page = self.accounting_page();
        let physical_end = end.min(self.capacity());
        let retained = if offset < physical_end {
            self.0.physical.clear(offset, physical_end)?
        } else {
            0
        };
        self.0.allocation.discard(
            &mut charges,
            round(offset, page)?..(end & !(page - 1)),
            retained,
        );
        if let Some(accounting) = self.0.accounting.get() {
            accounting.punch(offset, end);
        }
        Ok(())
    }
    pub fn set_len(&self, length: usize) -> io::Result<()> {
        let _context = self.context_scope();
        if !self.0.owned || length > MAX_SHARED_LENGTH {
            return Err(invalid());
        }
        // Preserve the existing charged -> resize lock order for allocation
        // changes. Never hold an accounting callback lock across host IO.
        loop {
            let mut allocation = (cfg!(not(feature = "hosted"))
                || self.0.accounting.get().is_some()
                || self.0.transaction.get().is_some())
            .then(|| self.0.allocation.charged.lock().map_err(lock_error))
            .transpose()?;
            self.check_transaction()?;
            let _resize = self.0.resize.lock().map_err(lock_error)?;
            // First installation may have completed between the lock-free
            // check and resize admission. Restart once in canonical order.
            if allocation.is_none() && self.0.accounting.get().is_some() {
                continue;
            }
            return self.resize_locked(length, allocation.as_deref_mut());
        }
    }
    fn resize_locked(&self, length: usize, charges: Option<&mut Charges>) -> io::Result<()> {
        let old = self.len();
        self.ensure_capacity(length)?;
        let retained = if length < old
            || (cfg!(not(feature = "hosted")) && length == old && self.capacity() > length)
        {
            // Retained native mappings must remain accessible. Guest frames
            // escape by reference and hand back their budget on last drop.
            #[cfg(feature = "hosted")]
            let end = round(old, self.accounting_page())?.min(self.capacity());
            #[cfg(not(feature = "hosted"))]
            let end = self.capacity();
            let start = if length == old {
                round(length, self.accounting_page())?
            } else {
                length
            };
            self.0.physical.clear(start, end)?
        } else {
            0
        };
        self.publish_len(length);
        if length <= old {
            if let Some(charges) = charges {
                let first = round(length, self.accounting_page())?;
                self.0
                    .allocation
                    .discard(charges, first..usize::MAX, retained);
            }
            if let Some(accounting) = self.0.accounting.get() {
                accounting.truncate(length);
            }
        }
        Ok(())
    }
    // Caller holds the resize lock. A failed extending write may leave spare
    // native capacity, but cannot publish unwritten bytes past logical EOF.
    fn ensure_capacity(&self, length: usize) -> io::Result<()> {
        let needed = round(length, host_page())?;
        if needed > self.capacity() {
            self.0.physical.grow(self.capacity(), needed)?;
            self.0.capacity.store(needed, Ordering::Release);
        }
        Ok(())
    }
    fn publish_len(&self, length: usize) {
        self.0.logical.store(length, Ordering::Release);
        if let Some(size) = self
            .0
            .logical_observer
            .get()
            .filter(|s| s.load(Ordering::Relaxed) != length as u64)
        {
            size.store(length as u64, Ordering::Relaxed);
        }
    }
    pub fn read_at(&self, offset: u64, count: usize) -> io::Result<Vec<u8>> {
        let size = self
            .len()
            .saturating_sub(usize::try_from(offset).unwrap_or(usize::MAX))
            .min(count);
        let mut bytes = read_buffer(size)?;
        if size != 0 {
            self.read_bytes(offset as usize, &mut bytes)?;
        }
        Ok(bytes)
    }
    pub fn write_at(&self, offset: u64, bytes: &[u8]) -> io::Result<usize> {
        let _context = self.context_scope();
        let offset = usize::try_from(offset).map_err(|_| invalid())?;
        let end = offset.checked_add(bytes.len()).ok_or_else(invalid)?;
        if bytes.is_empty() {
            return Ok(0);
        }
        if end > MAX_SHARED_LENGTH {
            return Err(invalid());
        }
        let chunk = |offset, length| {
            self.0
                .accounting
                .get()
                .map_or(length, |accounting| accounting.write_chunk(offset, length))
        };
        if (!self.0.owned || end <= WINDOW) && chunk(offset, bytes.len()) >= bytes.len() {
            return self.write_part(offset, bytes);
        }
        // Each completed window is a valid partial write if a later backing
        // allocation or write fails.
        let mut done = 0;
        while done < bytes.len() {
            let at = offset + done;
            let local = if self.0.owned { at % WINDOW } else { at };
            let remaining = bytes.len() - done;
            let allowed = chunk(at, remaining).max(1);
            #[cfg(not(feature = "hosted"))]
            if self.0.owned {
                let full = self.0.physical.fresh_write(at, remaining.min(allowed));
                // The batch is transactional until publication. A racing
                // first touch, busy provider or resource shortage retries
                // the original page for exact Linux short-write semantics.
                if full > WINDOW && self.write_part(at, &bytes[done..done + full]).is_ok() {
                    done += full;
                    continue;
                }
            }
            let n = remaining
                .min(if self.0.owned {
                    WINDOW - local
                } else {
                    remaining
                })
                .min(allowed);
            let part = &bytes[done..done + n];
            let result = self.write_part(at, part);
            match result {
                Ok(written) if written == n => done += written,
                Ok(written) => return Ok(done + written),
                Err(error) if ResourcePending::from_io(&error).is_some() => {
                    return Err(ResourcePending::add_progress(error, done));
                }
                Err(_) if done != 0 => return Ok(done),
                Err(error) => return Err(error),
            }
        }
        Ok(done)
    }
    fn write_part(&self, offset: usize, bytes: &[u8]) -> io::Result<usize> {
        let length = bytes.len();
        self.with_admission(
            offset,
            length,
            SharedFileAccess::Write,
            |written, _| *written,
            |gate| {
                let write = || self.0.physical.write(offset, bytes, gate);
                let end = offset + length;
                if end > self.len() {
                    let _resize = self.0.resize.lock().map_err(lock_error)?;
                    if end > self.len() {
                        if !self.0.owned {
                            return Err(invalid());
                        }
                        self.ensure_capacity(end)?;
                        let written = write()?;
                        if written != 0 && offset + written > self.len() {
                            self.publish_len(offset + written);
                        }
                        return Ok(written);
                    }
                }
                write()
            },
        )
        .map(|(written, _pin)| written)
    }
    /// Map retained physical bytes. Callers separately enforce logical EOF; this
    /// permits page-contained guest mappings and safe retained views at truncate.
    pub fn map(&self, offset: usize, length: usize) -> io::Result<Mapping> {
        let end = offset.checked_add(length).ok_or_else(invalid)?;
        if length == 0 || end > self.capacity() {
            return Err(invalid());
        }
        self.map_physical(offset, length, end)
    }
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "hosted")]
    use super::native::anonymous_file;
    use super::*;
    use crate::{IoSignal, IoSubscription, Readiness};
    #[cfg(feature = "hosted")]
    use crate::{IoWake, NativePipe};
    use core::sync::atomic::AtomicBool;
    #[cfg(feature = "hosted")]
    use std::fs::File;
    #[cfg(feature = "hosted")]
    use trames_platform::fs::FileExt;

    #[test]
    fn resource_wait_keeps_committed_write_prefix_instead_of_returning_a_short_write() {
        struct Wait {
            ready: AtomicBool,
            changed: Arc<Readiness>,
        }
        impl ResourceWait for Wait {
            fn ready(&self) -> bool {
                self.ready.load(Ordering::Relaxed)
            }
            fn subscribe(&self, signal: &Arc<IoSignal>) -> Vec<IoSubscription> {
                vec![self.changed.subscribe(signal)]
            }
        }
        struct Account(Arc<Wait>);
        struct Loan;
        impl SharedFileCharge for Loan {
            fn changed(&self) -> bool {
                true
            }
            fn commit(self: Box<Self>, _: usize) -> crate::allocation::ChargePin {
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
            ) -> io::Result<Box<dyn SharedFileCharge>> {
                if offset != 0 && !self.0.ready() {
                    Err(ResourcePending::io_error(self.0.clone()))
                } else {
                    Ok(Box::new(Loan))
                }
            }
            fn truncate(&self, _: usize) {}
            fn write_chunk(&self, _: usize, _: usize) -> usize {
                1
            }
        }
        let wait = Arc::new(Wait {
            ready: AtomicBool::new(false),
            changed: Arc::default(),
        });
        let file = SharedFile::anonymous().unwrap();
        file.set_accounting(Arc::new(Account(wait.clone())))
            .unwrap();
        let error = file.write_at(0, b"abc").unwrap_err();
        let pending = ResourcePending::detail(&error).unwrap();
        assert_eq!(pending.progress, 1);
        assert!(!pending.wait.ready());
        assert_eq!(file.read_at(0, 3).unwrap(), b"a");
        wait.ready.store(true, Ordering::Relaxed);
        wait.changed.notify_atomic();
        assert_eq!(
            file.write_at(pending.progress as u64, &b"abc"[pending.progress..])
                .unwrap(),
            2
        );
        assert_eq!(file.read_at(0, 3).unwrap(), b"abc");
    }
    #[test]
    #[cfg(feature = "hosted")]
    fn export_acknowledgement_notifies_after_releasing_the_shared_inode_registry() {
        struct Target {
            file: SharedFile,
            calls: AtomicUsize,
        }
        impl IoWake for Target {
            fn wake_io(&self, _: &Arc<IoSignal>) {
                // Re-entering export needs the same registry as import.
                drop(self.file.export().unwrap());
                self.calls.fetch_add(1, Ordering::Relaxed);
            }
        }
        let file = SharedFile::anonymous().unwrap();
        let (fd, lease) = file.export().unwrap();
        let target = Arc::new(Target {
            file,
            calls: AtomicUsize::new(0),
        });
        let erased: Arc<dyn IoWake> = target.clone();
        let signal = IoSignal::new(1, Arc::downgrade(&erased));
        let _subscription = lease.subscribe(&signal);
        let (send, receive) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            send.send(SharedFile::import(fd).unwrap()).unwrap();
        });
        let imported = receive
            .recv_timeout(core::time::Duration::from_secs(2))
            .unwrap();
        worker.join().unwrap();
        assert_eq!(imported.key(), target.file.key());
        assert!(lease.claimed());
        assert_eq!(target.calls.load(Ordering::Relaxed), 1);
    }

    #[test]
    #[cfg(feature = "hosted")]
    fn importing_a_pipe_as_shared_storage_rejects_the_original_capability_without_panicking() {
        let (reader, _writer) = NativePipe::pair().unwrap();
        assert!(SharedFile::import(reader.into_fd()).is_err());
    }
    #[test]
    #[cfg(feature = "hosted")]
    fn in_flight_fds_preserve_logical_eof_and_budget_before_receiver_import() {
        let budget = SharedBudget::new(host_page());
        let file = SharedFile::anonymous_in(budget.clone()).unwrap();
        file.write_at(0, b"abc").unwrap();
        let (cancelled_fd, cancelled) = file.export().unwrap();
        let (fd, lease) = file.export().unwrap();
        drop(cancelled_fd);
        drop(cancelled);
        drop(file);
        assert_eq!(budget.available(), 0);
        let native = SharedFile::import(fd).unwrap();
        assert!(lease.claimed());
        assert_eq!(native.len(), 3);
        assert_eq!(native.read_at(0, 8).unwrap(), b"abc");
        drop(lease);
        assert_eq!(budget.available(), 0);
        // Import recovers the same managed inode, including its resize ownership.
        native.set_len(4).unwrap();
        let mapping = native.map(0, 4).unwrap();
        drop(native);
        assert_eq!(budget.available(), 0);
        drop(mapping);
        assert_eq!(budget.available(), host_page());
    }
    #[test]
    #[cfg(feature = "hosted")]
    fn fd_import_and_independent_mappings_share_the_original_inode_bytes() {
        let file = SharedFile::anonymous().unwrap();
        file.set_len(131072).unwrap();
        let guest = file.map(4096, 4096).unwrap();
        let host = SharedFile::import(file.duplicate_fd().unwrap()).unwrap();
        assert_eq!(host.key(), file.key());
        let view = host.map(0, 131072).unwrap();
        // SAFETY: single-thread test; scopes end before the other alias is used.
        unsafe {
            guest.with_write(7, 4, |b| b.copy_from_slice(b"test"));
        }
        assert_eq!(file.read_at(4103, 4).unwrap(), b"test");
        unsafe {
            view.with_read(4103, 4, |b| assert_eq!(b, b"test"));
        }
        file.write_at(4103, b"next").unwrap();
        unsafe {
            guest.with_read(7, 4, |b| assert_eq!(b, b"next"));
        }
    }
    #[test]
    #[cfg(feature = "hosted")]
    fn truncate_retains_physical_leases_and_regrowth_is_zeroed() {
        let file = SharedFile::anonymous().unwrap();
        file.write_at(0, &vec![9; 8192]).unwrap();
        let lease = file.map(0, 8192).unwrap();
        let (physical, offset) = lease.file_alias().unwrap();
        assert_eq!(offset, 0);
        let physical = File::from(physical.try_clone_to_owned().unwrap());
        let physical_length = physical.metadata().unwrap().len();
        file.set_len(3).unwrap();
        assert_eq!(physical.metadata().unwrap().len(), physical_length);
        assert_eq!(file.len(), 3);
        assert!(file.capacity() >= 8192);
        assert_eq!(file.read_at(3, 8).unwrap(), []);
        // SAFETY: single-thread owned physical lease remains accessible at EOF.
        unsafe {
            lease.with_read(0, 8, |b| assert_eq!(b, &[9, 9, 9, 0, 0, 0, 0, 0]));
        }
        file.set_len(8192).unwrap();
        assert_eq!(file.read_at(3, 8189).unwrap(), vec![0; 8189]);
        drop(file);
        unsafe {
            lease.with_read(0, 3, |b| assert_eq!(b, &[9; 3]));
        }
    }
    #[test]
    #[cfg(feature = "hosted")]
    fn max_sparse_eof_aliases_high_pages_and_restarts_with_zeroes() {
        let page = host_page();
        let file = SharedFile::anonymous_in(SharedBudget::new(4 * page)).unwrap();
        file.set_len(MAX_SHARED_LENGTH).unwrap();
        assert_eq!(file.allocated(), 0);
        assert_eq!(
            file.read_at((MAX_SHARED_LENGTH - 3) as u64, 32).unwrap(),
            [0; 3]
        );
        assert!(file.reserve_range(0, MAX_SHARED_LENGTH).is_err());
        assert_eq!(file.allocated(), 0);
        file.write_at((MAX_SHARED_LENGTH - 3) as u64, b"end")
            .unwrap();
        let (token, lease) = file.export().unwrap();
        let peer = SharedFile::import(token).unwrap();
        assert!(lease.claimed());
        assert_eq!(peer.len(), MAX_SHARED_LENGTH);
        assert_eq!(
            peer.read_at((MAX_SHARED_LENGTH - 3) as u64, 5).unwrap(),
            b"end"
        );
        let at = WINDOW - page;
        file.write_at((WINDOW - 1) as u64, b"ab").unwrap();
        let crossing = peer.map(at, 2 * page).unwrap();
        // SAFETY: the test accesses sequentially and retains the mapped views.
        unsafe {
            crossing.with_read(page - 1, 2, |b| assert_eq!(b, b"ab"));
            crossing.with_write(page, 2, |b| b.copy_from_slice(b"xy"));
        }
        assert_eq!(file.read_at((WINDOW - 1) as u64, 3).unwrap(), b"axy");
        assert_eq!(file.allocated(), 3 * page);
        assert!(file.duplicate_fd().is_err());
        peer.set_len(WINDOW).unwrap();
        unsafe {
            crossing.with_read(page - 1, 3, |b| assert_eq!(b, &[b'a', 0, 0]));
        }
        file.set_len(MAX_SHARED_LENGTH).unwrap();
        assert_eq!(
            peer.read_at((MAX_SHARED_LENGTH - 3) as u64, 3).unwrap(),
            [0; 3]
        );
    }
    #[test]
    #[cfg(feature = "hosted")]
    fn physical_aliases_keep_high_window_offsets_and_reject_composite_or_foreign_files() {
        let page = host_page();
        let file = SharedFile::anonymous().unwrap();
        file.write_at((WINDOW + page + 19) as u64, b"x").unwrap();
        let high = file.map(WINDOW + page, page).unwrap();
        let (fd, offset) = high.file_alias().unwrap();
        let original = File::from(fd.try_clone_to_owned().unwrap());
        assert_eq!(offset + high.allocation_offset() as u64, page as u64);
        let mut byte = [0];
        original.read_exact_at(&mut byte, page as u64 + 19).unwrap();
        assert_eq!(byte, *b"x");
        let composite = file.map(WINDOW - page, 2 * page).unwrap();
        assert!(composite.file_alias().is_none());
        drop(file);
        drop(original);
        // The actual distant inode outlives the logical file handle.
        let original = File::from(high.file_alias().unwrap().0.try_clone_to_owned().unwrap());
        original.read_exact_at(&mut byte, page as u64 + 19).unwrap();
        assert_eq!(byte, *b"x");
        let foreign = anonymous_file().unwrap();
        foreign.set_len(page as u64).unwrap();
        let imported = SharedFile::import(foreign.into()).unwrap();
        assert!(imported.map(0, page).unwrap().file_alias().is_none());
    }

    #[test]
    fn sparse_charges_coalesce_overlaps_and_failed_operations_refund_quota() {
        let page = host_page();
        let budget = SharedBudget::new(7 * page);
        let file = SharedFile::anonymous_in(budget.clone()).unwrap();
        for (start, len) in [(1, 2), (5, 2), (2, 4), (1, 6)] {
            file.reserve_range(start * page, len * page).unwrap();
        }
        assert_eq!(file.allocated(), 6 * page);
        assert!(file.reserve_range(0, 8 * page).is_err());
        assert!(file
            .with_charge(0, page, SharedFileAccess::Allocate, || Err::<(), _>(
                invalid()
            ))
            .is_err());
        assert_eq!(budget.available(), page);
        file.reserve_range(0, page).unwrap();
        assert_eq!(file.allocated(), 7 * page);
    }
    #[test]
    fn write_crossing_quota_boundary_publishes_only_completed_prefix() {
        let file = SharedFile::anonymous_in(SharedBudget::new(host_page())).unwrap();
        assert_eq!(file.write_at((WINDOW - 2) as u64, b"abcd").unwrap(), 2);
        assert_eq!(file.len(), WINDOW);
        assert_eq!(file.read_at((WINDOW - 2) as u64, 4).unwrap(), b"ab");
        assert_eq!(file.allocated(), host_page());
        assert!(file.write_at(WINDOW as u64, b"cd").is_err());
        assert_eq!(file.len(), WINDOW);
    }
    #[test]
    fn ranges_and_physical_budget_are_bounded() {
        let file = SharedFile::anonymous().unwrap();
        assert!(file.map(0, 1).is_err());
        assert!(file.set_len(MAX_SHARED_LENGTH + 1).is_err());
        file.set_len(4096).unwrap();
        assert!(file.map(usize::MAX, 2).is_err());
        assert!(file.write_at(u64::MAX, b"x").is_err());
    }
}
