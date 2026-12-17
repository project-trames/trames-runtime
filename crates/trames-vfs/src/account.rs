// SPDX-License-Identifier: GPL-3.0-or-later
use crate::{Vfs, AT_FDCWD};
use alloc::{string::String, vec::Vec};

#[derive(Default)]
pub struct Account {
    pub uid: u32,
    pub gid: u32,
    pub user_found: bool,
    pub home: String,
    pub shell: String,
}

fn parse(line: &[u8], user: &str) -> Option<Account> {
    if line.is_empty() || line.starts_with(b"#") {
        return None;
    }
    let line = String::from_utf8_lossy(line);
    let mut fields = line.split(':');
    if fields.next()? != user {
        return None;
    }
    let _password = fields.next();
    let uid = fields.next().and_then(|s| s.parse().ok());
    let gid = fields.next().and_then(|s| s.parse().ok());
    let _description = fields.next();
    Some(Account {
        user_found: uid.is_some() && gid.is_some(),
        uid: uid.unwrap_or_default(),
        gid: gid.unwrap_or_default(),
        home: fields.next().unwrap_or_default().into(),
        shell: fields.next().unwrap_or_default().into(),
    })
}

/// Resolve the first matching passwd entry, retaining only the current
/// record. Both cold login and live exec use the caller's original VFS view.
pub fn account(vfs: &mut Vfs, user: &str) -> Account {
    let Ok(fd) = vfs.open_at(AT_FDCWD, b"/etc/passwd", 0, 0) else {
        return Account::default();
    };
    let mut line = Vec::new();
    let result = 'read: loop {
        let Ok(bytes) = vfs.read(fd, 4096) else {
            break None;
        };
        if bytes.is_empty() {
            break parse(&line, user);
        }
        for part in bytes.split_inclusive(|&c| c == b'\n') {
            if let Some(end) = part.strip_suffix(b"\n") {
                line.extend_from_slice(end);
                if let Some(account) = parse(line.strip_suffix(b"\r").unwrap_or(&line), user) {
                    break 'read Some(account);
                }
                line.clear();
            } else {
                line.extend_from_slice(part);
            }
        }
    };
    let _ = vfs.close(fd);
    result.unwrap_or_default()
}
