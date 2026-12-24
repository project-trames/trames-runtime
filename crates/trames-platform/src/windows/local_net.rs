// SPDX-License-Identifier: GPL-3.0-or-later
//! Native Windows filesystem-addressed IPC streams. No host broker or pump.
use super::{
    fd::{AsFd, BorrowedFd},
    socket_events::SocketEvents,
};
use socket2::{Domain, SockAddr, Socket, Type};
use std::{
    io::{self, Read, Write},
    os::windows::io::{AsSocket, BorrowedSocket},
    path::Path,
    sync::{Arc, Mutex},
};
struct Endpoint {
    events: Mutex<Option<Arc<Mutex<SocketEvents>>>>,
    socket: Socket,
}
impl Endpoint {
    fn events(&self) -> io::Result<Arc<Mutex<SocketEvents>>> {
        let mut events = self.events.lock().unwrap();
        if events.is_none() {
            *events = Some(Arc::new(Mutex::new(SocketEvents::new(&self.socket)?)));
        }
        Ok(events.as_ref().unwrap().clone())
    }
}
pub struct UnixListener(Endpoint);
pub struct UnixStream(Endpoint);
impl UnixListener {
    pub fn bind(path: impl AsRef<Path>) -> io::Result<Self> {
        let socket = Socket::new(Domain::UNIX, Type::STREAM, None)?;
        socket.bind(&SockAddr::unix(path)?)?;
        socket.listen(254)?;
        Ok(Self(Endpoint {
            events: Mutex::default(),
            socket,
        }))
    }
    pub fn accept(&self) -> io::Result<(UnixStream, SockAddr)> {
        let (socket, address) = self.0.socket.accept()?;
        Ok((socket.into(), address))
    }
    pub fn set_nonblocking(&self, value: bool) -> io::Result<()> {
        self.0.socket.set_nonblocking(value)
    }
    pub fn event_observer(&self) -> io::Result<Arc<Mutex<SocketEvents>>> {
        self.0.events()
    }
}
impl UnixStream {
    /// Build the terminal channel entirely in AF_UNIX. The service does not
    /// need an IP listener or a TCP loopback connection to its own process.
    pub fn pair() -> io::Result<(Self, Self)> {
        use std::hash::{BuildHasher, RandomState};
        let dir = std::env::temp_dir().join("trames");
        let _directory = super::private_directory(&dir)?;
        let path = dir.join(format!("pair-{:016x}", RandomState::new().hash_one(())));
        Self::pair_at(&path)
    }

    fn pair_at(path: &Path) -> io::Result<(Self, Self)> {
        let socket = Socket::new(Domain::UNIX, Type::STREAM, None)?;
        socket.bind(&SockAddr::unix(path)?)?;
        // Only remove a name we bound. Close the listener before removing it,
        // including on connect, accept or identity errors.
        let pair = (|| {
            socket.listen(1)?;
            let client = Self::connect(path)?;
            let (peer, _) = socket.accept()?;
            let peer = Self::from(peer);
            let pid = std::process::id();
            if client.peer_pid()? != pid || peer.peer_pid()? != pid {
                return Err(io::Error::other("unexpected local socket peer"));
            }
            Ok((client, peer))
        })();
        drop(socket);
        std::fs::remove_file(path)?;
        pair
    }

    pub fn peer_pid(&self) -> io::Result<u32> {
        use std::os::windows::io::AsRawSocket;
        use windows_sys::Win32::Networking::WinSock::{
            WSAGetLastError, WSAIoctl, SIO_AF_UNIX_GETPEERPID,
        };
        let (mut pid, mut count) = (0u32, 0u32);
        // SAFETY: the socket stays live and the synchronous ioctl fills one u32.
        if unsafe {
            WSAIoctl(
                self.0.socket.as_raw_socket() as usize,
                SIO_AF_UNIX_GETPEERPID,
                std::ptr::null(),
                0,
                (&raw mut pid).cast(),
                4,
                &mut count,
                std::ptr::null_mut(),
                None,
            )
        } != 0
        {
            return Err(io::Error::from_raw_os_error(unsafe { WSAGetLastError() }));
        }
        if pid == 0 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(pid)
    }

    /// The provider record is single-use, specific to the destination PID,
    /// and must travel over a private channel. Hold self until import.
    pub fn duplicate_to(&self, pid: u32, pipe: &mut impl Write) -> io::Result<()> {
        use std::os::windows::io::AsRawSocket;
        use windows_sys::Win32::Networking::WinSock::{WSADuplicateSocketW, WSAPROTOCOL_INFOW};
        let mut info = std::mem::MaybeUninit::<WSAPROTOCOL_INFOW>::zeroed();
        // SAFETY: live socket, aligned and zero-initialized output record,
        // including any padding. The pipe copies it before this scope ends.
        unsafe {
            if WSADuplicateSocketW(self.0.socket.as_raw_socket() as _, pid, info.as_mut_ptr()) != 0
            {
                return Err(io::Error::last_os_error());
            }
            pipe.write_all(std::slice::from_raw_parts(
                info.as_ptr().cast(),
                std::mem::size_of_val(&info),
            ))
        }
    }

    pub fn connect(path: impl AsRef<Path>) -> io::Result<Self> {
        let socket = Socket::new(Domain::UNIX, Type::STREAM, None)?;
        socket.connect(&SockAddr::unix(path)?)?;
        Ok(socket.into())
    }
    pub fn set_nonblocking(&self, value: bool) -> io::Result<()> {
        self.0.socket.set_nonblocking(value)
    }
    pub fn shutdown(&self, how: std::net::Shutdown) -> io::Result<()> {
        self.0.socket.shutdown(how)
    }
    pub fn event_observer(&self) -> io::Result<Arc<Mutex<SocketEvents>>> {
        self.0.events()
    }
}
impl From<Socket> for UnixStream {
    fn from(socket: Socket) -> Self {
        Self(Endpoint {
            events: Mutex::default(),
            socket,
        })
    }
}
macro_rules! native_traits { ($($kind:ty),*) => { $(
    impl AsSocket for $kind { fn as_socket(&self) -> BorrowedSocket<'_> { self.0.socket.as_socket() } }
    impl AsFd for $kind { fn as_fd(&self) -> BorrowedFd<'_> { self.0.socket.as_fd() } }
)* }; }
native_traits!(UnixListener, UnixStream);
impl Read for &UnixStream {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        (&self.0.socket).read(buffer)
    }
}
impl Read for UnixStream {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        (&*self).read(buffer)
    }
}
impl Write for &UnixStream {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        (&self.0.socket).write(buffer)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
impl Write for UnixStream {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        (&*self).write(buffer)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pair_retires_its_name_and_preserves_other_listeners() {
        let path = std::env::temp_dir().join(format!("tn-pair-{}", std::process::id()));
        let listener = UnixListener::bind(&path).unwrap();
        assert!(UnixStream::pair_at(&path).is_err());
        assert!(std::fs::symlink_metadata(&path).is_ok());
        drop(listener);
        std::fs::remove_file(&path).unwrap();
        let (mut a, mut b) = UnixStream::pair_at(&path).unwrap();
        assert_eq!(
            std::fs::symlink_metadata(&path).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        let mut buf = [0; 4];
        a.write_all(b"ping").unwrap();
        b.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"ping");
        b.write_all(b"pong").unwrap();
        drop(b);
        a.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"pong");
        assert_eq!(a.read(&mut buf).unwrap(), 0);
    }

    #[test]
    fn terminal_pair_transfers_to_monitor_and_observes_close() {
        use std::process::{Command, Stdio};
        let (mut owner, endpoint) = UnixStream::pair().unwrap();
        owner
            .0
            .socket
            .set_read_timeout(Some(std::time::Duration::from_secs(10)))
            .unwrap();
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "windows::local_net::tests::monitor_child",
            ])
            .env("TRAMES_TEST_IMPORT_PAIR", "1")
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        endpoint
            .duplicate_to(child.id(), &mut child.stdin.take().unwrap())
            .unwrap();
        let mut ack = [0; 8];
        owner.read_exact(&mut ack).unwrap();
        assert_eq!(&ack, b"TRM-PTY1");
        drop(endpoint);
        owner.write_all(b"done").unwrap();
        assert!(child.wait().unwrap().success());
        assert_eq!(owner.read(&mut ack).unwrap(), 0);
    }

    #[test]
    #[ignore = "monitor process for the terminal transfer test"]
    fn monitor_child() {
        use std::os::windows::io::FromRawSocket;
        use windows_sys::Win32::Networking::WinSock::*;
        if std::env::var_os("TRAMES_TEST_IMPORT_PAIR").is_none() {
            return;
        }
        let _winsock = Socket::new(Domain::UNIX, Type::STREAM, None).unwrap();
        let mut bytes = [0; std::mem::size_of::<WSAPROTOCOL_INFOW>()];
        io::stdin().read_exact(&mut bytes).unwrap();
        // SAFETY: initialized provider record sent by the parent for this child,
        // imported exactly once with the same flags as the WHPX monitor.
        let mut stream = unsafe {
            let info = bytes.as_ptr().cast::<WSAPROTOCOL_INFOW>().read_unaligned();
            let raw = WSASocketW(
                FROM_PROTOCOL_INFO,
                FROM_PROTOCOL_INFO,
                FROM_PROTOCOL_INFO,
                &info,
                0,
                WSA_FLAG_OVERLAPPED | WSA_FLAG_NO_HANDLE_INHERIT,
            );
            assert_ne!(raw, INVALID_SOCKET, "{}", WSAGetLastError());
            UnixStream::from(Socket::from_raw_socket(raw as _))
        };
        stream.write_all(b"TRM-PTY1").unwrap();
        let mut msg = [0; 4];
        stream.read_exact(&mut msg).unwrap();
        assert_eq!(&msg, b"done");
    }

    #[test]
    fn filesystem_address_connects_a_separate_native_process_and_shares_one_observer() {
        let path = std::env::temp_dir().join(format!("tn-local-{}", std::process::id()));
        let listener = UnixListener::bind(&path).unwrap();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "windows::local_net::tests::native_child",
            ])
            .env("TRAMES_TEST_LOCAL_SOCKET", &path)
            .spawn()
            .unwrap();
        let (mut stream, _) = listener.accept().unwrap();
        let mut payload = [0; 8];
        stream.read_exact(&mut payload).unwrap();
        assert_eq!(&payload, b"original");
        stream.write_all(b"reply").unwrap();
        stream.set_nonblocking(true).unwrap();
        assert!(Arc::ptr_eq(
            &stream.event_observer().unwrap(),
            &stream.event_observer().unwrap()
        ));
        assert!(child.wait().unwrap().success());
        drop((stream, listener));
        std::fs::remove_file(path).unwrap();
    }
    #[test]
    #[ignore = "child process helper for native cross-process IPC test"]
    fn native_child() {
        let Some(path) = std::env::var_os("TRAMES_TEST_LOCAL_SOCKET") else {
            return;
        };
        let mut stream = UnixStream::connect(path).unwrap();
        stream.write_all(b"original").unwrap();
        let mut payload = [0; 5];
        stream.read_exact(&mut payload).unwrap();
        assert_eq!(&payload, b"reply");
    }
}
