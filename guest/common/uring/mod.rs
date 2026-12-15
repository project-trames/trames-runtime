// SPDX-License-Identifier: GPL-3.0-or-later
//! Guest ring file and mapping ownership. Keep the syscall family closed
//! until submission, registration and task cancellation are wired together.
use super::*;
use alloc::{boxed::Box, sync::Arc};
mod bytes;
mod direct;
mod execution;
#[cfg(ring_probe)]
mod fixture;
mod input;
pub(super) use input::Setup;
mod paths;
mod registration;
mod socket;
pub(super) use execution::{Enter, Work};
pub(super) use registration::{Registration, Tasks};
use trames_kernel::files::uring::{Layout, Queue};

pub(super) struct Ring {
    pub(super) pages: memory::RingPages,
    pub(super) notify: Rc<event::Notify>,
    state: RefCell<registration::State>,
    space: u64,
    account: Option<Arc<trames_kernel::files::uring::resources::Account>>,
}

impl Ring {
    pub(super) fn poll(&self, mask: u16) -> (u16, [u64; 2]) {
        self.state
            .borrow()
            .queue
            .poll(self.pages.layout, &self.pages, mask)
    }
}

impl Files {
    // The output operation cannot park here. An error before publication
    // drops the private ring, its frame roots and the descriptor charge.
    #[cfg_attr(not(ring_probe), allow(dead_code))]
    fn create_ring(
        &mut self,
        entries: u32,
        mut params: [u8; 120],
        output: impl FnOnce(&[u8; 120]) -> Result<(), u32>,
    ) -> ResultCode {
        let layout = Layout::setup(entries, &mut params).map_err(|e| e.0)?;
        sysctl::admit(1)?;
        let ticket = self.table.reserve::<1>(process::nofile())?;
        let [fd] = ticket.numbers();
        let result = memory::RingPages::allocate(layout).and_then(|pages| {
            let slot = Slot::new(
                Object::Ring(Box::new(Ring {
                    pages,
                    notify: Default::default(),
                    state: Default::default(),
                    space: memory::space_identity(),
                    account: (!process::has_cap(
                        trames_kernel::credentials::capabilities::IPC_LOCK,
                    ))
                    .then(|| self.ring_users.get(process::ids()[0])),
                })),
                2 | O_CLOEXEC,
            );
            output(&params)?;
            Ok(slot)
        });
        match result {
            Ok(slot) => {
                self.table.publish(ticket, [slot]);
                self.ring_tasks.slots(crate::schedule::slot(), true);
                Ok(fd as u64)
            }
            Err(error) => {
                self.table.cancel(ticket);
                Err(error)
            }
        }
    }
}

// Supply inherited descriptors only in the ABI fixture image. No new
// syscall number, test operation or replacement request executor.
#[cfg(ring_probe)]
impl Files {
    pub(super) fn ring_fixtures(&mut self) {
        use trames_kernel::files::uring::{RingMemory, CQE32, NO_SQARRAY, SQE128};
        for index in 0..9u32 {
            let entries = if index == 8 { 32768 } else { 256 };
            let wide = if index == 8 { 3 } else { index };
            let flags = (wide & 3) * SQE128 | (wide & 4) * (NO_SQARRAY / 4);
            let mut params = [0; 120];
            params[8..12].copy_from_slice(&flags.to_le_bytes());
            let expected = 3 + index as u64;
            assert_eq!(self.create_ring(entries, params, |_| Err(14)), Err(14));
            assert_eq!(
                self.create_ring(entries, params, |out| {
                    assert_eq!(u32::from_le_bytes(out[0..4].try_into().unwrap()), entries);
                    Ok(())
                }),
                Ok(expected)
            );
            if index == 8 {
                self.resource_fixtures(expected as u32);
            }
            let Object::Ring(ring) = &self.slot(expected as u32).unwrap().open.object else {
                unreachable!()
            };
            let pages = &ring.pages;
            let layout = pages.layout;
            let mut state = ring.state.borrow_mut();
            let q = &mut state.queue;
            // Exercise the two ends of the physical page list, the
            // array-less format and a wrap on the final CQ entry.
            let last = entries - 1;
            if flags & NO_SQARRAY == 0 {
                pages.store_word(128 + last as usize * 4, last);
            }
            let stride = if flags & SQE128 == 0 { 64 } else { 128 };
            let pos = layout.ring_bytes() as usize + last as usize * stride + 32;
            pages.store_word(pos, 0xace0 + index);
            q.head = u32::MAX;
            let mut batch = q.batch(layout, pages, 1);
            let item = batch.take().unwrap();
            assert_eq!(item.sqe.user_data(), 0xace0 + index as u64);
            q.insert(item.entry());
            assert_eq!(batch.commit(q), (1, true));
            assert_eq!(q.head, 0);
            q.tail = layout.cq_entries() - 1;
            pages.store_word(64, q.tail);
            q.post(item.entry(), Ok(42), 0, Some(true));
            assert!(q.active.is_empty());
            q.overflow.push_back((7, -9, 0));
            drop(state);
            assert_eq!(ring.publish(), Ok(2));
            if flags & CQE32 != 0 {
                assert_eq!(pages.load_word(layout.cqes() + 16), 0);
            }
        }
    }
}
