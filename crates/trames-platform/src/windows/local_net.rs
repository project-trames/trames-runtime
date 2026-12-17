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
    /// Create an anonymous pair for transfer to a child. Check both ends
    /// while the connecting socket is still live, then retire the listener.
    pub fn pair() -> io::Result<(Self, Self)> {
        use std::net::{Ipv4Addr, TcpListener, TcpStream};
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let client = TcpStream::connect(listener.local_addr()?)?;
        let (peer, address) = listener.accept()?;
        if address != client.local_addr()? {
            return Err(io::Error::other("unexpected local socket peer"));
        }
        client.set_nodelay(true)?;
        peer.set_nodelay(true)?;
        Ok((Socket::from(client).into(), Socket::from(peer).into()))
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
