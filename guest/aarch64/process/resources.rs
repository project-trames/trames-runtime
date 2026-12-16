// SPDX-License-Identifier: GPL-3.0-or-later
//! The thread group owns its limits across exec. Fork takes an independent
//! snapshot. CORE and MEMLOCK are upper bounds: this boot profile never
//! emits a core or grants a locked mapping. Raising either limit does not
//! enable that operation. NOFILE is enforced by the descriptor allocator.
use super::*;
use alloc::rc::Rc;
use trames_kernel::{
    credentials::capabilities,
    limits::{self, FixedLimits, MutableLimits, Policy, Transfer},
};

pub(super) type Limits = Rc<Policy<Local<Active>>>;
fn ceiling() -> u64 {
    crate::files::sysctl::nr_open().into()
}
fn soft() -> u64 {
    u64::from(crate::files::DEFAULT_NR_OPEN).min(1024)
}
fn fixed() -> FixedLimits {
    FixedLimits {
        stack: memory::STACK_SIZE as u64,
        tasks: crate::files::sysctl::threads_max(),
        address_space: memory::ADDRESS_BYTES,
    }
}

impl State {
    pub(super) fn policy(&mut self) -> &Limits {
        self.limits.get_or_insert_with(|| {
            let mut values = MutableLimits([(0, 0); 11]);
            for resource in 0..=15 {
                if let Some(idx) = MutableLimits::index(resource) {
                    let max = match resource {
                        6 => u64::MAX,
                        7 => crate::files::DEFAULT_NR_OPEN.into(),
                        8 | 12 | 13 => 0,
                        _ => fixed().value(resource).unwrap(),
                    };
                    values.0[idx] = if resource == 7 {
                        (soft(), max)
                    } else if resource == 3 {
                        (max, u64::MAX)
                    } else {
                        (max, max)
                    };
                }
            }
            Rc::new(Policy::new(values))
        })
    }
}

pub(super) fn copy(parent: &Limits) -> Limits {
    Rc::new(Policy::new(parent.snapshot()))
}
pub fn stack_limit() -> u64 {
    schedule::with_state(|s| {
        s.limits
            .as_ref()
            .map_or(memory::STACK_SIZE as u64, |p| p.get(3).0)
    })
}
pub fn locked() -> u64 {
    schedule::with_state(|s| s.limits.as_ref().map_or(0, |p| p.get(8).0))
}
pub fn nofile() -> u32 {
    schedule::with_state(|s| s.limits.as_ref().map_or_else(soft, |p| p.get(7).0) as u32)
}

pub(crate) fn check_birth() -> Result<(), u32> {
    let (policy, caller) = schedule::with_state(|t| {
        (
            t.policy().clone(),
            t.ids.get_or_insert_with(Default::default).clone(),
        )
    });
    policy.check_birth(&caller, |uid, limit| {
        if (schedule::statistics().0 as u64) < limit {
            return false;
        }
        let mut count = 0u64;
        schedule::visit(|_, _, t| {
            if t.ids.as_ref().map_or(0, |c| c.uid) == uid {
                count += 1;
            }
        });
        count >= limit
    })
}

pub fn limits(number: u32, args: [u64; 6]) -> Result<u64, u32> {
    let tid = if number == 261 { args[0] as u32 } else { 0 };
    let mut transfer = Transfer::new(number, args);
    result(transfer.advance(&mut User, |resource, next| {
        let caller = schedule::with_state(|t| t.ids.get_or_insert_with(Default::default).clone());
        schedule::target_with_bank(tid, |bank, t| {
            if tid != 0 && tid != schedule::current().tid {
                limits::authorize(&caller, t.ids.get_or_insert_with(Default::default))?;
            }
            let privileged = caller.has_cap(capabilities::SYS_RESOURCE);
            let p = t.policy();
            if !matches!(resource, 3 | 4 | 6 | 7 | 8) && next.is_some() {
                let old = p.exchange(resource, None, fixed(), ceiling(), |_| {}, privileged)?;
                if next != Some(old) {
                    // Keep common validation and privilege errors, without
                    // committing a limit we cannot enforce.
                    Policy::<Local<Active>>::new(p.snapshot()).exchange(
                        resource,
                        next,
                        fixed(),
                        ceiling(),
                        |_| {},
                        privileged,
                    )?;
                    return Err(95);
                }
                return Ok(old);
            }
            p.exchange(
                resource,
                next,
                fixed(),
                ceiling(),
                |soft| {
                    if resource == 3 {
                        memory::set_stack_limit(bank, soft);
                    }
                },
                privileged,
            )
        })?
    }))
    .map(|_| 0)
}
