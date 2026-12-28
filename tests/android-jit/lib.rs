// SPDX-License-Identifier: GPL-3.0-or-later
//! Single-session Android 13 JIT smoke test. No product application dependencies.
#![cfg(all(target_arch = "aarch64", target_os = "android"))]
#![recursion_limit = "1024"]
mod android_boot;
use std::{
    io::{self, Write},
    sync::Arc,
    time::{Duration, Instant},
};
use trames_distro::android;
// Match the hosted products. System malloc on Android exhausts its Scudo
// size classes during the framework fork burst.
use trames_host as _;
use trames_linux::{GuestOutput, HostProcess, HostSpawn, HostState, OutputFd};
use trames_session::{MemoryLimits, Runtime, RuntimeOptions};
use trames_vfs::{ConsoleCallbacks, ConsoleIo, Vfs};
fn console() -> Arc<dyn ConsoleIo> {
    Arc::new(ConsoleCallbacks::new(
        |_| Ok(Vec::new()),
        |_, b| {
            let _ = io::stdout().write_all(b);
            Ok(b.len())
        },
        |_, ev| (ev, [0, 0]),
    ))
}
struct Watch {
    display: trames_wayland::Server,
    frame: Instant,
    logger: Option<Arc<HostProcess>>,
    seen: std::collections::BTreeMap<u64, u64>,
    frames: u64,
    start: Instant,
    next: Instant,
    observe: Instant,
    end: Instant,
    launch: Option<HostSpawn>,
    proc: Option<Arc<HostProcess>>,
    env: Vec<Vec<u8>>,
}
impl GuestOutput for Watch {
    fn source_console(&mut self) -> Arc<dyn ConsoleIo> {
        console()
    }
    fn write(&mut self, _: OutputFd, b: &[u8]) -> io::Result<usize> {
        io::stdout().write(b)
    }
    fn waits_for_host(&self) -> bool {
        true
    }
    fn host_interest(&mut self, w: &mut trames_shared::HostWait) -> io::Result<()> {
        w.until(self.end.min(self.next).min(self.frame));
        Ok(())
    }
    fn cancellation_requested(&self) -> bool {
        Instant::now() >= self.end
    }
    fn host_spawn(&mut self) -> Option<HostSpawn> {
        self.launch.take()
    }
    fn poll_host(&mut self, v: &Vfs) -> io::Result<HostState> {
        if Instant::now() >= self.frame {
            self.frame = Instant::now() + Duration::from_millis(16);
            for w in self.display.snapshot().windows {
                if self.seen.get(&w.id) == Some(&w.revision) {
                    continue;
                }
                // The Android composer publishes a single full-screen plane.
                for layer in &w.scene {
                    if let trames_wayland::ImageBuffer::Gpu(g) = &layer.buffer {
                        if let trames_wayland::NativeHandle::Android(data) = g.native_handle() {
                            publish(w.id, &data)?;
                        }
                    }
                }
                if self
                    .display
                    .presented(w.id, w.revision, self.start.elapsed().as_millis() as u32)
                    .is_ok()
                {
                    self.seen.insert(w.id, w.revision);
                    self.frames += 1;
                }
            }
        }
        if Instant::now() >= self.next {
            self.next = Instant::now() + Duration::from_millis(250);
            if std::path::Path::new("stop").exists() {
                return Ok(HostState::Cancelled);
            }
            let t = self.start.elapsed().as_secs();
            let taps = std::mem::take(&mut *TAPS.lock().unwrap());
            for (window, x, y) in taps {
                use trames_wayland::InputEvent::*;
                let time = self.start.elapsed().as_millis() as u32;
                self.display.input(Focus {
                    window: Some(window),
                })?;
                self.display.input(Pointer {
                    window,
                    x: x as f64,
                    y: y as f64,
                    time,
                })?;
                for pressed in [true, false] {
                    self.display.input(Button {
                        button: 272,
                        pressed,
                        time,
                    })?;
                }
                eprintln!("CLICK {time} {window} {x} {y}");
            }
            if Instant::now() < self.observe {
                return Ok(HostState::from_cancelled(self.cancellation_requested()));
            }
            self.observe = Instant::now() + Duration::from_secs(5);
            if let Ok(log) = v.syslog(3, 1024 * 1024) {
                let _ = std::fs::write("kernel-latest", log);
            }
            eprintln!(
                "WATCH t={t} frames={} previous={:?}",
                self.frames,
                self.proc.as_ref().map(|p| (p.pid(), p.status()))
            );
            if self.logger.is_none() && t >= 20 {
                let view = v.with_fresh_stdio();
                view.bind_console(console());
                let p = Arc::new(HostProcess::default());
                self.launch = Some(HostSpawn {
                    argv: [
                        "/system/bin/logcat",
                        "-b",
                        "system",
                        "-b",
                        "main",
                        "-b",
                        "crash",
                        "-b",
                        "events",
                        "-v",
                        "threadtime",
                        "EGL_emulation:V",
                        "libEGL:V",
                        "ANGLE:V",
                        "vulkan:V",
                        "Watchdog:V",
                        "Zygote:I",
                        "ActivityManager:W",
                        "ActivityTaskManager:I",
                        "WindowManager:W",
                        "AndroidRuntime:E",
                        "SystemServer:I",
                        "libc:W",
                        "DEBUG:F",
                        "lowmemorykiller:V",
                        "lmkd:V",
                        "am_kill:I",
                        "am_proc_start:I",
                        "am_anr:I",
                        "am_crash:I",
                        "wm_activity_launch_time:I",
                        "wm_resume_activity:I",
                        "wm_set_resumed_activity:I",
                        "boot_progress_enable_screen:I",
                        "am_proc_died:I",
                        "InputDispatcher:W",
                        "SurfaceFlinger:I",
                        "OpenGLRenderer:E",
                        "SystemUI:E",
                        "*:S",
                    ]
                    .iter()
                    .map(|s| s.as_bytes().to_vec())
                    .collect(),
                    environment: self.env.clone(),
                    vfs: view,
                    process: p.clone(),
                });
                self.logger = Some(p);
                return Ok(HostState::from_cancelled(false));
            }
            if t >= 30
                && std::path::Path::new("observe").exists()
                && self
                    .proc
                    .as_ref()
                    .is_none_or(|p| p.status() != trames_linux::HOST_RUNNING)
            {
                let view = v.with_fresh_stdio();
                view.bind_console(console());
                let p = Arc::new(HostProcess::default());
                let script = r#"
boot=$(getprop sys.boot_completed)
echo boot=$boot anim=$(getprop init.svc.bootanim)
if [ "$boot" = 1 ]; then
    dumpsys -t 10 activity activities | grep -E 'topResumedActivity|mCurrentFocus|mFocusedApp' |head -4
else
    for pid in $(pidof system_server); do
        grep -E 'VmSize|VmRSS|Threads' /proc/$pid/status
    done
    grep MemAvailable /proc/meminfo
fi"#;
                self.launch = Some(HostSpawn {
                    argv: vec![
                        b"/system/bin/sh".to_vec(),
                        b"-c".to_vec(),
                        script.as_bytes().to_vec(),
                    ],
                    environment: self.env.clone(),
                    vfs: view,
                    process: p.clone(),
                });
                self.proc = Some(p);
            }
        }
        Ok(HostState::from_cancelled(self.cancellation_requested()))
    }
}
fn boot() -> Result<(), Box<dyn std::error::Error>> {
    const { assert!(trames_jit_v2::NATIVE_COMPILED) };
    let path = std::env::current_dir()?.join("store");
    let seconds = 3600;
    eprintln!("Opening Android clone, JIT v2 native enabled");
    let mut v = Vfs::open_disk(path, Default::default())?;
    v.configure_managed_uplink(trames_vfs::NetworkMode::Off)?;
    v.retain_kernel_log_bursts();
    android::validate_image(&mut v)?;
    android::prepare(&mut v)?;
    let server = v.enable_wayland(b"/run/trames-wayland")?;
    android::display(&mut v, b"/run/trames-wayland")?;
    android_boot::boot_timeouts(&mut v)?;
    let argv = android::command();
    let env = android::environment();
    let file = v.open_executable(argv[0].as_bytes())?;
    let options = RuntimeOptions {
        memory_limits: MemoryLimits::configured(None, Some(4usize << 30))?,
        vulkan_accelerator: true,
        ..Default::default()
    };
    eprintln!("Starting {argv:?}");
    let mut rt =
        Runtime::<trames_jit_v2::Cpu>::load_file_with_options(file, &argv, &env, v, options)?;
    rt.cpu_count = 4;
    let start = Instant::now();
    let mut watch = Watch {
        display: server,
        frame: start,
        logger: None,
        seen: Default::default(),
        frames: 0,
        start,
        next: start + Duration::from_secs(1),
        observe: start + Duration::from_secs(5),
        end: start + Duration::from_secs(seconds),
        launch: None,
        proc: None,
        env: env.into_iter().map(String::into_bytes).collect(),
    };
    let exit = rt.run(&mut watch, u64::MAX);
    eprintln!(
        "FINISH {:?} exit={exit:?} syscalls={} chunks={} peak={}",
        start.elapsed(),
        rt.metrics.syscalls,
        rt.metrics.worker_chunks,
        rt.metrics.peak_parallel_cpus
    );
    let _ = std::fs::write("kernel-end", rt.linux.vfs.syslog(3, 1024 * 1024)?);
    Ok(())
}
use std::ffi::c_void;
use std::sync::Mutex;
type Ptr = *mut c_void;
#[derive(Default)]
struct Frame {
    revision: u64,
    window: u64,
    rgba: Vec<u8>,
}
static FRAME: Mutex<Frame> = Mutex::new(Frame {
    revision: 0,
    window: 0,
    rgba: Vec::new(),
});
static TAPS: Mutex<Vec<(u64, i32, i32)>> = Mutex::new(Vec::new());
#[link(name = "android")]
unsafe extern "C" {
    fn AHardwareBuffer_lock(b: Ptr, usage: u64, fence: i32, rect: Ptr, out: *mut *mut u8) -> i32;
    fn AHardwareBuffer_unlock(b: Ptr, fence: Ptr) -> i32;
}
#[repr(C)]
#[derive(Default)]
struct Info {
    w: u32,
    h: u32,
    stride: u32,
    format: i32,
    flags: u32,
}
#[link(name = "jnigraphics")]
unsafe extern "C" {
    fn AndroidBitmap_getInfo(env: Ptr, obj: Ptr, i: *mut Info) -> i32;
    fn AndroidBitmap_lockPixels(env: Ptr, obj: Ptr, out: *mut *mut u8) -> i32;
    fn AndroidBitmap_unlockPixels(env: Ptr, obj: Ptr) -> i32;
}
#[unsafe(no_mangle)]
/// # Safety
/// The UI thread supplies its JNI environment and a live mutable Bitmap.
pub unsafe extern "system" fn Java_org_trames_jitlab_Main_render(
    env: Ptr,
    _: Ptr,
    obj: Ptr,
    old: i64,
) -> i64 {
    let f = FRAME.lock().unwrap();
    if f.revision == 0 || old == f.revision as i64 {
        return old;
    }
    let mut i = Info::default();
    let mut dst = std::ptr::null_mut();
    unsafe {
        if AndroidBitmap_getInfo(env, obj, &mut i) != 0
            || (i.w, i.h, i.format) != (1024, 768, 1)
            || i.stride < 4096
            || AndroidBitmap_lockPixels(env, obj, &mut dst) != 0
        {
            return old;
        }
        for y in 0..768 {
            std::ptr::copy_nonoverlapping(
                f.rgba.as_ptr().add(y * 4096),
                dst.add(y * i.stride as usize),
                4096,
            )
        }
        AndroidBitmap_unlockPixels(env, obj);
    }
    f.revision as i64
}
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_trames_jitlab_Main_tap(_: Ptr, _: Ptr, x: i32, y: i32) {
    let id = FRAME.lock().unwrap().window;
    TAPS.lock().unwrap().push((id, x, y));
}
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_trames_jitlab_Main_start(_: Ptr, _: Ptr, directory: i32) {
    // Java transfers the descriptor to this dedicated test process.
    if unsafe { libc::fchdir(directory) } != 0 {
        unsafe { libc::close(directory) };
        return;
    }
    unsafe { libc::close(directory) };
    let Ok(out) = std::fs::File::create("boot.log") else {
        return;
    };
    use std::os::fd::AsRawFd;
    unsafe {
        libc::dup2(out.as_raw_fd(), 1);
        libc::dup2(out.as_raw_fd(), 2);
    }
    eprintln!("boot result {:?}", boot());
}

fn publish(window: u64, data: &trames_graphics::AndroidBuffer) -> io::Result<()> {
    use trames_graphics::Format;
    let info = data.info;
    if (info.width, info.height) != (1024, 768)
        || !matches!(info.format, Format::Rgba8 | Format::Bgra8)
    {
        return Ok(());
    }
    let mut f = FRAME.lock().unwrap();
    f.rgba.resize(4096 * 768, 0);
    let mut src = std::ptr::null_mut();
    // The retained plane outlives this synchronous CPU read. Allocation
    // validated pitch and extent. Copy only the visible pixels of each row.
    unsafe {
        let err = AHardwareBuffer_lock(data.as_ptr(), 3, -1, std::ptr::null_mut(), &mut src);
        if err != 0 {
            return Err(io::Error::from_raw_os_error(err.abs()));
        }
        for (y, row) in f.rgba.chunks_exact_mut(4096).enumerate() {
            std::ptr::copy_nonoverlapping(
                src.add(y * info.pitch as usize),
                row.as_mut_ptr(),
                row.len(),
            );
        }
        let err = AHardwareBuffer_unlock(data.as_ptr(), std::ptr::null_mut());
        if err != 0 {
            return Err(io::Error::from_raw_os_error(err.abs()));
        }
    }
    if info.format == Format::Bgra8 {
        for pixel in f.rgba.chunks_exact_mut(4) {
            pixel.swap(0, 2)
        }
    }
    if f.revision == 0 {
        eprintln!("First Android frame {info:?}");
    }
    f.window = window;
    f.revision += 1;
    Ok(())
}
