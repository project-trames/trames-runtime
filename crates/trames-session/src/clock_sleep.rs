// SPDX-License-Identifier: GPL-3.0-or-later
//! Retained sleeps whose clocks can advance independently of host Instant.
use alloc::sync::Arc;
use core::time::Duration;
use std::sync::Mutex;
use trames_kernel::sync::binding::Binding;
use trames_kernel::{signal::IoTask, timers::CpuSleep};
use trames_shared::time::Instant;
use trames_vfs::{BootTimer, Errno, IoSignal};

enum Source {
    Monotonic {
        clock: trames_shared::monotonic::Monotonic,
        deadline: Instant,
        subscription: Mutex<Binding<trames_vfs::IoSubscription>>,
    },
    Process(Arc<CpuSleep>),
    Boot {
        timer: BootTimer,
        fallback: Instant,
        subscription: Mutex<Binding<trames_shared::HostSubscription>>,
    },
}
pub(super) struct ClockSleep {
    source: Source,
    remainder: u64,
}
impl ClockSleep {
    pub fn monotonic(
        clock: &trames_shared::monotonic::Monotonic,
        deadline: Instant,
        remainder: u64,
    ) -> Arc<Self> {
        Arc::new(Self {
            source: Source::Monotonic {
                clock: clock.clone(),
                deadline,
                subscription: Default::default(),
            },
            remainder,
        })
    }
    pub fn new(
        request: trames_kernel::clock::sleep::Request,
        boot: trames_linux::Boottime,
        task: &IoTask,
    ) -> Result<Arc<Self>, Errno> {
        let remainder = request.remaining;
        let source = if request.clock == trames_kernel::clock::sleep::Clock::Process {
            Source::Process(CpuSleep::new(task, request.value, request.absolute)?)
        } else {
            let delay = request.delay(|| boot.elapsed());
            let fallback = Instant::now().checked_add(delay).ok_or(Errno(22))?;
            Source::Boot {
                timer: BootTimer::new(fallback)?,
                fallback,
                subscription: Mutex::default(),
            }
        };
        Ok(Arc::new(Self { source, remainder }))
    }
    pub fn ready(&self) -> bool {
        match &self.source {
            Source::Process(wait) => wait.ready(),
            Source::Monotonic { .. } | Source::Boot { .. } => self.remaining().is_zero(),
        }
    }
    fn remaining(&self) -> Duration {
        match &self.source {
            Source::Monotonic {
                clock, deadline, ..
            } => deadline.saturating_duration_since(clock.now()),
            Source::Process(wait) => wait.remaining(),
            Source::Boot { timer, .. } => timer
                .deadline
                .saturating_sub(trames_shared::boottime::continuous()),
        }
    }
    pub fn deadline(&self) -> Option<Instant> {
        match &self.source {
            Source::Monotonic {
                clock, deadline, ..
            } => clock.host_deadline(*deadline),
            Source::Boot { fallback, .. } => Some(*fallback),
            Source::Process(_) => None,
        }
    }
    pub fn bind(&self, signal: &Arc<IoSignal>) -> trames_shared::io::Result<()> {
        match &self.source {
            Source::Monotonic {
                clock,
                subscription,
                ..
            } => {
                Binding::bind(subscription, || clock.subscribe(signal));
            }
            Source::Process(wait) => wait.bind(signal),
            Source::Boot {
                timer,
                subscription,
                ..
            } => {
                Binding::try_bind(subscription, || {
                    signal.subscribe_host(
                        || {
                            timer.fd().ok_or_else(|| {
                                trames_shared::io::Error::other("cannot duplicate boottime timer")
                            })
                        },
                        false,
                    )
                })?;
            }
        }
        Ok(())
    }
    pub fn interruption(&self) -> (u64, Duration) {
        (self.remainder, self.remaining())
    }
}
