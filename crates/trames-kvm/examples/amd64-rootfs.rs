// SPDX-License-Identifier: GPL-3.0-or-later
//! Original dynamic musl/glibc userspace on the real KVM Session.
#![recursion_limit = "512"]
#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
fn main() {
    eprintln!("requires Linux/amd64 with KVM");
    std::process::exit(1);
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use trames_session::{MemoryLimits, Runtime, RuntimeOptions};
    let args: Vec<_> = std::env::args().skip(1).collect();
    assert!(
        (2..=3).contains(&args.len()),
        "usage: amd64-rootfs ROOTFS.tar.gz SHA256 [--debian]"
    );
    let debian = args.get(2).is_some_and(|mode| mode == "--debian");
    assert!(args.len() == 2 || debian, "unknown rootfs test mode");
    let mut vfs = if debian {
        trames_vfs::Vfs::open_disk(
            format!("debian-store-{}", std::process::id()),
            Default::default(),
        )?
    } else {
        trames_vfs::Vfs::default()
    };
    let import = |vfs: &mut trames_vfs::Vfs| {
        trames_distro::rootfs::install(std::path::Path::new(&args[0]), vfs, Some(&args[1]))
    };
    let digest = if debian {
        vfs.populate_staged(import)?
    } else {
        import(&mut vfs)?
    };
    let script = if debian {
        r#"
test "$(uname -m)" = x86_64
test "$(dpkg --print-architecture)" = amd64
test "$(getconf GNU_LIBC_VERSION)" = 'glibc 2.41'
test "$(id -u)" = 0
test -r /etc/debian_version
mkdir -p /tmp/native
printf 'original\n' >/tmp/native/input
cp --reflink=never /tmp/native/input /tmp/native/copy
cmp /tmp/native/input /tmp/native/copy
test "$(stat -c '%s' /tmp/native/copy)" = 9
test "$(ls -1 /tmp/native | wc -l)" -eq 2
test "$(printf 'native pipe' | tr a-z A-Z)" = 'NATIVE PIPE'
ln -s input /tmp/native/link
test "$(readlink /tmp/native/link)" = input
(cd /tmp/native && sha256sum input >checksums && sha256sum -c checksums >/dev/null)
tar -czf /tmp/native.tar.gz -C /tmp/native input copy
mkdir /tmp/unpacked
tar -xzf /tmp/native.tar.gz -C /tmp/unpacked
cmp /tmp/unpacked/input /tmp/native/input
/bin/bash -ec 'test "$(printf "%s" glibc)" = glibc; (exit 0) & wait'
dpkg-query -W -f='${Architecture}\n' libc6 | grep -qx amd64
apt-cache policy libc6 >/tmp/policy
grep -q 'Installed:' /tmp/policy
mv /tmp/native/copy /tmp/native/moved
rm -rf /tmp/native /tmp/unpacked /tmp/native.tar.gz /tmp/policy
printf 'debian-amd64 ok\n'
"#
    } else {
        r#"
test "$(/bin/busybox uname -m)" = x86_64
test -r /etc/alpine-release
/bin/busybox mkdir -p /tmp/native
printf 'original\n' >/tmp/native/input
/bin/busybox cp /tmp/native/input /tmp/native/copy
/bin/busybox cmp /tmp/native/input /tmp/native/copy
test "$(/bin/busybox stat -c '%s' /tmp/native/copy)" = 9
test "$(/bin/busybox ls -1 /tmp/native | /bin/busybox wc -l)" -eq 2
test "$(printf 'native pipe' | /bin/busybox tr a-z A-Z)" = 'NATIVE PIPE'
/bin/busybox ln -s input /tmp/native/link
test "$(/bin/busybox readlink /tmp/native/link)" = input
/bin/busybox mv /tmp/native/copy /tmp/native/moved
/bin/busybox rm /tmp/native/input /tmp/native/moved /tmp/native/link
/bin/busybox rmdir /tmp/native
printf 'busybox-amd64 ok\n'
"#
    };
    let argv = if debian {
        vec!["/bin/sh".into(), "-ec".into(), script.into()]
    } else {
        vec![
            "/bin/busybox".into(),
            "sh".into(),
            "-ec".into(),
            script.into(),
        ]
    };
    trames_distro::rootfs::validate_command_for::<trames_execution::X86_64Abi>(&mut vfs, &argv)?;
    let bytes = vfs
        .executable_file_at(trames_vfs::AT_FDCWD, argv[0].as_bytes(), 0)?
        .bytes()?;
    let mut runtime = Runtime::<trames_kvm::x86_64::Cpu>::load_with_options(
        &bytes,
        &argv,
        &[
            "PATH=/usr/sbin:/usr/bin:/sbin:/bin".into(),
            "HOME=/root".into(),
            "LANG=C".into(),
        ],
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
    runtime.profile_syscalls = true;
    runtime.linux.trace = std::env::var_os("TRAMES_SYSCALL_TRACE").is_some();
    let mut output = trames_linux_abi::CapturedOutput::default();
    let exit = runtime.run(&mut output, u64::MAX)?;
    eprintln!(
        "rootfs exit={exit:?}, stdout={:?}, stderr={:?}, syscalls={}",
        String::from_utf8_lossy(&output.stdout.snapshot()),
        String::from_utf8_lossy(&output.stderr.snapshot()),
        runtime.metrics.syscalls
    );
    assert_eq!(exit.code, 0);
    assert_eq!(
        output.stdout.snapshot(),
        if debian {
            b"debian-amd64 ok\n".as_slice()
        } else {
            b"busybox-amd64 ok\n".as_slice()
        }
    );
    assert!(output.stderr.snapshot().is_empty());
    println!("{{\"dynamic_musl\":{},\"dynamic_glibc\":{debian},\"fork_exec_pipeline\":true,\"filesystem\":true,\"rootfs_sha256\":\"{digest}\"}}", !debian);
    Ok(())
}
