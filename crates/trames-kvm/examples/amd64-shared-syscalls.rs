// SPDX-License-Identifier: GPL-3.0-or-later
#![recursion_limit = "512"]
#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
fn main() {
    panic!("Linux amd64 KVM required");
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use trames_session::{MemoryLimits, Runtime, RuntimeOptions};
    let path = std::env::args().nth(1).expect("fixture ELF");
    let image = std::fs::read(path)?;
    let mut runtime = Runtime::<trames_kvm::x86_64::Cpu>::load_with_options(
        &image,
        &["/shared-test".into(), "guest".into()],
        &[],
        trames_vfs::Vfs::default(),
        RuntimeOptions {
            memory_limits: MemoryLimits {
                per_process: 64 << 20,
                total: 192 << 20,
            },
            ..Default::default()
        },
    )?;
    runtime.cpu_count = std::env::var("TRAMES_TEST_CPUS")
        .unwrap_or("1".into())
        .parse()?;
    assert!((1..=4).contains(&runtime.cpu_count));
    runtime.linux.trace = std::env::var_os("TRAMES_SYSCALL_TRACE").is_some();
    let mut output = trames_linux_abi::CapturedOutput::default();
    let exit = runtime.run(&mut output, u64::MAX)?;
    eprintln!(
        "exit={exit:?} syscalls={} stdout={} stderr={}",
        runtime.metrics.syscalls,
        String::from_utf8_lossy(&output.stdout.snapshot()),
        String::from_utf8_lossy(&output.stderr.snapshot())
    );
    assert_eq!(exit.code, 0);
    assert!(String::from_utf8_lossy(&output.stdout.snapshot())
        .contains("shared-syscalls: 75/75 entries exercised"));
    assert!(output.stderr.snapshot().is_empty());
    Ok(())
}
