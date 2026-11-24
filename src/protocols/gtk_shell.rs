// SPDX-License-Identifier: MIT OR Apache-2.0
//! Dialogues modaux de GTK 3 (cahier des charges § 8.1): GTK 3 ne connaît
//! pas xdg-dialog et annonce un dialogue modal par `gtk_surface1.set_modal`.
//! Seule la version 1 de gtk_shell1 est proposée, et seule cette indication
//! est retenue: les autres demandes sont acceptées sans effet (GTK active
//! ses fenêtres par xdg-activation). Les versions suivantes confieraient au
//! compositeur les gestes de la barre de titre des fenêtres GTK.

use std::sync::atomic::{AtomicBool, Ordering};

use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::{Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New};
use smithay::wayland::compositor::with_states;

use crate::state::State;

#[allow(
    non_upper_case_globals,
    non_camel_case_types,
    clippy::all,
    missing_docs,
    unused
)]
mod generated {
    use smithay::reexports::wayland_server;
    use smithay::reexports::wayland_server::protocol::*;

    pub mod __interfaces {
        use smithay::reexports::wayland_server::backend as wayland_backend;
        use smithay::reexports::wayland_server::protocol::__interfaces::*;
        wayland_scanner::generate_interfaces!("src/protocols/gtk-shell.xml");
    }
    use self::__interfaces::*;

    wayland_scanner::generate_server_code!("src/protocols/gtk-shell.xml");
}

use generated::gtk_shell1::{self, GtkShell1};
use generated::gtk_surface1::{self, GtkSurface1};

/// Indication « modal » posée sur la surface d'une fenêtre
#[derive(Default)]
struct GtkModal(AtomicBool);

/// La fenêtre de cette surface s'est déclarée modale par gtk_shell1
pub fn is_modal(surface: &WlSurface) -> bool {
    with_states(surface, |states| {
        states
            .data_map
            .get::<GtkModal>()
            .is_some_and(|m| m.0.load(Ordering::Relaxed))
    })
}

pub fn init(dh: &DisplayHandle) {
    dh.create_global::<State, GtkShell1, _>(1, ());
}

impl GlobalDispatch<GtkShell1, ()> for State {
    fn bind(
        _state: &mut State,
        _dh: &DisplayHandle,
        _client: &Client,
        resource: New<GtkShell1>,
        _data: &(),
        data_init: &mut DataInit<'_, State>,
    ) {
        // Aucune capacité: ni menu d'application ni barre de menus globale
        data_init.init(resource, ()).capabilities(0);
    }
}

impl Dispatch<GtkShell1, ()> for State {
    fn request(
        _state: &mut State,
        _client: &Client,
        _resource: &GtkShell1,
        request: gtk_shell1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, State>,
    ) {
        if let gtk_shell1::Request::GetGtkSurface { gtk_surface, surface } = request {
            data_init.init(gtk_surface, surface);
        }
    }
}

impl Dispatch<GtkSurface1, WlSurface> for State {
    fn request(
        _state: &mut State,
        _client: &Client,
        _resource: &GtkSurface1,
        request: gtk_surface1::Request,
        surface: &WlSurface,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, State>,
    ) {
        let modal = match request {
            gtk_surface1::Request::SetModal => true,
            gtk_surface1::Request::UnsetModal => false,
            _ => return,
        };
        with_states(surface, |states| {
            states.data_map.insert_if_missing_threadsafe(GtkModal::default);
            if let Some(m) = states.data_map.get::<GtkModal>() {
                m.0.store(modal, Ordering::Relaxed);
            }
        });
    }
}
