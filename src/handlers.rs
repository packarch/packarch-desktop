// SPDX-License-Identifier: MIT OR Apache-2.0
//! Protocoles Wayland du prototype (cahier des charges § 9.1)

use smithay::backend::allocator::dmabuf::Dmabuf;
use smithay::backend::renderer::ImportDma;
use smithay::backend::renderer::utils::{on_commit_buffer_handler, with_renderer_surface_state};
use smithay::desktop::utils::with_surfaces_surface_tree;
use smithay::desktop::{
    LayerSurface, PopupKeyboardGrab, PopupKind, PopupManager, PopupPointerGrab, PopupUngrabStrategy, Window,
    find_popup_root_surface, get_popup_toplevel_coords, layer_map_for_output,
};
use smithay::input::pointer::{CursorImageStatus, Focus};
use smithay::input::{Seat, SeatHandler, SeatState};
use smithay::output::Output;
use smithay::reexports::calloop::Interest;
use smithay::reexports::wayland_protocols::xdg::decoration::zv1::server::zxdg_toplevel_decoration_v1::Mode as DecoMode;
use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel;
use smithay::reexports::wayland_server::protocol::{
    wl_buffer, wl_data_source::WlDataSource, wl_output, wl_seat, wl_surface::WlSurface,
};
use smithay::reexports::wayland_server::{Client, Resource};
use smithay::utils::Transform;
use smithay::utils::{Point, Serial};
use smithay::wayland::buffer::BufferHandler;
use smithay::wayland::compositor::{
    BufferAssignment, CompositorClientState, CompositorHandler, CompositorState, SurfaceAttributes,
    SurfaceData, add_blocker, add_pre_commit_hook, get_parent, is_sync_subsurface, send_surface_state,
    with_states,
};
use smithay::wayland::dmabuf::{DmabufGlobal, DmabufHandler, DmabufState, ImportNotifier, get_dmabuf};
use smithay::wayland::drm_syncobj::DrmSyncobjCachedState;
use smithay::wayland::fractional_scale::{FractionalScaleHandler, with_fractional_scale};
use smithay::wayland::output::OutputHandler;
use smithay::wayland::selection::data_device::{
    ClientDndGrabHandler, DataDeviceHandler, DataDeviceState, ServerDndGrabHandler, set_data_device_focus,
};
use smithay::wayland::selection::primary_selection::{
    PrimarySelectionHandler, PrimarySelectionState, set_primary_focus,
};
use smithay::wayland::shell::kde::decoration::{KdeDecorationHandler, KdeDecorationState};
use smithay::wayland::shell::wlr_layer::{
    KeyboardInteractivity, Layer, LayerSurface as WlrLayerSurface, LayerSurfaceData, WlrLayerShellHandler,
    WlrLayerShellState,
};
use smithay::wayland::shell::xdg::decoration::XdgDecorationHandler;
use smithay::wayland::shell::xdg::{
    PopupSurface, PositionerState, ShellClient, ToplevelSurface, XdgShellHandler, XdgShellState,
    XdgToplevelSurfaceData,
};
use smithay::wayland::shm::{ShmHandler, ShmState};
use smithay::{
    delegate_compositor, delegate_data_device, delegate_dmabuf, delegate_fractional_scale,
    delegate_kde_decoration, delegate_layer_shell, delegate_output, delegate_primary_selection,
    delegate_seat, delegate_shm, delegate_viewporter, delegate_xdg_decoration, delegate_xdg_shell,
};
use tracing::{debug, info};

use crate::deco::Edges;
use crate::input::MoveGrab;
use crate::state::{ClientState, State};
use crate::view::{Axis, Tiling, View};
use crate::wm::Origin;

// --- Surfaces -------------------------------------------------------------

/// Échelle annoncée à une surface (fractional-scale, et
/// wl_surface.preferred_buffer_scale); sans effet si elle n'a pas changé
fn set_scale(surface: &WlSurface, data: &SurfaceData, scale: f64) {
    with_fractional_scale(data, |fs| fs.set_preferred_scale(scale));
    send_surface_state(surface, data, scale.ceil() as i32, Transform::Normal);
}

/// Échelle annoncée à une surface, ses sous-surfaces et ses fenêtres
/// surgissantes
fn set_tree_scale(surface: &WlSurface, scale: f64) {
    with_surfaces_surface_tree(surface, |s, data| set_scale(s, data, scale));
    for (popup, _) in PopupManager::popups_for_surface(surface) {
        with_surfaces_surface_tree(popup.wl_surface(), |s, data| set_scale(s, data, scale));
    }
}

/// Première échelle d'une surface, avant son premier rendu: celle de
/// l'écran de sa vue si elle en a une, sinon de l'écran du pointeur (où
/// les nouvelles fenêtres se placent). `update_surface_outputs` la corrige
/// ensuite à chaque rendu. À appeler hors de `with_states`: la recherche
/// de la surface parente verrouille les mêmes données.
fn surface_scale(state: &State, surface: &WlSurface) {
    let mut root = surface.clone();
    while let Some(parent) = get_parent(&root) {
        root = parent;
    }
    let output = match state.view_index(&root) {
        Some(i) if state.views[i].mapped => state.view_output(i),
        _ => state.output_at(state.pointer),
    };
    let scale = output
        .map(|o| o.current_scale().fractional_scale())
        .unwrap_or(1.0);
    with_states(surface, |data| set_scale(surface, data, scale));
}

impl CompositorHandler for State {
    fn compositor_state(&mut self) -> &mut CompositorState {
        &mut self.compositor_state
    }

    fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
        // Le client Xwayland porte les données de Smithay
        if let Some(x) = client.get_data::<smithay::xwayland::XWaylandClientData>() {
            return &x.compositor_state;
        }
        &client.get_data::<ClientState>().unwrap().compositor_state
    }

    fn new_surface(&mut self, surface: &WlSurface) {
        surface_scale(self, surface);
        add_commit_blockers(surface);
    }

    fn commit(&mut self, surface: &WlSurface) {
        on_commit_buffer_handler::<Self>(surface);
        if !is_sync_subsurface(surface) {
            let mut root = surface.clone();
            while let Some(parent) = get_parent(&root) {
                root = parent;
            }
            if let Some(i) = self.view_index(&root) {
                self.views[i].window.on_commit();
            }
        }
        // Icône du glisser-déposer : le client la déplace par wl_surface.offset
        if let Some((icon, offset)) = self.dnd_icon.as_mut()
            && icon == surface
        {
            let delta = with_states(surface, |s| {
                s.cached_state
                    .get::<SurfaceAttributes>()
                    .current()
                    .buffer_delta
                    .take()
            });
            if let Some(d) = delta {
                *offset += d;
            }
        }
        self.commit_toplevel(surface);
        self.commit_popup(surface);
        self.commit_layer(surface);
    }
}

/// Retient chaque commit d'un tampon dmabuf jusqu'à ce que le GPU du client
/// ait fini de le dessiner: point d'acquisition de linux-drm-syncobj-v1
/// (synchronisation explicite), sinon barrière implicite du dmabuf. Le rendu
/// n'attend ainsi jamais un client lent, et ne montre jamais une image à
/// moitié dessinée (pilote NVIDIA: synchronisation explicite seulement).
fn add_commit_blockers(surface: &WlSurface) {
    add_pre_commit_hook::<State, _>(surface, |state, _dh, surface| {
        let (acquire, dmabuf) = with_states(surface, |data| {
            let acquire = data
                .cached_state
                .get::<DrmSyncobjCachedState>()
                .pending()
                .acquire_point
                .clone();
            let dmabuf = match data
                .cached_state
                .get::<SurfaceAttributes>()
                .pending()
                .buffer
                .as_ref()
            {
                Some(BufferAssignment::NewBuffer(buffer)) => get_dmabuf(buffer).cloned().ok(),
                _ => None,
            };
            (acquire, dmabuf)
        });
        let Some(dmabuf) = dmabuf else { return };
        let Some(client) = surface.client() else { return };
        // Commit appliqué : l'image a changé. Sans demande de rendu, la
        // nouvelle image attendait la requête suivante du client (vidéo
        // saccadée : une image sur deux affichée avec une période de retard)
        let release = move |state: &mut State| {
            let dh = state.dh.clone();
            state.client_compositor_state(&client).blocker_cleared(state, &dh);
            state.request_redraw();
        };
        if let Some(point) = acquire {
            // Point déjà signalé (ou erreur): le commit passe tout de suite.
            // La barrière implicite n'a pas de sens avec un point d'acquisition
            if let Ok((blocker, source)) = point.generate_blocker()
                && state
                    .handle
                    .insert_source(source, move |_, _, state| {
                        release(state);
                        Ok(())
                    })
                    .is_ok()
            {
                add_blocker(surface, blocker);
            }
            return;
        }
        if let Ok((blocker, source)) = dmabuf.generate_blocker(Interest::READ)
            && state
                .handle
                .insert_source(source, move |_, _, state| {
                    release(state);
                    Ok(())
                })
                .is_ok()
        {
            add_blocker(surface, blocker);
        }
    });
}

impl State {
    fn commit_toplevel(&mut self, surface: &WlSurface) {
        let Some(i) = self.view_index(surface) else { return };
        // Première configuration xdg (les fenêtres X11 n'en ont pas)
        if let Some(toplevel) = self.views[i].window.toplevel().cloned() {
            let initial_sent = with_states(surface, |s| {
                s.data_map
                    .get::<XdgToplevelSurfaceData>()
                    .unwrap()
                    .lock()
                    .unwrap()
                    .initial_configure_sent
            });
            if !initial_sent {
                toplevel.with_pending_state(|s| s.decoration_mode = Some(DecoMode::ServerSide));
                toplevel.send_configure();
                return;
            }
        }
        let has_buffer = with_renderer_surface_state(surface, |s| s.buffer().is_some()).unwrap_or(false);
        let view = &mut self.views[i];
        if has_buffer && !view.mapped {
            self.map_view(i);
            return;
        }
        if !has_buffer && view.mapped {
            self.ghost_view(i, crate::render::GhostKind::Close);
            self.views[i].mapped = false;
            self.focus_top();
            return;
        }
        // Redimensionnement par la gauche ou le haut: le bord opposé reste fixe
        let view = &mut self.views[i];
        if let Some(r) = view.resize {
            let size = view.window.geometry().size;
            if r.edges.left {
                view.loc.x = r.initial_loc.x + (r.initial_size.w - size.w);
            }
            if r.edges.top {
                view.loc.y = r.initial_loc.y + (r.initial_size.h - size.h);
            }
            // Fini quand le client a appliqué la dernière configuration
            if let Some(last) = r.ending {
                let acked = with_states(surface, |s| {
                    s.data_map
                        .get::<XdgToplevelSurfaceData>()
                        .unwrap()
                        .lock()
                        .unwrap()
                        .current_serial
                });
                if last.is_none_or(|l| acked.is_some_and(|a| a >= l)) {
                    view.resize = None;
                }
            }
        }
    }

    fn commit_popup(&mut self, surface: &WlSurface) {
        self.popups.commit(surface);
        if let Some(PopupKind::Xdg(xdg)) = self.popups.find_popup(surface)
            && !xdg.is_initial_configure_sent()
        {
            let _ = xdg.send_configure();
        }
    }

    fn commit_layer(&mut self, surface: &WlSurface) {
        let Some(output) = self
            .outputs
            .iter()
            .find(|o| {
                layer_map_for_output(o)
                    .layer_for_surface(surface, smithay::desktop::WindowSurfaceType::TOPLEVEL)
                    .is_some()
            })
            .cloned()
        else {
            return;
        };
        let initial_sent = with_states(surface, |s| {
            s.data_map
                .get::<LayerSurfaceData>()
                .unwrap()
                .lock()
                .unwrap()
                .initial_configure_sent
        });
        let mut map = layer_map_for_output(&output);
        map.arrange();
        let layer = map
            .layer_for_surface(surface, smithay::desktop::WindowSurfaceType::TOPLEVEL)
            .cloned();
        drop(map);
        self.check_zone(&output);
        let Some(layer) = layer else { return };
        if !initial_sent {
            layer.layer_surface().send_configure();
            return;
        }
        // Clavier exclusif (lanceurs comme rofi): il prend le focus
        let exclusive = layer.cached_state().keyboard_interactivity == KeyboardInteractivity::Exclusive;
        let mapped = with_renderer_surface_state(surface, |s| s.buffer().is_some()).unwrap_or(false);
        if exclusive && mapped && self.focused_surface().as_ref() != Some(surface) {
            self.set_keyboard_focus(Some(surface.clone()));
        }
    }

    /// Première apparition d'une vue: placement, focus, animation, règles
    pub fn map_view(&mut self, i: usize) {
        self.views[i].mapped = true;
        // Une fenêtre X11 qui demande une position visible la garde (§ 8.2)
        let x11_pos = self.views[i].x11().map(|x| x.geometry().loc).filter(|p| {
            *p != Point::from((0, 0)) && self.outputs.iter().any(|o| self.output_geometry(o).contains(*p))
        });
        // Plein écran demandé avant l'affichage: déjà sur son écran
        let full = self.views[i].tiling == Tiling::Fullscreen;
        match (x11_pos, self.parent_view(i)) {
            _ if full => {}
            (Some(p), _) => self.views[i].loc = p,
            (None, Some(parent)) => self.center_on(i, parent),
            (None, None) => self.place_new(i),
        }
        // Géométrie imposée demandée avant l'affichage (Firefox rouvert
        // agrandi): calculée sans position, donc refaite dans la zone utile
        // de l'écran où la vue vient d'être placée
        let tiling = self.views[i].tiling.clone();
        if !matches!(tiling, Tiling::None | Tiling::Fullscreen) {
            self.reapply_tiling(i, tiling);
            self.views[i].geom_anim = None;
        }
        if self.views[i].x11().is_some() {
            self.configure(i, None);
        }
        self.update_view_output(i);
        let i = self.focus_view(i, true);
        self.appear(i, crate::render::Appear::Open);
        let app_id = self.views[i].app_id();
        if app_id.is_empty() {
            info!("fenêtre: « {} »", self.views[i].title());
        } else {
            info!("fenêtre: « {} » ({app_id})", self.views[i].title());
        }
        self.apply_rules(i);
    }

    /// Écran d'une vue: celui du centre de son cadre, sinon le premier.
    /// Une vue pas encore affichée n'a pas de position: c'est l'écran sous
    /// le pointeur, où elle sera placée (`place_new`)
    pub fn view_output(&self, i: usize) -> Option<Output> {
        if !self.views[i].mapped {
            return self.output_at(self.pointer);
        }
        let frame = self.frame_rect(i);
        let center = frame.loc.to_f64() + frame.size.to_f64().to_point().downscale(2.0);
        self.output_at(center)
    }

    /// Écrans et échelle d'une vue affichée: wl_surface.enter et leave pour
    /// chaque écran qu'elle touche, échelle de son écran (`view_output`)
    /// pour ses surfaces et ses fenêtres surgissantes
    fn update_view_output(&self, i: usize) {
        use smithay::desktop::space::SpaceElement;
        let view = &self.views[i];
        if !view.mapped {
            return;
        }
        // Origine de la surface, et son étendue (sous-surfaces et fenêtres
        // surgissantes comprises) en coordonnées globales
        let origin = view.loc - view.window.geometry().loc;
        let mut bbox = view.window.bbox();
        bbox.loc += origin;
        for output in &self.outputs {
            match bbox.intersection(self.output_geometry(output)) {
                Some(mut overlap) => {
                    overlap.loc -= origin;
                    view.window.output_enter(output, overlap);
                }
                None => view.window.output_leave(output),
            }
        }
        if let Some(output) = self.view_output(i) {
            set_tree_scale(view.surface(), output.current_scale().fractional_scale());
        }
    }

    /// Écran et échelle de toutes les surfaces affichées, après chaque
    /// rendu et chaque changement d'écran: avec deux écrans d'échelles
    /// différentes, chaque fenêtre suit l'échelle du sien, y compris quand
    /// elle en change. Sans effet pour une surface dont rien n'a changé.
    pub fn update_surface_outputs(&self) {
        for i in 0..self.views.len() {
            self.update_view_output(i);
        }
        for output in &self.outputs {
            let scale = output.current_scale().fractional_scale();
            for layer in layer_map_for_output(output).layers() {
                set_tree_scale(layer.wl_surface(), scale);
            }
        }
        for (output, lock) in &self.lock_surfaces {
            set_tree_scale(lock.wl_surface(), output.current_scale().fractional_scale());
        }
        if let Some((icon, _)) = &self.dnd_icon
            && let Some(output) = self.output_at(self.pointer)
        {
            set_tree_scale(icon, output.current_scale().fractional_scale());
        }
    }

    /// Vue parente d'un dialogue (xdg parent, WM_TRANSIENT_FOR)
    pub fn parent_view(&self, i: usize) -> Option<usize> {
        if let Some(t) = self.views[i].window.toplevel() {
            return t.parent().and_then(|p| self.view_index(&p));
        }
        let parent = self.views[i].x11()?.is_transient_for()?;
        self.views
            .iter()
            .position(|v| v.x11().is_some_and(|x| x.window_id() == parent))
    }

    /// Centre une vue sur une autre, dans la zone utile (§ 8.1)
    fn center_on(&mut self, i: usize, parent: usize) {
        self.views[i].desktop = self.views[parent].desktop;
        let p = self.frame_rect(parent);
        let f = self.frame_rect(i);
        let zone = self.view_zone(parent);
        let x = (p.loc.x + (p.size.w - f.size.w) / 2)
            .clamp(zone.loc.x, zone.loc.x + (zone.size.w - f.size.w).max(0));
        let y = (p.loc.y + (p.size.h - f.size.h) / 2)
            .clamp(zone.loc.y, zone.loc.y + (zone.size.h - f.size.h).max(0));
        let layout = self.layout(&self.views[i]);
        self.views[i].loc = Point::from((x, y)) + layout.client.loc;
    }

    fn view_of(&self, surface: &ToplevelSurface) -> Option<usize> {
        self.view_index(surface.wl_surface())
    }

    /// Place une fenêtre surgissante dans l'écran (§ 9.1, xdg_positioner)
    fn unconstrain_popup(&self, popup: &PopupSurface) {
        let kind = PopupKind::Xdg(popup.clone());
        let Ok(root) = find_popup_root_surface(&kind) else {
            return;
        };
        let parent_loc = if let Some(i) = self.view_index(&root) {
            self.views[i].loc
        } else if let Some((output, geo)) = self.outputs.iter().find_map(|o| {
            let map = layer_map_for_output(o);
            let layer = map.layer_for_surface(&root, smithay::desktop::WindowSurfaceType::TOPLEVEL)?;
            Some((o.clone(), map.layer_geometry(layer)?))
        }) {
            geo.loc + output.current_location()
        } else {
            return;
        };
        let Some(output) = self.output_at(parent_loc.to_f64()) else {
            return;
        };
        let mut target = self.output_geometry(&output);
        target.loc -= get_popup_toplevel_coords(&kind);
        target.loc -= parent_loc;
        popup.with_pending_state(|s| s.geometry = s.positioner.get_unconstrained_geometry(target));
    }
}

impl BufferHandler for State {
    fn buffer_destroyed(&mut self, _buffer: &wl_buffer::WlBuffer) {}
}

impl ShmHandler for State {
    fn shm_state(&self) -> &ShmState {
        &self.shm_state
    }
}

impl DmabufHandler for State {
    fn dmabuf_state(&mut self) -> &mut DmabufState {
        &mut self.dmabuf.as_mut().unwrap().0
    }

    fn dmabuf_imported(&mut self, _global: &DmabufGlobal, dmabuf: Dmabuf, notifier: ImportNotifier) {
        let ok = self
            .backend
            .as_mut()
            .is_some_and(|b| b.renderer().import_dmabuf(&dmabuf, None).is_ok());
        if ok {
            let _ = notifier.successful::<State>();
        } else {
            notifier.failed();
        }
    }
}

impl FractionalScaleHandler for State {
    fn new_fractional_scale(&mut self, surface: WlSurface) {
        surface_scale(self, &surface);
    }
}

delegate_compositor!(State);
delegate_shm!(State);
delegate_dmabuf!(State);
delegate_viewporter!(State);
delegate_fractional_scale!(State);

// --- Siège, presse-papiers, écrans ----------------------------------------

impl SeatHandler for State {
    type KeyboardFocus = crate::state::KbFocus;
    type PointerFocus = WlSurface;
    type TouchFocus = WlSurface;

    fn seat_state(&mut self) -> &mut SeatState<State> {
        &mut self.seat_state
    }

    fn cursor_image(&mut self, _seat: &Seat<Self>, image: CursorImageStatus) {
        self.cursor_status = image;
    }

    fn focus_changed(&mut self, seat: &Seat<Self>, focused: Option<&crate::state::KbFocus>) {
        let client = focused.and_then(|f| self.dh.get_client(f.surface.id()).ok());
        set_data_device_focus(&self.dh, seat, client.clone());
        set_primary_focus(&self.dh, seat, client);
    }
}

impl DataDeviceHandler for State {
    fn data_device_state(&self) -> &DataDeviceState {
        &self.data_device_state
    }
}

impl ClientDndGrabHandler for State {
    fn started(&mut self, source: Option<WlDataSource>, icon: Option<WlSurface>, _seat: Seat<Self>) {
        self.dnd_icon = icon.map(|s| (s, Point::from((0, 0))));
        self.start_dnd_source(source);
    }

    fn dropped(&mut self, target: Option<WlSurface>, validated: bool, _seat: Seat<Self>) {
        self.dnd_icon = None;
        // Déposé sur une fenêtre X11: la source reste jusqu'à XdndFinished
        let on_x11 = target.is_some_and(|t| self.is_xwayland_surface(&t));
        if !(validated && on_x11) {
            self.end_dnd_source();
        }
    }

    // Fenêtres X11: le glisser-déposer passe par XDND (xwayland.rs)
    fn foreign_dnd_target(&mut self, surface: &WlSurface) -> bool {
        self.is_xwayland_surface(surface)
    }

    fn foreign_dnd_motion(
        &mut self,
        source: &WlDataSource,
        target: Option<(&WlSurface, Point<f64, smithay::utils::Logical>)>,
    ) {
        self.dnd_over_x11(source, target.map(|(s, _)| s));
    }

    fn foreign_dnd_drop(&mut self, _source: &WlDataSource) -> bool {
        self.dnd_drop_on_x11()
    }
}
impl ServerDndGrabHandler for State {}

impl PrimarySelectionHandler for State {
    fn primary_selection_state(&self) -> &PrimarySelectionState {
        &self.primary_selection_state
    }
}

impl OutputHandler for State {}

delegate_seat!(State);
delegate_data_device!(State);
delegate_primary_selection!(State);
delegate_output!(State);

// --- xdg-shell -----------------------------------------------------------

fn check_grab(
    seat: &Seat<State>,
    surface: &WlSurface,
    serial: Serial,
) -> Option<smithay::input::pointer::GrabStartData<State>> {
    let pointer = seat.get_pointer()?;
    if !pointer.has_grab(serial) {
        return None;
    }
    let start = pointer.grab_start_data()?;
    let (focus, _) = start.focus.as_ref()?;
    if !focus.id().same_client_as(&surface.id()) {
        return None;
    }
    Some(start)
}

impl XdgShellHandler for State {
    fn xdg_shell_state(&mut self) -> &mut XdgShellState {
        &mut self.xdg_shell_state
    }

    /// Réponse au ping (gel.rs) : un client qui était gelé reçoit la
    /// position du pointeur retenue pendant son gel
    fn client_pong(&mut self, client: ShellClient) {
        if self.gel.pong(&client) {
            self.pointer_refresh();
        }
    }

    /// Le cadre du compositeur n'est dessiné que si le client le demande
    /// (xdg-decoration, ou décoration KDE des applications GTK3) : sans
    /// l'un ni l'autre, il dessine le sien (GTK4, libadwaita…)
    fn new_toplevel(&mut self, surface: ToplevelSurface) {
        let mut view = View::new(
            Window::new_wayland_window(surface.clone()),
            surface.wl_surface().clone(),
            self.desktop,
        );
        self.kde_ssd.retain(|s| s.is_alive());
        view.decorated = self.kde_ssd.contains(surface.wl_surface());
        self.views.push(view);
    }

    fn toplevel_destroyed(&mut self, surface: ToplevelSurface) {
        if let Some(i) = self.view_of(&surface) {
            if self.views[i].mapped {
                self.ghost_view(i, crate::render::GhostKind::Close);
            }
            let view = self.views.remove(i);
            self.mru.retain(|w| *w != view.window);
            if let Some(c) = self.cycle.as_mut() {
                c.windows.retain(|w| *w != view.window);
                if c.windows.is_empty() {
                    self.cycle = None;
                } else {
                    c.index = c.index.min(c.windows.len() - 1);
                }
            }
            self.focus_top();
        }
    }

    fn parent_changed(&mut self, surface: ToplevelSurface) {
        if let Some(i) = self.view_of(&surface) {
            self.adopt(i);
        }
    }

    fn new_popup(&mut self, surface: PopupSurface, _positioner: PositionerState) {
        self.unconstrain_popup(&surface);
        let _ = self.popups.track_popup(PopupKind::Xdg(surface));
    }

    fn reposition_request(&mut self, surface: PopupSurface, positioner: PositionerState, token: u32) {
        surface.with_pending_state(|s| {
            s.geometry = positioner.get_geometry();
            s.positioner = positioner;
        });
        self.unconstrain_popup(&surface);
        surface.send_repositioned(token);
    }

    fn grab(&mut self, surface: PopupSurface, seat: wl_seat::WlSeat, serial: Serial) {
        let Some(seat) = Seat::<State>::from_resource(&seat) else {
            return;
        };
        let kind = PopupKind::Xdg(surface);
        let Ok(root) = find_popup_root_surface(&kind) else {
            return;
        };
        let Ok(mut grab) = self
            .popups
            .grab_popup(crate::state::KbFocus::from(root), kind, &seat, serial)
        else {
            return;
        };
        if let Some(keyboard) = seat.get_keyboard() {
            if keyboard.is_grabbed()
                && !(keyboard.has_grab(serial) || keyboard.has_grab(grab.previous_serial().unwrap_or(serial)))
            {
                grab.ungrab(PopupUngrabStrategy::All);
                return;
            }
            keyboard.set_focus(self, grab.current_grab(), serial);
            keyboard.set_grab(self, PopupKeyboardGrab::new(&grab), serial);
        }
        if let Some(pointer) = seat.get_pointer() {
            if pointer.is_grabbed()
                && !(pointer.has_grab(serial)
                    || pointer.has_grab(grab.previous_serial().unwrap_or_else(|| grab.serial())))
            {
                grab.ungrab(PopupUngrabStrategy::All);
                return;
            }
            pointer.set_grab(self, PopupPointerGrab::new(&grab), serial, Focus::Keep);
        }
    }

    fn move_request(&mut self, surface: ToplevelSurface, seat: wl_seat::WlSeat, serial: Serial) {
        let Some(seat) = Seat::<State>::from_resource(&seat) else {
            return;
        };
        let Some(start) = check_grab(&seat, surface.wl_surface(), serial) else {
            return;
        };
        let Some(i) = self.view_of(&surface) else { return };
        let Some(pointer) = seat.get_pointer() else { return };
        let grab = MoveGrab {
            start,
            window: self.views[i].window.clone(),
            initial_loc: self.views[i].loc,
            keyboard: false,
            snap: None,
        };
        pointer.set_grab(self, grab, serial, Focus::Clear);
    }

    fn resize_request(
        &mut self,
        surface: ToplevelSurface,
        seat: wl_seat::WlSeat,
        serial: Serial,
        edges: xdg_toplevel::ResizeEdge,
    ) {
        use xdg_toplevel::ResizeEdge as E;
        let Some(seat) = Seat::<State>::from_resource(&seat) else {
            return;
        };
        let Some(start) = check_grab(&seat, surface.wl_surface(), serial) else {
            return;
        };
        let Some(i) = self.view_of(&surface) else { return };
        let e = Edges {
            left: matches!(edges, E::Left | E::TopLeft | E::BottomLeft),
            right: matches!(edges, E::Right | E::TopRight | E::BottomRight),
            top: matches!(edges, E::Top | E::TopLeft | E::TopRight),
            bottom: matches!(edges, E::Bottom | E::BottomLeft | E::BottomRight),
        };
        let origin = Origin {
            button: Some(start.button),
            location: start.location,
        };
        self.start_resize_edges(i, e, origin);
    }

    fn maximize_request(&mut self, surface: ToplevelSurface) {
        if let Some(i) = self.view_of(&surface) {
            self.maximize(i, Axis::Both);
        }
    }

    fn unmaximize_request(&mut self, surface: ToplevelSurface) {
        if let Some(i) = self.view_of(&surface)
            && self.views[i].tiling.is_maximized()
        {
            self.restore(i);
        }
    }

    /// Plein écran sur l'écran demandé par le client, sinon sur celui de la
    /// fenêtre; une fenêtre déjà en plein écran change d'écran
    fn fullscreen_request(&mut self, surface: ToplevelSurface, output: Option<wl_output::WlOutput>) {
        let output = output
            .as_ref()
            .and_then(Output::from_resource)
            .filter(|o| self.outputs.contains(o));
        match self.view_of(&surface) {
            Some(i) if self.views[i].tiling != Tiling::Fullscreen || output.is_some() => {
                self.fullscreen(i, output);
            }
            _ => {
                surface.send_pending_configure();
            }
        }
    }

    /// Menu de fenêtre demandé par le client (clic droit sur la barre de
    /// titre d'une application qui la dessine): celui de `ShowMenu
    /// client-menu`, au point donné (relatif à la géométrie de la fenêtre).
    /// Seulement pour la fenêtre active ou celle du clic en cours
    fn show_window_menu(
        &mut self,
        surface: ToplevelSurface,
        _seat: wl_seat::WlSeat,
        _serial: Serial,
        location: Point<i32, smithay::utils::Logical>,
    ) {
        let Some(i) = self.view_of(&surface) else { return };
        let pressed = self
            .press
            .as_ref()
            .is_some_and(|p| p.window.as_ref() == Some(&self.views[i].window));
        if self.is_locked() || !(pressed || self.focused_view() == Some(i)) {
            return;
        }
        let at = self.views[i].loc + location;
        self.show_menu_at(crate::menu::CLIENT, true, Some(i), Some(at));
    }

    fn unfullscreen_request(&mut self, surface: ToplevelSurface) {
        if let Some(i) = self.view_of(&surface)
            && self.views[i].tiling == Tiling::Fullscreen
        {
            self.toggle_fullscreen(i);
        }
    }

    fn minimize_request(&mut self, surface: ToplevelSurface) {
        if let Some(i) = self.view_of(&surface) {
            self.iconify(i);
        }
    }

    fn title_changed(&mut self, _surface: ToplevelSurface) {}
}

delegate_xdg_shell!(State);

// --- Décorations ----------------------------------------------------------

impl XdgDecorationHandler for State {
    fn new_decoration(&mut self, toplevel: ToplevelSurface) {
        let mode = if self.config.server_decoration {
            DecoMode::ServerSide
        } else {
            DecoMode::ClientSide
        };
        if let Some(i) = self.view_of(&toplevel) {
            self.views[i].decorated = mode == DecoMode::ServerSide;
        }
        toplevel.with_pending_state(|s| s.decoration_mode = Some(mode));
    }

    /// Le mode demandé par le client est respecté, comme sous labwc: une
    /// application qui dessine sa barre de titre (GtkHeaderBar) n'en a pas
    /// deux. `core/decoration` ne vaut que pour les clients sans préférence
    /// (`unset_mode`); la règle de fenêtre `serverDecoration` impose le cadre
    fn request_mode(&mut self, toplevel: ToplevelSurface, mode: DecoMode) {
        if let Some(i) = self.view_of(&toplevel) {
            self.views[i].decorated = mode == DecoMode::ServerSide;
        }
        toplevel.with_pending_state(|s| s.decoration_mode = Some(mode));
        if toplevel.is_initial_configure_sent() {
            toplevel.send_pending_configure();
        }
    }

    fn unset_mode(&mut self, toplevel: ToplevelSurface) {
        let mode = if self.config.server_decoration {
            DecoMode::ServerSide
        } else {
            DecoMode::ClientSide
        };
        XdgDecorationHandler::request_mode(self, toplevel, mode);
    }
}

impl KdeDecorationHandler for State {
    fn kde_decoration_state(&self) -> &KdeDecorationState {
        &self.kde_decoration_state
    }

    /// GTK3: mode par défaut (`core/decoration`) jusqu'à la demande du
    /// client, souvent annoncée avant le rôle de fenêtre
    fn new_decoration(
        &mut self,
        surface: &WlSurface,
        _decoration: &smithay::reexports::wayland_protocols_misc::server_decoration::server::org_kde_kwin_server_decoration::OrgKdeKwinServerDecoration,
    ) {
        self.set_kde_ssd(surface, self.config.server_decoration);
    }

    fn request_mode(
        &mut self,
        surface: &WlSurface,
        decoration: &smithay::reexports::wayland_protocols_misc::server_decoration::server::org_kde_kwin_server_decoration::OrgKdeKwinServerDecoration,
        mode: smithay::reexports::wayland_server::WEnum<
            smithay::reexports::wayland_protocols_misc::server_decoration::server::org_kde_kwin_server_decoration::Mode,
        >,
    ) {
        use smithay::reexports::wayland_protocols_misc::server_decoration::server::org_kde_kwin_server_decoration::Mode;
        if let smithay::reexports::wayland_server::WEnum::Value(m) = mode {
            // GTK3 demande Client pour une fenêtre à GtkHeaderBar
            // (Packarch Hello, Firefox), Server pour les autres (Thunar)
            let server = m == Mode::Server;
            self.set_kde_ssd(surface, server);
            decoration.mode(m);
        }
    }
}

impl State {
    fn set_kde_ssd(&mut self, surface: &WlSurface, server: bool) {
        self.kde_ssd.retain(|s| s.is_alive() && s != surface);
        if server {
            self.kde_ssd.push(surface.clone());
        }
        if let Some(i) = self.view_index(surface) {
            self.views[i].decorated = server;
        }
    }
}

delegate_xdg_decoration!(State);
delegate_kde_decoration!(State);

// --- layer-shell ----------------------------------------------------------

impl WlrLayerShellHandler for State {
    fn shell_state(&mut self) -> &mut WlrLayerShellState {
        &mut self.layer_shell_state
    }

    fn new_layer_surface(
        &mut self,
        surface: WlrLayerSurface,
        output: Option<wl_output::WlOutput>,
        _layer: Layer,
        namespace: String,
    ) {
        let output = output
            .as_ref()
            .and_then(Output::from_resource)
            .or_else(|| self.output_at(self.pointer));
        let Some(output) = output else {
            surface.send_close();
            return;
        };
        debug!("couche « {namespace} »");
        let mut map = layer_map_for_output(&output);
        let _ = map.map_layer(&LayerSurface::new(surface, namespace));
    }

    fn new_popup(&mut self, _parent: WlrLayerSurface, popup: PopupSurface) {
        self.unconstrain_popup(&popup);
    }

    fn layer_destroyed(&mut self, surface: WlrLayerSurface) {
        let was_focused = self.focused_surface().as_ref() == Some(surface.wl_surface());
        for output in &self.outputs {
            let mut map = layer_map_for_output(output);
            let layer = map.layers().find(|l| l.layer_surface() == &surface).cloned();
            if let Some(layer) = layer {
                map.unmap_layer(&layer);
            }
        }
        for output in self.outputs.clone() {
            layer_map_for_output(&output).arrange();
            self.check_zone(&output);
        }
        if was_focused {
            self.focus_top();
        }
    }
}

delegate_layer_shell!(State);
