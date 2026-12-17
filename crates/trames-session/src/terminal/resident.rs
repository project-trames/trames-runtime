// SPDX-License-Identifier: GPL-3.0-or-later
//! On a resident boot CPU the execution turn can park inside the outer
//! embedding wait. Give the same PTY pump an owned executor registration so
//! nested waits and ordinary job boundaries can service the device too.
use super::*;
use trames_shared::{state::Slot, IoSignal, IoSubscription, Protocol, ProtocolTurn, Readiness};

struct Transfer {
    pair: Arc<Pty>,
    device: Box<dyn GuestOutput + Send>,
    output: ConsoleOutput,
    binding: Option<IoSubscription>,
}
pub(super) struct Port {
    changed: Arc<Readiness>,
    transfer: Slot<Option<Transfer>>,
}
impl Port {
    pub(super) fn new(
        pair: Arc<Pty>,
        device: Box<dyn GuestOutput + Send>,
        changed: Arc<Readiness>,
    ) -> Arc<Self> {
        Arc::new(Self {
            changed,
            transfer: Slot::new(Some(Transfer {
                pair,
                device,
                output: ConsoleOutput::default(),
                binding: None,
            })),
        })
    }
    pub(super) fn retire(&self) -> ConsoleOutput {
        // Only the boot driver's synchronous call chain enters progress or
        // retires it. IRQ and remote callbacks only publish notifications.
        let transfer = self.transfer.take().expect("live terminal");
        self.changed.notify_atomic();
        transfer.output
    }
}
impl Protocol for Port {
    fn identity(&self) -> usize {
        self as *const Self as usize
    }
    fn alive(&self) -> bool {
        self.transfer.with(|t| t.is_some())
    }
    fn changed(&self) -> Arc<Readiness> {
        self.changed.clone()
    }
    fn progress(&self, signal: &Arc<IoSignal>) -> io::Result<ProtocolTurn> {
        let mut state = self.transfer.take().expect("single terminal owner");
        if state.binding.is_none() {
            state.binding = Some(state.pair.subscribe(signal));
        }
        let result = (|| {
            // A successful short transfer schedules a retry. A full ring,
            // empty input or full line discipline waits for real readiness.
            let count = pump_input(&state.pair, &mut *state.device)?;
            refill(&state.pair, &mut state.output)?;
            let sent = send(&mut *state.device, &mut state.output)?;
            if count || sent {
                signal.notify();
            }
            Ok(ProtocolTurn::Observed((Vec::new(), None)))
        })();
        drop(self.transfer.replace(Some(state)));
        result
    }
}
