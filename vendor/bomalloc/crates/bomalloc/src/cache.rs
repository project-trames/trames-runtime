use super::ThreadCache;

thread_local! {
    static CACHE: ThreadCache = const { super::new_cache() };
}

#[inline(always)]
pub(super) fn with<R>(f: impl FnOnce(&ThreadCache) -> R) -> Option<R> {
    CACHE.try_with(f).ok()
}
