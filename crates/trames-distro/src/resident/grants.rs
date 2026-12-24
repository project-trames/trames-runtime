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
pub(super) fn template(root: &Path, cpus: usize, bytes: u64, devices: bool) -> Result<PathBuf> {
    let mut best = None;
    for entry in fs::read_dir(root)? {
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
        if word(58) != 0x54524d5350524432 && (devices || slots != cpus || word(2) != bytes) {
            continue;
        }
        if slots >= cpus && capacity >= bytes && bytes >= word(5).saturating_add(8192) {
            let candidate = (slots, capacity, entry.path());
            if best.as_ref().is_none_or(|current| &candidate < current) {
                best = Some(candidate);
            }
        }
    }
    Ok(best
        .ok_or_else(|| {
            format!(
                "no compatible Guest template for {cpus} CPUs and {} MiB in {}",
                bytes >> 20,
                root.display()
            )
        })?
        .2)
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
    }
}
