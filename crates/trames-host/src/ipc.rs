// SPDX-License-Identifier: GPL-3.0-or-later
//! Native local IPC in the original host wait. Windows callers supply a
//! current-user-private parent directory before publishing control endpoints.
#[cfg(unix)]
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::{fs, io, path::Path};
use trames_platform::local_net::{UnixListener, UnixStream};
pub(crate) fn remove_stale(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            #[cfg(unix)]
            let socket = metadata.file_type().is_socket();
            #[cfg(windows)]
            let socket = {
                let _ = metadata;
                match trames_platform::local_record::socket_key(path) {
                    Ok(_) => true,
                    Err(e) if e.kind() == io::ErrorKind::InvalidData => false,
                    Err(e) => return Err(e),
                }
            };
            if !socket {
                return Err(io::Error::other("control path is not a native socket"));
            }
            fs::remove_file(path)
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}
pub(crate) fn restrict(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    // Winsock AF_UNIX names inherit the actual parent directory ACL. Products
    // create that directory using private_directory before calling bind.
    #[cfg(windows)]
    let _ = path;
    Ok(())
}
pub trait Watch {
    fn interest(
        &self,
        wait: &mut trames_linux::HostWait,
        read: bool,
        write: bool,
    ) -> io::Result<()>;
}
macro_rules! watch {
    ($($socket:ty),*) => { $(impl Watch for $socket {
        fn interest(&self, wait: &mut trames_linux::HostWait, read: bool, write: bool) -> io::Result<()> {
            #[cfg(unix)] {
                if read { wait.watch(self, false)?; }
                if write { wait.watch(self, true)?; }
            }
            #[cfg(windows)] {
                use trames_platform::fd::{AsFd, AsRawFd};
                if read || write {
                    let observer = self.event_observer()?;
                    let event = {
                        let mut events = observer.lock().unwrap();
                        events.sample()?;
                        events.duplicate()?
                    };
                    wait.watch_owned(trames_vfs::HostFd::retained(event, observer), false)?;
                    // Reset the sole edge observer before the deciding native
                    // level check. Buffered data/space must not lose a wake.
                    let mut check = trames_platform::pollfd {
                        fd: self.as_fd().as_raw_fd(),
                        events: (if read { trames_platform::POLLIN } else { 0 })
                            | (if write { trames_platform::POLLOUT } else { 0 }),
                        revents: 0,
                    };
                    let result = unsafe { trames_platform::poll(&mut check, 1, 0) };
                    if result < 0 { return Err(io::Error::last_os_error()); }
                    if result != 0 { wait.signal().notify(); }
                }
            }
            Ok(())
        }
    })* };
}
watch!(UnixListener, UnixStream);

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{Read, Write},
        time::{Duration, Instant},
    };
    fn ready(wait: &mut trames_linux::HostWait) {
        let deadline = Instant::now() + Duration::from_secs(2);
        wait.until(deadline);
        while !wait.signal().ready() {
            // A retired registration can already have an IOCP completion in
            // flight. Native waits permit spurious returns; keep the current
            // registration armed until its real source arrives or times out.
            assert!(Instant::now() < deadline, "native source failed to wake");
            wait.wait().unwrap();
        }
    }
    #[test]
    fn native_accept_partial_reads_and_close_wake_the_original_wait() {
        let root = std::env::temp_dir().join(format!(
            "tnh-{}-{:x}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        trames_distro::registry::private_dir(&root).unwrap();
        let path = root.join("control");
        let listener = UnixListener::bind(&path).unwrap();
        listener.set_nonblocking(true).unwrap();
        let mut wait = trames_linux::HostWait::new().unwrap();
        wait.begin();
        listener.interest(&mut wait, true, false).unwrap();
        let mut client = UnixStream::connect(&path).unwrap();
        ready(&mut wait);
        let (mut server, _) = listener.accept().unwrap();
        server.set_nonblocking(true).unwrap();
        wait.begin();
        server.interest(&mut wait, true, false).unwrap();
        client.write_all(&vec![0x93; 8192]).unwrap();
        ready(&mut wait);
        let mut bytes = [0; 4096];
        assert_eq!(server.read(&mut bytes).unwrap(), 4096);
        assert_eq!(bytes, [0x93; 4096]);
        wait.begin();
        server.interest(&mut wait, true, false).unwrap();
        let start = Instant::now();
        ready(&mut wait);
        assert!(wait.signal().ready() && start.elapsed() < Duration::from_secs(1));
        assert_eq!(server.read(&mut bytes).unwrap(), 4096);
        wait.begin();
        server.interest(&mut wait, true, false).unwrap();
        drop(client);
        ready(&mut wait);
        assert_eq!(server.read(&mut bytes).unwrap(), 0);
        drop((wait, server, listener));
        fs::remove_file(path).unwrap();
        fs::remove_dir(root).unwrap();
    }
}
