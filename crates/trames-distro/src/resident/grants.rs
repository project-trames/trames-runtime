// SPDX-License-Identifier: GPL-3.0-or-later
//! Resolve the owner's capabilities before handing the store to the monitor.
use super::{Foreground, Manifest, Path, Result};
use crate::environment::{self, Authorization, Publish};
use std::{
    fs,
    io::{Read, Seek, SeekFrom},
    path::PathBuf,
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Network {
    Offline,
    Outbound,
    Host,
}

pub(super) fn publication(value: &str) -> Result<Publish> {
    let mut fields = value.split(',');
    let protocol = fields.next().ok_or(super::USAGE)?;
    let host: std::net::SocketAddr = fields.next().ok_or(super::USAGE)?.parse()?;
    let guest = fields.next().ok_or(super::USAGE)?.parse()?;
    if !matches!(protocol, "tcp" | "udp")
        || host.port() == 0
        || guest == 0
        || fields.next().is_some()
    {
        return Err("expected tcp|udp,HOST:PORT,GUEST_PORT with nonzero ports".into());
    }
    Ok(Publish {
        protocol: protocol.into(),
        host,
        guest,
    })
}

impl Foreground<'_> {
    pub(super) fn devices(&self, config: &Manifest, directory: &Path) -> Result<Vec<u8>> {
        let host = self.network == Network::Host;
        if !host && !self.shares {
            return Ok(Vec::new());
        }
        let auth: Authorization =
            environment::decode(&fs::read_to_string(directory.join("grants.toml"))?)?;
        let grant = auth.for_environment(&config.environment.uuid)?;
        let policy = grant.effective(&config.interop);
        if host && !policy.ports.enabled {
            return Err("Guest host services require the ports request and owner grant".into());
        }
        let mut mounts = Vec::new();
        if self.shares {
            if !policy.mounts.enabled {
                return Err(
                    "Guest directory exports require the mounts request and owner grant".into(),
                );
            }
            let mut allowed = grant.clone();
            allowed.shares.retain(|name, _| {
                policy
                    .mounts
                    .shares
                    .as_ref()
                    .is_some_and(|names| names.contains(name))
            });
            for mount in allowed.mounts(config)? {
                if mount.target == "/" {
                    return Err("cannot export over the Guest root".into());
                }
                let path = Path::new(mount.host.as_deref().ok_or("missing share source")?);
                let canonical = path.canonicalize()?;
                if canonical != path || !canonical.is_dir() {
                    return Err("share source must remain a canonical directory".into());
                }
                mounts.push((mount.target, canonical, mount.readonly));
            }
        }
        let ports: Vec<_> = self
            .ports
            .iter()
            .map(|p| (if p.protocol == "tcp" { 1 } else { 2 }, p.host, p.guest))
            .collect();
        Ok(serde_json::to_vec(&(host, ports, mounts))?)
    }
}

// The filename describes packaging, not authorization. Select the smallest
// adequate linked bank from the signed header, never from a caller path.
pub(super) fn host_physical_memory() -> Option<u64> {
    #[cfg(target_vendor = "apple")]
    {
        let mut bytes = 0u64;
        let mut len = std::mem::size_of::<u64>();
        // SAFETY: exact initialized output scalar and length for hw.memsize.
        let ok = unsafe {
            libc::sysctlbyname(
                c"hw.memsize".as_ptr(),
                (&mut bytes as *mut u64).cast(),
                &mut len,
                std::ptr::null_mut(),
                0,
            ) == 0
        };
        (ok && len == std::mem::size_of::<u64>() && bytes > 0).then_some(bytes)
    }
    #[cfg(windows)]
    {
        trames_platform::physical_memory()
            .ok()
            .and_then(|(total, _)| (total > 0).then_some(total as u64))
    }
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        let mut info: libc::sysinfo = unsafe { std::mem::zeroed() };
        // SAFETY: writable local libc struct; no guest memory involved.
        if unsafe { libc::sysinfo(&mut info) } != 0 {
            return None;
        }
        let unit = (info.mem_unit as u64).max(1);
        let total = (info.totalram as u64).saturating_mul(unit);
        (total > 0).then_some(total)
    }
    #[cfg(not(any(
        target_vendor = "apple",
        windows,
        target_os = "linux",
        target_os = "android"
    )))]
    {
        None
    }
}

pub(super) fn select_template(
    root: &Path,
    req_cpus: Option<usize>,
    max_cpus: usize,
    req_bytes: Option<u64>,
    max_bytes: Option<u64>,
    host_bytes: Option<u64>,
    devices: bool,
) -> Result<(usize, u64, PathBuf)> {
    const MIB: u64 = 1 << 20;
    const AUTO_MIN_BYTES: u64 = 512 * MIB;
    const AUTO_FALLBACK_BYTES: u64 = 4096 * MIB;
    let auto_target = host_bytes
        .map(|total| ((total / 2) & !(MIB - 1)).max(AUTO_MIN_BYTES))
        .unwrap_or(AUTO_FALLBACK_BYTES);
    let auto_target = max_bytes.map_or(auto_target, |cap| auto_target.min(cap));
    let explicit = req_cpus.is_some() && req_bytes.is_some();

    let mut best: Option<(usize, u64, usize, u64, PathBuf)> = None;
    let entries = fs::read_dir(root)
        .map_err(|e| format!("cannot read Guest kernel directory {}: {e}", root.display()))?;
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if !name.starts_with("session-") || !name.ends_with(".ram") || !entry.file_type()?.is_file()
        {
            continue;
        }
        let mut file = fs::File::open(entry.path())?;
        file.seek(SeekFrom::Start(0x100000))?;
        let mut header = [0; 60 * 8];
        file.read_exact(&mut header)?;
        let word = |i: usize| u64::from_le_bytes(header[8 * i..8 * i + 8].try_into().unwrap());
        let slots = word(16) as usize;
        let capacity = word(2).max(word(51));
        let min_bytes = word(5).saturating_add(8192);
        let v2 = word(58) == 0x54524d5350524432;

        let (eff_cpus, eff_bytes) = if !v2 {
            if devices || slots == 0 || slots > max_cpus {
                continue;
            }
            if req_cpus.is_some_and(|c| c != slots)
                || req_bytes.is_some_and(|b| b != word(2))
                || max_bytes.is_some_and(|cap| word(2) > cap)
                || word(2) < min_bytes
            {
                continue;
            }
            (slots, word(2))
        } else {
            let eff_cpus = match req_cpus {
                Some(c) if slots >= c => c,
                Some(_) => continue,
                None => {
                    let c = slots.min(max_cpus);
                    if c == 0 {
                        continue;
                    }
                    c
                }
            };
            let eff_bytes = match req_bytes {
                Some(b) if capacity >= b && b >= min_bytes => b,
                Some(_) => continue,
                None => {
                    let b = auto_target.min(capacity);
                    if b < min_bytes {
                        continue;
                    }
                    b
                }
            };
            (eff_cpus, eff_bytes)
        };

        let better = match &best {
            None => true,
            Some((b_cpus, b_bytes, b_slots, b_cap, b_path)) => {
                if explicit {
                    (slots, capacity, entry.path()) < (*b_slots, *b_cap, b_path.clone())
                } else {
                    (eff_cpus, eff_bytes) > (*b_cpus, *b_bytes)
                        || ((eff_cpus, eff_bytes) == (*b_cpus, *b_bytes)
                            && (slots, capacity, entry.path()) < (*b_slots, *b_cap, b_path.clone()))
                }
            }
        };
        if better {
            best = Some((eff_cpus, eff_bytes, slots, capacity, entry.path()));
        }
    }
    best.map(|(cpus, bytes, _, _, path)| (cpus, bytes, path))
        .ok_or_else(|| {
            let cpu_label =
                req_cpus.map_or_else(|| format!("auto (up to {max_cpus})"), |c| c.to_string());
            let mem_label = req_bytes.map_or_else(|| "auto".into(), |b| format!("{} MiB", b >> 20));
            format!(
                "no compatible Guest template for {cpu_label} CPUs and {mem_label} in {}",
                root.display()
            )
            .into()
        })
}

#[cfg(test)]
pub(super) fn template(root: &Path, cpus: usize, bytes: u64, devices: bool) -> Result<PathBuf> {
    select_template(
        root,
        Some(cpus),
        cpus,
        Some(bytes),
        Some(bytes),
        None,
        devices,
    )
    .map(|(_, _, path)| path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::environment::{Grant, Mount, Share};

    struct Temp(PathBuf);
    impl Temp {
        fn new() -> Self {
            let path = std::env::temp_dir().join(environment::uuid().unwrap());
            fs::create_dir(&path).unwrap();
            Self(path.canonicalize().unwrap())
        }
    }
    impl Drop for Temp {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }
    fn args(s: &str) -> Vec<String> {
        s.split_ascii_whitespace().map(String::from).collect()
    }

    #[test]
    fn host_and_export_require_matching_active_grants() {
        let tmp = Temp::new();
        let mut c = Manifest::new("qa");
        c.environment.uuid = environment::uuid().unwrap();
        c.mounts.push(Mount {
            target: "/shared".into(),
            host: None,
            share: Some("work".into()),
            readonly: false,
        });
        let argv =
            args("--host --shares --publish tcp,127.0.0.1:8000,80 --publish udp,[::1]:8000,53");
        let request = Foreground::service(&argv).unwrap();
        assert!(request.devices(&c, &tmp.0).is_err());
        let save = |auth: &Authorization| {
            fs::write(
                tmp.0.join("grants.toml"),
                environment::encode(auth).unwrap(),
            )
            .unwrap()
        };
        let mut auth = Authorization {
            environment_uuid: environment::uuid().unwrap(),
            grant: Grant::allowed(),
        };
        auth.grant.shares.insert(
            "work".into(),
            Share {
                host: tmp.0.to_str().unwrap().into(),
                readonly: true,
            },
        );
        save(&auth);
        assert!(request.devices(&c, &tmp.0).is_err());
        auth.environment_uuid.clone_from(&c.environment.uuid);
        auth.grant.ports = false;
        save(&auth);
        assert!(request.devices(&c, &tmp.0).is_err());
        auth.grant.ports = true;
        save(&auth);
        c.interop.mounts.shares = Some(vec![]);
        assert!(request.devices(&c, &tmp.0).is_err());
        c.interop.mounts.shares = None;
        let bytes = request.devices(&c, &tmp.0).unwrap();
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            value,
            serde_json::json!([
                true,
                [[1, "127.0.0.1:8000", 80], [2, "[::1]:8000", 53]],
                [["/shared", tmp.0, true]]
            ])
        );
        for mode in ["--offline", "--outbound"] {
            assert!(Foreground::service(&args(mode))
                .unwrap()
                .devices(&c, &tmp.0)
                .unwrap()
                .is_empty());
        }
        for bad in [
            "--offline --publish tcp,127.0.0.1:1,80",
            "--outbound --host",
            "--outbound --publish udp,[::1]:53,53",
            "--host --publish tcp,127.0.0.1:0,1",
            "--host --publish udp,[::1]:53,0",
            "--host --publish udp,[::1]:53,1,2",
            "--host --shares --shares",
        ] {
            assert!(Foreground::service(&args(bad)).is_err(), "{bad}");
        }
    }

    #[test]
    fn legacy_requires_exact_match_and_templates_only_lend_their_capacity() {
        use std::io::Write;
        let tmp = Temp::new();
        let image = |name: &str, cpus: u64, mib: u64, tag: u64| {
            let path = tmp.0.join(name);
            let mut file = fs::File::create(&path).unwrap();
            let mut header = [0u8; 60 * 8];
            for (i, word) in [(2, mib << 20), (5, 16 << 20), (16, cpus), (58, tag)] {
                header[8 * i..8 * i + 8].copy_from_slice(&word.to_le_bytes());
            }
            file.seek(SeekFrom::Start(0x100000)).unwrap();
            file.write_all(&header).unwrap();
            path
        };
        let legacy = image("session-4-4096.ram", 4, 4096, 0);
        assert_eq!(template(&tmp.0, 4, 4096 << 20, false).unwrap(), legacy);
        assert!(template(&tmp.0, 4, 4096 << 20, true).is_err());
        assert!(template(&tmp.0, 1, 769 << 20, false).is_err());
        let current = image("session-8-16384.ram", 8, 16384, 0x54524d5350524432);
        for (cpus, mib) in [(1, 769), (3, 1536), (8, 16384)] {
            assert_eq!(template(&tmp.0, cpus, mib << 20, true).unwrap(), current);
        }
        for (cpus, mib) in [(9, 512), (1, 16385), (4, 16)] {
            assert!(template(&tmp.0, cpus, mib << 20, false).is_err());
        }
        // Auto sizing respects host capacity, template bounds, and environment limits.
        let (cpus, bytes, path) =
            select_template(&tmp.0, None, 12, None, None, Some(24 << 30), true).unwrap();
        assert_eq!((cpus, bytes >> 20, path), (8, 12288, current.clone()));
        let (cpus, bytes, path) = select_template(
            &tmp.0,
            None,
            4,
            None,
            Some(2048 << 20),
            Some(32 << 30),
            true,
        )
        .unwrap();
        assert_eq!((cpus, bytes >> 20, path), (4, 2048, current));
    }
}
