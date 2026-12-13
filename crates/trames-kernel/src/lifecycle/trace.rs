// SPDX-License-Identifier: GPL-3.0-or-later
//! Ptrace job-control transitions under the task's relationship transaction.
//! A pending request asks the scheduler to revisit the tracee. Listening and
//! continued events keep the task parked until an actual request arrives.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Voluntary,
    Inherited,
    Attach,
    Seize,
}

#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub enum Control {
    #[default]
    Idle,
    Attach,
    Group,
    Interrupt,
    // Remember the already reported group stop across delayed notifications.
    Listening(Option<u64>),
    // SIGCONT arrived while the tracer still owns PTRACE_EVENT_STOP.
    Continued,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Event {
    pub status: u32,
    pub generation: Option<u64>,
}

impl Control {
    pub fn new(mode: Mode, stopped: bool) -> Self {
        match mode {
            Mode::Attach => Self::Attach,
            Mode::Seize if stopped => Self::Group,
            _ => Self::Idle,
        }
    }

    pub fn pending(self) -> bool {
        matches!(self, Self::Attach | Self::Group | Self::Interrupt)
    }

    /// A plain group stop can expire before dispatch. It must never replace
    /// an explicit interrupt or an initial attach, which survive SIGCONT.
    pub fn job_event(
        &mut self,
        mode: Mode,
        held_status: Option<u32>,
        continued: bool,
        current: Option<u64>,
    ) -> bool {
        if mode != Mode::Seize {
            return false;
        }
        if let Some(status) = held_status {
            if continued && status >> 8 == 128 {
                *self = Self::Continued;
            }
            return false;
        }
        if let Self::Listening(observed) = *self {
            if continued || current.is_some() && current != observed {
                *self = Self::Interrupt;
                return true;
            }
        } else if !continued && current.is_some() && !self.pending() {
            *self = Self::Group;
            return true;
        }
        false
    }

    /// Recheck under the same transaction that consumes the held event.
    /// The group may have stopped before LISTEN acquired the trace slot.
    pub fn listen(&mut self, observed: Option<u64>, current: Option<u64>) -> bool {
        *self = if *self == Self::Continued || current.is_some() && current != observed {
            Self::Interrupt
        } else {
            Self::Listening(observed)
        };
        self.pending()
    }

    pub fn resume(&mut self, mode: Mode, stopped: bool) -> bool {
        *self = if mode == Mode::Seize && stopped {
            Self::Group
        } else {
            Self::Idle
        };
        self.pending()
    }

    pub fn take(
        &mut self,
        mode: Mode,
        event: impl FnOnce() -> Option<(u32, u64)>,
    ) -> Option<Event> {
        if !self.pending() {
            return None;
        }
        let request = core::mem::take(self);
        let (signal, generation) = match event() {
            Some((signal, generation)) => (signal, Some(generation)),
            None if request == Self::Group => return None,
            None if request == Self::Attach && mode != Mode::Seize => (19, None),
            None => (5, None),
        };
        let status = if mode == Mode::Seize {
            signal | (128 << 8)
        } else {
            signal
        };
        Some(Event { status, generation })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interrupt_survives_a_transient_group_stop() {
        for mut control in [Control::Interrupt, Control::Attach, Control::Idle] {
            let initial = control;
            control.job_event(Mode::Seize, None, false, Some(7));
            control.job_event(Mode::Seize, None, true, None);
            let event = control.take(Mode::Seize, || None);
            assert_eq!(
                event.map(|e| e.status),
                (initial != Control::Idle).then_some(0x8005)
            );
            assert_eq!(control, Control::Idle);
        }
    }

    #[test]
    fn listen_ignores_delayed_delivery_of_the_observed_stop() {
        let mut control = Control::Idle;
        assert!(!control.listen(Some(1), Some(1)));
        assert!(!control.job_event(Mode::Seize, None, false, Some(1)));
        assert_eq!(control.take(Mode::Seize, || unreachable!()), None);
        assert!(control.job_event(Mode::Seize, None, false, Some(2)));
        assert_eq!(
            control.take(Mode::Seize, || Some((19, 2))),
            Some(Event {
                status: 0x8013,
                generation: Some(2)
            })
        );
        assert!(!control.pending());
    }

    #[test]
    fn continue_is_consumed_by_listen_or_discarded_on_resume() {
        let mut control = Control::Idle;
        for resume in [true, false] {
            assert!(!control.job_event(Mode::Seize, Some(0x8005), true, None));
            assert!(!control.pending());
            if resume {
                assert!(!control.resume(Mode::Seize, false));
                assert_eq!(control, Control::Idle);
            } else {
                assert!(control.listen(None, None));
                assert_eq!(control.take(Mode::Seize, || None).unwrap().status, 0x8005);
            }
        }
    }
}
