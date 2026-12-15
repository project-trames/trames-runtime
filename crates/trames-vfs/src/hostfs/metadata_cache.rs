// SPDX-License-Identifier: GPL-3.0-or-later
//! At most sixteen original metadata descriptors per existing worker. Weak
//! identities retain no guest node. Hits lend the FD locally without Arc RMWs.
use super::*;
trames_shared::thread_local! {
    static CACHE:RefCell<Vec<(alloc::sync::Weak<HostFile>,Arc<OpenFile>)>>=const{RefCell::new(Vec::new())};
}
pub(super) fn with<T>(
    file: &Arc<HostFile>,
    open: impl FnOnce() -> Result<Arc<OpenFile>>,
    call: impl FnOnce(&OpenFile) -> Result<T>,
) -> Result<T> {
    if !file.root.fast {
        let opened = open()?;
        return call(&opened);
    }
    let mut call = Some(call);
    let found = CACHE.with(|cell| {
        let mut cache = cell.borrow_mut();
        cache.retain(|(key, _)| key.strong_count() != 0);
        let at = cache
            .iter()
            .position(|(key, _)| key.as_ptr() == Arc::as_ptr(file))?;
        let entry = cache.remove(at);
        cache.push(entry);
        // This is worker-local custody, never the shared inode/name index.
        Some(call.take().unwrap()(&cache.last().unwrap().1))
    });
    if let Some(result) = found {
        return result;
    }
    let opened = open()?;
    CACHE.with(|cell| {
        let mut cache = cell.borrow_mut();
        if cache.len() == 16 {
            cache.remove(0);
        }
        cache.push((Arc::downgrade(file), opened));
        call.take().unwrap()(&cache.last().unwrap().1)
    })
}
