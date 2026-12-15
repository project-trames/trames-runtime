// SPDX-License-Identifier: GPL-3.0-or-later
//! The pipe owns watch quota. Keys keep weak endpoints and weak liveness
//! tokens so neither a watch nor a closed descriptor pins its peer.
use super::*;
use crate::pipe::watch::Sink;

pub(super) struct Subscription<N: Domain> {
    sink: N::Watch,
    active: Weak<()>,
}

impl<N: Domain> SessionKeys<N> {
    pub fn watch(
        &self,
        registry: &KeyRegistry<N>,
        c: &Identity<N>,
        args: [u64; 6],
        limit: u32,
        lookup: impl FnOnce(u32) -> Option<N::Watch>,
    ) -> Result<u64> {
        let tag = args[3] as i32;
        if !(-1..=255).contains(&tag) {
            return Err(Errno(22));
        }
        let (key, have) = self.resolve(registry, c, args[1] as i32, true)?;
        key.live()?;
        links::check(&key, c, have, VIEW)?;
        let sink = lookup(args[2] as u32).ok_or(Errno(22))?;
        let user = if tag >= 0 {
            let mut index = registry.index.guard();
            // Changing real UIDs on a long-lived key need not allocate new keys.
            index.collect_if_needed();
            let entry = index.watch_users.entry(c.uid).or_default();
            Some(entry.upgrade().unwrap_or_else(|| {
                let user = Arc::new(AtomicU32::new(0));
                *entry = Arc::downgrade(&user);
                user
            }))
        } else {
            None
        };
        let mut subscriptions = key.subscriptions.guard();
        key.live()?;
        subscriptions.retain(|s| s.active.strong_count() != 0);
        if let Some(user) = user {
            let active = sink
                .access(|pipe| pipe.subscribe_key(key.id, tag as u8, user, limit))
                .ok_or(Errno(22))??;
            subscriptions.push(Subscription { sink, active });
        } else {
            sink.access(|pipe| pipe.unsubscribe_key(key.id, false))
                .ok_or(Errno(22))??;
            subscriptions.retain(|s| s.active.strong_count() != 0);
        }
        Ok(0)
    }
}
impl<N: Domain> Ring<N> {
    pub(super) fn notify(&self, subtype: u8, aux: u32) {
        self.subscriptions.guard().retain(|s| {
            s.active.strong_count() != 0
                && s.sink
                    .access(|pipe| pipe.post_key(self.id, subtype, aux))
                    .is_some()
        });
    }
}
impl<N: Domain> Drop for Ring<N> {
    fn drop(&mut self) {
        for subscription in self.subscriptions.guard().drain(..) {
            if subscription.active.strong_count() != 0 {
                let _ = subscription
                    .sink
                    .access(|pipe| pipe.unsubscribe_key(self.id, true));
            }
        }
    }
}
