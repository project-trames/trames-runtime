// SPDX-License-Identifier: GPL-3.0-or-later
//! Diagnose an original guest program in a stopped, private VFS disk store.
#![recursion_limit = "512"]
#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
fn main() {
    eprintln!("requires Linux/amd64 with KVM");
    std::process::exit(1);
}
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use std::io::Write;
    use trames_session::{MemoryLimits, Runtime, RuntimeOptions};
    let args: Vec<_> = std::env::args().skip(1).collect();
    assert!(
        args.len() >= 2,
        "usage: amd64-store STORE /GUEST/PROGRAM [ARG...]"
    );
    let mut vfs = trames_vfs::Vfs::open_disk(&args[0], Default::default())?;
    vfs.configure_network(trames_vfs::NetworkMode::Full)?;
    let argv = &args[1..];
    trames_distro::rootfs::validate_command_for::<trames_execution::X86_64Abi>(&mut vfs, argv)?;
    let image = vfs
        .executable_file_at(trames_vfs::AT_FDCWD, argv[0].as_bytes(), 0)?
        .bytes()?;
    let mut runtime = Runtime::<trames_kvm::x86_64::Cpu>::load_with_options(
        &image,
        argv,
        &[
            "PATH=/usr/sbin:/usr/bin:/sbin:/bin".into(),
            "HOME=/root".into(),
            "LANG=C".into(),
        ],
        vfs,
        RuntimeOptions {
            memory_limits: MemoryLimits {
                per_process: 128 << 20,
                total: 512 << 20,
            },
            ..Default::default()
        },
    )?;
    runtime.cpu_count = 1;
    runtime.linux.trace = std::env::var_os("TRAMES_SYSCALL_TRACE").is_some();
    let mut output = trames_linux_abi::CapturedOutput::default();
    let exit = runtime.run(&mut output, u64::MAX)?;
    std::io::stdout().write_all(&output.stdout.snapshot())?;
    std::io::stderr().write_all(&output.stderr.snapshot())?;
    eprintln!(
        "guest exit={}, syscalls={}",
        exit.code, runtime.metrics.syscalls
    );
    runtime.linux.vfs.sync()?;
    std::process::exit(exit.code as i32);
}
