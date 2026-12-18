// SPDX-License-Identifier: GPL-3.0-or-later
//! Exercise the original Session scheduler and resource handlers on amd64 KVM.
#![recursion_limit = "512"]

#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
fn main() {
    eprintln!("requires Linux/amd64 with KVM");
    std::process::exit(1);
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use trames_session::{MemoryLimits, Runtime, RuntimeOptions};
    let arguments: Vec<_> = std::env::args().skip(1).collect();
    let fixture = match arguments.first().map(String::as_str) {
        Some("--uring-only") => Some("uring"),
        Some("--mmsg-only") => Some("mmsg"),
        Some("--locks-only") => Some("locks"),
        Some("--vulkan-only") => Some("vulkan"),
        Some("--vulkan-disabled-only") => Some("vulkan-disabled"),
        Some("--video-only") => Some("video"),
        Some("--video-disabled-only") => Some("video-disabled"),
        Some("--audio-only") => Some("audio"),
        Some("--audio-disabled-only") => Some("audio-disabled"),
        Some("--splice-only") => Some("splice"),
        Some("--xattr-only") => Some("xattr"),
        Some("--nodes-only") => Some("nodes"),
        Some("--allocation-only") => Some("allocation"),
        Some("--personality-only") => Some("personality"),
        Some("--halt-only") => Some("halt"),
        Some("--poweroff-only") => Some("poweroff"),
        Some("--sandbox-only") => Some("sandbox"),
        Some("--inotify-only") => Some("inotify"),
        Some("--system-info-only") => Some("system-info"),
        Some("--statfs-only") => Some("statfs"),
        Some("--memory-queries-only") => Some("memory-queries"),
        Some("--udp-errors-only") => Some("udp-errors"),
        _ => None,
    };
    if let Some(fixture) = fixture {
        assert_eq!(
            arguments.len(),
            2,
            "usage: amd64-session --{fixture}-only FIXTURE.elf"
        );
        let image = std::fs::read(&arguments[1])?;
        let mut vfs = trames_vfs::Vfs::default();
        if matches!(fixture, "mmsg" | "udp-errors") {
            vfs.configure_network(trames_vfs::NetworkMode::Loopback)?;
        }
        if matches!(fixture, "audio" | "video" | "vulkan") {
            vfs.import_file(format!("/{fixture}-test").as_bytes(), image.clone())?;
            vfs.chmod_at(-100, format!("/{fixture}-test").as_bytes(), 0o755)?;
        }
        let mut runtime = Runtime::<trames_kvm::x86_64::Cpu>::load_with_options(
            &image,
            &[format!("/{fixture}-test")],
            &[],
            vfs,
            RuntimeOptions {
                audio_output: fixture == "audio",
                video_accelerator: fixture == "video",
                vulkan_accelerator: fixture == "vulkan",
                memory_limits: MemoryLimits {
                    per_process: 32 << 20,
                    total: 128 << 20,
                },
                ..Default::default()
            },
        )?;
        runtime.cpu_count =
            std::env::var("TRAMES_TEST_CPUS").map_or(Ok(2), |value| value.parse::<usize>())?;
        assert!((1..=4).contains(&runtime.cpu_count));
        runtime.linux.trace = std::env::var_os("TRAMES_SYSCALL_TRACE").is_some();
        let mut output = trames_linux_abi::CapturedOutput::default();
        let exit = runtime.run(&mut output, u64::MAX)?;
        eprintln!(
            "{fixture} exit={exit:?}, stdout={:?}, stderr={:?}, syscalls={}",
            output.stdout.snapshot(),
            output.stderr.snapshot(),
            runtime.metrics.syscalls
        );
        assert_eq!(exit.code, 0);
        assert_eq!(
            output.stdout.snapshot(),
            format!("{fixture}-amd64 ok\n").as_bytes()
        );
        assert!(output.stderr.snapshot().is_empty());
        if fixture == "uring" {
            println!("{{\"hardware_executed\":true,\"production_session\":true,\"io_uring\":true,\"registered_resources\":true,\"pipe_wakeup\":true,\"epoll_eventfd\":true,\"timeouts\":true,\"seccomp_native_entry\":true}}");
        } else if fixture == "mmsg" {
            println!("{{\"hardware_executed\":true,\"production_session\":true,\"mmsg\":true,\"unix_rights\":true,\"udp_loopback\":true,\"thread_wakeup\":true,\"partial_fault\":true,\"seccomp_native_entry\":true}}");
        } else if fixture == "memory-queries" {
            println!("{{\"hardware_executed\":true,\"production_session\":true,\"msync\":true,\"mincore\":true,\"madvise\":true,\"cow_writeback\":true}}");
        } else if matches!(fixture, "halt" | "poweroff") {
            println!("{{\"hardware_executed\":true,\"production_session\":true,\"guest_power_control\":\"{fixture}\",\"host_power_api\":false}}");
        } else if matches!(fixture, "vulkan" | "vulkan-disabled") {
            println!("{{\"hardware_executed\":true,\"production_session\":true,\"vulkan_bridge\":\"{fixture}\",\"host_driver_opened\":false}}");
        } else if matches!(fixture, "video" | "video-disabled") {
            println!("{{\"hardware_executed\":true,\"production_session\":true,\"video_bridge\":\"{fixture}\",\"host_decoder_opened\":false}}");
        } else if matches!(fixture, "audio" | "audio-disabled") {
            println!("{{\"hardware_executed\":true,\"production_session\":true,\"audio_bridge\":\"{fixture}\",\"host_stream_opened\":false}}");
        } else if fixture == "splice" {
            println!("{{\"hardware_executed\":true,\"production_session\":true,\"splice\":true,\"tee\":true,\"backpressure\":true,\"signal_interrupt\":true,\"seccomp_native_entry\":true}}");
        } else if fixture == "xattr" {
            println!("{{\"hardware_executed\":true,\"production_session\":true,\"xattr\":true,\"nofollow\":true,\"descriptor_lifetime\":true}}");
        } else if fixture == "nodes" {
            println!("{{\"hardware_executed\":true,\"production_session\":true,\"mknod\":true,\"mknodat\":true,\"fifo_lifecycle\":true}}");
        } else if fixture == "allocation" {
            println!("{{\"hardware_executed\":true,\"production_session\":true,\"fallocate\":true,\"keep_size\":true,\"shared_mapping\":true}}");
        } else if fixture == "personality" {
            println!("{{\"hardware_executed\":true,\"production_session\":true,\"personality\":true,\"seccomp_native_entry\":true}}");
        } else if fixture == "sandbox" {
            println!("{{\"hardware_executed\":true,\"production_session\":true,\"capabilities\":true,\"mount_namespace\":true,\"permission_enforcement\":true}}");
        } else if fixture == "inotify" {
            println!("{{\"hardware_executed\":true,\"production_session\":true,\"inotify\":true,\"watch_lifecycle\":true}}");
        } else if fixture == "system-info" {
            println!("{{\"hardware_executed\":true,\"production_session\":true,\"sysinfo\":true,\"uts_namespace\":true}}");
        } else if fixture == "statfs" {
            println!("{{\"hardware_executed\":true,\"production_session\":true,\"lp64_statfs\":true,\"libc_statvfs\":true}}");
        } else if fixture == "udp-errors" {
            println!("{{\"hardware_executed\":true,\"production_session\":true,\"udp_error_queue\":true,\"original_datagram_preserved\":true}}");
        } else {
            println!("{{\"hardware_executed\":true,\"production_session\":true,\"record_locks\":true,\"posix_fork_wait\":true,\"ofd_thread_wait\":true,\"seccomp_native_entry\":true,\"cpus\":{}}}", runtime.cpu_count);
        }
        return Ok(());
    }
    assert!(
        (2..=3).contains(&arguments.len()),
        "usage: amd64-session MAIN.elf CHILD.elf [LIBC.elf]"
    );
    let main = std::fs::read(&arguments[0])?;
    let child = std::fs::read(&arguments[1])?;
    let mut vfs = trames_vfs::Vfs::default();
    vfs.import_executable(b"/child", child)?;
    let mut runtime = Runtime::<trames_kvm::x86_64::Cpu>::load_with_options(
        &main,
        &["/main".into()],
        &[],
        vfs,
        RuntimeOptions {
            memory_limits: MemoryLimits {
                per_process: 32 << 20,
                total: 128 << 20,
            },
            ..Default::default()
        },
    )?;
    runtime.cpu_count = 2;
    runtime.linux.trace = std::env::var_os("TRAMES_SYSCALL_TRACE").is_some();
    let mut output = trames_linux_abi::CapturedOutput::default();
    let exit = runtime.run(&mut output, u64::MAX)?;
    let stdout = output.stdout.snapshot();
    eprintln!(
        "exit={exit:?}, stdout={:?}, stderr={:?}",
        String::from_utf8_lossy(&stdout),
        output.stderr.snapshot()
    );
    assert_eq!(exit.code, 0);
    assert_eq!(stdout, b"child-exec\nsession-amd64 ok\n");
    println!("{{\"hardware_executed\":true,\"production_session\":true,\"tls\":true,\"vdso\":true,\"signals\":true,\"fork_exec_wait\":true,\"clone_tls_tid\":true,\"seccomp_native_entry\":true}}");
    if let Some(path) = arguments.get(2) {
        let image = std::fs::read(path)?;
        let mut runtime = Runtime::<trames_kvm::x86_64::Cpu>::load_with_options(
            &image,
            &["/libc-test".into()],
            &[],
            trames_vfs::Vfs::default(),
            RuntimeOptions {
                memory_limits: MemoryLimits {
                    per_process: 32 << 20,
                    total: 128 << 20,
                },
                ..Default::default()
            },
        )?;
        runtime.cpu_count = 2;
        runtime.linux.trace = std::env::var_os("TRAMES_SYSCALL_TRACE").is_some();
        let mut output = trames_linux_abi::CapturedOutput::default();
        let exit = runtime.run(&mut output, u64::MAX)?;
        eprintln!(
            "libc exit={exit:?}, stdout={:?}, stderr={:?}, syscalls={}",
            output.stdout.snapshot(),
            output.stderr.snapshot(),
            runtime.metrics.syscalls
        );
        assert_eq!(exit.code, 0);
        assert_eq!(output.stdout.snapshot(), b"libc-amd64 ok\n");
        println!("{{\"native_musl\":true,\"pthread_tls\":true,\"pipe_readv_writev\":true,\"join\":true,\"file_stat\":true,\"mmap_mprotect\":true,\"packed_epoll\":true,\"epoll_wait_pwait_pwait2\":true,\"epoll_seccomp_raw\":true}}");
    }
    Ok(())
}
