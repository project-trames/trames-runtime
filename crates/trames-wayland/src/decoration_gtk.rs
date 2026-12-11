// SPDX-License-Identifier: GPL-3.0-or-later
//! GTK3's legacy KDE decoration capability, sharing the xdg-decoration host policy.
use crate::{scene::SurfaceKey, State};
use wayland_server::{Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource};
#[allow(
    dead_code,
    non_camel_case_types,
    non_upper_case_globals,
    non_snake_case
)]
#[allow(unused_imports, unused_unsafe, unused_variables, clippy::all)]
mod wire {
    use wayland_server;
    use wayland_server::protocol::wl_surface;
    pub mod __interfaces {
        use wayland_server::protocol::__interfaces::*;
        wayland_scanner::generate_interfaces!("server-decoration.xml");
    }
    use self::__interfaces::*;
    wayland_scanner::generate_server_code!("server-decoration.xml");
}
use wire::{
    org_kde_kwin_server_decoration as decoration, org_kde_kwin_server_decoration_manager as manager,
};

#[derive(Default)]
pub(crate) struct Decorations {
    managers: Vec<manager::OrgKdeKwinServerDecorationManager>,
    windows: Vec<(decoration::OrgKdeKwinServerDecoration, Option<u32>)>,
}
fn preferred(server_side: bool) -> u32 {
    if server_side {
        2
    } else {
        1
    }
}
fn selected(request: Option<u32>, server_side: bool) -> u32 {
    match request {
        // Unlike xdg-decoration, this older protocol permits forcing CSD,
        // and popups may explicitly request no decoration at all.
        Some(mode @ (0 | 1)) => mode,
        _ => preferred(server_side),
    }
}
impl Decorations {
    pub(crate) fn configure(&mut self, server_side: bool) {
        for manager in &self.managers {
            manager.default_mode(preferred(server_side));
        }
        for (window, request) in &self.windows {
            window.mode(selected(*request, server_side));
        }
    }
}
pub(crate) fn globals(handle: &DisplayHandle) {
    handle.create_global::<State, manager::OrgKdeKwinServerDecorationManager, _>(1, ());
}
impl GlobalDispatch<manager::OrgKdeKwinServerDecorationManager, ()> for State {
    fn bind(
        state: &mut Self,
        _: &DisplayHandle,
        _: &Client,
        id: New<manager::OrgKdeKwinServerDecorationManager>,
        _: &(),
        init: &mut DataInit<'_, Self>,
    ) {
        let r = init.init(id, ());
        r.default_mode(preferred(state.server_decorations));
        state.gtk_decorations.managers.push(r);
    }
}
impl Dispatch<manager::OrgKdeKwinServerDecorationManager, ()> for State {
    fn request(
        state: &mut Self,
        _: &Client,
        r: &manager::OrgKdeKwinServerDecorationManager,
        request: manager::Request,
        _: &(),
        _: &DisplayHandle,
        init: &mut DataInit<'_, Self>,
    ) {
        match request {
            manager::Request::Create { id, surface } => {
                let Some(key) = surface.data::<SurfaceKey>().copied() else {
                    r.post_error(0u32, "foreign decoration surface");
                    return;
                };
                let window = init.init(id, key);
                window.mode(preferred(state.server_decorations));
                state.gtk_decorations.windows.push((window, None));
            }
        }
    }
    fn destroyed(
        state: &mut Self,
        _: wayland_backend::server::ClientId,
        r: &manager::OrgKdeKwinServerDecorationManager,
        _: &(),
    ) {
        state.gtk_decorations.managers.retain(|entry| entry != r);
    }
}
impl Dispatch<decoration::OrgKdeKwinServerDecoration, SurfaceKey> for State {
    fn request(
        state: &mut Self,
        _: &Client,
        r: &decoration::OrgKdeKwinServerDecoration,
        request: decoration::Request,
        _: &SurfaceKey,
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        match request {
            decoration::Request::Release => {
                state
                    .gtk_decorations
                    .windows
                    .retain(|(window, _)| window != r);
            }
            decoration::Request::RequestMode { mode } => {
                if mode > 2 {
                    r.post_error(0u32, "invalid decoration mode");
                    return;
                }
                if let Some((_, request)) = state
                    .gtk_decorations
                    .windows
                    .iter_mut()
                    .find(|(window, _)| window == r)
                {
                    *request = Some(mode);
                    r.mode(selected(*request, state.server_decorations));
                }
            }
        }
    }
    fn destroyed(
        state: &mut Self,
        _: wayland_backend::server::ClientId,
        r: &decoration::OrgKdeKwinServerDecoration,
        _: &SurfaceKey,
    ) {
        state
            .gtk_decorations
            .windows
            .retain(|(window, _)| window != r);
    }
}
