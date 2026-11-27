// SPDX-License-Identifier: MIT OR Apache-2.0
//! Gestion des fenêtres (cahier des charges § 7, § 8): focus, empilement,
//! placement, maximisation, collage, bureaux, et exécution des actions.

use smithay::desktop::Window;
use smithay::input::pointer::{CursorIcon, CursorImageStatus, Focus, GrabStartData};
use smithay::output::Output;
use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel;
use smithay::reexports::wayland_server::Resource;
use smithay::utils::{Logical, Point, Rectangle, SERIAL_COUNTER, Size};
use tracing::{debug, info, warn};

use crate::actions::{Action, DesktopTarget};
use crate::config::{Config, Placement};
use crate::deco::Edges;
use crate::input::{BTN_LEFT, BTN_RIGHT, MoveGrab, ResizeGrab};
use crate::state::{Cycle, State};
use crate::theme::Theme;
use crate::view::{Axis, Corner, Edge, Snap, Stack, Tiling};

/// Origine d'une action: la souris (bouton et position de l'appui) ou le
/// clavier
#[derive(Debug, Clone, Copy)]
pub struct Origin {
    pub button: Option<u32>,
    pub location: Point<f64, Logical>,
}

fn overlap(a: Rectangle<i32, Logical>, b: Rectangle<i32, Logical>) -> i64 {
    a.intersection(b)
        .map(|r| r.size.w as i64 * r.size.h as i64)
        .unwrap_or(0)
}

/// Rectangle d'une région en pourcentage d'une zone
fn percent_rect(zone: Rectangle<i32, Logical>, x: f64, y: f64, w: f64, h: f64) -> Rectangle<i32, Logical> {
    let px = |v: f64, total: i32| (v * total as f64 / 100.0).round() as i32;
    Rectangle::new(
        (zone.loc.x + px(x, zone.size.w), zone.loc.y + px(y, zone.size.h)).into(),
        (px(w, zone.size.w), px(h, zone.size.h)).into(),
    )
}

/// Rétrécit un rectangle de `gap` pixels de chaque côté
fn inset(r: Rectangle<i32, Logical>, gap: i32) -> Rectangle<i32, Logical> {
    Rectangle::new(
        (r.loc.x + gap, r.loc.y + gap).into(),
        ((r.size.w - 2 * gap).max(1), (r.size.h - 2 * gap).max(1)).into(),
    )
}

/// Moitié ou totalité d'une zone pour un collage à un bord
pub fn edge_rect(zone: Rectangle<i32, Logical>, edge: Edge, gap: i32) -> Rectangle<i32, Logical> {
    let (x, y, w, h) = (zone.loc.x, zone.loc.y, zone.size.w, zone.size.h);
    let r = match edge {
        Edge::Left => Rectangle::new((x, y).into(), (w / 2, h).into()),
        Edge::Right => Rectangle::new((x + w / 2, y).into(), (w - w / 2, h).into()),
        Edge::Down => Rectangle::new((x, y + h / 2).into(), (w, h - h / 2).into()),
        Edge::Up | Edge::Center => zone,
    };
    inset(r, gap)
}

/// Rectangle d'un collage: moitié le long d'un bord ou quart de la zone
pub fn snap_rect(zone: Rectangle<i32, Logical>, snap: Snap, gap: i32) -> Rectangle<i32, Logical> {
    match snap {
        Snap::Edge(e) => edge_rect(zone, e, gap),
        Snap::Corner(c) => {
            let (x, y, w, h) = (zone.loc.x, zone.loc.y, zone.size.w, zone.size.h);
            let (x, w) = if c.left {
                (x, w / 2)
            } else {
                (x + w / 2, w - w / 2)
            };
            let (y, h) = if c.up { (y, h / 2) } else { (y + h / 2, h - h / 2) };
            inset(Rectangle::new((x, y).into(), (w, h).into()), gap)
        }
    }
}

/// Position la moins recouverte pour un cadre de taille `size` dans `zone`
/// (§ 8.2): positions candidates aux bords de la zone et des autres vues,
/// la première de haut en bas puis de gauche à droite à recouvrement minimal
pub fn least_overlap(
    zone: Rectangle<i32, Logical>,
    size: Size<i32, Logical>,
    others: &[Rectangle<i32, Logical>],
) -> Point<i32, Logical> {
    let max_x = zone.loc.x + (zone.size.w - size.w).max(0);
    let max_y = zone.loc.y + (zone.size.h - size.h).max(0);
    let mut xs = vec![zone.loc.x, max_x];
    let mut ys = vec![zone.loc.y, max_y];
    for o in others {
        xs.extend([o.loc.x + o.size.w, o.loc.x - size.w]);
        ys.extend([o.loc.y + o.size.h, o.loc.y - size.h]);
    }
    let clamp = |v: i32, lo: i32, hi: i32| v.max(lo).min(hi);
    let mut xs: Vec<i32> = xs.into_iter().map(|x| clamp(x, zone.loc.x, max_x)).collect();
    let mut ys: Vec<i32> = ys.into_iter().map(|y| clamp(y, zone.loc.y, max_y)).collect();
    xs.sort();
    xs.dedup();
    ys.sort();
    ys.dedup();
    // Sans autre vue: centré
    if others.is_empty() {
        return Point::from((
            zone.loc.x + (zone.size.w - size.w).max(0) / 2,
            zone.loc.y + (zone.size.h - size.h).max(0) / 2,
        ));
    }
    let mut best = (i64::MAX, Point::from((zone.loc.x, zone.loc.y)));
    for &y in &ys {
        for &x in &xs {
            let r = Rectangle::new((x, y).into(), size);
            let cost: i64 = others.iter().map(|o| overlap(r, *o)).sum();
            if cost < best.0 {
                best = (cost, r.loc);
            }
        }
    }
    best.1
}

/// Collage d'une vue déplacée, selon la position du pointeur: un bord, ou
/// un quart quand le pointeur est aussi à moins de `corner` d'un coin
pub fn snap_edge(
    zone: Rectangle<i32, Logical>,
    p: Point<f64, Logical>,
    range: i32,
    corner: i32,
    top_maximize: bool,
) -> Option<Snap> {
    if range <= 0 {
        return None;
    }
    let (r, c) = (range as f64, corner.max(0) as f64);
    let (x0, y0) = (zone.loc.x as f64, zone.loc.y as f64);
    let (x1, y1) = (x0 + zone.size.w as f64, y0 + zone.size.h as f64);
    // Côté (gauche ou non, haut ou non) sous le pointeur, à `d` près
    let side = |v: f64, lo: f64, hi: f64, d: f64| {
        if v < lo + d {
            Some(true)
        } else if v >= hi - d {
            Some(false)
        } else {
            None
        }
    };
    let corner_of = |up, left| (c > 0.0).then_some(Snap::Corner(Corner { up, left }));
    if let Some(left) = side(p.x, x0, x1, r) {
        let quarter = side(p.y, y0, y1, c).and_then(|up| corner_of(up, left));
        return quarter.or(Some(Snap::Edge(if left { Edge::Left } else { Edge::Right })));
    }
    let up = side(p.y, y0, y1, r)?;
    if let Some(q) = side(p.x, x0, x1, c).and_then(|left| corner_of(up, left)) {
        return Some(q);
    }
    if up {
        top_maximize.then_some(Snap::Edge(Edge::Up))
    } else {
        Some(Snap::Edge(Edge::Down))
    }
}

/// Résistance des bords pendant un déplacement (§ 8.6), à sens unique comme
/// sous Openbox: un bord du cadre qui franchit un bord d'écran vers
/// l'extérieur, ou entre dans une autre vue en face, y est retenu tant qu'il
/// ne le dépasse pas de plus de `strength` pixels. `cur` est la place du
/// cadre avant ce mouvement: s'éloigner d'un bord ou revenir vers lui n'est
/// jamais retenu, quelle que soit la force
pub fn resist(
    frame: Rectangle<i32, Logical>,
    cur: Point<i32, Logical>,
    zone: Rectangle<i32, Logical>,
    screen: i32,
    others: &[Rectangle<i32, Logical>],
    window: i32,
) -> Point<i32, Logical> {
    let mut loc = frame.loc;
    let (w, h) = (frame.size.w, frame.size.h);
    // Bord gauche ou haut du cadre: il était du bon côté de `edge` (`c`) et
    // veut le passer (`v`) de `strength` pixels au plus
    let low = |c: i32, v: i32, edge: i32, strength: i32| {
        c >= edge && v < edge && v >= edge.saturating_sub(strength)
    };
    // Bord droit ou bas du cadre
    let high = |c: i32, v: i32, edge: i32, strength: i32| {
        c <= edge && v > edge && v <= edge.saturating_add(strength)
    };
    // Bords de l'écran (zone utile)
    if screen > 0 {
        let (right, bottom) = (zone.loc.x + zone.size.w, zone.loc.y + zone.size.h);
        if low(cur.x, loc.x, zone.loc.x, screen) {
            loc.x = zone.loc.x;
        } else if high(cur.x + w, loc.x + w, right, screen) {
            loc.x = right - w;
        }
        if low(cur.y, loc.y, zone.loc.y, screen) {
            loc.y = zone.loc.y;
        } else if high(cur.y + h, loc.y + h, bottom, screen) {
            loc.y = bottom - h;
        }
    }
    // Bords des autres vues, s'ils se font face
    if window > 0 {
        for o in others {
            let vert = loc.y < o.loc.y + o.size.h && loc.y + h > o.loc.y;
            let horiz = loc.x < o.loc.x + o.size.w && loc.x + w > o.loc.x;
            if vert {
                if low(cur.x, loc.x, o.loc.x + o.size.w, window) {
                    loc.x = o.loc.x + o.size.w;
                } else if high(cur.x + w, loc.x + w, o.loc.x, window) {
                    loc.x = o.loc.x - w;
                }
            }
            if horiz {
                if low(cur.y, loc.y, o.loc.y + o.size.h, window) {
                    loc.y = o.loc.y + o.size.h;
                } else if high(cur.y + h, loc.y + h, o.loc.y, window) {
                    loc.y = o.loc.y - h;
                }
            }
        }
    }
    loc
}

/// Haut du cadre d'une vue libre tel que sa barre de titre reste
/// attrapable: ni sous un panneau (bande entre le bord d'un écran et sa zone
/// utile, où waybar passe devant les fenêtres), ni hors de tout écran. `y`
/// est le haut voulu, `title_h` la hauteur de la barre de titre, `x` une
/// abscisse du cadre (le pointeur pendant un glissement); `screens` donne
/// pour chaque écran sa géométrie et sa zone utile. Un écran au-dessus ou
/// en dessous reste accessible: le titre saute par-dessus les panneaux
pub fn title_stop(
    y: i32,
    title_h: i32,
    x: i32,
    screens: &[(Rectangle<i32, Logical>, Rectangle<i32, Logical>)],
) -> i32 {
    type Screen = (Rectangle<i32, Logical>, Rectangle<i32, Logical>);
    let facing = |(s, _): &&Screen| x >= s.loc.x && x < s.loc.x + s.size.w;
    let bottom = |r: &Rectangle<i32, Logical>| r.loc.y + r.size.h;
    // Le haut du cadre est sur un écran: dans sa zone utile
    if let Some((_, zone)) = screens
        .iter()
        .filter(facing)
        .find(|(s, _)| y >= s.loc.y && y < bottom(s))
    {
        return y.min(bottom(zone) - title_h).max(zone.loc.y);
    }
    // Au-dessus de tout écran: sous le haut de la zone du plus proche
    if let Some((_, zone)) = screens
        .iter()
        .filter(facing)
        .filter(|(s, _)| s.loc.y > y)
        .min_by_key(|(s, _)| s.loc.y)
    {
        return zone.loc.y;
    }
    // En dessous de tout écran: le titre au bas de la zone du plus proche
    screens
        .iter()
        .filter(facing)
        .filter(|(s, _)| bottom(s) <= y)
        .max_by_key(|(s, _)| bottom(s))
        .map_or(y, |(_, zone)| (bottom(zone) - title_h).max(zone.loc.y))
}

/// Arrêt d'un bord du cadre `f` poussé dans une direction: bord de la zone,
/// ou bord d'une autre vue en face (recouvrement sur l'autre axe) rencontré
/// avant
pub fn edge_stop(
    f: Rectangle<i32, Logical>,
    zone: Rectangle<i32, Logical>,
    dir: Edge,
    others: &[Rectangle<i32, Logical>],
) -> i32 {
    let (l, t, r, b) = (f.loc.x, f.loc.y, f.loc.x + f.size.w, f.loc.y + f.size.h);
    let vert = |o: &Rectangle<i32, Logical>| o.loc.y < b && o.loc.y + o.size.h > t;
    let horiz = |o: &Rectangle<i32, Logical>| o.loc.x < r && o.loc.x + o.size.w > l;
    match dir {
        Edge::Left => others
            .iter()
            .filter(|o| vert(o) && o.loc.x + o.size.w <= l)
            .map(|o| o.loc.x + o.size.w)
            .fold(zone.loc.x, i32::max),
        Edge::Right => others
            .iter()
            .filter(|o| vert(o) && o.loc.x >= r)
            .map(|o| o.loc.x)
            .fold(zone.loc.x + zone.size.w, i32::min),
        Edge::Up => others
            .iter()
            .filter(|o| horiz(o) && o.loc.y + o.size.h <= t)
            .map(|o| o.loc.y + o.size.h)
            .fold(zone.loc.y, i32::max),
        _ => others
            .iter()
            .filter(|o| horiz(o) && o.loc.y >= b)
            .map(|o| o.loc.y)
            .fold(zone.loc.y + zone.size.h, i32::min),
    }
}

/// Rétrécit le cadre `f` par son bord `dir`: jusqu'au bord d'une autre vue
/// à l'intérieur, sinon de moitié
pub fn shrink_rect(
    f: Rectangle<i32, Logical>,
    dir: Edge,
    others: &[Rectangle<i32, Logical>],
) -> Rectangle<i32, Logical> {
    let (l, t, r, b) = (f.loc.x, f.loc.y, f.loc.x + f.size.w, f.loc.y + f.size.h);
    let min = 50;
    let (l, t, r, b) = match dir {
        Edge::Left => {
            let x = others
                .iter()
                .flat_map(|o| [o.loc.x, o.loc.x + o.size.w])
                .filter(|&x| x > l && x < r - min)
                .min()
                .unwrap_or(l + f.size.w / 2);
            (x, t, r, b)
        }
        Edge::Right => {
            let x = others
                .iter()
                .flat_map(|o| [o.loc.x, o.loc.x + o.size.w])
                .filter(|&x| x < r && x > l + min)
                .max()
                .unwrap_or(r - f.size.w / 2);
            (l, t, x, b)
        }
        Edge::Up => {
            let y = others
                .iter()
                .flat_map(|o| [o.loc.y, o.loc.y + o.size.h])
                .filter(|&y| y > t && y < b - min)
                .min()
                .unwrap_or(t + f.size.h / 2);
            (l, y, r, b)
        }
        _ => {
            let y = others
                .iter()
                .flat_map(|o| [o.loc.y, o.loc.y + o.size.h])
                .filter(|&y| y < b && y > t + min)
                .max()
                .unwrap_or(b - f.size.h / 2);
            (l, t, r, y)
        }
    };
    Rectangle::new((l, t).into(), (r - l, b - t).into())
}

/// Bureau visé par GoToDesktop et SendToDesktop
pub fn target_desktop(
    target: &DesktopTarget,
    current: usize,
    last: usize,
    count: usize,
    wrap: bool,
) -> usize {
    match target {
        DesktopTarget::Index(i) => (*i).min(count - 1),
        DesktopTarget::Current => current,
        DesktopTarget::Last => last.min(count - 1),
        DesktopTarget::Left => {
            if current > 0 {
                current - 1
            } else if wrap {
                count - 1
            } else {
                current
            }
        }
        DesktopTarget::Right => {
            if current + 1 < count {
                current + 1
            } else if wrap {
                0
            } else {
                current
            }
        }
    }
}

/// Une vue et ses dialogues (enfants, petits-enfants…), chaque parent avant
/// ses enfants, les vues de même rang dans leur ordre d'empilement.
/// `parents[j]` est l'indice du parent de la vue `j`.
fn family(parents: &[Option<usize>], root: usize) -> Vec<usize> {
    let mut order = vec![root];
    let mut n = 0;
    while n < order.len() {
        let p = order[n];
        for (j, parent) in parents.iter().enumerate() {
            if *parent == Some(p) && !order.contains(&j) {
                order.push(j);
            }
        }
        n += 1;
    }
    order
}

/// Fenêtre dont la vue `i` est le dialogue, en remontant de parent en
/// parent (elle-même si elle n'en a pas)
fn root(parents: &[Option<usize>], i: usize) -> usize {
    let mut seen = vec![i];
    let mut root = i;
    while let Some(p) = parents[root] {
        if seen.contains(&p) {
            break;
        }
        seen.push(p);
        root = p;
    }
    root
}

impl State {
    pub fn window_index(&self, window: &Window) -> Option<usize> {
        self.views.iter().position(|v| v.window == *window)
    }

    /// Vue qui a le clavier
    pub fn focused_view(&self) -> Option<usize> {
        self.focused_root().and_then(|s| self.view_index(&s))
    }

    /// Cadre d'une vue, coordonnées globales
    pub fn frame_rect(&self, i: usize) -> Rectangle<i32, Logical> {
        let layout = self.layout(&self.views[i]);
        Rectangle::new(self.views[i].loc - layout.client.loc, layout.size)
    }

    /// Zone utile de l'écran d'une vue (sans panneaux ni marges)
    pub fn view_zone(&self, i: usize) -> Rectangle<i32, Logical> {
        self.view_output(i)
            .map(|o| self.usable_area(&o))
            .unwrap_or_default()
    }

    /// Cadres des autres vues affichées
    fn other_frames(&self, i: usize) -> Vec<Rectangle<i32, Logical>> {
        self.stacking()
            .into_iter()
            .filter(|&j| j != i)
            .map(|j| self.frame_rect(j))
            .collect()
    }

    /// Parent de chaque vue (`parent_view`), par indice
    fn parents(&self) -> Vec<Option<usize>> {
        (0..self.views.len()).map(|i| self.parent_view(i)).collect()
    }

    /// Déplace un groupe de vues, dans l'ordre donné, tout devant (`top`)
    /// ou tout derrière; rend l'indice de la première du groupe
    fn regroup(&mut self, group: &[usize], top: bool) -> usize {
        let mut slots: Vec<_> = std::mem::take(&mut self.views).into_iter().map(Some).collect();
        let moved: Vec<_> = group.iter().filter_map(|&j| slots[j].take()).collect();
        let first = if top { slots.len() - moved.len() } else { 0 };
        let rest = slots.into_iter().flatten();
        self.views = if top {
            rest.chain(moved).collect()
        } else {
            moved.into_iter().chain(rest).collect()
        };
        first
    }

    /// Met une vue au premier plan de sa couche, ses dialogues au-dessus
    /// d'elle (§ 8.1)
    pub fn raise(&mut self, i: usize) -> usize {
        let group = family(&self.parents(), i);
        let i = self.regroup(&group, true);
        for j in i..self.views.len() {
            self.raise_x11(j);
        }
        i
    }

    /// Met une vue à l'arrière-plan de sa couche, avec la fenêtre dont elle
    /// est le dialogue et les autres dialogues de celle-ci: un dialogue ne
    /// passe pas sous son parent
    pub fn lower(&mut self, i: usize) -> usize {
        let group = self.whole_family(i);
        self.regroup(&group, false);
        group.iter().position(|&j| j == i).unwrap_or(0)
    }

    /// Toute la famille d'une vue: la fenêtre dont elle dépend, et tous
    /// les dialogues de celle-ci, parents avant enfants
    pub fn whole_family(&self, i: usize) -> Vec<usize> {
        let parents = self.parents();
        family(&parents, root(&parents, i))
    }

    /// Fenêtre dont une vue est le dialogue (elle-même si elle n'en a pas):
    /// c'est elle que montrent la barre des tâches et Alt+Tab
    pub fn root_view(&self, i: usize) -> usize {
        root(&self.parents(), i)
    }

    /// Un dialogue reçoit ou change de parent alors qu'il est affiché
    /// (xdg_toplevel.set_parent, WM_TRANSIENT_FOR): il rejoint son bureau
    /// et passe devant lui
    pub fn adopt(&mut self, i: usize) {
        let Some(parent) = self.parent_view(i) else { return };
        if !self.views[i].mapped || !self.views[parent].mapped {
            return;
        }
        let group = family(&self.parents(), i);
        if group.contains(&parent) {
            return;
        }
        let (desktop, omnipresent) = (self.views[parent].desktop, self.views[parent].omnipresent);
        for &j in &group {
            self.views[j].desktop = desktop;
            self.views[j].omnipresent = omnipresent;
        }
        if i > parent {
            return;
        }
        // Le groupe est replacé juste devant le parent
        let window = self.views[parent].window.clone();
        let mut slots: Vec<_> = std::mem::take(&mut self.views).into_iter().map(Some).collect();
        let moved: Vec<_> = group.iter().filter_map(|&j| slots[j].take()).collect();
        self.views = slots.into_iter().flatten().collect();
        let at = self.window_index(&window).map_or(self.views.len(), |p| p + 1);
        self.views.splice(at..at, moved);
        for j in at..self.views.len() {
            self.raise_x11(j);
        }
    }

    /// Dialogue modal affiché d'une vue (xdg-dialog, _NET_WM_STATE_MODAL),
    /// le plus profond et le plus en avant: c'est lui qui attend une réponse
    pub fn modal_child(&self, i: usize) -> Option<usize> {
        let parents = self.parents();
        let mut seen = vec![i];
        let mut cur = i;
        while let Some(j) = (0..self.views.len()).rev().find(|&j| {
            parents[j] == Some(cur) && !seen.contains(&j) && self.views[j].mapped && self.views[j].modal()
        }) {
            seen.push(j);
            cur = j;
        }
        (cur != i).then_some(cur)
    }

    /// Donne le clavier à une vue (et la met au premier plan si `raise`);
    /// une vue réduite ou d'un autre bureau est d'abord rendue visible.
    /// Si elle attend la réponse d'un dialogue modal, c'est lui qui reçoit
    /// le clavier. Rend l'indice de la vue demandée.
    pub fn focus_view(&mut self, i: usize, raise: bool) -> usize {
        self.show_desktop = false;
        let mut i = i;
        // Une famille réduite revient entière (fenêtre et dialogues)
        if self.views[i].minimized {
            for j in self.whole_family(i) {
                if self.views[j].minimized {
                    self.views[j].minimized = false;
                    let to = self.minimize_point(j);
                    self.appear(j, crate::render::Appear::Restore(to));
                }
            }
        }
        if !self.views[i].on_desktop(self.desktop) {
            let d = self.views[i].desktop;
            self.switch_desktop(d);
        }
        if raise {
            i = self.raise(i);
        }
        if let Some(modal) = self.modal_child(i) {
            let window = self.views[i].window.clone();
            // Il avait déjà le clavier: la fenêtre demandée est bloquée,
            // le dialogue se signale
            if self.focused_view() == Some(modal) {
                self.appear(modal, crate::render::Appear::Attention);
            }
            self.focus_view(modal, raise);
            return self.window_index(&window).unwrap_or(i);
        }
        let surface = self.views[i].surface().clone();
        self.set_keyboard_focus(Some(surface));
        i
    }

    /// Donne le clavier à la vue affichée la plus en avant
    pub fn focus_top(&mut self) {
        let top = self.stacking().last().map(|&i| self.views[i].surface().clone());
        self.set_keyboard_focus(top);
    }

    /// Envoie au client la taille et les états voulus
    pub fn configure(&mut self, i: usize, size: Option<Size<i32, Logical>>) {
        let tiling = self.views[i].tiling.clone();
        if size.is_some() {
            self.views[i].pending_size = size;
        }
        // Fenêtre X11: états _NET_WM_STATE et géométrie globale
        if let Some(x) = self.views[i].x11().cloned() {
            let full = tiling == Tiling::Fullscreen;
            let _ = x.set_fullscreen(full);
            let _ = x.set_maximized(!full && tiling != Tiling::None);
            let size = size.unwrap_or(self.views[i].window.geometry().size);
            let _ = x.configure(Rectangle::new(self.views[i].loc, size));
            return;
        }
        let Some(toplevel) = self.views[i].window.toplevel().cloned() else {
            return;
        };
        toplevel.with_pending_state(|s| {
            use xdg_toplevel::State as S;
            for st in [
                S::Maximized,
                S::Fullscreen,
                S::TiledLeft,
                S::TiledRight,
                S::TiledTop,
                S::TiledBottom,
            ] {
                s.states.unset(st);
            }
            match &tiling {
                Tiling::None => {}
                Tiling::Fullscreen => {
                    s.states.set(S::Fullscreen);
                }
                Tiling::Maximized(Axis::Both) | Tiling::Edge(Edge::Up | Edge::Center) => {
                    s.states.set(S::Maximized);
                }
                Tiling::Maximized(_) | Tiling::Region(_) => {
                    for st in [S::TiledLeft, S::TiledRight, S::TiledTop, S::TiledBottom] {
                        s.states.set(st);
                    }
                }
                Tiling::Corner(c) => {
                    s.states.set(if c.left { S::TiledLeft } else { S::TiledRight });
                    s.states.set(if c.up { S::TiledTop } else { S::TiledBottom });
                }
                Tiling::Edge(e) => {
                    let states: &[S] = match e {
                        Edge::Left => &[S::TiledLeft, S::TiledTop, S::TiledBottom],
                        Edge::Right => &[S::TiledRight, S::TiledTop, S::TiledBottom],
                        _ => &[S::TiledLeft, S::TiledRight, S::TiledBottom],
                    };
                    for st in states {
                        s.states.set(*st);
                    }
                }
            }
            if let Some(size) = size {
                s.size = Some(size);
            }
        });
        if toplevel.is_initial_configure_sent() {
            toplevel.send_pending_configure();
        }
    }

    /// Place le cadre d'une vue dans un rectangle (le client prend la place
    /// restante)
    fn fit_frame(&mut self, i: usize, frame: Rectangle<i32, Logical>) {
        let layout = self.layout(&self.views[i]);
        let deco = layout.size - self.views[i].client_size();
        self.views[i].loc = frame.loc + layout.client.loc;
        let size = Size::from(((frame.size.w - deco.w).max(1), (frame.size.h - deco.h).max(1)));
        self.configure(i, Some(size));
    }

    /// Passe une vue à une géométrie imposée, en gardant l'ancienne
    fn set_tiling(&mut self, i: usize, tiling: Tiling, frame: Rectangle<i32, Logical>) {
        let from = self.frame_rect(i);
        let current = self.views[i].tiling.clone();
        self.views[i].prev_tiling = match (&current, &tiling) {
            (Tiling::Edge(_) | Tiling::Corner(_) | Tiling::Region(_), Tiling::Maximized(_)) => {
                Some(current.clone())
            }
            (_, Tiling::Maximized(_)) => self.views[i].prev_tiling.take(),
            _ => None,
        };
        if self.views[i].tiling == Tiling::None {
            let geo = self.views[i].window.geometry();
            self.views[i].saved = Some(Rectangle::new(self.views[i].loc, geo.size));
        }
        self.views[i].shaded = false;
        self.views[i].tiling = tiling;
        self.fit_frame(i, frame);
        self.start_geom_anim(i, from);
    }

    /// Animation du rectangle d'une vue (§ 10.5): de `from` au cadre que le
    /// client va prendre
    fn start_geom_anim(&mut self, i: usize, from: Rectangle<i32, Logical>) {
        if !self.visible(&self.views[i]) || self.views[i].tiling == Tiling::Fullscreen {
            self.views[i].geom_anim = None;
            return;
        }
        let layout = self.layout(&self.views[i]);
        let deco = layout.size - self.views[i].client_size();
        let size = self.views[i].pending_size.unwrap_or(self.views[i].client_size());
        let to = Rectangle::new(self.views[i].loc - layout.client.loc, size + deco);
        let now = self.now();
        self.views[i].geom_anim = (from != to)
            .then(|| self.config.animations.start(crate::anim::Kind::Maximize, now))
            .flatten()
            .map(|a| (a, from, to));
    }

    /// Rend à une vue sa géométrie libre
    pub fn restore(&mut self, i: usize) {
        if self.views[i].tiling == Tiling::None {
            return;
        }
        let from = self.frame_rect(i);
        // Maximisée depuis un collage: elle y retourne
        if matches!(self.views[i].tiling, Tiling::Maximized(_) | Tiling::Fullscreen) {
            match self.views[i].prev_tiling.take() {
                Some(t @ (Tiling::Edge(_) | Tiling::Corner(_))) => {
                    self.views[i].tiling = Tiling::None;
                    let saved = self.views[i].saved;
                    self.reapply_tiling(i, t);
                    self.views[i].saved = saved;
                    return;
                }
                Some(Tiling::Region(r)) => {
                    self.views[i].tiling = Tiling::None;
                    let saved = self.views[i].saved;
                    self.snap_to_region(i, &r);
                    self.views[i].saved = saved;
                    return;
                }
                _ => {}
            }
        }
        self.views[i].prev_tiling = None;
        self.views[i].tiling = Tiling::None;
        match self.views[i].saved.take() {
            Some(saved) => {
                self.views[i].loc = self.reachable_loc(i, saved);
                self.configure(i, Some(saved.size));
            }
            None => self.configure(i, None),
        }
        self.start_geom_anim(i, from);
    }

    /// Haut du cadre de la vue `i` pour un haut voulu `y`, barre de titre
    /// gardée attrapable (`title_stop`); `x`: abscisse du pointeur, ou du
    /// milieu du cadre
    pub fn title_reachable_y(&self, i: usize, y: i32, x: i32) -> i32 {
        let title_h = self.layout(&self.views[i]).client.loc.y.max(1);
        let screens: Vec<_> = self
            .outputs
            .iter()
            .map(|o| (self.output_geometry(o), self.usable_area(o)))
            .collect();
        title_stop(y, title_h, x, &screens)
    }

    /// Place d'une vue libre de géométrie `saved` (client) telle que sa
    /// barre de titre reste attrapable: sous le haut de la zone utile (sous
    /// la barre), au-dessus de son bas, et visible sur 50 px au moins en
    /// largeur
    fn reachable_loc(&self, i: usize, saved: Rectangle<i32, Logical>) -> Point<i32, Logical> {
        let zone = self.view_zone(i);
        let layout = self.layout(&self.views[i]);
        let off = layout.client.loc;
        let frame_w = saved.size.w + layout.size.w - layout.client.size.w;
        let title_h = off.y.max(1);
        let (x, y) = (saved.loc.x - off.x, saved.loc.y - off.y);
        let keep = 50.min(frame_w);
        let x = x
            .min(zone.loc.x + zone.size.w - keep)
            .max(zone.loc.x + keep - frame_w);
        let y = y.min(zone.loc.y + zone.size.h - title_h).max(zone.loc.y);
        Point::from((x, y)) + off
    }

    pub fn maximize(&mut self, i: usize, axis: Axis) {
        let zone = inset(self.view_zone(i), self.config.gap);
        let current = self.frame_rect(i);
        let frame = match axis {
            Axis::Both => zone,
            Axis::Horizontal => Rectangle::new(
                (zone.loc.x, current.loc.y).into(),
                (zone.size.w, current.size.h).into(),
            ),
            Axis::Vertical => Rectangle::new(
                (current.loc.x, zone.loc.y).into(),
                (current.size.w, zone.size.h).into(),
            ),
        };
        self.set_tiling(i, Tiling::Maximized(axis), frame);
    }

    pub fn toggle_maximize(&mut self, i: usize, axis: Axis) {
        if self.views[i].tiling.is_maximized_in(axis) {
            self.restore(i);
        } else {
            self.maximize(i, axis);
        }
    }

    pub fn toggle_fullscreen(&mut self, i: usize) {
        if self.views[i].tiling == Tiling::Fullscreen {
            self.restore(i);
        } else {
            self.fullscreen(i, Option::None);
        }
    }

    /// Plein écran sur `output`, sinon sur l'écran où est le centre du
    /// cadre. Une vue déjà en plein écran y est seulement déplacée
    pub fn fullscreen(&mut self, i: usize, output: Option<Output>) {
        let frame = self.frame_rect(i);
        let Some(output) = output.or_else(|| self.view_output(i)) else {
            return;
        };
        let rect = self.output_geometry(&output);
        if self.views[i].tiling == Tiling::Fullscreen {
            if self.views[i].loc != rect.loc || frame.size != rect.size {
                self.views[i].loc = rect.loc;
                self.configure(i, Some(rect.size));
            }
            self.raise(i);
            return;
        }
        if self.views[i].tiling == Tiling::None {
            let geo = self.views[i].window.geometry();
            self.views[i].saved = Some(Rectangle::new(self.views[i].loc, geo.size));
        }
        self.views[i].prev_tiling = match &self.views[i].tiling {
            t @ (Tiling::Edge(_) | Tiling::Corner(_) | Tiling::Region(_)) => Some(t.clone()),
            _ => None,
        };
        self.views[i].shaded = false;
        self.views[i].tiling = Tiling::Fullscreen;
        self.views[i].loc = rect.loc;
        self.configure(i, Some(rect.size));
        self.raise(i);
    }

    pub fn snap_to_edge(&mut self, i: usize, edge: Edge) {
        self.snap(i, Snap::Edge(edge));
    }

    /// Colle une vue à un bord ou dans un quart de sa zone utile
    pub fn snap(&mut self, i: usize, snap: Snap) {
        let zone = self.view_zone(i);
        let frame = snap_rect(zone, snap, self.config.gap);
        self.set_tiling(i, snap.tiling(), frame);
    }

    /// Réapplique une géométrie imposée (zone utile ou cadre changés);
    /// plein écran et vue libre ne changent pas
    pub fn reapply_tiling(&mut self, i: usize, tiling: Tiling) {
        match tiling {
            Tiling::Maximized(a) => self.maximize(i, a),
            Tiling::Edge(e) => self.snap(i, Snap::Edge(e)),
            Tiling::Corner(c) => self.snap(i, Snap::Corner(c)),
            Tiling::Region(r) => self.snap_to_region(i, &r),
            Tiling::None | Tiling::Fullscreen => {}
        }
    }

    pub fn snap_to_region(&mut self, i: usize, name: &str) {
        let Some(r) = self.config.region(name).cloned() else {
            warn!("région inconnue: {name}");
            return;
        };
        let zone = self.view_zone(i);
        let frame = inset(percent_rect(zone, r.x, r.y, r.width, r.height), self.config.gap);
        self.set_tiling(i, Tiling::Region(name.to_string()), frame);
    }

    /// Place une vue selon une politique (§ 8.2)
    pub fn place(&mut self, i: usize, policy: Placement) {
        let zone = self.view_zone(i);
        let frame = self.frame_rect(i);
        let loc = match policy {
            Placement::Center => Point::from((
                zone.loc.x + (zone.size.w - frame.size.w).max(0) / 2,
                zone.loc.y + (zone.size.h - frame.size.h).max(0) / 2,
            )),
            Placement::Cursor => {
                let p = self.pointer.to_i32_round::<i32>();
                let x = (p.x - frame.size.w / 2)
                    .clamp(zone.loc.x, zone.loc.x + (zone.size.w - frame.size.w).max(0));
                let y = (p.y - frame.size.h / 2)
                    .clamp(zone.loc.y, zone.loc.y + (zone.size.h - frame.size.h).max(0));
                Point::from((x, y))
            }
            Placement::Automatic => least_overlap(zone, frame.size, &self.other_frames(i)),
        };
        let layout = self.layout(&self.views[i]);
        self.views[i].loc = loc + layout.client.loc;
    }

    /// Zone utile de l'écran sous le pointeur, pour une vue pas encore placée
    pub fn place_new(&mut self, i: usize) {
        let Some(output) = self.output_at(self.pointer) else {
            return;
        };
        // Position provisoire sur le bon écran avant le calcul
        self.views[i].loc = self.usable_area(&output).loc;
        let policy = self.config.placement;
        self.place(i, policy);
    }

    /// Réduit une vue et toute sa famille: un dialogue ne reste pas seul à
    /// l'écran, et sa fenêtre ne reste pas affichée et bloquée
    pub fn iconify(&mut self, i: usize) {
        if self.views[i].minimized {
            return;
        }
        let focused = self.focused_view().map(|f| self.views[f].window.clone());
        let mut lost = false;
        for j in self.whole_family(i) {
            if self.views[j].minimized || !self.views[j].mapped {
                continue;
            }
            let to = self.minimize_point(j);
            self.ghost_view(j, crate::render::GhostKind::Minimize(to));
            self.views[j].minimized = true;
            lost |= focused.as_ref() == Some(&self.views[j].window);
        }
        if lost {
            self.focus_top();
        }
    }

    pub fn switch_desktop(&mut self, d: usize) {
        if d == self.desktop || d >= self.config.desktop_names.len() {
            return;
        }
        let now = self.now();
        let from = self.desktop;
        self.desk_anim = self
            .config
            .animations
            .start(crate::anim::Kind::WorkspaceSwitch, now)
            .map(|a| (a, from));
        self.last_desktop = self.desktop;
        self.desktop = d;
        self.show_desktop = false;
        self.show_desktop_osd();
        info!("bureau {}", self.config.desktop_names[d]);
        let keep = self.focused_view().filter(|&i| self.views[i].omnipresent);
        if keep.is_none() {
            // La vue la plus récemment active du nouveau bureau
            let next = self
                .mru
                .iter()
                .filter_map(|w| self.window_index(w))
                .find(|&i| self.visible(&self.views[i]));
            match next {
                Some(i) => {
                    let i = self
                        .modal_child(i)
                        .filter(|&m| self.visible(&self.views[m]))
                        .unwrap_or(i);
                    let s = self.views[i].surface().clone();
                    self.set_keyboard_focus(Some(s));
                }
                None => self.focus_top(),
            }
        }
    }

    /// Alt+Tab (§ 8.3, sans liste à l'écran pour l'instant): vue suivante
    /// dans l'ordre d'activité, aperçue au premier plan; le choix est
    /// validé quand les modificateurs sont relâchés
    pub fn cycle_window(&mut self, forward: bool) {
        if self.cycle.is_none() {
            // Un dialogue est représenté par sa fenêtre: la choisir remet
            // ses dialogues devant elle, et le clavier au dialogue modal
            let order: Vec<usize> = self
                .mru
                .iter()
                .filter_map(|w| self.window_index(w))
                .chain(0..self.views.len())
                .collect();
            let mut windows: Vec<Window> = vec![];
            for i in order {
                let v = &self.views[self.root_view(i)];
                if v.mapped && !v.skip_switcher && v.on_desktop(self.desktop) && !windows.contains(&v.window)
                {
                    windows.push(v.window.clone());
                }
            }
            if windows.is_empty() {
                return;
            }
            self.cycle = Some(Cycle { windows, index: 0 });
            self.show_switcher();
        }
        let cycle = self.cycle.as_mut().unwrap();
        let n = cycle.windows.len();
        cycle.index = if forward {
            (cycle.index + 1) % n
        } else {
            (cycle.index + n - 1) % n
        };
        let w = cycle.windows[cycle.index].clone();
        if let Some(i) = self.window_index(&w) {
            self.focus_view(i, true);
        }
    }

    /// Fin d'Alt+Tab: la vue choisie devient la plus récente
    pub fn end_cycle(&mut self) {
        if matches!(
            self.osd.as_ref().map(|o| &o.kind),
            Some(crate::osd::OsdKind::Switcher)
        ) {
            self.hide_osd();
        }
        if let Some(c) = self.cycle.take() {
            let w = c.windows[c.index].clone();
            self.mru.retain(|x| *x != w);
            self.mru.insert(0, w);
        }
    }

    /// Échap pendant Alt+Tab: retour à la vue de départ
    pub fn cancel_cycle(&mut self) {
        let Some(c) = self.cycle.take() else { return };
        if matches!(
            self.osd.as_ref().map(|o| &o.kind),
            Some(crate::osd::OsdKind::Switcher)
        ) {
            self.hide_osd();
        }
        if let Some(i) = c.windows.first().and_then(|w| self.window_index(w)) {
            self.focus_view(i, true);
        }
    }

    /// Termine le processus d'un client: SIGTERM, puis SIGKILL après 2 s
    fn kill(&mut self, i: usize) {
        // Fenêtre X11: le client Wayland de sa surface est Xwayland, que le
        // signal arrêterait avec toutes les applications X11. Son processus
        // est celui de _NET_WM_PID; sans lui, la fenêtre est seulement fermée
        let pid = if let Some(x) = self.views[i].x11() {
            let Some(pid) = x.pid().and_then(|p| i32::try_from(p).ok()) else {
                info!("fenêtre X11 sans _NET_WM_PID: fermée, processus non arrêté");
                self.views[i].close();
                return;
            };
            pid
        } else {
            let surface = self.views[i].surface().clone();
            let Some(pid) = self
                .dh
                .get_client(surface.id())
                .ok()
                .and_then(|c| c.get_credentials(&self.dh).ok())
                .map(|c| c.pid)
            else {
                return;
            };
            pid
        };
        if pid <= 1 || pid as u32 == std::process::id() {
            return;
        }
        info!("arrêt du processus {pid}");
        unsafe {
            libc::kill(pid, libc::SIGTERM);
        }
        let timer =
            smithay::reexports::calloop::timer::Timer::from_duration(std::time::Duration::from_secs(2));
        let _ = self.handle.insert_source(timer, move |_, _, _| {
            // Sûr: simple appel système; sans effet si le processus est parti
            unsafe {
                if libc::kill(pid, 0) == 0 {
                    libc::kill(pid, libc::SIGKILL);
                }
            }
            smithay::reexports::calloop::timer::TimeoutAction::Drop
        });
    }

    /// Exécute des actions sur une vue (celle sous le pointeur pour la
    /// souris, celle qui a le clavier sinon)
    pub fn run_actions(&mut self, actions: &[Action], target: Option<Window>, origin: Origin) {
        for action in actions {
            let i = target.as_ref().and_then(|w| self.window_index(w));
            self.run_action(action, i, origin);
        }
    }

    fn run_action(&mut self, action: &Action, i: Option<usize>, origin: Origin) {
        use Action::*;
        match action {
            Execute(cmd) => self.spawn(cmd),
            ShowMenu { menu, at_cursor } => self.show_menu(menu, *at_cursor, i),
            Reconfigure => self.reconfigure(),
            Exit => self.exit(),
            GoToDesktop { to, wrap } => {
                let n = self.config.desktop_names.len();
                let d = target_desktop(to, self.desktop, self.last_desktop, n, *wrap);
                self.switch_desktop(d);
            }
            NextWindow => self.cycle_window(true),
            PreviousWindow => self.cycle_window(false),
            ToggleShowDesktop => {
                self.show_desktop = !self.show_desktop;
                if self.show_desktop {
                    self.set_keyboard_focus(Option::None);
                } else {
                    self.focus_top();
                }
            }
            Unfocus => self.set_keyboard_focus(Option::None),
            None => {}
            ToggleKeybinds => {
                self.keybinds_off = !self.keybinds_off;
                info!(
                    "raccourcis {}",
                    if self.keybinds_off {
                        "désactivés"
                    } else {
                        "réactivés"
                    }
                );
            }
            Zoom(z) => self.zoom(*z),
            FocusOutput(target) => self.focus_output(target, i),
            If {
                queries,
                then,
                otherwise,
            } => {
                let ok = i.is_some_and(|i| queries.iter().any(|q| self.query_matches(q, i)));
                let target = i.map(|i| self.views[i].window.clone());
                self.run_actions(if ok { then } else { otherwise }, target, origin);
            }
            ForEach {
                queries,
                then,
                otherwise,
            } => {
                let matching: Vec<Window> = (0..self.views.len())
                    .filter(|&j| self.views[j].mapped && queries.iter().any(|q| self.query_matches(q, j)))
                    .map(|j| self.views[j].window.clone())
                    .collect();
                if matching.is_empty() {
                    let target = i.map(|i| self.views[i].window.clone());
                    self.run_actions(otherwise, target, origin);
                }
                for w in matching {
                    self.run_actions(then, Some(w), origin);
                }
            }
            _ => {
                let Some(i) = i else { return };
                self.run_view_action(action, i, origin);
            }
        }
    }

    fn run_view_action(&mut self, action: &Action, i: usize, origin: Origin) {
        use Action::*;
        match action {
            Focus => {
                if self.focused_view() != Some(i) {
                    let raise = self.config.raise_on_focus;
                    self.focus_view(i, raise);
                }
            }
            Raise => {
                self.raise(i);
            }
            Lower => {
                self.lower(i);
            }
            Close => self.views[i].close(),
            Kill => self.kill(i),
            Iconify => self.iconify(i),
            Maximize(axis) => self.maximize(i, *axis),
            UnMaximize(axis) => {
                if *axis == Axis::Both && self.views[i].tiling.is_maximized()
                    || self.views[i].tiling.is_maximized_in(*axis)
                {
                    self.restore(i);
                }
            }
            ToggleMaximize(axis) => self.toggle_maximize(i, *axis),
            ToggleFullscreen => self.toggle_fullscreen(i),
            ToggleDecorations => {
                // Le cadre garde sa place: le client gagne ou perd la barre
                let frame = self.frame_rect(i);
                self.views[i].decorated = !self.views[i].decorated;
                self.fit_frame(i, frame);
            }
            Shade => self.set_shaded(i, true),
            Unshade => self.set_shaded(i, false),
            ToggleShade => {
                let s = !self.views[i].shaded;
                self.set_shaded(i, s);
            }
            ToggleAlwaysOnTop => {
                let v = &mut self.views[i];
                v.stack = if v.stack == Stack::Top {
                    Stack::Normal
                } else {
                    Stack::Top
                };
            }
            ToggleAlwaysOnBottom => {
                let v = &mut self.views[i];
                v.stack = if v.stack == Stack::Bottom {
                    Stack::Normal
                } else {
                    Stack::Bottom
                };
            }
            ToggleOmnipresent => {
                let d = self.desktop;
                let omnipresent = !self.views[i].omnipresent;
                for j in self.whole_family(i) {
                    self.views[j].omnipresent = omnipresent;
                    self.views[j].desktop = d;
                }
            }
            // Position fixe (règle fixedPosition): ni déplacement ni placement
            Move | MoveRelative { .. } | AutoPlace(_) if self.views[i].fixed_position => {}
            Move => self.begin_move(i, origin),
            Resize => self.begin_resize(i, origin),
            MoveRelative { x, y } => {
                if self.views[i].tiling == Tiling::None {
                    self.views[i].loc += Point::from((*x, *y));
                    // La barre de titre ne passe pas sous un panneau
                    let f = self.frame_rect(i);
                    let top = self.title_reachable_y(i, f.loc.y, f.loc.x + f.size.w / 2);
                    self.views[i].loc.y += top - f.loc.y;
                }
            }
            ResizeRelative {
                left,
                right,
                top,
                bottom,
            } => {
                if self.views[i].tiling != Tiling::None {
                    return;
                }
                let size = self.views[i].window.geometry().size;
                let new = Size::from(((size.w + left + right).max(1), (size.h + top + bottom).max(1)));
                self.views[i].loc -= Point::from((*left, *top));
                self.configure(i, Some(new));
            }
            MoveToEdge {
                direction,
                snap_windows,
            } => {
                if self.views[i].tiling == Tiling::None {
                    let f = self.frame_rect(i);
                    let stop = self.edge_stop(i, f, *direction, *snap_windows);
                    let mut loc = f.loc;
                    match direction {
                        Edge::Left => loc.x = stop,
                        Edge::Right => loc.x = stop - f.size.w,
                        Edge::Up => loc.y = stop,
                        _ => loc.y = stop - f.size.h,
                    }
                    self.set_frame(i, Rectangle::new(loc, f.size));
                }
            }
            GrowToEdge(direction) => {
                if self.views[i].tiling == Tiling::None {
                    let f = self.frame_rect(i);
                    let stop = self.edge_stop(i, f, *direction, true);
                    let (l, t, r, b) = (f.loc.x, f.loc.y, f.loc.x + f.size.w, f.loc.y + f.size.h);
                    let (l, t, r, b) = match direction {
                        Edge::Left => (stop.min(l), t, r, b),
                        Edge::Right => (l, t, stop.max(r), b),
                        Edge::Up => (l, stop.min(t), r, b),
                        _ => (l, t, r, stop.max(b)),
                    };
                    self.set_frame(i, Rectangle::new((l, t).into(), (r - l, b - t).into()));
                }
            }
            ShrinkToEdge(direction) => {
                if self.views[i].tiling == Tiling::None {
                    let f = self.frame_rect(i);
                    let r = shrink_rect(f, *direction, &self.other_frames(i));
                    self.set_frame(i, r);
                }
            }
            MoveTo { x, y } => {
                if self.views[i].tiling == Tiling::None {
                    let zone = self.view_zone(i);
                    let f = self.frame_rect(i);
                    self.set_frame(i, Rectangle::new(zone.loc + Point::from((*x, *y)), f.size));
                }
            }
            ResizeTo { width, height } => {
                if self.views[i].tiling == Tiling::None {
                    let size = self.views[i].window.geometry().size;
                    let w = if *width > 0 { *width } else { size.w };
                    let h = if *height > 0 { *height } else { size.h };
                    self.configure(i, Some(Size::from((w, h))));
                }
            }
            MoveToCursor => {
                if self.views[i].tiling == Tiling::None {
                    self.place(i, Placement::Cursor);
                    self.configure(i, Option::None);
                }
            }
            MoveToOutput(target) => self.move_to_output(i, target),
            SnapToEdge { edge, combine } => {
                let snap = if *combine {
                    Snap::combine(&self.views[i].tiling, *edge)
                } else {
                    Snap::Edge(*edge)
                };
                self.snap(i, snap);
            }
            UnSnap => {
                if matches!(
                    self.views[i].tiling,
                    Tiling::Edge(_) | Tiling::Corner(_) | Tiling::Region(_)
                ) {
                    self.restore(i);
                }
            }
            SnapToRegion(name) => self.snap_to_region(i, name),
            SendToDesktop { to, follow, wrap } => {
                let n = self.config.desktop_names.len();
                let d = target_desktop(to, self.views[i].desktop, self.last_desktop, n, *wrap);
                // Les dialogues suivent leur fenêtre
                let window = self.views[i].window.clone();
                for j in self.whole_family(i) {
                    self.views[j].desktop = d;
                    self.views[j].omnipresent = false;
                }
                let i = self.window_index(&window).unwrap_or(i);
                if *follow {
                    self.switch_desktop(d);
                    self.focus_view(i, true);
                } else if !self.views[i].on_desktop(self.desktop) {
                    self.focus_top();
                }
            }
            AutoPlace(policy) => {
                let policy = policy.unwrap_or(self.config.placement);
                if self.views[i].tiling == Tiling::None {
                    self.place(i, policy);
                }
            }
            _ => {}
        }
    }

    /// La zone utile d'un écran a changé (barre apparue, redimensionnée ou
    /// fermée): les vues imposées s'y adaptent, et une vue libre dont la
    /// barre de titre passe au-dessus est redescendue, pour rester
    /// attrapable
    pub fn check_zone(&mut self, output: &Output) {
        let zone = self.usable_area(output);
        let name = output.name();
        if self.zones.get(&name) == Some(&zone) {
            return;
        }
        self.zones.insert(name, zone);
        let screen = self.output_geometry(output);
        for i in 0..self.views.len() {
            if !self.views[i].mapped {
                continue;
            }
            let f = self.frame_rect(i);
            let center = f.loc + f.size.to_point().downscale(2);
            if !screen.contains(center) {
                continue;
            }
            match self.views[i].tiling.clone() {
                Tiling::Fullscreen => {}
                Tiling::None => {
                    if f.loc.y < zone.loc.y && f.loc.y + f.size.h > zone.loc.y {
                        self.views[i].loc.y += zone.loc.y - f.loc.y;
                        self.configure(i, None);
                    }
                }
                t => self.reapply_tiling(i, t),
            }
            if let Some(v) = self.views.get_mut(i) {
                v.geom_anim = None;
            }
        }
    }

    /// Enroule ou déroule une vue, avec l'animation de sa hauteur (§ 10.5)
    pub fn set_shaded(&mut self, i: usize, shaded: bool) {
        let shaded = shaded && self.views[i].tiling != Tiling::Fullscreen;
        if self.views[i].shaded == shaded {
            return;
        }
        let now = self.now();
        let anim = self
            .visible(&self.views[i])
            .then(|| self.config.animations.start(crate::anim::Kind::Shade, now))
            .flatten();
        let full = if shaded { self.views[i].last.clone() } else { None };
        self.views[i].shade_anim = anim.map(|a| (a, shaded, full));
        self.views[i].shaded = shaded;
    }

    /// Place le cadre d'une vue libre dans un rectangle
    fn set_frame(&mut self, i: usize, frame: Rectangle<i32, Logical>) {
        let layout = self.layout(&self.views[i]);
        let deco = layout.size - self.views[i].client_size();
        self.views[i].loc = frame.loc + layout.client.loc;
        let size = Size::from(((frame.size.w - deco.w).max(1), (frame.size.h - deco.h).max(1)));
        let current = self.views[i].window.geometry().size;
        self.configure(i, (size != current).then_some(size));
    }

    /// Coordonnée où s'arrête un bord poussé dans une direction: bord de la
    /// zone utile, ou (`windows`) bord d'une autre vue rencontrée avant
    fn edge_stop(&self, i: usize, f: Rectangle<i32, Logical>, dir: Edge, windows: bool) -> i32 {
        let zone = self.view_zone(i);
        let others = if windows { self.other_frames(i) } else { vec![] };
        edge_stop(f, zone, dir, &others)
    }

    /// Écran visé par un nom ou une direction, depuis un point
    fn find_output(
        &self,
        target: &crate::actions::OutputTarget,
        from: Point<f64, Logical>,
    ) -> Option<Output> {
        use crate::actions::OutputTarget;
        match target {
            OutputTarget::Name(n) => self.outputs.iter().find(|o| o.name() == *n).cloned(),
            OutputTarget::Direction(d) => {
                let here = self.output_at(from)?;
                let c = |o: &Output| {
                    let g = self.output_geometry(o).to_f64();
                    g.loc + g.size.to_point().downscale(2.0)
                };
                let start = c(&here);
                self.outputs
                    .iter()
                    .filter(|o| **o != here)
                    .filter(|o| {
                        let p = c(o);
                        match d {
                            Edge::Left => p.x < start.x,
                            Edge::Right => p.x > start.x,
                            Edge::Up => p.y < start.y,
                            _ => p.y > start.y,
                        }
                    })
                    .min_by(|a, b| {
                        let da = c(a) - start;
                        let db = c(b) - start;
                        da.x.hypot(da.y).total_cmp(&db.x.hypot(db.y))
                    })
                    .cloned()
            }
        }
    }

    /// Pointeur au centre d'un écran, focus à sa vue la plus en avant
    fn focus_output(&mut self, target: &crate::actions::OutputTarget, i: Option<usize>) {
        let from = i
            .map(|i| {
                let f = self.frame_rect(i).to_f64();
                f.loc + f.size.to_point().downscale(2.0)
            })
            .unwrap_or(self.pointer);
        let Some(output) = self.find_output(target, from) else {
            return;
        };
        let g = self.output_geometry(&output);
        let center = g.loc.to_f64() + g.size.to_f64().to_point().downscale(2.0);
        let time = self.start.elapsed().as_millis() as u32;
        self.pointer_motion(center, time);
        let top = self.stacking().into_iter().rev().find(|&j| {
            g.to_f64().contains({
                let f = self.frame_rect(j).to_f64();
                f.loc + f.size.to_point().downscale(2.0)
            })
        });
        match top {
            Some(j) => {
                self.focus_view(j, false);
            }
            Option::None => self.set_keyboard_focus(Option::None),
        }
    }

    /// Envoie une vue sur un autre écran, même position relative; une vue
    /// imposée y reprend sa géométrie
    fn move_to_output(&mut self, i: usize, target: &crate::actions::OutputTarget) {
        let f = self.frame_rect(i);
        let center = f.loc.to_f64() + f.size.to_f64().to_point().downscale(2.0);
        let (Some(src), Some(dst)) = (self.output_at(center), self.find_output(target, center)) else {
            return;
        };
        if src == dst {
            return;
        }
        let (a, b) = (self.usable_area(&src), self.usable_area(&dst));
        let rel = f.loc - a.loc;
        let x = (b.loc.x + rel.x).clamp(b.loc.x, b.loc.x + (b.size.w - f.size.w).max(0));
        let y = (b.loc.y + rel.y).clamp(b.loc.y, b.loc.y + (b.size.h - f.size.h).max(0));
        let shift = Point::from((x, y)) - f.loc;
        self.views[i].loc += shift;
        if let Some(saved) = self.views[i].saved.as_mut() {
            saved.loc += shift;
        }
        match self.views[i].tiling.clone() {
            Tiling::Fullscreen => {
                let g = self.output_geometry(&dst);
                self.views[i].loc = g.loc;
                self.configure(i, Some(g.size));
            }
            Tiling::None => self.configure(i, Option::None),
            t => self.reapply_tiling(i, t),
        }
    }

    /// Une requête `If`/`ForEach` correspond-elle à la vue `i`
    fn query_matches(&self, q: &crate::actions::Query, i: usize) -> bool {
        use crate::actions::DesktopQuery;
        use crate::config::wildcard;
        let v = &self.views[i];
        let eq = |want: Option<bool>, got: bool| want.is_none_or(|w| w == got);
        q.identifier.as_deref().is_none_or(|p| wildcard(p, &v.app_id()))
            && q.title.as_deref().is_none_or(|p| wildcard(p, &v.title()))
            && eq(q.maximized, v.tiling.is_maximized())
            && eq(q.iconified, v.minimized)
            && eq(q.focused, self.focused_view() == Some(i))
            && eq(q.omnipresent, v.omnipresent)
            && eq(q.shaded, v.shaded)
            && eq(q.fullscreen, v.tiling == Tiling::Fullscreen)
            && match &q.desktop {
                Option::None => true,
                Some(DesktopQuery::Current) => v.on_desktop(self.desktop),
                Some(DesktopQuery::Index(d)) => v.omnipresent || v.desktop == *d,
            }
    }

    /// Déplacement interactif: depuis la souris (glisser) ou le clavier
    /// (jusqu'au prochain clic)
    fn begin_move(&mut self, i: usize, origin: Origin) {
        if self.views[i].tiling == Tiling::Fullscreen {
            return;
        }
        let Some(pointer) = self.seat.get_pointer() else {
            return;
        };
        let start = GrabStartData {
            focus: None,
            button: origin.button.unwrap_or(BTN_LEFT),
            location: origin.location,
        };
        self.cursor_status = CursorImageStatus::Named(CursorIcon::Move);
        let grab = MoveGrab {
            start,
            window: self.views[i].window.clone(),
            initial_loc: self.views[i].loc,
            keyboard: origin.button.is_none(),
            snap: None,
        };
        pointer.set_grab(self, grab, SERIAL_COUNTER.next_serial(), Focus::Clear);
    }

    /// Redimensionnement interactif; les bords suivent le quart du cadre où
    /// se trouve le pointeur
    fn begin_resize(&mut self, i: usize, origin: Origin) {
        if self.views[i].tiling != Tiling::None {
            return;
        }
        let edges = self.resize_edges(i, origin.location);
        self.start_resize_edges(i, edges, origin);
    }

    /// Bords à déplacer pour un redimensionnement depuis `p`: ceux du bord
    /// ou du coin attrapé; ailleurs (Super+clic droit), selon le tiers de la
    /// vue où se trouve le pointeur (au centre: le coin le plus proche)
    pub fn resize_edges(&self, i: usize, p: Point<f64, Logical>) -> Edges {
        let layout = self.layout(&self.views[i]);
        let frame = self.frame_rect(i).to_f64();
        if let Some(crate::deco::Part::Border(e)) = layout.part_at(p - frame.loc) {
            return e;
        }
        let (rx, ry) = (
            (p.x - frame.loc.x) / frame.size.w.max(1.0),
            (p.y - frame.loc.y) / frame.size.h.max(1.0),
        );
        let mut e = Edges {
            left: rx < 1.0 / 3.0,
            right: rx > 2.0 / 3.0,
            top: ry < 1.0 / 3.0,
            bottom: ry > 2.0 / 3.0,
        };
        if !(e.left || e.right || e.top || e.bottom) {
            e.left = rx < 0.5;
            e.right = !e.left;
            e.top = ry < 0.5;
            e.bottom = !e.top;
        }
        e
    }

    pub fn start_resize_edges(&mut self, i: usize, edges: Edges, origin: Origin) {
        if self.views[i].tiling != Tiling::None || self.views[i].shaded {
            return;
        }
        let Some(pointer) = self.seat.get_pointer() else {
            return;
        };
        let view = &mut self.views[i];
        let size = view.window.geometry().size;
        view.resize = Some(crate::view::Resize {
            edges,
            initial_loc: view.loc,
            initial_size: size,
            last_serial: None,
            ending: None,
        });
        let toplevel = view.window.toplevel().cloned();
        self.cursor_status = CursorImageStatus::Named(crate::input::resize_cursor(edges));
        let view = &mut self.views[i];
        if let Some(toplevel) = toplevel {
            toplevel.with_pending_state(|s| s.states.set(xdg_toplevel::State::Resizing));
            toplevel.send_pending_configure();
        }
        let start = GrabStartData {
            focus: None,
            button: origin.button.unwrap_or(BTN_RIGHT),
            location: origin.location,
        };
        let grab = ResizeGrab {
            start,
            window: view.window.clone(),
            edges,
            initial_size: size,
            keyboard: origin.button.is_none(),
            pending: None,
        };
        pointer.set_grab(self, grab, SERIAL_COUNTER.next_serial(), Focus::Clear);
    }

    /// Règles de fenêtre à la première apparition d'une vue (§ 8.5)
    pub fn apply_rules(&mut self, i: usize) {
        let app_id = self.views[i].app_id();
        let title = self.views[i].title();
        let rules: Vec<_> = self
            .config
            .window_rules
            .iter()
            .filter(|r| r.matches(&app_id, &title))
            .cloned()
            .collect();
        let window = self.views[i].window.clone();
        for rule in rules {
            debug!("règle de fenêtre pour « {title} » ({app_id})");
            if let Some(i) = self.window_index(&window) {
                let v = &mut self.views[i];
                if let Some(d) = rule.server_decoration {
                    v.decorated = d;
                }
                if let Some(b) = rule.skip_taskbar {
                    v.skip_taskbar = b;
                }
                if let Some(b) = rule.skip_window_switcher {
                    v.skip_switcher = b;
                }
                if let Some(b) = rule.fixed_position {
                    v.fixed_position = b;
                }
                if let Some(b) = rule.drop_shadow {
                    v.drop_shadow = b;
                }
                if let Some(b) = rule.keep_border {
                    v.keep_border = Some(b);
                }
            }
            let origin = Origin {
                button: None,
                location: self.pointer,
            };
            self.run_actions(&rule.actions, Some(window.clone()), origin);
        }
    }

    /// Recharge la configuration (§ 5.7); une erreur garde l'ancienne
    pub fn reconfigure(&mut self) {
        self.request_redraw();
        let dir = self.config.dir.clone();
        match Config::load(&dir) {
            Ok(config) => {
                info!("configuration rechargée");
                self.config = config;
            }
            Err(e) => {
                warn!("rechargement impossible, configuration gardée: {e}");
                return;
            }
        }
        if self.no_animations {
            self.config.animations.enabled = false;
        }
        self.key_repeat = None;
        self.theme = Theme::load(&self.config);
        self.close_menus();
        self.reload_menus();
        self.apps.clear();
        for v in &mut self.views {
            v.deco = None;
        }
        let n = self.config.desktop_names.len();
        if self.desktop >= n {
            self.switch_desktop(n - 1);
        }
        for v in &mut self.views {
            v.desktop = v.desktop.min(n - 1);
        }
        self.apply_session_env();
        self.apply_keyboard();
        self.configure_devices();
        self.update_xwayland_scale();
        // Les vues imposées suivent les nouvelles marges et le nouveau cadre
        for i in 0..self.views.len() {
            self.reapply_tiling(i, self.views[i].tiling.clone());
        }
    }

    /// Quitte la session: script `shutdown` (5 s au plus), puis arrêt
    pub fn exit(&mut self) {
        let script = self.config.dir.join("shutdown");
        if script.is_file() {
            info!("script shutdown");
            let mut cmd = std::process::Command::new("sh");
            cmd.arg(&script);
            for (k, v) in &self.child_env {
                cmd.env(k, v);
            }
            if let Ok(mut child) = cmd.spawn() {
                let start = std::time::Instant::now();
                while start.elapsed() < std::time::Duration::from_secs(5) {
                    if let Ok(Some(_)) = child.try_wait() {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
            }
        }
        self.signal.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn famille() {
        // 0: fenêtre, 1: autre fenêtre, 2: dialogue de 0, 3: dialogue de 2,
        // 4: dialogue de 0
        let parents = [None, None, Some(0), Some(2), Some(0)];
        assert_eq!(family(&parents, 0), vec![0, 2, 4, 3]);
        assert_eq!(family(&parents, 2), vec![2, 3]);
        assert_eq!(family(&parents, 1), vec![1]);
        // Parenté en boucle (WM_TRANSIENT_FOR mal posé): chaque vue une fois
        assert_eq!(family(&[Some(1), Some(0)], 0), vec![0, 1]);
    }

    fn rect(x: i32, y: i32, w: i32, h: i32) -> Rectangle<i32, Logical> {
        Rectangle::new((x, y).into(), (w, h).into())
    }

    #[test]
    fn placement() {
        let zone = rect(0, 0, 1000, 800);
        // Seule: centrée
        assert_eq!(
            least_overlap(zone, (400, 300).into(), &[]),
            Point::from((300, 250))
        );
        // Une vue en haut à gauche: la nouvelle va à côté, sans recouvrement
        let p = least_overlap(zone, (400, 300).into(), &[rect(0, 0, 500, 400)]);
        assert_eq!(
            overlap(Rectangle::new(p, (400, 300).into()), rect(0, 0, 500, 400)),
            0
        );
        assert!(zone.contains_rect(Rectangle::new(p, (400, 300).into())));
    }

    #[test]
    fn edges() {
        let zone = rect(0, 38, 1280, 724);
        assert_eq!(edge_rect(zone, Edge::Left, 0), rect(0, 38, 640, 724));
        assert_eq!(edge_rect(zone, Edge::Right, 0), rect(640, 38, 640, 724));
        assert_eq!(edge_rect(zone, Edge::Up, 10), rect(10, 48, 1260, 704));
        let e = |e| Some(Snap::Edge(e));
        assert_eq!(snap_edge(zone, (3.0, 300.0).into(), 10, 50, true), e(Edge::Left));
        assert_eq!(snap_edge(zone, (600.0, 40.0).into(), 10, 50, true), e(Edge::Up));
        assert_eq!(snap_edge(zone, (600.0, 40.0).into(), 10, 50, false), None);
        assert_eq!(snap_edge(zone, (600.0, 400.0).into(), 10, 50, true), None);
        assert_eq!(
            snap_edge(zone, (600.0, 760.0).into(), 10, 50, true),
            e(Edge::Down)
        );
        // Près d'un coin: quart, le long d'un bord vertical ou horizontal
        let q = |up, left| Some(Snap::Corner(Corner { up, left }));
        assert_eq!(snap_edge(zone, (3.0, 60.0).into(), 10, 50, true), q(true, true));
        assert_eq!(
            snap_edge(zone, (1240.0, 40.0).into(), 10, 50, false),
            q(true, false)
        );
        assert_eq!(
            snap_edge(zone, (1278.0, 740.0).into(), 10, 50, true),
            q(false, false)
        );
        assert_eq!(snap_edge(zone, (3.0, 60.0).into(), 10, 0, true), e(Edge::Left));
        assert_eq!(
            snap_rect(
                zone,
                Snap::Corner(Corner {
                    up: false,
                    left: false
                }),
                0
            ),
            rect(640, 400, 640, 362)
        );
        assert_eq!(
            snap_rect(zone, Snap::Corner(Corner { up: true, left: true }), 10),
            rect(10, 48, 620, 342)
        );
        assert_eq!(
            percent_rect(zone, 50.0, 0.0, 50.0, 100.0),
            rect(640, 38, 640, 724)
        );
    }

    #[test]
    fn combined_snap() {
        let q = |up, left| Snap::Corner(Corner { up, left });
        let c = |t: Tiling, d| Snap::combine(&t, d);
        // Libre ou maximisée: le bord demandé
        assert_eq!(c(Tiling::None, Edge::Left), Snap::Edge(Edge::Left));
        assert_eq!(c(Tiling::Maximized(Axis::Both), Edge::Up), Snap::Edge(Edge::Up));
        // Moitié puis direction perpendiculaire: quart
        assert_eq!(c(Tiling::Edge(Edge::Left), Edge::Up), q(true, true));
        assert_eq!(c(Tiling::Edge(Edge::Down), Edge::Right), q(false, false));
        assert_eq!(c(Tiling::Edge(Edge::Up), Edge::Left), q(true, true));
        // Moitié puis direction opposée: l'autre moitié
        assert_eq!(c(Tiling::Edge(Edge::Left), Edge::Right), Snap::Edge(Edge::Right));
        // Quart: la direction remplace la composante de son axe
        assert_eq!(
            c(Tiling::Corner(Corner { up: true, left: true }), Edge::Down),
            q(false, true)
        );
        assert_eq!(
            c(Tiling::Corner(Corner { up: true, left: true }), Edge::Right),
            q(true, false)
        );
        assert_eq!(
            c(Tiling::Corner(Corner { up: true, left: true }), Edge::Up),
            q(true, true)
        );
        assert_eq!(
            c(Tiling::Corner(Corner { up: true, left: true }), Edge::Center),
            Snap::Edge(Edge::Center)
        );
    }

    #[test]
    fn resistance() {
        let zone = rect(0, 0, 1000, 800);
        let at = |x, y| Point::<i32, Logical>::from((x, y));
        // Près du bord gauche mais à l'intérieur: libre, pas d'aimant
        assert_eq!(
            resist(rect(12, 100, 300, 200), at(30, 100), zone, 20, &[], 0),
            at(12, 100)
        );
        // Franchit le bord gauche de moins que la force: retenu au bord
        assert_eq!(
            resist(rect(-12, 100, 300, 200), at(5, 100), zone, 20, &[], 0),
            at(0, 100)
        );
        // Au-delà de la force: passe
        assert_eq!(
            resist(rect(-25, 100, 300, 200), at(0, 100), zone, 20, &[], 0),
            at(-25, 100)
        );
        // Déjà dehors: revient librement
        assert_eq!(
            resist(rect(-12, 100, 300, 200), at(-25, 100), zone, 20, &[], 0),
            at(-12, 100)
        );
        // Bords droit et bas
        assert_eq!(
            resist(rect(710, 610, 300, 200), at(700, 600), zone, 20, &[], 0),
            at(700, 600)
        );
        // Force énorme (rc.xml repris d'Openbox): la vue reste dans l'écran
        // et se déplace librement à l'intérieur
        assert_eq!(
            resist(rect(-500, -90, 300, 200), at(0, 0), zone, 10000, &[], 0),
            at(0, 0)
        );
        assert_eq!(
            resist(rect(350, 240, 300, 200), at(0, 0), zone, 10000, &[], 0),
            at(350, 240)
        );
        // Bord d'une autre vue en face: retenu en y entrant
        let other = rect(500, 100, 200, 200);
        assert_eq!(
            resist(rect(210, 150, 300, 100), at(195, 150), zone, 20, &[other], 20),
            at(200, 150)
        );
        // Collée à l'autre vue: s'en éloigne librement, même avec une force
        // énorme
        assert_eq!(
            resist(rect(100, 150, 300, 100), at(200, 150), zone, 20, &[other], 10000),
            at(100, 150)
        );
        // Pas en face: libre
        assert_eq!(
            resist(rect(210, 400, 300, 100), at(195, 400), zone, 20, &[other], 20),
            at(210, 400)
        );
    }

    #[test]
    fn titre_attrapable() {
        // Un écran, waybar de 40 px en haut
        let one = [(rect(0, 0, 1920, 1080), rect(0, 40, 1920, 1040))];
        // Dans la zone utile: libre
        assert_eq!(title_stop(300, 30, 500, &one), 300);
        // Sous la barre, ou au-dessus de l'écran: ramené sous la barre
        assert_eq!(title_stop(12, 30, 500, &one), 40);
        assert_eq!(title_stop(-400, 30, 500, &one), 40);
        // Titre sorti par le bas: gardé entier dans la zone
        assert_eq!(title_stop(1075, 30, 500, &one), 1050);
        assert_eq!(title_stop(1500, 30, 500, &one), 1050);
        // Barre en bas
        let low = [(rect(0, 0, 1920, 1080), rect(0, 0, 1920, 1040))];
        assert_eq!(title_stop(1030, 30, 500, &low), 1010);
        assert_eq!(title_stop(0, 30, 500, &low), 0);
        // Deux écrans l'un sur l'autre, une barre en haut de chacun: le
        // titre saute par-dessus la barre de celui du bas
        let two = [
            (rect(0, -1080, 1920, 1080), rect(0, -1040, 1920, 1040)),
            (rect(0, 0, 1920, 1080), rect(0, 40, 1920, 1040)),
        ];
        assert_eq!(title_stop(20, 30, 500, &two), 40);
        assert_eq!(title_stop(-5, 30, 500, &two), -30);
        assert_eq!(title_stop(-600, 30, 500, &two), -600);
        assert_eq!(title_stop(-1070, 30, 500, &two), -1040);
        // Écran à côté, sans barre: rien ne retient en face de lui
        let side = [
            (rect(0, 0, 1920, 1080), rect(0, 40, 1920, 1040)),
            (rect(1920, 0, 1920, 1080), rect(1920, 0, 1920, 1080)),
        ];
        assert_eq!(title_stop(12, 30, 2500, &side), 12);
        assert_eq!(title_stop(12, 30, 500, &side), 40);
        // Aucun écran en face: inchangé
        assert_eq!(title_stop(12, 30, 5000, &side), 12);
    }

    #[test]
    fn edges_and_shrink() {
        let zone = rect(0, 0, 1000, 800);
        let f = rect(400, 300, 200, 100);
        let other = rect(100, 320, 100, 50);
        // À gauche: s'arrête contre l'autre vue, sinon au bord de la zone
        assert_eq!(edge_stop(f, zone, Edge::Left, &[other]), 200);
        assert_eq!(edge_stop(f, zone, Edge::Left, &[]), 0);
        assert_eq!(edge_stop(f, zone, Edge::Right, &[other]), 1000);
        // Vue sans recouvrement vertical: ignorée
        assert_eq!(edge_stop(f, zone, Edge::Left, &[rect(100, 0, 100, 50)]), 0);
        assert_eq!(edge_stop(f, zone, Edge::Down, &[]), 800);
        // Rétrécir par la droite: de moitié, ou jusqu'à une vue à l'intérieur
        assert_eq!(shrink_rect(f, Edge::Right, &[]), rect(400, 300, 100, 100));
        assert_eq!(
            shrink_rect(f, Edge::Right, &[rect(520, 0, 10, 10)]),
            rect(400, 300, 130, 100)
        );
        assert_eq!(shrink_rect(f, Edge::Up, &[]), rect(400, 350, 200, 50));
    }

    #[test]
    fn desktops() {
        use DesktopTarget::*;
        assert_eq!(target_desktop(&Right, 3, 0, 4, true), 0);
        assert_eq!(target_desktop(&Right, 3, 0, 4, false), 3);
        assert_eq!(target_desktop(&Left, 0, 0, 4, true), 3);
        assert_eq!(target_desktop(&Index(9), 0, 0, 4, true), 3);
        assert_eq!(target_desktop(&Last, 2, 1, 4, true), 1);
    }
}
