// SPDX-License-Identifier: GPL-3.0-or-later
//! Only the dynamic single-CPU boot owns a key graph. Never borrow it across a handoff.
use super::{memory, schedule, Initial};
use alloc::{vec, vec::Vec};
use trames_kernel::files::{keyrings, Errno};

impl keyrings::Domain for Initial {
    type Lock<T> = core::cell::RefCell<T>;
    type Watch = crate::files::KeySink;
    fn key_namespace_id(&self) -> u64 {
        1
    }
}
pub(crate) type Registry = keyrings::KeyRegistry<Initial>;
pub(crate) type Answer = keyrings::Reply<Initial>;
pub(super) type Selection = keyrings::SessionKeys<Initial>;

struct Import;
impl keyrings::Input for Import {
    fn string(&self, at: u64, limit: usize) -> Result<Vec<u8>, Errno> {
        let mut bytes = vec![0; limit];
        let len = memory::read_string(at, &mut bytes).map_err(Errno)?;
        if len == limit {
            return Err(Errno(22));
        }
        bytes.truncate(len);
        Ok(bytes)
    }
    fn bytes(&self, at: u64, size: usize) -> Result<Vec<u8>, Errno> {
        let mut bytes = vec![0; size];
        memory::read(at, &mut bytes).map_err(Errno)?;
        Ok(bytes)
    }
}
pub(crate) fn invoke(
    registry: &Registry,
    number: u32,
    args: [u64; 6],
    lookup: impl FnOnce(u32) -> Option<crate::files::KeySink>,
) -> Result<Answer, u32> {
    // Reserve space for the imported payload and transient graph traversal.
    if crate::arena::metadata_room() < 128 * 1024
        && !(number == 219 && matches!(args[0] as u32, 3 | 7 | 9 | 21))
    {
        registry.collect();
        if crate::arena::metadata_room() < 128 * 1024 {
            return Err(12);
        }
    }
    let watching = number == 219 && args[0] as u32 == 32;
    let limit = if watching { super::nofile() } else { 0 };
    schedule::with_state(|task| {
        let selection = task.keys.get_or_insert_with(Default::default);
        let ids = task.ids.get_or_insert_with(Default::default);
        if watching {
            return selection
                .watch(registry, ids, args, limit, lookup)
                .map(Answer::number)
                .map_err(|e| e.0);
        }
        selection
            .syscall(registry, ids, number, args, &Import)
            .map_err(|e| e.0)
    })
}
