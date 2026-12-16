// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared display namespace, connection identity and descriptor authority.
//! Native transports consume kernel endpoints, never filesystem paths on the host.
use super::*;

#[cfg(not(target_os = "none"))]
pub type DisplaySession = trames_wayland::Server;
#[cfg(target_os = "none")]
pub type DisplaySession = Arc<dyn DisplayService>;

pub trait DisplayService: Send + Sync {
    /// One monotonic origin per original display, stable across launches.
    #[cfg(target_os = "none")]
    fn guest_clock_origin(&self) -> trames_shared::time::Instant;
    fn bound(&self, path: &[u8]) -> bool;
    fn bind(&self, path: Vec<u8>, listener: Arc<LocalResource>, xwm: bool) -> Result<()>;
    fn local_token(&self, socket: &LocalResource) -> Result<u64>;
    fn surface_token(&self, file: &SharedFd) -> Result<u64>;
    fn connected(&self) -> bool;
    fn dispatch(&self);
    #[cfg(not(target_os = "none"))]
    fn server(&self) -> DisplaySession;
    #[cfg(unix)]
    fn event_fd(&self) -> Option<HostFd>;
}

fn display_session(services: &Arc<dyn DisplayService>) -> DisplaySession {
    #[cfg(not(target_os = "none"))]
    {
        services.server()
    }
    #[cfg(target_os = "none")]
    {
        services.clone()
    }
}

impl LocalResource {
    pub fn same_display_channel(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.channel.borrow(), &other.channel.borrow())
    }
    /// Transfer queued clients and release the listener before waking senders.
    pub fn take_display_clients(&self) -> VecDeque<Arc<Self>> {
        let pending = self.listener.get().map(|l| l.drain()).unwrap_or_default();
        if !pending.is_empty() {
            self.listen_epoch.fetch_add(1, Ordering::Relaxed);
            self.notify();
        }
        pending.into()
    }
}

/// A live descriptor authority, not an epoch's copied grants. Resolving accepts
/// one original OFD before native work; closed/reused slots cannot redirect it.
#[derive(Clone, Default)]
pub struct WaylandAuth {
    source: Option<(SharedFiles, alloc::sync::Weak<dyn DisplayService>)>,
}
pub struct WaylandGrant {
    server: DisplaySession,
    token: u64,
    pub(super) _file: SharedFd,
}
impl WaylandGrant {
    pub fn connection(&self) -> (DisplaySession, u64) {
        (self.server.clone(), self.token)
    }
}
impl WaylandAuth {
    /// A namespace switch changes Files lookup, never the native service root.
    pub fn with_files(&self, files: SharedFiles) -> Self {
        Self {
            source: self
                .source
                .as_ref()
                .map(|(_, services)| (files, services.clone())),
        }
    }
    pub fn resolve(&self, fd: u32) -> Result<WaylandGrant> {
        let (files, services) = self.source.as_ref().ok_or(Errno(95))?;
        let services = services.upgrade().ok_or(Errno(95))?;
        let file = files.query_lookup(fd).unwrap_or(Err(Errno(95)))?;
        let token = if let Some(socket) = &file.open.local {
            services.local_token(socket)?
        } else {
            let flags = file.open.flags.get();
            if !fd_can_read(flags) {
                return Err(Errno(9));
            }
            services.surface_token(&file)?
        };
        Ok(WaylandGrant {
            server: display_session(&services),
            token,
            _file: file,
        })
    }
}

impl Vfs {
    fn clear_stale_x11_endpoints(&mut self) {
        let Ok(directory) = self.resolve_final(AT_FDCWD, b"/tmp/.X11-unix", false) else {
            return;
        };
        let names =
            {
                let fs = directory.mount().map_or(&self.fs, |m| &m.fs).borrow();
                crate::directory::children(&fs.paths,directory.key()).filter(|(name,node)| {
                name.starts_with(b"X") && name.len()>1 && name[1..].iter().all(u8::is_ascii_digit)
                 && matches!(&node.borrow().content,Content::Socket(peer) if !peer.is_live())
            }).map(|(name,_)|name.to_vec()).collect::<Vec<_>>()
            };
        for name in names {
            let mut socket = b"/tmp/.X11-unix/".to_vec();
            socket.extend_from_slice(&name);
            if self.unlink_at(AT_FDCWD, &socket, false).is_err() {
                continue;
            }
            let mut lock = b"/tmp/.".to_vec();
            lock.extend_from_slice(&name);
            lock.extend_from_slice(b"-lock");
            if let Ok(path) = self.resolve_final(AT_FDCWD, &lock, false) {
                let regular = self
                    .node(&path)
                    .is_ok_and(|node| matches!(node.borrow().content, Content::File(_)));
                if regular {
                    let _ = self.unlink_at(AT_FDCWD, &lock, false);
                }
            }
        }
    }
    /// The device creates its transport only on first use. Paths, ownership,
    /// listener limits and stale endpoint replacement belong to this VFS.
    pub fn attach_display(
        &mut self,
        directory: &[u8],
        create: impl FnOnce(&Vfs) -> Result<Arc<dyn DisplayService>>,
    ) -> Result<DisplaySession> {
        if !directory.starts_with(b"/") || directory.contains(&0) {
            return Err(Errno(22));
        }
        let mut path = Vec::new();
        for part in directory.split(|c| *c == b'/').filter(|p| !p.is_empty()) {
            path.push(b'/');
            path.extend_from_slice(part);
            match self.mkdir_at(AT_FDCWD, &path, 0o700) {
                Ok(()) | Err(Errno(17)) => {}
                Err(e) => return Err(e),
            }
        }
        let services = self.native_services.get().cloned();
        let services = match services {
            Some(services) => services,
            None => {
                // A persisted X11 socket without a live endpoint proves its
                // lock belongs to an earlier session. Linux PIDs restart at 1,
                // so kill(old_pid,0) alone can mistake a reused PID for Xwayland.
                self.clear_stale_x11_endpoints();
                let services = create(self)?;
                drop(self.native_services.set(services));
                self.native_services
                    .get()
                    .expect("installed display")
                    .clone()
            }
        };
        // Register the XWM endpoint before the Wayland display: a launcher
        // connects it first and then execs Xwayland without changing its PID.
        for (name, xwm) in [
            (b"/trames-xwm".as_slice(), true),
            (b"/wayland-0".as_slice(), false),
        ] {
            let mut path = path.clone();
            path.extend_from_slice(name);
            if services.bound(&path) {
                continue;
            }
            // Persisted socket inodes have no live endpoint after a cold restart.
            // Replace only such a stale socket; never replace an ordinary user file.
            if let Ok(resolved) = self.resolve_final(AT_FDCWD, &path, false) {
                if let Ok(node) = self.node(&resolved) {
                    let stale =
                        matches!(&node.borrow().content,Content::Socket(peer)if !peer.is_live());
                    if stale {
                        self.unlink_at(AT_FDCWD, &path, false)?;
                    }
                }
            }
            let listener = self.new_local(1)?;
            let mut name = vec![1, 0];
            name.extend_from_slice(&path);
            name.push(0);
            self.local_bind(&listener, &name)?;
            self.local_listen(&listener, u32::MAX)?;
            services.bind(path, listener.core.clone(), xwm)?;
        }
        Ok(display_session(&services))
    }
    pub fn dispatch_native_events(&self) {
        let services = self.native_services.get().cloned();
        if let Some(services) = services {
            services.dispatch();
        }
    }
    pub fn wayland_server(&self) -> Option<DisplaySession> {
        self.native_services.get().map(display_session)
    }
    pub fn has_native_services(&self) -> bool {
        self.native_services
            .get()
            .is_some_and(|services| services.connected())
    }
    /// Only the resource identity and live Files domain cross to a worker.
    pub fn wayland_auth(&self) -> WaylandAuth {
        WaylandAuth {
            source: self
                .native_services
                .get()
                .map(|services| (self.shared_files(), Arc::downgrade(services))),
        }
    }
    pub fn wayland_connection(&self, fd: u32) -> Result<WaylandGrant> {
        self.wayland_auth().resolve(fd)
    }
}
