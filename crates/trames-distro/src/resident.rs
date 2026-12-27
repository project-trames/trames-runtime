// SPDX-License-Identifier: GPL-3.0-or-later
//! Explicit foreground or resident deployment of an existing environment.
//! The product holds the registry owner lock through final monitor retirement.
//! Only the installed executable's directory may supply executable assets.
use crate::environment::{memory_mib, Init, Manifest, NetworkMode, ResolvedLogin, Result};
use std::{
    io::{self, IsTerminal, Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};
use trames_vfs::Vfs;
mod grants;
mod terminal;
use grants::Network;

pub const USAGE: &str = "env run NAME --kernel guest (--offline|--outbound|--host [--publish tcp|udp,HOST:PORT,GUEST_PORT]...) [--shares] [--pty] [--cpus N] [--memory-mib N] -- /absolute/command [ARG...] or env start|restart NAME --kernel guest (--offline|--outbound|--host [--publish tcp|udp,HOST:PORT,GUEST_PORT]...) [--shares] [--cpus N] [--memory-mib N]";

/// Legacy opt-in for the Windows x64 backend. Never read monitor flags
/// or a Linux application's environment when deciding whether to grant DXG.
pub fn cuda_requested() -> bool {
    cfg!(all(windows, target_arch = "x86_64"))
        && std::env::var("TRAMES_DXG_EXPERIMENTAL").as_deref() == Ok("1")
}

/// Add the installed Linux driver and tools only to a CUDA-enabled launch.
/// Existing Vulkan, video and application directories keep their precedence.
pub fn add_cuda_environment(env: &mut Vec<String>) {
    const DRIVER: &str = "/usr/lib/wsl/lib";
    for prefix in ["PATH=", "LD_LIBRARY_PATH="] {
        if let Some(entry) = env.iter_mut().find(|v| v.starts_with(prefix)) {
            let value = &entry[prefix.len()..];
            if !value.split(':').any(|dir| dir == DRIVER) {
                if !value.is_empty() && !value.ends_with(':') {
                    entry.push(':');
                }
                entry.push_str(DRIVER);
            }
        } else {
            env.push(format!("{prefix}{DRIVER}"));
        }
    }
}

pub struct Foreground<'a> {
    service: bool,
    cuda: bool,
    network: Network,
    ports: Vec<crate::environment::Publish>,
    shares: bool,
    pty: bool,
    cpus: Option<usize>,
    memory: Option<u64>,
    argv: &'a [String],
    desktop: Option<Desktop>,
}

#[derive(Debug, PartialEq, Eq)]
struct ResourceRequest {
    cpus: Option<usize>,
    max_cpus: usize,
    memory: Option<u64>,
    max_memory: Option<u64>,
}

struct Launch {
    cpus: usize,
    memory: u64,
    monitor: PathBuf,
    image: PathBuf,
    grant: Vec<u8>,
}

struct Desktop {
    endpoint: std::path::PathBuf,
    vulkan: bool,
    environment: Vec<String>,
}

impl<'a> Foreground<'a> {
    /// Only the native product may supply a presentation endpoint. This
    /// path belongs to the monitor, never to the Linux launch environment.
    pub fn desktop(
        mut self,
        endpoint: std::path::PathBuf,
        vulkan: bool,
        environment: Vec<String>,
    ) -> Self {
        self.desktop = Some(Desktop {
            endpoint,
            vulkan,
            environment,
        });
        self
    }

    /// A native product can opt in for one launch without changing the
    /// environment of the product process or a saved deployment.
    pub fn with_cuda(mut self, requested: bool) -> Self {
        self.cuda |= cfg!(all(windows, target_arch = "x86_64")) && requested;
        self
    }

    pub fn parse(args: &'a [String]) -> Result<Self> {
        Self::options(args, false)
    }
    pub fn service(args: &'a [String]) -> Result<Self> {
        Self::options(args, true)
    }
    fn options(mut args: &'a [String], service: bool) -> Result<Self> {
        let cuda = cuda_requested();
        let mut cpus = None;
        let mut memory = None;
        let mut network = None;
        let mut shares = false;
        let mut ports = Vec::new();
        let mut pty = false;
        loop {
            match args {
                [flag, rest @ ..] if flag == "--pty" && !pty && !service => {
                    pty = true;
                    args = rest;
                }
                [flag, rest @ ..]
                    if matches!(flag.as_str(), "--offline" | "--outbound" | "--host")
                        && network.is_none() =>
                {
                    network = Some(match flag.as_str() {
                        "--host" => Network::Host,
                        "--outbound" => Network::Outbound,
                        _ => Network::Offline,
                    });
                    args = rest;
                }
                [flag, rest @ ..] if flag == "--shares" && !shares => {
                    shares = true;
                    args = rest;
                }
                [flag, value, rest @ ..]
                    if flag == "--publish" && network == Some(Network::Host) =>
                {
                    ports.push(grants::publication(value)?);
                    args = rest;
                }
                [flag, n, rest @ ..] if flag == "--cpus" && cpus.is_none() => {
                    cpus = Some(n.parse()?);
                    args = rest;
                }
                [flag, n, rest @ ..] if flag == "--memory-mib" && memory.is_none() => {
                    memory = Some(n.parse()?);
                    args = rest;
                }
                [] if service && network.is_some() && cpus != Some(0) && memory != Some(0) => {
                    return Ok(Self {
                        service,
                        cuda,
                        network: network.ok_or(USAGE)?,
                        ports,
                        shares,
                        pty: false,
                        cpus,
                        memory,
                        desktop: None,
                        argv: &[],
                    });
                }
                [end, command, ..]
                    if !service && end == "--" && network.is_some() && command.starts_with('/') =>
                {
                    if cpus == Some(0)
                        || memory == Some(0)
                        || args[1..].iter().any(|a| a.as_bytes().contains(&0))
                    {
                        return Err(USAGE.into());
                    }
                    return Ok(Self {
                        service,
                        cuda,
                        network: network.ok_or(USAGE)?,
                        ports,
                        shares,
                        pty,
                        cpus,
                        memory,
                        desktop: None,
                        argv: &args[1..],
                    });
                }
                _ => return Err(USAGE.into()),
            }
        }
    }

    fn profile(&self, config: &Manifest, available: usize) -> Result<ResourceRequest> {
        if let Some(desktop) = &self.desktop {
            if !self.service || !config.display.windows || desktop.endpoint.as_os_str().is_empty() {
                return Err("desktop requires a resident session with windows enabled".into());
            }
            if desktop.vulkan && !config.components.vulkan.resolve(true)? {
                return Err("desktop cannot override a disabled Vulkan grant".into());
            }
        }
        if self.network != Network::Offline && config.network.mode != NetworkMode::Host {
            return Err(
                "Guest network access requires host networking in the instance configuration"
                    .into(),
            );
        }
        let max_cpus = config.resources.cpus.resolve(available)?;
        if let Some(cpus) = self.cpus {
            if cpus > max_cpus {
                return Err("Guest CPU count exceeds the environment grant".into());
            }
        }
        let cpus = match (self.cpus, &config.resources.cpus) {
            (Some(n), _) => Some(n),
            (None, crate::environment::CpuCount::Count(_)) => Some(max_cpus),
            (None, crate::environment::CpuCount::All(_)) => None,
        };
        let resources = &config.resources;
        let limit_mib = memory_mib(
            resources
                .memory_limit
                .as_deref()
                .unwrap_or(&resources.memory),
        )?;
        if let (Some(mib), Some(max)) = (self.memory, limit_mib) {
            if mib > max {
                return Err("Guest memory exceeds the environment grant".into());
            }
        }
        let to_bytes = |mib: u64| mib.checked_mul(1 << 20).ok_or("Guest RAM size overflow");
        let memory = self.memory.or(limit_mib).map(to_bytes).transpose()?;
        let max_memory = limit_mib.map(to_bytes).transpose()?;
        Ok(ResourceRequest {
            cpus,
            max_cpus,
            memory,
            max_memory,
        })
    }

    fn configure_devices(&self, command: &mut Command, video: bool, dxg: bool) {
        // In foreground mode stderr belongs to the command, including when
        // VA-API attaches a GPU device without a desktop.
        if !self.service {
            command.env("TRAMES_SESSION_GPU_STATS", "0");
        }
        // An inherited diagnostic setting must never grant a device.
        for name in [
            "TRAMES_SESSION_DXG",
            "TRAMES_SESSION_VIDEO",
            "TRAMES_SESSION_GPU",
            "TRAMES_SESSION_DISPLAY",
            "TRAMES_SESSION_SCENE",
            "TRAMES_SESSION_VULKAN",
        ] {
            command.env_remove(name);
        }
        if let Some(desktop) = &self.desktop {
            command
                .env("TRAMES_SESSION_GPU", "1")
                .env("TRAMES_SESSION_DISPLAY", "1")
                .env("TRAMES_SESSION_SCENE", &desktop.endpoint)
                .env(
                    "TRAMES_SESSION_VULKAN",
                    if desktop.vulkan { "1" } else { "0" },
                );
        }
        if dxg {
            command
                .env("TRAMES_SESSION_GPU", "1")
                .env("TRAMES_SESSION_DXG", "1");
            if self.desktop.is_none() {
                command.env("TRAMES_SESSION_VULKAN", "0");
            }
        }
        if video {
            command
                .env("TRAMES_SESSION_GPU", "1")
                .env("TRAMES_SESSION_VIDEO", "1");
            if self.desktop.is_none() {
                command.env("TRAMES_SESSION_VULKAN", "0");
            }
        }
    }

    /// Check the same resource limits, host grants and installed images as
    /// launch, without acquiring the live store or displacing its owner.
    pub fn check_service(
        &self,
        config: &Manifest,
        directory: &Path,
        available: usize,
    ) -> Result<()> {
        if !self.service {
            return Err("expected a resident service".into());
        }
        self.prepare(config, directory, available).map(drop)
    }

    fn prepare(&self, config: &Manifest, directory: &Path, available: usize) -> Result<Launch> {
        config.validate()?;
        if !self.service && config.boot.mode != Init::Shell {
            return Err("Use env start to boot systemd or Android".into());
        }
        let req = self.profile(config, available)?;
        let mut endpoints = std::collections::BTreeSet::new();
        for port in &self.ports {
            if !endpoints.insert((&port.protocol, port.host)) {
                return Err("duplicate Guest publication".into());
            }
        }
        let exe = std::env::current_exe()?;
        let exe = std::fs::canonicalize(&exe).unwrap_or(exe);
        let root = exe
            .parent()
            .ok_or("missing executable directory")?
            .join("kernel");
        let monitor = root.join(format!("trames-monitor{}", std::env::consts::EXE_SUFFIX));
        // Apple validates everything under Contents/MacOS as executable code.
        // The monitor is signed there. The immutable RAM files are resources.
        #[cfg(target_os = "macos")]
        let root = match root.parent() {
            Some(bin) if bin.ends_with("Contents/MacOS") => bin
                .parent()
                .expect("bundle contents")
                .join("Resources/kernel"),
            _ => root,
        };
        // Preserve the original OS error and distinguish owner-side failures
        // from monitor diagnostics without logging the launch record.
        let failed = |stage: &str| {
            let _ = writeln!(io::stderr(), "Guest failed while {stage}");
        };
        let grant = self
            .devices(config, directory)
            .inspect_err(|_| failed("preparing device grants"))?;
        let (cpus, memory, image) = grants::select_template(
            &root,
            req.cpus,
            req.max_cpus,
            req.memory,
            req.max_memory,
            grants::host_physical_memory(),
            !grant.is_empty(),
        )?;
        if !monitor.is_file() || !image.is_file() {
            return Err(format!(
                "Guest deployment requires {} and {}",
                monitor.display(),
                image.display()
            )
            .into());
        }
        Ok(Launch {
            cpus,
            memory,
            monitor,
            image,
            grant,
        })
    }

    pub fn pty(&self) -> bool {
        self.pty
    }

    pub fn run(
        self,
        config: &Manifest,
        directory: &Path,
        vfs: Vfs,
        available: usize,
    ) -> Result<u8> {
        if self.pty || self.service {
            return Err("Guest PTY requires a terminal adapter".into());
        }
        self.run_with_terminal(
            config,
            directory,
            vfs,
            available,
            (0, 0),
            |_| unreachable!(),
        )
    }

    /// Consume the cold VFS before the monitor takes the exclusive store lease.
    /// Host services and shares require explicit launch options and matching grants.
    pub fn run_with_terminal(
        self,
        config: &Manifest,
        directory: &Path,
        mut vfs: Vfs,
        available: usize,
        size: (u16, u16),
        forward: impl FnOnce(trames_platform::local_net::UnixStream) -> io::Result<()>,
    ) -> Result<u8> {
        let Launch {
            cpus,
            memory,
            monitor,
            image,
            grant,
        } = self.prepare(config, directory, available)?;
        let failed = |stage: &str| {
            let _ = writeln!(io::stderr(), "Guest failed while {stage}");
        };
        let login = config.resolve_login(&mut vfs);
        if !login.user_found && login.user != "root" {
            return Err("configured login user does not exist in the guest".into());
        }
        let mut input = Vec::new();
        if !self.service && !self.pty && !io::stdin().is_terminal() {
            io::stdin().lock().read_to_end(&mut input)?;
        }
        let launcher;
        let android = config.boot.mode == Init::Android;
        let argv = if android {
            launcher = crate::android::command();
            vfs.open_executable(launcher[0].as_bytes())?;
            &launcher[..]
        } else if config.boot.mode == Init::Systemd {
            launcher = crate::systemd::manager_argv();
            vfs.open_executable(launcher[0].as_bytes())?;
            &launcher[..]
        } else if self.service {
            launcher = vec![
                String::from("/bin/sh"),
                String::from("-c"),
                crate::terminals::launcher_for_session(&config.session),
            ];
            &launcher[..]
        } else {
            self.argv
        };
        let bundle = std::env::var_os("TRAMES_GUEST_ASSETS")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                image
                    .parent()
                    .and_then(std::path::Path::parent)
                    .unwrap_or_else(|| std::path::Path::new("."))
                    .join("guest")
            });
        let audio = u8::from(config.components.audio)
            | (u8::from(!android && config.components.audio_input) << 1);
        if android {
            crate::android::prepare_audio(&bundle, &mut vfs)?;
        } else if audio != 0 {
            crate::audio::prepare_available(&bundle, &mut vfs)?;
        }
        let video = !android && crate::prepare_vaapi(&bundle, &mut vfs, &config.components.vaapi)?;
        let record = self.record(
            config.boot.mode,
            argv,
            &login,
            config.kernel.sysctl.get("kernel.threads-max").copied(),
            &input,
            video,
        )?;
        drop(input);
        if !android && self.network != Network::Offline {
            crate::install_resolver(&mut vfs, b"nameserver 169.254.0.53\n")?;
        }
        vfs.sync()?;
        drop(vfs);
        // The monitor consumes the entire record before attaching the store
        // or writing stdout. Close stdin even on failure and always reap it.
        let mut command = Command::new(monitor);
        command
            .arg(image)
            .arg("--launch")
            .arg("--disk")
            .arg(directory.join("store"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        self.configure_devices(&mut command, video, self.cuda && !android);
        command.env_remove("TRAMES_SESSION_AUDIO");
        if audio != 0 {
            command
                .env("TRAMES_SESSION_AUDIO", audio.to_string())
                .env("TRAMES_SESSION_GPU", "1");
            if self.desktop.is_none() {
                command.env("TRAMES_SESSION_VULKAN", "0");
            }
        }
        // Android's SurfaceFlinger needs the Wayland endpoint even when
        // the monitor consumes the scene offscreen.
        if android && config.display.windows && self.desktop.is_none() {
            command
                .env("TRAMES_SESSION_GPU", "1")
                .env("TRAMES_SESSION_DISPLAY", "1")
                .env(
                    "TRAMES_SESSION_VULKAN",
                    if config.components.vulkan.resolve(true)? {
                        "1"
                    } else {
                        "0"
                    },
                );
        }
        let link = (self.pty || self.service)
            .then(|| terminal::Link::new(&mut command, size))
            .transpose()
            .inspect_err(|_| failed("creating the local terminal pair"))?;
        let mut child = command
            .spawn()
            .inspect_err(|_| failed("starting the monitor"))?;
        let mut pipe = child.stdin.take().expect("piped input");
        let sent = (|| -> io::Result<()> {
            for value in [cpus as u64, memory, record.len() as u64] {
                pipe.write_all(&value.to_le_bytes())?;
            }
            pipe.write_all(&record)?;
            if let Some(link) = &link {
                link.grant(&mut pipe, child.id())
                    .inspect_err(|_| failed("transferring the terminal to the monitor"))?;
            }
            if !grant.is_empty() {
                pipe.write_all(b"G")?;
                pipe.write_all(&(grant.len() as u64).to_le_bytes())?;
                pipe.write_all(&grant)?;
            }
            if self.network != Network::Offline {
                // Private pipe, separate from the user-controlled launch record.
                pipe.write_all(b"N")?;
            }
            Ok(())
        })();
        drop(pipe);
        drop(record);
        let live = sent.and_then(|()| match link {
            Some(link) => {
                let endpoint = link
                    .accept(&mut child)
                    .inspect_err(|_| failed("waiting for terminal acknowledgement"))?;
                forward(endpoint).inspect_err(|_| failed("running the resident connection"))
            }
            None => Ok(()),
        });
        if let Err(error) = live {
            let _ = child.kill();
            child.wait()?;
            return Err(error.into());
        }
        let output = child.wait_with_output()?;
        if !output.status.success() {
            return Err(format!(
                "Guest monitor exited with {} for {cpus} CPUs and {} MiB",
                output.status,
                memory >> 20
            )
            .into());
        }
        let (code, out, err) = capture(&output.stdout)?;
        io::stdout().lock().write_all(out)?;
        io::stderr().lock().write_all(err)?;
        Ok(code)
    }

    fn record(
        &self,
        init: Init,
        argv: &[String],
        login: &ResolvedLogin,
        threads: Option<u32>,
        input: &[u8],
        video: bool,
    ) -> Result<Vec<u8>> {
        // The store owner selects PID 1 independently of the user command.
        let mut buf = match init {
            Init::Android => b"TRAMESD6",
            Init::Systemd => b"TRAMESD5",
            Init::Shell if self.service => b"TRAMESD4",
            Init::Shell => b"TRAMESD3",
        }
        .to_vec();
        let mut env = if init == Init::Android {
            crate::android::environment()
        } else {
            vec![
                "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".to_string(),
                "LANG=C.UTF-8".into(),
                if self.pty || self.service {
                    "TERM=xterm-256color"
                } else {
                    "TERM=dumb"
                }
                .into(),
                format!("HOME={}", login.home),
                format!("USER={}", login.user),
                format!("LOGNAME={}", login.user),
                format!("SHELL={}", login.shell),
            ]
        };
        if let Some(desktop) = &self.desktop {
            env.extend_from_slice(&desktop.environment);
        }
        if video {
            crate::add_vaapi_environment(&mut env);
        }
        if self.cuda && init != Init::Android {
            add_cuda_environment(&mut env);
        }
        for n in [login.uid, login.gid, threads.unwrap_or(0)] {
            buf.extend(u64::from(n).to_le_bytes());
        }
        fn bytes(buf: &mut Vec<u8>, value: &[u8]) {
            buf.extend((value.len() as u64).to_le_bytes());
            buf.extend(value);
        }
        if !login.cwd.starts_with('/') || login.cwd.contains('\0') {
            return Err("invalid guest working directory".into());
        }
        bytes(&mut buf, login.cwd.as_bytes());
        for list in [argv, env.as_slice()] {
            buf.extend((list.len() as u64).to_le_bytes());
            for value in list {
                if value.contains('\0') {
                    return Err("NUL in Guest launch string".into());
                }
                bytes(&mut buf, value.as_bytes());
            }
        }
        bytes(&mut buf, input);
        Ok(buf)
    }
}

// Only the monitor writes the preamble. Never scan the binary output for
// control lines once a frame begins, including on malformed lengths.
fn capture(mut data: &[u8]) -> Result<(u8, &[u8], &[u8])> {
    while let Some(end) = data.iter().position(|&b| b == b'\n') {
        let header = std::str::from_utf8(&data[..end])?;
        data = &data[end + 1..];
        let Some(header) = header.strip_prefix("CAPTURE ") else {
            continue;
        };
        let mut fields = header.split_ascii_whitespace();
        let mut field = || fields.next().ok_or("short Guest response");
        let code = field()?.parse::<u8>()?;
        let stdout = field()?.parse::<usize>()?;
        let stderr = field()?.parse::<usize>()?;
        if fields.next().is_some() || stdout.checked_add(stderr) != Some(data.len()) {
            return Err("inconsistent Guest output lengths".into());
        }
        return Ok((code, &data[..stdout], &data[stdout..]));
    }
    Err("Guest monitor returned no exit status".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::environment::CpuCount;

    fn strings(s: &[&str]) -> Vec<String> {
        s.iter().map(|v| v.to_string()).collect()
    }

    #[test]
    fn cuda_paths_preserve_graphics_and_follow_the_launch_grant() {
        let mut paths = vec![
            "PATH=/bin:/usr/bin".into(),
            format!("LD_LIBRARY_PATH={}", crate::ZINK_LIBRARY_PATH),
        ];
        crate::add_vaapi_environment(&mut paths);
        add_cuda_environment(&mut paths);
        add_cuda_environment(&mut paths);
        assert_eq!(paths[0], "PATH=/bin:/usr/bin:/usr/lib/wsl/lib");
        assert_eq!(
            paths[1],
            format!(
                "LD_LIBRARY_PATH={}:/usr/local/lib/dri:/usr/lib/wsl/lib",
                crate::ZINK_LIBRARY_PATH
            )
        );
        let mut empty = vec!["LD_LIBRARY_PATH=".into()];
        add_cuda_environment(&mut empty);
        assert_eq!(
            empty,
            ["LD_LIBRARY_PATH=/usr/lib/wsl/lib", "PATH=/usr/lib/wsl/lib"]
        );

        let login = Manifest::new("debian").resolve_login(&mut Vfs::default());
        let args = strings(&["--offline"]);
        let mut service = Foreground::service(&args).unwrap();
        for (grant, init, present) in [
            (false, Init::Shell, false),
            (true, Init::Shell, true),
            (true, Init::Android, false),
        ] {
            service.cuda = grant;
            let data = service.record(init, &[], &login, None, &[], false).unwrap();
            let path = b"/usr/lib/wsl/lib";
            assert_eq!(
                data.windows(path.len())
                    .filter(|item| *item == path)
                    .count(),
                if present { 2 } else { 0 }
            );
        }
    }

    #[test]
    fn android_uses_its_own_init_record_and_environment() {
        let config = Manifest::new("android");
        let args = strings(&["--offline"]);
        let service = Foreground::service(&args).unwrap();
        let login = config.resolve_login(&mut Vfs::default());
        let record = service
            .record(
                config.boot.mode,
                &crate::android::command(),
                &login,
                None,
                &[],
                false,
            )
            .unwrap();
        assert!(record.starts_with(b"TRAMESD6"));
        for field in [
            "/system/bin/init",
            "second_stage",
            "ANDROID_ROOT=/system",
            "ANDROID_DATA=/data",
        ] {
            assert!(record
                .windows(field.len())
                .any(|window| window == field.as_bytes()));
        }
        assert!(!record.windows(6).any(|window| window == b"SHELL="));
    }

    #[test]
    fn desktop_is_scoped_to_the_configured_service() {
        let mut config = Manifest::new("alpine");
        let args = strings(&["--offline", "--memory-mib", "512"]);
        let desktop = |vulkan| {
            Foreground::service(&args).unwrap().desktop(
                "private.gui".into(),
                vulkan,
                strings(&["WAYLAND_DISPLAY=wayland-0"]),
            )
        };
        config.display.windows = false;
        assert!(desktop(false).profile(&config, 4).is_err());
        config.display.windows = true;
        config.components.vulkan = crate::environment::Switch::Enabled(false);
        assert!(desktop(true).profile(&config, 4).is_err());
        assert!(desktop(false).profile(&config, 4).is_ok());
        let foreground = strings(&["--offline", "--memory-mib", "512", "--", "/bin/true"]);
        assert!(Foreground::parse(&foreground)
            .unwrap()
            .desktop("private.gui".into(), false, vec![])
            .profile(&config, 4)
            .is_err());
        let mut command = Command::new("monitor");
        desktop(false).configure_devices(&mut command, false, false);
        let vars: std::collections::BTreeMap<_, _> = command.get_envs().collect();
        let value = |key: &str| vars[std::ffi::OsStr::new(key)].unwrap().to_str().unwrap();
        assert_eq!(value("TRAMES_SESSION_SCENE"), "private.gui");
        assert_eq!(value("TRAMES_SESSION_VULKAN"), "0");
        assert_eq!(value("TRAMES_SESSION_DISPLAY"), "1");
        assert_eq!(value("TRAMES_SESSION_GPU"), "1");
        drop(vars);
        let service = Foreground::service(&args).unwrap();
        service.configure_devices(&mut command, false, true);
        let vars: std::collections::BTreeMap<_, _> = command.get_envs().collect();
        let value = |key: &str| vars[std::ffi::OsStr::new(key)].and_then(|v| v.to_str());
        assert_eq!(value("TRAMES_SESSION_DXG"), Some("1"));
        assert_eq!(value("TRAMES_SESSION_GPU"), Some("1"));
        assert_eq!(value("TRAMES_SESSION_VULKAN"), Some("0"));
        assert_eq!(value("TRAMES_SESSION_DISPLAY"), None);
        assert_eq!(value("TRAMES_SESSION_VIDEO"), None);
        drop(vars);
        desktop(true).configure_devices(&mut command, false, true);
        let vars: std::collections::BTreeMap<_, _> = command.get_envs().collect();
        for key in [
            "TRAMES_SESSION_VULKAN",
            "TRAMES_SESSION_DXG",
            "TRAMES_SESSION_DISPLAY",
        ] {
            assert_eq!(
                vars[std::ffi::OsStr::new(key)].and_then(|v| v.to_str()),
                Some("1")
            );
        }
        drop(vars);
        service.configure_devices(&mut command, false, false);
        let vars: std::collections::BTreeMap<_, _> = command.get_envs().collect();
        for key in [
            "TRAMES_SESSION_DXG",
            "TRAMES_SESSION_GPU",
            "TRAMES_SESSION_VULKAN",
            "TRAMES_SESSION_VIDEO",
            "TRAMES_SESSION_SCENE",
            "TRAMES_SESSION_DISPLAY",
        ] {
            assert_eq!(vars[std::ffi::OsStr::new(key)], None);
        }
        drop(vars);
        service.configure_devices(&mut command, true, false);
        let vars: std::collections::BTreeMap<_, _> = command.get_envs().collect();
        let value = |key: &str| vars[std::ffi::OsStr::new(key)].and_then(|v| v.to_str());
        assert_eq!(value("TRAMES_SESSION_VIDEO"), Some("1"));
        assert_eq!(value("TRAMES_SESSION_DXG"), None);
        assert_eq!(value("TRAMES_SESSION_GPU"), Some("1"));
        assert_eq!(value("TRAMES_SESSION_VULKAN"), Some("0"));
        assert_eq!(value("TRAMES_SESSION_DISPLAY"), None);
    }

    #[test]
    fn foreground_video_keeps_device_statistics_off_stderr() {
        let args = strings(&["--offline", "--memory-mib", "512", "--", "/bin/true"]);
        let mut command = Command::new("monitor");
        Foreground::parse(&args)
            .unwrap()
            .configure_devices(&mut command, true, false);
        let vars: std::collections::BTreeMap<_, _> = command.get_envs().collect();
        let value = |key: &str| vars[std::ffi::OsStr::new(key)].and_then(|v| v.to_str());
        assert_eq!(value("TRAMES_SESSION_GPU_STATS"), Some("0"));
        assert_eq!(value("TRAMES_SESSION_VIDEO"), Some("1"));
    }

    #[test]
    fn only_explicit_network_choices_cross_the_boundary() {
        for bad in [
            "-- /bin/true",
            "--offline -- /bin/true\0",
            "--offline --offline -- /bin/true",
            "--offline --outbound -- /bin/true",
            "--outbound --offline -- /bin/true",
            "--outbound --outbound -- /bin/true",
            "--offline --cpus 1 --cpus 2 -- /bin/true",
            "--offline --memory-mib 0 -- /bin/true",
            "--offline --cpus 0 -- /bin/true",
            "--offline --pty --pty -- /bin/true",
            "--offline --console -- /bin/true",
            "--offline -- true",
            "--offline --",
        ] {
            let args: Vec<_> = bad.split_ascii_whitespace().map(String::from).collect();
            assert!(Foreground::parse(&args).is_err(), "{bad:?}");
        }
        let args = strings(&["--offline", "--", "/bin/echo", "--cpus", "3", "", "a b"]);
        assert_eq!(Foreground::parse(&args).unwrap().argv, &args[2..]);
    }

    #[test]
    fn outbound_requires_an_explicit_grant_and_a_permitting_environment() {
        let mut c = Manifest::new("alpine");
        let online = strings(&["--outbound", "--memory-mib", "512"]);
        let offline = strings(&["--offline", "--memory-mib", "512"]);
        let foreground = strings(&["--outbound", "--memory-mib", "512", "--", "/bin/sh"]);
        assert!(Foreground::service(&[]).is_err());
        for mode in [NetworkMode::Host, NetworkMode::Bridge, NetworkMode::None] {
            c.network.mode = mode;
            for request in [Foreground::service(&online), Foreground::parse(&foreground)] {
                assert_eq!(
                    request.unwrap().profile(&c, 4).is_ok(),
                    mode == NetworkMode::Host
                );
            }
            assert!(Foreground::service(&offline)
                .unwrap()
                .profile(&c, 4)
                .is_ok());
        }
    }

    #[test]
    fn command_may_reduce_but_not_expand_the_environment_grant() {
        let mut c = Manifest::new("alpine");
        c.resources.cpus = CpuCount::Count(4);
        c.resources.memory = "2GiB".into();
        c.resources.memory_limit = Some("1GiB".into());
        let args = strings(&["--offline", "--", "/bin/true"]);
        let command = Foreground::parse(&args).unwrap();
        assert_eq!(
            command.profile(&c, 8).unwrap(),
            ResourceRequest {
                cpus: Some(4),
                max_cpus: 4,
                memory: Some(1 << 30),
                max_memory: Some(1 << 30),
            }
        );
        assert!(command.profile(&c, 2).is_err());
        for (cpu, mib) in [("5", "512"), ("4", "1025")] {
            let args = strings(&[
                "--cpus",
                cpu,
                "--memory-mib",
                mib,
                "--offline",
                "--",
                "/bin/true",
            ]);
            assert!(Foreground::parse(&args).unwrap().profile(&c, 8).is_err());
        }
        c.resources.memory_limit = None;
        assert_eq!(
            command.profile(&c, 8).unwrap(),
            ResourceRequest {
                cpus: Some(4),
                max_cpus: 4,
                memory: Some(2 << 30),
                max_memory: Some(2 << 30),
            }
        );
        c.resources.memory = "auto".into();
        c.resources.cpus = CpuCount::All("all".into());
        assert_eq!(
            command.profile(&c, 8).unwrap(),
            ResourceRequest {
                cpus: None,
                max_cpus: 8,
                memory: None,
                max_memory: None,
            }
        );
        let args = strings(&[
            "--cpus",
            "2",
            "--memory-mib",
            "513",
            "--offline",
            "--",
            "/bin/true",
        ]);
        assert_eq!(
            Foreground::parse(&args).unwrap().profile(&c, 8).unwrap(),
            ResourceRequest {
                cpus: Some(2),
                max_cpus: 8,
                memory: Some(513 << 20),
                max_memory: None,
            }
        );
    }

    #[test]
    fn framed_result_is_binary_exact_and_never_resynchronizes_on_user_bytes() {
        let stdout = b"\xffCAPTURE 0 0 0\n\0";
        let mut frame = format!("RAM bytes=4096\nCAPTURE 255 {} 2\n", stdout.len()).into_bytes();
        frame.extend(stdout);
        frame.extend(b"\0\xff");
        assert_eq!(capture(&frame).unwrap(), (255, &stdout[..], &b"\0\xff"[..]));
        for n in 0..frame.len() {
            assert!(capture(&frame[..n]).is_err());
        }
        frame.push(0);
        assert!(capture(&frame).is_err());
        for bad in [
            "CAPTURE 256 0 0\n",
            "CAPTURE 0 1 0\nCAPTURE 0 0 0\n",
            "CAPTURE 0 18446744073709551615 1\n",
            "CAPTURE 1 0 0 extra\n",
        ] {
            assert!(capture(bad.as_bytes()).is_err());
        }
    }
}
