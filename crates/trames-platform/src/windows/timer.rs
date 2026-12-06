// SPDX-License-Identifier: GPL-3.0-or-later
//! Sleep-aware native deadlines, driven by existing executor waits. One process
//! power subscription wakes actual timer resources; it carries no guest state.
use super::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::{
    collections::BTreeMap,
    ffi::c_void,
    io,
    sync::{
        atomic::{AtomicU64, Ordering::Relaxed},
        Arc, Mutex, OnceLock, Weak,
    },
    time::Duration,
};
use windows_sys::Win32::{
    System::{
        Power::{PowerRegisterSuspendResumeNotification, DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS},
        Threading::*,
        WindowsProgramming::QueryInterruptTimePrecise,
    },
    UI::WindowsAndMessaging::{
        DEVICE_NOTIFY_CALLBACK, PBT_APMRESUMEAUTOMATIC, PBT_APMRESUMESUSPEND,
    },
};

pub fn continuous_time() -> Duration {
    let mut ticks = 0;
    // Native interrupt time is monotonic and includes time in low-power states.
    unsafe {
        QueryInterruptTimePrecise(&mut ticks);
    }
    Duration::new(ticks / 10_000_000, ((ticks % 10_000_000) * 100) as u32)
}
struct PowerContext {
    timers: Mutex<BTreeMap<usize, Weak<Timer>>>,
}
struct PowerHook {
    context: Box<PowerContext>,
    // Native subscription and its immutable parameter block intentionally have
    // process lifetime, like Winsock startup. Timer entries themselves are weak
    // and are removed at final resource close; there is no per-timer leak.
    _registration: usize,
    _parameters: usize,
}
static POWER: OnceLock<PowerHook> = OnceLock::new();
static INITIALIZING: Mutex<()> = Mutex::new(());
fn power() -> io::Result<&'static PowerHook> {
    if let Some(power) = POWER.get() {
        return Ok(power);
    }
    let _initializing = INITIALIZING.lock().unwrap();
    if let Some(power) = POWER.get() {
        return Ok(power);
    }
    let context = Box::new(PowerContext {
        timers: Mutex::default(),
    });
    let mut parameters = Box::new(DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS {
        Callback: Some(power_changed),
        Context: (&raw const *context).cast_mut().cast(),
    });
    let mut registration = std::ptr::null_mut();
    let status = unsafe {
        PowerRegisterSuspendResumeNotification(
            DEVICE_NOTIFY_CALLBACK,
            (&raw mut *parameters).cast(),
            &mut registration,
        )
    };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    let hook = PowerHook {
        context,
        _registration: registration as usize,
        _parameters: Box::into_raw(parameters) as usize,
    };
    let _ = POWER.set(hook);
    Ok(POWER.get().unwrap())
}
unsafe extern "system" fn power_changed(
    context: *const c_void,
    kind: u32,
    _: *const c_void,
) -> u32 {
    if matches!(kind, PBT_APMRESUMEAUTOMATIC | PBT_APMRESUMESUSPEND) {
        // The context and native registration have process lifetime. Each actual
        // timer is upgraded before dropping the registry lock and touching it.
        let context = unsafe { &*context.cast::<PowerContext>() };
        let timers: Vec<_> = context
            .timers
            .lock()
            .unwrap()
            .values()
            .filter_map(Weak::upgrade)
            .collect();
        for timer in timers {
            timer.resumed();
        }
    }
    0
}
struct Timer {
    fd: OwnedFd,
    resume: AtomicU64,
    armed: AtomicU64,
}
impl Timer {
    fn resumed(&self) {
        let immediate = -1;
        // A Windows relative waitable timer stops during sleep. On resume, wake
        // the original executor so it decides against interrupt-time deadlines.
        unsafe {
            SetWaitableTimerEx(
                self.fd.as_raw_fd().handle().unwrap() as _,
                &immediate,
                0,
                None,
                std::ptr::null(),
                std::ptr::null(),
                0,
            );
        }
        // Increment after the native operation. Arming compares both sides of
        // its own operation, so this cannot leave a stale sleep-excluding delay.
        self.resume.fetch_add(1, Relaxed);
    }
}
impl Drop for Timer {
    fn drop(&mut self) {
        if let Some(power) = POWER.get() {
            power
                .context
                .timers
                .lock()
                .unwrap()
                .remove(&(self as *const Self as usize));
        }
    }
}
#[derive(Clone)]
pub struct SleepTimer(Arc<Timer>);
impl SleepTimer {
    pub fn new() -> io::Result<Self> {
        let power = power()?;
        let handle = unsafe {
            CreateWaitableTimerExW(
                std::ptr::null(),
                std::ptr::null(),
                CREATE_WAITABLE_TIMER_MANUAL_RESET,
                TIMER_MODIFY_STATE
                    | windows_sys::Win32::System::Threading::SYNCHRONIZATION_SYNCHRONIZE,
            )
        };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        let timer = Arc::new(Timer {
            fd: unsafe { OwnedFd::from_raw_fd(RawFd::Event(handle as isize)) },
            resume: AtomicU64::new(0),
            armed: AtomicU64::new(0),
        });
        power
            .context
            .timers
            .lock()
            .unwrap()
            .insert(Arc::as_ptr(&timer) as usize, Arc::downgrade(&timer));
        Ok(Self(timer))
    }
    pub fn lease(&self) -> Arc<dyn Send + Sync> {
        self.0.clone()
    }
    pub fn needs_rearm(&self) -> bool {
        self.0.resume.load(Relaxed) != self.0.armed.load(Relaxed)
            // Native expiry is a wake hint. Windows timer resolution can place
            // it before the precise interrupt-time target; reset/rearm that
            // signal rather than repeatedly waking an executor until the target.
            || unsafe { WaitForSingleObject(self.0.fd.as_raw_fd().handle().unwrap() as _, 0) }
                == windows_sys::Win32::Foundation::WAIT_OBJECT_0
    }
    pub fn arm(&self, deadline: Duration) -> io::Result<()> {
        loop {
            let generation = self.0.resume.load(Relaxed);
            let remaining = deadline.saturating_sub(continuous_time());
            let ticks = remaining
                .as_nanos()
                .div_ceil(100)
                .max(1)
                .min(i64::MAX as u128) as i64;
            let due = -ticks;
            if unsafe {
                SetWaitableTimerEx(
                    self.0.fd.as_raw_fd().handle()? as _,
                    &due,
                    0,
                    None,
                    std::ptr::null(),
                    std::ptr::null(),
                    0,
                )
            } == 0
            {
                return Err(io::Error::last_os_error());
            }
            if self.0.resume.load(Relaxed) == generation {
                self.0.armed.store(generation, Relaxed);
                return Ok(());
            }
            // Retry only if an actual resume overlapped this native arm.
        }
    }
    pub fn drain(&self) -> io::Result<()> {
        // Setting resets a manual timer's signal; cancellation alone does not.
        let future = -i64::MAX;
        if unsafe {
            SetWaitableTimerEx(
                self.0.fd.as_raw_fd().handle()? as _,
                &future,
                0,
                None,
                std::ptr::null(),
                std::ptr::null(),
                0,
            )
        } == 0
            || unsafe { CancelWaitableTimer(self.0.fd.as_raw_fd().handle()? as _) } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}
impl AsFd for SleepTimer {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.fd.as_fd()
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn ready(timer: &SleepTimer, timeout: i32) -> i32 {
        let mut fd = crate::pollfd {
            fd: timer.as_fd().as_raw_fd(),
            events: crate::POLLIN,
            revents: 0,
        };
        unsafe { crate::poll(&mut fd, 1, timeout) }
    }
    #[test]
    fn original_waitable_timer_expires_rearms_and_observes_a_resume_notification() {
        let timer = SleepTimer::new().unwrap();
        timer
            .arm(continuous_time() + Duration::from_millis(20))
            .unwrap();
        assert_eq!(ready(&timer, 2000), 1);
        assert_eq!(ready(&timer, 0), 1); // manual state is not consumed by querying.
        timer.drain().unwrap();
        assert_eq!(ready(&timer, 0), 0);
        let target = continuous_time() + Duration::from_secs(3600);
        timer.arm(target).unwrap();
        assert!(!timer.needs_rearm());
        timer.0.resumed(); // Only this original timer; no actual host suspension.
        assert_eq!(ready(&timer, 2000), 1);
        assert!(timer.needs_rearm());
        timer.arm(target).unwrap();
        assert!(!timer.needs_rearm());
        assert_eq!(ready(&timer, 0), 0);
    }
}
