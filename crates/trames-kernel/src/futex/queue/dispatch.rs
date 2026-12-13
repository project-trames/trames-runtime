// SPDX-License-Identifier: GPL-3.0-or-later
//! Deliver a committed selection to the original schedulers. The queue and
//! ticket locks are released before any callback, including single wakes.
use super::*;

#[derive(Default, Debug, PartialEq, Eq)]
pub struct Effect {
    pub woken: u64,
    pub moved: u64,
}
impl Effect {
    pub fn total(&self) -> u64 {
        self.woken + self.moved
    }
}

struct Group<P: Platform> {
    target: Arc<P::Target>,
    tickets: Vec<Arc<Ticket<P>>>,
}

impl<P: Platform> Selection<P> {
    /// Count committed winners even if their original waiter has retired.
    /// Return tickets without a live or accepting executor to the ready path.
    /// Targets are visited in first-seen order, preserving FIFO within each.
    #[must_use]
    pub fn dispatch(
        self,
        single: impl FnOnce(&P::Target, &Arc<Ticket<P>>) -> bool,
        mut batch: impl FnMut(&P::Target, &[Arc<Ticket<P>>]) -> Vec<Arc<Ticket<P>>>,
    ) -> (Effect, Vec<Arc<Ticket<P>>>) {
        let Self { tickets, moved } = self;
        let effect = Effect {
            woken: tickets.len() as u64,
            moved,
        };
        let mut tickets = match tickets {
            Batch::Empty => return (effect, Vec::new()),
            Batch::One(winner) => {
                // Only an unaccepted winner needs storage for a later retry.
                if let Some((ticket, target)) = winner.delivery() {
                    if !target.is_some_and(|target| single(&target, &ticket)) {
                        return (effect, alloc::vec![ticket]);
                    }
                }
                return (effect, Vec::new());
            }
            Batch::Many(all) => all,
        };

        // The usual broadcast has one scheduler. Reuse the selection itself
        // for its batch, allocating groups only for additional destinations.
        let mut first = None;
        let mut groups: Vec<Group<P>> = Vec::new();
        let mut indices = BTreeMap::new();
        let mut unbound = Vec::new();
        tickets.retain_mut(|ticket| {
            if !Ticket::resolve(ticket) {
                return false;
            }
            let Some(target) = ticket.target() else {
                unbound.push(ticket.clone());
                return false;
            };
            let Some(primary) = &first else {
                first = Some(target);
                return true;
            };
            if Arc::ptr_eq(primary, &target) {
                return true;
            }
            // The group owns an Arc until all lookups are complete. Ignore
            // trait-object metadata just as Arc::ptr_eq does.
            let key = Arc::as_ptr(&target).cast::<()>();
            let index = *indices.entry(key).or_insert_with(|| {
                let index = groups.len();
                groups.push(Group {
                    target,
                    tickets: Vec::new(),
                });
                index
            });
            groups[index].tickets.push(ticket.clone());
            false
        });
        if let Some(target) = first {
            unbound.extend(batch(&target, &tickets));
        }
        for group in groups {
            unbound.extend(batch(&group.target, &group.tickets));
        }
        (effect, unbound)
    }
}
