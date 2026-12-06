// SPDX-License-Identifier: GPL-3.0-or-later
//! Double-buffered xdg-toplevel-icon metadata, retaining original SHM storage.
//! Icon buffers do not use the scene's wl_buffer.release completion protocol.
use crate::{
    scene::{BufferData, SurfaceKey},
    ShmBuffer, State,
};
use std::sync::{Arc, Mutex};
use wayland_protocols::xdg::toplevel_icon::v1::server::{
    xdg_toplevel_icon_manager_v1 as manager, xdg_toplevel_icon_v1 as icon,
};
use wayland_server::protocol::wl_buffer::WlBuffer;
use wayland_server::{Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource};

#[derive(Clone)]
pub struct IconBuffer {
    pub scale: i32,
    pub pixels: Arc<ShmBuffer>,
}
#[derive(Clone, Default)]
pub struct WindowIcon {
    /// Resolve only in the guest's icon theme. Never interpret this as a host path.
    pub name: Option<String>,
    pub buffers: Vec<IconBuffer>,
}
#[derive(Default)]
pub(crate) struct IconData {
    immutable: bool,
    name: Option<String>,
    buffers: Vec<(WlBuffer, IconBuffer)>,
}
pub(crate) struct IconObject {
    resource: icon::XdgToplevelIconV1,
    data: Arc<Mutex<IconData>>,
}
impl IconData {
    fn snapshot(&mut self) -> Option<Arc<WindowIcon>> {
        self.immutable = true;
        (self.name.is_some() || !self.buffers.is_empty()).then(|| {
            Arc::new(WindowIcon {
                name: self.name.clone(),
                buffers: self
                    .buffers
                    .iter()
                    .map(|(_, buffer)| buffer.clone())
                    .collect(),
            })
        })
    }
}
pub(crate) fn globals(handle: &DisplayHandle) {
    handle.create_global::<State, manager::XdgToplevelIconManagerV1, _>(1, ());
}
impl State {
    pub(crate) fn icon_buffer_destroyed(&mut self, buffer: &WlBuffer) {
        for icon in &self.icons {
            if icon.resource.is_alive()
                && icon
                    .data
                    .lock()
                    .unwrap()
                    .buffers
                    .iter()
                    .any(|(original, _)| original == buffer)
            {
                icon.resource.post_error(
                    icon::Error::NoBuffer,
                    "icon buffer destroyed before its icon",
                );
            }
        }
    }
}
impl GlobalDispatch<manager::XdgToplevelIconManagerV1, ()> for State {
    fn bind(
        _: &mut Self,
        _: &DisplayHandle,
        _: &Client,
        id: New<manager::XdgToplevelIconManagerV1>,
        _: &(),
        init: &mut DataInit<'_, Self>,
    ) {
        let manager = init.init(id, ());
        for size in [16, 32, 48, 64, 128, 256] {
            manager.icon_size(size);
        }
        manager.done();
    }
}
impl Dispatch<manager::XdgToplevelIconManagerV1, ()> for State {
    fn request(
        state: &mut Self,
        _: &Client,
        _: &manager::XdgToplevelIconManagerV1,
        request: manager::Request,
        _: &(),
        _: &DisplayHandle,
        init: &mut DataInit<'_, Self>,
    ) {
        match request {
            manager::Request::Destroy => {}
            manager::Request::CreateIcon { id } => {
                let data = Arc::new(Mutex::new(IconData::default()));
                let resource = init.init(id, data.clone());
                state.icons.push(IconObject { resource, data });
            }
            manager::Request::SetIcon { toplevel, icon } => {
                let Some(key) = toplevel.data::<SurfaceKey>() else {
                    return;
                };
                let value = icon.and_then(|resource| {
                    resource
                        .data::<Arc<Mutex<IconData>>>()?
                        .lock()
                        .ok()?
                        .snapshot()
                });
                if let Some(surface) = state.surfaces.get_mut(&key.0) {
                    surface.pending_icon = Some(value);
                }
            }
            _ => unreachable!(),
        }
    }
}
impl Dispatch<icon::XdgToplevelIconV1, Arc<Mutex<IconData>>> for State {
    fn destroyed(
        state: &mut Self,
        _: wayland_server::backend::ClientId,
        resource: &icon::XdgToplevelIconV1,
        _: &Arc<Mutex<IconData>>,
    ) {
        state.icons.retain(|entry| entry.resource != *resource);
    }
    fn request(
        state: &mut Self,
        _: &Client,
        resource: &icon::XdgToplevelIconV1,
        request: icon::Request,
        data: &Arc<Mutex<IconData>>,
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        if matches!(request, icon::Request::Destroy) {
            state.icons.retain(|entry| entry.resource != *resource);
            return;
        }
        let mut data = data.lock().unwrap();
        if data.immutable {
            resource.post_error(
                icon::Error::Immutable,
                "assigned toplevel icons are immutable",
            );
            return;
        }
        match request {
            icon::Request::SetName { icon_name } => {
                data.name = (!icon_name.is_empty()).then_some(icon_name);
            }
            icon::Request::AddBuffer { buffer, scale } => {
                let pixels = buffer
                    .data::<BufferData>()
                    .and_then(|data| data.pixels.get())
                    .cloned();
                let Some(pixels) = pixels.filter(|pixels| {
                    pixels.width == pixels.height && pixels.width > 0 && scale > 0
                }) else {
                    resource.post_error(
                        icon::Error::InvalidBuffer,
                        "icon needs square wl_shm pixels and positive scale",
                    );
                    return;
                };
                data.buffers.retain(|(_, entry)| {
                    entry.scale != scale || entry.pixels.width != pixels.width
                });
                data.buffers.push((buffer, IconBuffer { scale, pixels }));
            }
            _ => unreachable!(),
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
        fn new() -> Self {
            let mut compositor = Compositor::new().unwrap();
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
            let mut wire = Self { compositor, stream };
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
            for (interface, version, id) in [
                ("wl_compositor", 6, 3),
                ("xdg_wm_base", 3, 4),
                ("xdg_toplevel_icon_manager_v1", 1, 5),
                ("wl_shm", 1, 6),
            ] {
                let mut words = vec![globals[interface]];
                words.extend(string(interface));
                words.extend([version, id]);
                let events = wire.send(2, 0, &words);
                if id == 5 {
                    assert_eq!(events.len(), 7);
                    assert_eq!(events.last().unwrap()[1] & 0xffff, 1);
                }
            }
            wire.send(3, 0, &[7]);
            wire.send(4, 2, &[8, 7]);
            wire.send(8, 1, &[9]);
            let events = wire.send(7, 6, &[]);
            let serial = events
                .iter()
                .find(|packet| packet[0] == 8 && packet[1] & 0xffff == 0)
                .unwrap()[2];
            wire.send(8, 4, &[serial]);
            let file = trames_shared::SharedFile::anonymous().unwrap();
            file.set_len(4096).unwrap();
            file.write_at(
                0,
                &[
                    0x11, 0x22, 0x33, 0xff, 0x44, 0x55, 0x66, 0xff, 0x77, 0x88, 0x99, 0xff, 0xaa,
                    0xbb, 0xcc, 0xff,
                ],
            )
            .unwrap();
            let (fd, lease) = file.export().unwrap();
            let native = trames_shared::NativeSocket::from(wire.stream.try_clone().unwrap());
            native.send_msg(&message(6, 0, &[10, 4096]), &[fd]).unwrap();
            wire.compositor.retain_exports(77, vec![lease]);
            wire.compositor.dispatch().unwrap();
            wire.drain();
            wire.send(10, 0, &[11, 0, 2, 2, 8, 0]);
            wire.send(5, 1, &[12]);
            wire.send(12, 2, &[11, 1]);
            wire
        }
        fn assign(&mut self) {
            self.send(5, 2, &[9, 12]);
        }
        fn map(&mut self) {
            self.send(7, 1, &[11, 0, 0]);
            self.send(7, 6, &[]);
        }
    }
    #[test]
    fn protocol_icon_is_double_buffered_and_survives_icon_and_buffer_destruction() {
        let mut wire = Wire::new();
        wire.send(9, 2, &string("Wayland 标题 / Ω"));
        wire.send(12, 1, &string("org.example.Guest"));
        wire.assign();
        assert!(wire.compositor.window_icons().is_empty());
        wire.map();
        assert_eq!(wire.compositor.windows()[0].title, "Wayland 标题 / Ω");
        let icons = wire.compositor.window_icons();
        let value = icons.values().next().unwrap();
        assert_eq!(value.name.as_deref(), Some("org.example.Guest"));
        assert_eq!(
            value.buffers[0].pixels.file.read_at(0, 4).unwrap(),
            [0x11, 0x22, 0x33, 0xff]
        );
        wire.send(12, 0, &[]);
        wire.send(11, 0, &[]);
        assert_eq!(wire.compositor.window_icons().len(), 1);
        wire.send(5, 2, &[9, 0]);
        assert_eq!(wire.compositor.window_icons().len(), 1);
        wire.send(7, 6, &[]);
        assert!(wire.compositor.window_icons().is_empty());
    }
    #[test]
    fn assigned_icons_are_immutable_and_buffers_must_outlive_the_icon() {
        for (operation, expected) in [(1, 2), (2, 3)] {
            let mut wire = Wire::new();
            wire.assign();
            let packets = if operation == 1 {
                wire.send(12, 1, &string("changed"))
            } else {
                wire.send(11, 0, &[])
            };
            assert!(
                packets
                    .iter()
                    .any(|p| p[0] == 1 && p[1] & 0xffff == 0 && p[3] == expected),
                "{packets:?}"
            );
        }
    }
}
