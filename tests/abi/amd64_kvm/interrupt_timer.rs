// SPDX-License-Identifier: GPL-3.0-or-later
//! Standalone probe signal driver. Production Linux already owns its retained
//! worker timer/kick implementation; this fixture creates no service thread.
use super::transport::{Result, Vm};
use std::{cell::Cell, ptr, time::Duration};

#[derive(Clone, Copy)]
struct Active {
    pointer: *mut u8,
    timer: libc::timer_t,
}
thread_local! {
    static ACTIVE: Cell<Option<Active>> = const { Cell::new(None) };
}
unsafe extern "C" fn handler(_: i32, info: *mut libc::siginfo_t, _: *mut libc::c_void) {
    if info.is_null() {
        return;
    }
    let code = unsafe { (*info).si_code };
    if code != libc::SI_TIMER && code != libc::SI_TKILL {
        return;
    }
    let _ = ACTIVE.try_with(|active| {
        let Some(active) = active.get() else {
            return;
        };
        if code == libc::SI_TIMER {
            // Ignore a queued old expiry if this retained timer was rearmed.
            let expired = unsafe {
                let errno = libc::__errno_location();
                let saved = *errno;
                let mut remaining: libc::itimerspec = std::mem::zeroed();
                let result = libc::timer_gettime(active.timer, &mut remaining);
                *errno = saved;
                result != 0 || (remaining.it_value.tv_sec == 0 && remaining.it_value.tv_nsec == 0)
            };
            if !expired {
                return;
            }
        }
        // SAFETY: creator-thread signal delivery is blocked while the guard
        // publishes/retires this pointer. No Rust reference aliases the byte.
        unsafe { active.pointer.write_volatile(1) };
    });
}
pub struct Timer {
    timer: libc::timer_t,
    signals: [i32; 2],
    _thread: std::marker::PhantomData<std::rc::Rc<()>>,
}
impl Timer {
    pub fn new() -> Result<Self> {
        let signals = [libc::SIGRTMIN() + 6, libc::SIGRTMIN() + 7];
        for signal in signals {
            let mut old: libc::sigaction = unsafe { std::mem::zeroed() };
            if unsafe { libc::sigaction(signal, ptr::null(), &mut old) } != 0 {
                return Err(std::io::Error::last_os_error().into());
            }
            if old.sa_sigaction != libc::SIG_DFL {
                return Err("probe signal already has an owner".into());
            }
            let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
            action.sa_flags = libc::SA_SIGINFO;
            action.sa_sigaction = handler as *const () as usize;
            unsafe { libc::sigemptyset(&mut action.sa_mask) };
            if unsafe { libc::sigaction(signal, &action, ptr::null_mut()) } != 0 {
                return Err(std::io::Error::last_os_error().into());
            }
        }
        let mut event: libc::sigevent = unsafe { std::mem::zeroed() };
        event.sigev_notify = libc::SIGEV_THREAD_ID;
        event.sigev_signo = signals[0];
        event.sigev_notify_thread_id = unsafe { libc::syscall(libc::SYS_gettid) } as i32;
        let mut timer: libc::timer_t = unsafe { std::mem::zeroed() };
        if unsafe { libc::timer_create(libc::CLOCK_MONOTONIC, &mut event, &mut timer) } != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(Self {
            timer,
            signals,
            _thread: std::marker::PhantomData,
        })
    }
    pub fn kick_signal(&self) -> i32 {
        self.signals[1]
    }
    pub fn enter(&self, vm: &Vm, duration: Duration) -> Result<Option<u32>> {
        let mut mask: libc::sigset_t = unsafe { std::mem::zeroed() };
        let mut old: libc::sigset_t = unsafe { std::mem::zeroed() };
        unsafe {
            libc::sigemptyset(&mut mask);
            for signal in self.signals {
                libc::sigaddset(&mut mask, signal);
            }
        }
        let error = unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, &mask, &mut old) };
        if error != 0 {
            return Err(std::io::Error::from_raw_os_error(error).into());
        }
        assert!(ACTIVE.with(|active| active.get().is_none()));
        let guard = Guard {
            timer: self.timer,
            mask,
            old,
            pointer: unsafe { vm.immediate_exit_pointer() },
        };
        unsafe { guard.pointer.write_volatile(0) };
        ACTIVE.with(|active| {
            active.set(Some(Active {
                pointer: guard.pointer,
                timer: self.timer,
            }))
        });
        let spec = libc::itimerspec {
            it_interval: libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            },
            it_value: libc::timespec {
                tv_sec: duration.as_secs() as _,
                tv_nsec: duration.subsec_nanos().max(1) as _,
            },
        };
        if unsafe { libc::timer_settime(self.timer, 0, &spec, ptr::null_mut()) } != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        let mut running = old;
        unsafe {
            for signal in self.signals {
                libc::sigdelset(&mut running, signal);
            }
        }
        let error = unsafe { libc::pthread_sigmask(libc::SIG_SETMASK, &running, ptr::null_mut()) };
        if error != 0 {
            return Err(std::io::Error::from_raw_os_error(error).into());
        }
        let result = vm.step_interruptible();
        drop(guard);
        result
    }
}
struct Guard {
    timer: libc::timer_t,
    mask: libc::sigset_t,
    old: libc::sigset_t,
    pointer: *mut u8,
}
impl Drop for Guard {
    fn drop(&mut self) {
        unsafe {
            libc::pthread_sigmask(libc::SIG_BLOCK, &self.mask, ptr::null_mut());
            let zero: libc::itimerspec = std::mem::zeroed();
            libc::timer_settime(self.timer, 0, &zero, ptr::null_mut());
            ACTIVE.with(|active| active.set(None));
            self.pointer.write_volatile(0);
            libc::pthread_sigmask(libc::SIG_SETMASK, &self.old, ptr::null_mut());
        }
    }
}
impl Drop for Timer {
    fn drop(&mut self) {
        unsafe { libc::timer_delete(self.timer) };
    }
}
