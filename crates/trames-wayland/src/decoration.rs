// SPDX-License-Identifier: GPL-3.0-or-later
//! xdg-decoration negotiation; native chrome remains the embedding's responsibility.
use crate::{scene::SurfaceKey, Compositor, State};
use wayland_protocols::xdg::decoration::zv1::server::{
    zxdg_decoration_manager_v1 as manager, zxdg_toplevel_decoration_v1 as decoration,
};
use wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, WEnum,
};

pub(crate) fn globals(handle: &DisplayHandle) {
    handle.create_global::<State, manager::ZxdgDecorationManagerV1, _>(1, ());
}
impl Compositor {
    pub fn server_side_decorations(&mut self, enabled: bool) {
        if self.state.server_decorations == enabled {
            return;
        }
        self.state.server_decorations = enabled;
        self.state.gtk_decorations.configure(enabled);
        let windows: Vec<_> = self
            .state
            .surfaces
            .iter()
            .filter_map(|(&id, s)| s.decoration.as_ref().map(|_| id))
            .collect();
        for id in windows {
            self.state.configure_decoration(id);
        }
    }
}
impl State {
    fn configure_decoration(&mut self, id: u64) {
        if let Some(r) = self.surfaces.get(&id).and_then(|s| s.decoration.as_ref()) {
            r.configure(if self.server_decorations {
                decoration::Mode::ServerSide
            } else {
                decoration::Mode::ClientSide
            });
            // The mode belongs to this xdg_surface configure transaction.
            self.configure(id);
        }
    }
}
impl GlobalDispatch<manager::ZxdgDecorationManagerV1, ()> for State {
    fn bind(
        _: &mut Self,
        _: &DisplayHandle,
        _: &Client,
        id: New<manager::ZxdgDecorationManagerV1>,
        _: &(),
        init: &mut DataInit<'_, Self>,
    ) {
        init.init(id, ());
    }
}
impl Dispatch<manager::ZxdgDecorationManagerV1, ()> for State {
    fn request(
        state: &mut Self,
        _: &Client,
        r: &manager::ZxdgDecorationManagerV1,
        request: manager::Request,
        _: &(),
        _: &DisplayHandle,
        init: &mut DataInit<'_, Self>,
    ) {
        match request {
            manager::Request::Destroy => {}
            manager::Request::GetToplevelDecoration { id, toplevel } => {
                let Some(key) = toplevel.data::<SurfaceKey>().copied() else {
                    r.post_error(0u32, "foreign toplevel");
                    return;
                };
                let decoration = init.init(id, key);
                let Some(s) = state.surfaces.get_mut(&key.0) else {
                    decoration.post_error(decoration::Error::Orphaned, "missing toplevel");
                    return;
                };
                if s.top.as_ref() != Some(&toplevel) {
                    decoration.post_error(decoration::Error::Orphaned, "missing toplevel");
                    return;
                }
                if s.decoration.is_some() {
                    decoration.post_error(
                        decoration::Error::AlreadyConstructed,
                        "duplicate decoration",
                    );
                    return;
                }
                if s.current.is_some() || s.pending_buffer.as_ref().is_some_and(Option::is_some) {
                    decoration.post_error(
                        decoration::Error::UnconfiguredBuffer,
                        "buffer before decoration",
                    );
                    return;
                }
                s.decoration = Some(decoration);
                state.configure_decoration(key.0);
            }
            _ => r.post_error(0u32, "unsupported decoration manager request"),
        }
    }
}
impl Dispatch<decoration::ZxdgToplevelDecorationV1, SurfaceKey> for State {
    fn request(
        state: &mut Self,
        _: &Client,
        r: &decoration::ZxdgToplevelDecorationV1,
        request: decoration::Request,
        key: &SurfaceKey,
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        match request {
            decoration::Request::Destroy => {
                if let Some(s) = state.surfaces.get_mut(&key.0) {
                    s.decoration = None;
                }
            }
            decoration::Request::SetMode { mode } => {
                if !matches!(
                    mode,
                    WEnum::Value(decoration::Mode::ClientSide | decoration::Mode::ServerSide)
                ) {
                    r.post_error(decoration::Error::InvalidMode, "invalid decoration mode");
                    return;
                }
                // The client's preference does not override native host policy.
                state.configure_decoration(key.0);
            }
            decoration::Request::UnsetMode => state.configure_decoration(key.0),
            _ => r.post_error(0u32, "unsupported decoration request"),
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::{ClientIdentity, Compositor};
    use std::{
        collections::BTreeMap,
        io::{Read, Write},
    };
    use trames_platform::unix_net::UnixStream;
    fn message(id: u32, opcode: u32, words: &[u32]) -> Vec<u8> {
        [id, (((words.len() + 2) * 4) as u32) << 16 | opcode]
            .into_iter()
            .chain(words.iter().copied())
            .flat_map(u32::to_ne_bytes)
            .collect()
    }
    fn string(value: &str) -> Vec<u32> {
        let mut bytes = value.as_bytes().to_vec();
        bytes.push(0);
        bytes.resize(bytes.len().next_multiple_of(4), 0);
        std::iter::once((value.len() + 1) as u32)
            .chain(
                bytes
                    .chunks_exact(4)
                    .map(|b| u32::from_ne_bytes(b.try_into().unwrap())),
            )
            .collect()
    }
    struct Wire {
        compositor: Compositor,
        stream: UnixStream,
        legacy_name: u32,
    }
    impl Wire {
        fn send(&mut self, id: u32, opcode: u32, words: &[u32]) -> Vec<Vec<u32>> {
            self.stream.write_all(&message(id, opcode, words)).unwrap();
            self.compositor.dispatch().unwrap();
            self.drain()
        }
        fn drain(&mut self) -> Vec<Vec<u32>> {
            let mut bytes = Vec::new();
            let mut buffer = [0; 8192];
            loop {
                match self.stream.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(n) => bytes.extend_from_slice(&buffer[..n]),
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(e) => panic!("{e}"),
                }
            }
            let mut packets = Vec::new();
            let mut at = 0;
            while at < bytes.len() {
                let size =
                    (u32::from_ne_bytes(bytes[at + 4..at + 8].try_into().unwrap()) >> 16) as usize;
                packets.push(
                    bytes[at..at + size]
                        .chunks_exact(4)
                        .map(|b| u32::from_ne_bytes(b.try_into().unwrap()))
                        .collect(),
                );
                at += size;
            }
            packets
        }
        fn new(server_side: bool) -> Self {
            let mut compositor = Compositor::new().unwrap();
            compositor.server_side_decorations(server_side);
            let (stream, peer) = UnixStream::pair().unwrap();
            stream.set_nonblocking(true).unwrap();
            compositor
                .connect(
                    peer,
                    ClientIdentity {
                        connection: 77,
                        pid: 3,
                        uid: 0,
                        gid: 0,
                    },
                )
                .unwrap();
            let mut wire = Self {
                compositor,
                stream,
                legacy_name: 0,
            };
            let packets = wire.send(1, 1, &[2]);
            let mut globals = BTreeMap::new();
            for packet in packets {
                if packet[0] == 2 && packet[1] & 0xffff == 0 {
                    let name = packet[2];
                    let length = packet[3] as usize;
                    let bytes: Vec<_> = packet[4..]
                        .iter()
                        .flat_map(|word| word.to_ne_bytes())
                        .collect();
                    globals.insert(
                        String::from_utf8(bytes[..length - 1].to_vec()).unwrap(),
                        name,
                    );
                }
            }
            wire.legacy_name = globals["org_kde_kwin_server_decoration_manager"];
            for (interface, version, id) in [
                ("wl_compositor", 6, 3),
                ("xdg_wm_base", 3, 4),
                ("zxdg_decoration_manager_v1", 1, 5),
                ("wl_shm", 1, 6),
            ] {
                let mut words = vec![globals[interface]];
                words.extend(string(interface));
                words.extend([version, id]);
                wire.send(2, 0, &words);
            }
            wire.send(3, 0, &[7]);
            wire.send(4, 2, &[8, 7]);
            wire.send(8, 1, &[9]);
            wire
        }
    }
    fn assert_configure(events: &[Vec<u32>], decoration: u32, mode: u32) {
        assert_eq!(events[0], vec![decoration, 12 << 16, mode]);
        let top = events.iter().position(|e| e[0] == 9).unwrap();
        let surface = events.iter().position(|e| e[0] == 8).unwrap();
        assert!(
            top > 0 && surface > top,
            "decoration precedes the shell configure"
        );
    }
    fn assert_error(events: &[Vec<u32>], code: u32) {
        let e = events
            .iter()
            .find(|e| e[0] == 1 && e[1] & 0xffff == 0)
            .unwrap();
        assert_eq!(e[3], code);
    }
    #[test]
    fn host_chrome_policy_controls_initial_client_preference_and_unset_transactions() {
        for (server_side, mode) in [(false, 1), (true, 2)] {
            let mut w = Wire::new(server_side);
            assert_configure(&w.send(5, 1, &[10, 9]), 10, mode);
            for preference in [1, 2] {
                let events = w.send(10, 1, &[preference]);
                assert_configure(&events, 10, mode);
                let serial = events.iter().find(|e| e[0] == 8).unwrap()[2];
                w.send(8, 4, &[serial]);
                w.send(7, 6, &[]);
            }
            assert_configure(&w.send(10, 2, &[]), 10, mode);
            w.send(10, 0, &[]);
            assert!(w
                .compositor
                .state
                .surfaces
                .values()
                .all(|s| s.decoration.is_none()));
            assert_configure(&w.send(5, 1, &[11, 9]), 11, mode);
        }
    }
    #[test]
    fn host_policy_switch_reconfigures_existing_decorations_and_same_policy_does_not_loop() {
        let mut w = Wire::new(false);
        w.send(5, 1, &[10, 9]);
        w.compositor.server_side_decorations(true);
        w.compositor.dispatch().unwrap();
        assert_configure(&w.drain(), 10, 2);
        w.compositor.server_side_decorations(true);
        w.compositor.dispatch().unwrap();
        assert!(w.drain().is_empty());
    }
    #[test]
    fn duplicate_decoration_is_a_protocol_error() {
        let mut w = Wire::new(true);
        w.send(5, 1, &[10, 9]);
        assert_error(&w.send(5, 1, &[11, 9]), 1);
    }
    #[test]
    fn invalid_mode_and_destroying_toplevel_first_are_protocol_errors() {
        for invalid_mode in [false, true] {
            let mut w = Wire::new(true);
            w.send(5, 1, &[10, 9]);
            let events = if invalid_mode {
                w.send(10, 1, &[99])
            } else {
                w.send(9, 0, &[])
            };
            assert_error(&events, if invalid_mode { 3 } else { 2 });
        }
    }
    #[test]
    fn version_one_rejects_pending_and_committed_buffers_before_decoration() {
        for commit in [false, true] {
            let mut w = Wire::new(true);
            let file = trames_shared::SharedFile::anonymous().unwrap();
            file.set_len(4096).unwrap();
            let (fd, lease) = file.export().unwrap();
            let native = trames_shared::NativeSocket::from(w.stream.try_clone().unwrap());
            native.send_msg(&message(6, 0, &[10, 4096]), &[fd]).unwrap();
            w.compositor.retain_exports(77, vec![lease]);
            w.compositor.dispatch().unwrap();
            w.drain();
            w.send(10, 0, &[11, 0, 2, 2, 8, 0]);
            if commit {
                let events = w.send(7, 6, &[]);
                let serial = events.iter().find(|e| e[0] == 8).unwrap()[2];
                w.send(8, 4, &[serial]);
            }
            w.send(7, 1, &[11, 0, 0]);
            if commit {
                w.send(7, 6, &[]);
            }
            assert_error(&w.send(5, 1, &[12, 9]), 0);
        }
    }
    fn bind_legacy(w: &mut Wire) -> Vec<Vec<u32>> {
        let mut words = vec![w.legacy_name];
        words.extend(string("org_kde_kwin_server_decoration_manager"));
        words.extend([1, 10]);
        w.send(2, 0, &words)
    }
    #[test]
    fn gtk3_default_mode_shares_native_policy_but_preserves_explicit_client_and_popup_modes() {
        for server_side in [false, true] {
            let mut w = Wire::new(server_side);
            let mode = if server_side { 2 } else { 1 };
            assert_eq!(bind_legacy(&mut w), vec![vec![10, 12 << 16, mode]]);
            assert_eq!(w.send(10, 0, &[11, 7]), vec![vec![11, 12 << 16, mode]]);
            for (request, expected) in [(0, 0), (1, 1), (2, mode)] {
                assert_eq!(
                    w.send(11, 1, &[request]),
                    vec![vec![11, 12 << 16, expected]]
                );
            }
            w.compositor.server_side_decorations(!server_side);
            w.compositor.dispatch().unwrap();
            let next = if server_side { 1 } else { 2 };
            assert_eq!(
                w.drain(),
                vec![vec![10, 12 << 16, next], vec![11, 12 << 16, next]]
            );
            w.send(11, 1, &[1]);
            w.compositor.server_side_decorations(server_side);
            w.compositor.dispatch().unwrap();
            assert_eq!(
                w.drain(),
                vec![vec![10, 12 << 16, mode], vec![11, 12 << 16, 1]]
            );
            w.send(11, 0, &[]);
            assert_eq!(w.send(10, 0, &[12, 7]), vec![vec![12, 12 << 16, mode]]);
        }
    }
    #[test]
    fn gtk3_invalid_mode_is_rejected() {
        let mut w = Wire::new(true);
        bind_legacy(&mut w);
        w.send(10, 0, &[11, 7]);
        assert_error(&w.send(11, 1, &[3]), 0);
    }
}
