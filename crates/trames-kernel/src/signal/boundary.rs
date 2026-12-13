// SPDX-License-Identifier: GPL-3.0-or-later
//! Task state at a potential signal-delivery boundary. Shared by the
//! dispatcher and the last readiness check before releasing a CPU slot.
use super::Disposition;

#[derive(Clone, Copy, Default)]
pub enum DeviceWait {
    #[default]
    None,
    BeforeSubmission,
    Submitted,
}

#[derive(Clone, Copy, Default)]
pub struct Boundary {
    /// An accepted operation must reach a resumable point before user code.
    pub committed: bool,
    pub hardware_wait: bool,
    pub device: DeviceWait,
}

impl Boundary {
    /// Linux io_submit retains the submission even before a copy is attached.
    /// Other operations expose the actual state of the retained request.
    pub fn io_committed(number: u32, copying: impl FnOnce() -> bool) -> bool {
        number == 2 || copying()
    }

    pub fn holds_stop(self) -> bool {
        self.committed || self.hardware_wait || matches!(self.device, DeviceWait::Submitted)
    }

    /// A handler can replace a hardware retry. Device waits retain their
    /// original register context even before a submission has been accepted.
    pub fn allows_handler(self) -> bool {
        !self.committed && matches!(self.device, DeviceWait::None)
    }

    pub fn should_wake(
        disposition: Disposition,
        boundary: impl FnOnce() -> Self,
        interrupt_needed: impl FnOnce() -> bool,
    ) -> bool {
        match disposition {
            Disposition::Terminate | Disposition::Ignore => true,
            Disposition::Stop => !boundary().holds_stop(),
            Disposition::Handler => interrupt_needed() || boundary().allows_handler(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wake_matches_dispatch_unless_a_resource_needs_an_interrupt() {
        for device in [
            DeviceWait::None,
            DeviceWait::BeforeSubmission,
            DeviceWait::Submitted,
        ] {
            for committed in [false, true] {
                for hardware_wait in [false, true] {
                    let state = Boundary {
                        committed,
                        hardware_wait,
                        device,
                    };
                    assert_eq!(
                        Boundary::should_wake(Disposition::Stop, || state, || unreachable!()),
                        !committed && !hardware_wait && !matches!(device, DeviceWait::Submitted)
                    );
                    assert_eq!(
                        Boundary::should_wake(Disposition::Handler, || state, || false),
                        !committed && matches!(device, DeviceWait::None)
                    );
                }
            }
        }
        assert!(Boundary::should_wake(
            Disposition::Handler,
            || unreachable!(),
            || true
        ));
        for disposition in [Disposition::Terminate, Disposition::Ignore] {
            assert!(Boundary::should_wake(
                disposition,
                || unreachable!(),
                || unreachable!()
            ));
        }
    }

    #[test]
    fn io_holds_follow_the_accepted_request_except_for_submission() {
        assert!(Boundary::io_committed(2, || unreachable!()));
        for number in [117, 270, 271, 29] {
            assert!(!Boundary::io_committed(number, || false));
            assert!(Boundary::io_committed(number, || true));
        }
    }
}
