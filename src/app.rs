//! The Mackup user interface (egui).
//!
//! Layout: a docked sidebar (filters), header (device, tabs, status, settings) and footer
//! (counts and export actions) around a scrollable viewer. All panels are always visible.
//! Colours, radii, gaps, fonts and scale come from [`Settings`].

use std::collections::{BTreeMap, HashMap, HashSet};
use std::f32::consts::TAU;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use eframe::egui::{
    self, Align, Align2, Button, Color32, CornerRadius, FontId, Frame, Id, Layout as ELayout, Margin,
    Painter, Pos2, Rect, Response, RichText, ScrollArea, Sense, Shadow, Shape, Stroke, StrokeKind, TextStyle,
    TextureHandle, TextureOptions, Ui, pos2, vec2,
};

use chrono::Datelike;

use crate::export::{self, Format, Job, Layout, Progress};
use crate::model::{DateKey, GroupBy, Item, Kind, human_size};
use crate::settings::{
    self, ACCENT_PRESETS, DARK_LEVELS, LIGHT_LEVELS, Palette, Settings, ThemeMode, bold, bold_family,
};
use crate::workers::{BrowseMsg, DeviceWatcher, ScanMsg, Session};
use crate::source::{DeviceInfo, Protocol};
use crate::viewer::{ViewMsg, ViewReq};

const SIDEBAR_W: f32 = 300.0;

// ---------------------------------------------------------------------------------------
// Theme

fn apply_style(ctx: &egui::Context, pal: &Palette, st: &Settings) {
    ctx.set_theme(if pal.dark { egui::ThemePreference::Dark } else { egui::ThemePreference::Light });
    let fs = st.font_size;
    ctx.all_styles_mut(|style| {
        style.text_styles.insert(TextStyle::Body, FontId::proportional(fs));
        style.text_styles.insert(TextStyle::Button, FontId::proportional(fs));
        style.text_styles.insert(TextStyle::Small, FontId::proportional(fs * 0.85));
        style.text_styles.insert(TextStyle::Heading, bold(fs * 1.7));
        style.text_styles.insert(TextStyle::Monospace, FontId::monospace(fs * 0.95));

        let v = &mut style.visuals;
        v.dark_mode = pal.dark;
        v.override_text_color = Some(pal.fg);
        v.panel_fill = pal.bg;
        v.window_fill = pal.panel;
        v.window_stroke = Stroke::new(1.0, pal.border);
        v.window_shadow = Shadow { offset: [0, 10], blur: 30, spread: 0, color: pal.shadow };
        v.popup_shadow = Shadow { offset: [0, 6], blur: 16, spread: 0, color: pal.shadow };
        v.window_corner_radius = CornerRadius::same(st.r_ctrl() + 4);
        v.menu_corner_radius = CornerRadius::same(st.r_ctrl());
        v.faint_bg_color = pal.tile;
        v.extreme_bg_color = pal.control;
        v.hyperlink_color = pal.accent_text;
        v.selection.bg_fill = pal.accent;
        v.selection.stroke = Stroke::new(1.0, Color32::WHITE);
        let w = &mut v.widgets;
        for (wv, fill, stroke) in [
            (&mut w.noninteractive, pal.panel, Stroke::NONE),
            (&mut w.inactive, pal.control, Stroke::new(1.0, pal.border)),
            (&mut w.hovered, pal.raised, Stroke::new(1.0, pal.border)),
            (&mut w.active, pal.accent, Stroke::NONE),
            (&mut w.open, pal.raised, Stroke::new(1.0, pal.border)),
        ] {
            wv.bg_fill = fill;
            wv.weak_bg_fill = fill;
            wv.bg_stroke = stroke;
            wv.corner_radius = CornerRadius::same(st.r_ctrl());
            wv.fg_stroke = Stroke::new(1.5, pal.fg);
            wv.expansion = 0.0;
        }
        w.noninteractive.fg_stroke = Stroke::new(1.0, pal.muted);
        w.active.fg_stroke = Stroke::new(1.5, Color32::WHITE);
        style.spacing.item_spacing = vec2(8.0, 8.0);
        style.spacing.button_padding = vec2(14.0, 6.0);
        style.spacing.interact_size.y = 30.0;
        style.spacing.slider_rail_height = 6.0;
    });
}

/// A docked panel: rounded, with a hairline border and a soft shadow.
fn card(pal: &Palette, radius: u8, margin: Margin) -> Frame {
    Frame::new()
        .fill(pal.panel)
        .corner_radius(CornerRadius::same(radius))
        .stroke(Stroke::new(1.0, pal.border))
        .inner_margin(margin)
        .shadow(Shadow { offset: [0, 8], blur: 24, spread: 0, color: pal.shadow })
}

/// A dialog card: lifted off the dimmed app with a large, soft drop shadow.
fn modal_card(pal: &Palette, radius: u8) -> Frame {
    card(pal, radius, Margin::same(24)).shadow(Shadow {
        offset: [0, 24],
        blur: 90,
        spread: 10,
        color: Color32::from_black_alpha(if pal.dark { 255 } else { 110 }),
    })
}

fn section_label(ui: &mut Ui, pal: &Palette, st: &Settings, text: &str) {
    ui.label(RichText::new(text.to_uppercase()).font(bold(st.font_size * 0.82)).color(pal.muted));
}

/// A minimal flat slider: a thin track, the accent fill up to a vertical bar handle, and a
/// clear gap after the handle before the unfilled track. Drag or click to set; arrow keys
/// step it when focused.
fn flat_slider(ui: &mut Ui, pal: &Palette, value: &mut f32, range: std::ops::RangeInclusive<f32>, step: f32, width: f32) -> Response {
    const TRACK: f32 = 4.0;
    const BAR_W: f32 = 4.0;
    const GAP: f32 = 5.0;
    let (lo, hi) = (*range.start(), *range.end());
    let (rect, mut resp) = ui.allocate_exact_size(vec2(width.max(40.0), 22.0), Sense::click_and_drag());
    let (x0, x1) = (rect.left() + BAR_W / 2.0, rect.right() - BAR_W / 2.0);

    let snap = |v: f32| (((v - lo) / step).round() * step + lo).clamp(lo, hi);
    let mut new = *value;
    if let Some(p) = resp.interact_pointer_pos() {
        let t = ((p.x - x0) / (x1 - x0)).clamp(0.0, 1.0);
        new = snap(lo + t * (hi - lo));
    }
    if resp.has_focus() {
        let (l, r) = ui.input(|i| (i.key_pressed(egui::Key::ArrowLeft), i.key_pressed(egui::Key::ArrowRight)));
        if l {
            new = snap(new - step);
        }
        if r {
            new = snap(new + step);
        }
    }
    if new != *value {
        *value = new;
        resp.mark_changed();
    }

    if ui.is_rect_visible(rect) {
        let t = ((*value - lo) / (hi - lo)).clamp(0.0, 1.0);
        let hx = x0 + t * (x1 - x0);
        let cy = rect.center().y;
        let p = ui.painter();
        let active = resp.hovered() || resp.dragged() || resp.has_focus();
        // Filled part, flush with the bar (drawn underneath it).
        let fill_end = hx;
        if fill_end > rect.left() {
            p.rect_filled(
                Rect::from_min_max(pos2(rect.left(), cy - TRACK / 2.0), pos2(fill_end, cy + TRACK / 2.0)),
                CornerRadius::same(2),
                pal.accent,
            );
        }
        // Unfilled part, after a transparent gap.
        let rest = hx + BAR_W / 2.0 + GAP;
        if rest < rect.right() {
            p.rect_filled(
                Rect::from_min_max(pos2(rest, cy - TRACK / 2.0), pos2(rect.right(), cy + TRACK / 2.0)),
                CornerRadius::same(2),
                pal.raised,
            );
        }
        // The handle: a vertical bar.
        let h = if active { 20.0 } else { 16.0 };
        p.rect_filled(Rect::from_center_size(pos2(hx, cy), vec2(BAR_W, h)), CornerRadius::same(2), pal.accent);
    }
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// A flat slider with its value shown to the right, for the settings dialog.
fn slider_row(
    ui: &mut Ui,
    pal: &Palette,
    value: &mut f32,
    range: std::ops::RangeInclusive<f32>,
    step: f32,
    fmt: impl Fn(f32) -> String,
) -> Response {
    ui.horizontal(|ui| {
        let r = flat_slider(ui, pal, value, range, step, 200.0);
        ui.add_space(6.0);
        ui.label(RichText::new(fmt(*value)).color(pal.muted));
        r
    })
    .inner
}

fn soft_button(pal: &Palette, st: &Settings, text: &str) -> Button<'static> {
    Button::new(RichText::new(text.to_string()).color(pal.fg).family(bold_family()))
        .fill(pal.control)
        .stroke(Stroke::new(1.0, pal.border))
        .corner_radius(CornerRadius::same(st.r_ctrl()))
        .min_size(vec2(0.0, 38.0))
}

/// A primary (accent) or secondary action button with hover, press and disabled states.
fn action_button(ui: &mut Ui, pal: &Palette, st: &Settings, text: &str, primary: bool, enabled: bool) -> Response {
    let g = ui.painter().layout_no_wrap(text.to_string(), bold(st.font_size), Color32::WHITE);
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let (rect, resp) = ui.allocate_exact_size(vec2(g.size().x + 36.0, 40.0), sense);
    let (hovered, pressed) = (enabled && resp.hovered(), enabled && resp.is_pointer_button_down_on());
    let (fill, text_col, stroke) = if primary {
        let fill = if pressed {
            pal.accent.lerp_to_gamma(Color32::BLACK, 0.15)
        } else if hovered {
            pal.accent.lerp_to_gamma(Color32::WHITE, 0.14)
        } else {
            pal.accent
        };
        (fill, Color32::WHITE, Stroke::NONE)
    } else {
        let fill = if pressed {
            pal.hover
        } else if hovered {
            pal.raised
        } else {
            pal.control
        };
        let border = if hovered { pal.accent.gamma_multiply(0.7) } else { pal.border };
        (fill, pal.fg, Stroke::new(1.0, border))
    };
    let alpha = if enabled { 1.0 } else { 0.4 };
    let p = ui.painter();
    p.rect(rect, CornerRadius::same(st.r_ctrl()), fill.gamma_multiply(alpha), stroke, StrokeKind::Inside);
    let pos = rect.center() - g.size() / 2.0 + vec2(0.0, if pressed { 1.0 } else { 0.0 });
    p.galley_with_override_text_color(pos, g, text_col.gamma_multiply(alpha));
    if enabled { resp.on_hover_cursor(egui::CursorIcon::PointingHand) } else { resp }
}

fn accent_button(pal: &Palette, st: &Settings, text: &str) -> Button<'static> {
    Button::new(RichText::new(text.to_string()).color(Color32::WHITE).family(bold_family()))
        .fill(pal.accent)
        .stroke(Stroke::NONE)
        .corner_radius(CornerRadius::same(st.r_ctrl()))
        .min_size(vec2(0.0, 40.0))
}

/// A segmented control. With `fill_width`, the segments share the available width.
fn segmented<T: Copy + PartialEq>(
    ui: &mut Ui,
    pal: &Palette,
    st: &Settings,
    opts: &[(T, &str)],
    cur: &mut T,
    fill_width: bool,
) -> bool {
    segmented_h(ui, pal, st, opts, cur, fill_width, 30.0)
}

/// [`segmented`] with a given segment height.
fn segmented_h<T: Copy + PartialEq>(
    ui: &mut Ui,
    pal: &Palette,
    st: &Settings,
    opts: &[(T, &str)],
    cur: &mut T,
    fill_width: bool,
    h: f32,
) -> bool {
    let mut changed = false;
    let r = st.r_seg();
    // Measure before the well's 4 px margin, so the control never grows its parent.
    let outer = ui.available_width() - 8.0;
    Frame::new()
        .fill(pal.well)
        .corner_radius(CornerRadius::same(r.saturating_add(4)))
        .inner_margin(Margin::same(4))
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            // Short segments (the header) get less vertical padding so the text fits `h`.
            ui.spacing_mut().button_padding = vec2(10.0, if h < 30.0 { 1.0 } else { 4.0 });
            ui.spacing_mut().interact_size.y = h;
            ui.horizontal(|ui| {
                let n = opts.len() as f32;
                let w = if fill_width { ((outer - 4.0 * (n - 1.0)) / n).floor() } else { 0.0 };
                for (v, label) in opts {
                    let on = *cur == *v;
                    let size = st.font_size * 0.95;
                    let text = if on {
                        RichText::new(*label).color(pal.fg).family(bold_family()).size(size)
                    } else {
                        RichText::new(*label).color(pal.muted).size(size)
                    };
                    let b = Button::new(text)
                        .fill(if on { pal.raised } else { Color32::TRANSPARENT })
                        .min_size(vec2(w, h))
                        .stroke(Stroke::NONE)
                        .corner_radius(CornerRadius::same(r));
                    if ui.add(b).clicked() && !on {
                        *cur = *v;
                        changed = true;
                    }
                }
            });
        });
    changed
}

/// A segmented control whose segments carry an icon before the label. Built for a
/// right-to-left layout: `opts` are listed right to left.
fn icon_segmented<T: Copy + PartialEq>(ui: &mut Ui, pal: &Palette, st: &Settings, opts: &[(T, Icon, &str)], cur: &mut T) -> bool {
    let mut changed = false;
    let r = st.r_seg();
    Frame::new()
        .fill(pal.well)
        .corner_radius(CornerRadius::same(r.saturating_add(4)))
        .inner_margin(Margin::same(4))
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            for (v, icon, label) in opts {
                let on = *cur == *v;
                let font = if on { bold(st.font_size * 0.95) } else { FontId::proportional(st.font_size * 0.95) };
                let col = if on { pal.fg } else { pal.muted };
                let g = ui.painter().layout_no_wrap(label.to_string(), font, col);
                let (rect, resp) = ui.allocate_exact_size(vec2(12.0 + 14.0 + 8.0 + g.size().x + 14.0, BAR_H - 8.0), Sense::click());
                let p = ui.painter();
                if on {
                    p.rect_filled(rect, CornerRadius::same(r), pal.raised);
                } else if resp.hovered() {
                    p.rect_filled(rect, CornerRadius::same(r), pal.hover);
                }
                paint_icon(p, *icon, pos2(rect.left() + 19.0, rect.center().y), col);
                p.galley(pos2(rect.left() + 34.0, rect.center().y - g.size().y / 2.0), g, col);
                if resp.clicked() && !on {
                    *cur = *v;
                    changed = true;
                }
            }
        });
    changed
}

#[derive(Clone, Copy)]
enum Icon {
    Refresh,
    Gear,
    Phone,
    /// 3×3 small squares.
    GridSmall,
    /// 2×2 squares.
    GridLarge,
    /// Arrows pointing out: hide the sidebar.
    Expand,
    /// Arrows pointing in: show the sidebar again.
    Shrink,
}

fn paint_icon(p: &Painter, icon: Icon, c: Pos2, col: Color32) {
    match icon {
        Icon::Refresh => {
            let r = 7.0;
            let (a0, a1) = (0.7_f32, TAU - 0.5);
            let pts: Vec<Pos2> = (0..=24)
                .map(|i| {
                    let a = a0 + (a1 - a0) * i as f32 / 24.0;
                    c + vec2(a.cos(), a.sin()) * r
                })
                .collect();
            let end = *pts.last().unwrap();
            p.add(Shape::line(pts, Stroke::new(1.8, col)));
            let tangent = vec2(-a1.sin(), a1.cos());
            let normal = vec2(a1.cos(), a1.sin());
            p.add(Shape::convex_polygon(
                vec![end + tangent * 4.5, end - normal * 3.5, end + normal * 3.5],
                col,
                Stroke::NONE,
            ));
        }
        Icon::Gear => {
            p.circle_stroke(c, 2.3, Stroke::new(1.5, col));
            p.circle_stroke(c, 5.4, Stroke::new(1.5, col));
            for i in 0..8 {
                let a = i as f32 * TAU / 8.0;
                let d = vec2(a.cos(), a.sin());
                p.line_segment([c + d * 5.4, c + d * 7.8], Stroke::new(2.3, col));
            }
        }
        Icon::Phone => {
            let r = Rect::from_center_size(c, vec2(9.0, 14.0));
            p.rect_stroke(r, CornerRadius::same(2), Stroke::new(1.4, col), StrokeKind::Inside);
            p.line_segment([pos2(c.x - 1.5, r.bottom() - 2.6), pos2(c.x + 1.5, r.bottom() - 2.6)], Stroke::new(1.2, col));
        }
        Icon::GridSmall | Icon::GridLarge => {
            let (n, cell, gap) = if matches!(icon, Icon::GridSmall) { (3, 3.2, 1.6) } else { (2, 5.0, 2.0) };
            let total = n as f32 * cell + (n - 1) as f32 * gap;
            let o = c - vec2(total, total) / 2.0;
            for i in 0..n {
                for j in 0..n {
                    let min = o + vec2(i as f32, j as f32) * (cell + gap);
                    p.rect_stroke(
                        Rect::from_min_size(min, vec2(cell, cell)),
                        CornerRadius::same(1),
                        Stroke::new(1.2, col),
                        StrokeKind::Inside,
                    );
                }
            }
        }
        Icon::Expand | Icon::Shrink => {
            let s = Stroke::new(1.6, col);
            for d in [vec2(1.0, -1.0), vec2(-1.0, 1.0)] {
                // Outward: the arrow head sits at the corner; inward: near the centre.
                let (tip, tail) = if matches!(icon, Icon::Expand) { (c + d * 6.0, c + d * 1.5) } else { (c + d * 1.5, c + d * 6.0) };
                p.line_segment([tail, tip], s);
                let back = (tail - tip).normalized() * 4.0;
                p.line_segment([tip, tip + vec2(back.x, 0.0)], s);
                p.line_segment([tip, tip + vec2(0.0, back.y)], s);
            }
        }
    }
}

/// Height of the controls in the header bar.
const BAR_H: f32 = 32.0;

fn icon_button(ui: &mut Ui, pal: &Palette, st: &Settings, icon: Icon, tip: &str) -> Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(BAR_H, BAR_H), Sense::click());
    let fill = if resp.hovered() { pal.raised } else { pal.control };
    let p = ui.painter();
    p.rect(rect, CornerRadius::same(st.r_ctrl()), fill, Stroke::new(1.0, pal.border), StrokeKind::Inside);
    paint_icon(p, icon, rect.center(), pal.fg);
    resp.on_hover_text(tip)
}

fn paint_chevron(p: &Painter, c: Pos2, open: bool, col: Color32) {
    let pts = if open {
        vec![c + vec2(-4.0, -2.0), c + vec2(0.0, 2.0), c + vec2(4.0, -2.0)]
    } else {
        vec![c + vec2(-2.0, -4.0), c + vec2(2.0, 0.0), c + vec2(-2.0, 4.0)]
    };
    p.add(Shape::line(pts, Stroke::new(1.8, col)));
}

fn paint_check(p: &Painter, c: Pos2, col: Color32) {
    p.add(Shape::line(vec![c + vec2(-4.0, 0.0), c + vec2(-1.0, 3.0), c + vec2(4.5, -3.0)], Stroke::new(2.2, col)));
}

/// One row of a sidebar list. Returns (row clicked, chevron clicked).
#[allow(clippy::too_many_arguments)]
fn list_row(
    ui: &mut Ui,
    pal: &Palette,
    st: &Settings,
    id: Id,
    indent: f32,
    chevron: Option<bool>,
    label: &str,
    count: Option<String>,
    selected: bool,
) -> (bool, bool) {
    let h = (st.font_size * 2.4).max(30.0);
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), h), Sense::click());
    let chev_rect = Rect::from_min_size(rect.min + vec2(indent + 2.0, 0.0), vec2(24.0, h));
    let chev = chevron.map(|_| ui.interact(chev_rect, id.with("chev"), Sense::click()));
    let hovered = resp.hovered() || chev.as_ref().is_some_and(|c| c.hovered());
    let p = ui.painter();
    let fill = if selected {
        pal.accent
    } else if hovered {
        pal.hover
    } else {
        Color32::TRANSPARENT
    };
    p.rect_filled(rect, CornerRadius::same(st.r_ctrl()), fill);
    let (col, mcol) = if selected { (Color32::WHITE, Color32::from_white_alpha(210)) } else { (pal.fg, pal.muted) };
    if let Some(open) = chevron {
        paint_chevron(p, chev_rect.center(), open, mcol);
    }
    let text_x = rect.left() + indent + if chevron.is_some() { 30.0 } else { 12.0 };
    let font = if selected { bold(st.font_size) } else { FontId::proportional(st.font_size) };
    p.text(pos2(text_x, rect.center().y), Align2::LEFT_CENTER, label, font, col);
    if let Some(n) = count {
        let f = FontId::proportional(st.font_size * 0.85);
        if selected {
            let g = p.layout_no_wrap(n.clone(), f.clone(), col);
            let pill = Rect::from_center_size(
                pos2(rect.right() - 12.0 - g.size().x / 2.0 - 4.0, rect.center().y),
                g.size() + vec2(16.0, 6.0),
            );
            // Follows the Border radius setting, like the item-count pill next to the title.
            p.rect_filled(pill, CornerRadius::same(st.r_ctrl()), Color32::from_white_alpha(56));
        }
        p.text(pos2(rect.right() - 16.0, rect.center().y), Align2::RIGHT_CENTER, n, f, mcol);
    }
    let chev_clicked = chev.is_some_and(|c| c.clicked());
    (resp.clicked() && !chev_clicked, chev_clicked)
}

/// Which protocol the connected device is read over. AFC is the fast, direct path; WPD is
/// shown in amber when an iPhone had to fall back to it.
fn protocol_badge(ui: &mut Ui, pal: &Palette, st: &Settings, d: &DeviceInfo) {
    let fallback = d.proto == Protocol::Wpd && d.is_apple();
    let (fg, bg, text) = match d.proto {
        Protocol::Afc => (pal.accent_text, pal.accent_soft, "AFC"),
        Protocol::Wpd if fallback => (pal.warn, pal.warn.gamma_multiply(0.16), "WPD"),
        Protocol::Wpd => (pal.muted, pal.control, "WPD"),
    };
    let font = bold(st.font_size * 0.88);
    let g = ui.painter().layout_no_wrap(text.to_string(), font, fg);
    let (rect, r) = ui.allocate_exact_size(vec2(g.size().x + 34.0, BAR_H), Sense::hover());
    let p = ui.painter();
    p.rect(rect, CornerRadius::same(st.r_ctrl()), bg, Stroke::new(1.0, pal.border), StrokeKind::Inside);
    p.circle_filled(pos2(rect.left() + 13.0, rect.center().y), 3.5, fg);
    p.galley(pos2(rect.left() + 22.0, rect.center().y - g.size().y / 2.0), g, fg);
    let mut tip = format!("Protocol: {}
{}", d.proto.short(), d.proto.describe());
    if let Some(n) = &d.note {
        tip.push_str(&format!("

Why not AFC: {n}"));
    }
    r.on_hover_text(tip);
}

/// A round, translucent button for the dark viewer, with an icon painted by `icon`.
fn round_button(ui: &mut Ui, r: Rect, id: &str, tip: &str, icon: impl FnOnce(&Painter, Pos2, Color32)) -> bool {
    let resp = ui.interact(r, Id::unique(id), Sense::click());
    let fill = if resp.is_pointer_button_down_on() {
        Color32::from_white_alpha(70)
    } else if resp.hovered() {
        Color32::from_white_alpha(46)
    } else {
        Color32::from_white_alpha(22)
    };
    let p = ui.painter();
    p.circle_filled(r.center(), r.width() / 2.0, fill);
    icon(p, r.center(), Color32::from_gray(240));
    resp.on_hover_cursor(egui::CursorIcon::PointingHand).on_hover_text(tip).clicked()
}

/// An on/off switch.
fn toggle_switch(ui: &mut Ui, pal: &Palette, on: bool) -> Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(40.0, 22.0), Sense::click());
    let t = ui.ctx().animate_bool_with_time(resp.id, on, 0.12);
    let track = if on { pal.accent } else { pal.raised };
    let track = if resp.hovered() { track.lerp_to_gamma(Color32::WHITE, 0.08) } else { track };
    let p = ui.painter();
    p.rect(rect, CornerRadius::same(11), track, Stroke::new(1.0, if on { Color32::TRANSPARENT } else { pal.border }), StrokeKind::Inside);
    let x = egui::lerp(rect.left() + 11.0..=rect.right() - 11.0, t);
    p.circle_filled(pos2(x, rect.center().y), 8.0, if on { Color32::WHITE } else { pal.fg });
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

#[derive(Clone, Copy)]
enum CardIcon {
    Zip,
    Files,
    Calendar,
    Flat,
    Tree,
    Folder,
}

/// Small line icons for the export dialog's cards (about 24 px).
fn paint_card_icon(p: &Painter, icon: CardIcon, c: Pos2, col: Color32) {
    let s = Stroke::new(1.6, col);
    let r = |x0: f32, y0: f32, x1: f32, y1: f32| Rect::from_min_max(c + vec2(x0, y0), c + vec2(x1, y1));
    let cr = CornerRadius::same(2);
    match icon {
        CardIcon::Zip => {
            p.rect_stroke(r(-8.0, -10.0, 8.0, 10.0), cr, s, StrokeKind::Middle);
            // Zipper teeth down the middle, then the pull tab.
            for i in 0..4 {
                let y = -8.0 + i as f32 * 3.0;
                let dx = if i % 2 == 0 { -1.5 } else { 1.5 };
                p.line_segment([c + vec2(dx - 1.0, y), c + vec2(dx + 1.0, y)], s);
            }
            p.rect_stroke(r(-2.5, 3.0, 2.5, 7.5), CornerRadius::same(1), s, StrokeKind::Middle);
        }
        CardIcon::Files => {
            p.rect_stroke(r(-5.0, -10.0, 9.0, 7.0), cr, s, StrokeKind::Middle);
            p.line_segment([c + vec2(-9.0, -6.0), c + vec2(-9.0, 11.0)], s);
            p.line_segment([c + vec2(-9.0, 11.0), c + vec2(5.0, 11.0)], s);
            p.line_segment([c + vec2(-2.0, -4.0), c + vec2(6.0, -4.0)], s);
            p.line_segment([c + vec2(-2.0, 0.0), c + vec2(6.0, 0.0)], s);
        }
        CardIcon::Calendar => {
            p.rect_stroke(r(-9.0, -7.0, 9.0, 9.0), cr, s, StrokeKind::Middle);
            p.line_segment([c + vec2(-9.0, -2.5), c + vec2(9.0, -2.5)], s);
            p.line_segment([c + vec2(-4.5, -10.0), c + vec2(-4.5, -5.0)], s);
            p.line_segment([c + vec2(4.5, -10.0), c + vec2(4.5, -5.0)], s);
            for (x, y) in [(-4.5, 1.5), (0.0, 1.5), (4.5, 1.5), (-4.5, 5.5), (0.0, 5.5)] {
                p.circle_filled(c + vec2(x, y), 1.1, col);
            }
        }
        CardIcon::Flat => {
            for i in 0..4 {
                let y = -7.5 + i as f32 * 5.0;
                p.rect_stroke(r(-9.0, y - 1.5, -6.0, y + 1.5), CornerRadius::same(1), s, StrokeKind::Middle);
                p.line_segment([c + vec2(-3.0, y), c + vec2(9.0, y)], s);
            }
        }
        CardIcon::Tree => {
            p.rect_stroke(r(-9.0, -10.0, -3.0, -5.0), CornerRadius::same(1), s, StrokeKind::Middle);
            p.line_segment([c + vec2(-6.0, -5.0), c + vec2(-6.0, 7.5)], s);
            for y in [-0.5, 7.5] {
                p.line_segment([c + vec2(-6.0, y), c + vec2(-1.0, y)], s);
                p.rect_stroke(r(-1.0, y - 2.5, 9.0, y + 2.5), CornerRadius::same(1), s, StrokeKind::Middle);
            }
        }
        CardIcon::Folder => {
            p.add(Shape::line(
                vec![
                    c + vec2(-10.0, -7.0),
                    c + vec2(-3.0, -7.0),
                    c + vec2(-1.0, -4.5),
                    c + vec2(10.0, -4.5),
                    c + vec2(10.0, 8.0),
                    c + vec2(-10.0, 8.0),
                    c + vec2(-10.0, -7.0),
                ],
                s,
            ));
            p.line_segment([c + vec2(-10.0, -1.5), c + vec2(10.0, -1.5)], s);
        }
    }
}

/// A row of equal-width option cards (icon, title, description); the selected one has an
/// accent border, a tint and a check. Returns the option clicked, if any.
fn option_cards<T: Copy + PartialEq>(
    ui: &mut Ui,
    pal: &Palette,
    st: &Settings,
    opts: &[(T, CardIcon, &str, &str)],
    cur: T,
) -> Option<T> {
    let fs = st.font_size;
    let gap = 10.0;
    let n = opts.len() as f32;
    let w = ((ui.available_width() - gap * (n - 1.0)) / n).floor();
    let pad = 14.0;
    // One height for the row: the tallest description decides.
    let desc_h = opts
        .iter()
        .map(|(.., d)| ui.painter().layout(d.to_string(), FontId::proportional(fs * 0.86), pal.muted, w - 2.0 * pad).size().y)
        .fold(0.0, f32::max);
    let h = pad + 26.0 + 10.0 + fs * 1.3 + 4.0 + desc_h + pad;
    let mut picked = None;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = gap;
        for (v, icon, title, desc) in opts {
            let (rect, resp) = ui.allocate_exact_size(vec2(w, h), Sense::click());
            let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
            let on = *v == cur;
            let (fill, stroke) = if on {
                (pal.accent_soft, Stroke::new(2.0, pal.accent))
            } else if resp.hovered() {
                (pal.raised, Stroke::new(1.0, pal.accent.gamma_multiply(0.6)))
            } else {
                (pal.control, Stroke::new(1.0, pal.border))
            };
            let p = ui.painter();
            p.rect(rect, CornerRadius::same(st.r_ctrl()), fill, stroke, StrokeKind::Inside);
            // Icon in a small rounded square.
            let ib = Rect::from_min_size(rect.min + vec2(pad, pad), vec2(30.0, 30.0));
            p.rect_filled(ib, CornerRadius::same(st.r_ctrl().saturating_sub(2)), if on { pal.accent.gamma_multiply(0.25) } else { pal.well });
            paint_card_icon(p, *icon, ib.center(), if on { pal.accent_text } else { pal.muted });
            // Check badge, top right.
            let bc = pos2(rect.right() - pad - 9.0, rect.top() + pad + 9.0);
            if on {
                p.circle_filled(bc, 10.0, pal.accent);
                paint_check(p, bc, Color32::WHITE);
            } else {
                p.circle_stroke(bc, 9.0, Stroke::new(1.5, pal.border));
            }
            let ty = ib.bottom() + 10.0;
            p.text(pos2(rect.left() + pad, ty), Align2::LEFT_TOP, *title, bold(fs * 1.02), pal.fg);
            let g = p.layout(desc.to_string(), FontId::proportional(fs * 0.86), pal.muted, w - 2.0 * pad);
            p.galley(pos2(rect.left() + pad, ty + fs * 1.3 + 4.0), g, pal.muted);
            if resp.clicked() && !on {
                picked = Some(*v);
            }
        }
    });
    picked
}

/// The footer's "Clear selection": a small red-tinted button with an ✕, shown next to the count.
fn clear_button(ui: &mut Ui, pal: &Palette, st: &Settings) -> bool {
    ui.add_space(6.0);
    let fs = st.font_size * 0.92;
    let g = ui.painter().layout_no_wrap("Clear selection".into(), FontId::proportional(fs), pal.fg);
    let (rect, resp) = ui.allocate_exact_size(vec2(12.0 + 10.0 + 8.0 + g.size().x + 12.0, 30.0), Sense::click());
    let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
    // Error-themed: a red tint that deepens on hover.
    let col = pal.danger;
    let (fill, edge) = if resp.hovered() { (col.gamma_multiply(0.24), col.gamma_multiply(0.7)) } else { (col.gamma_multiply(0.12), col.gamma_multiply(0.4)) };
    let p = ui.painter();
    p.rect(rect, CornerRadius::same(st.r_ctrl()), fill, Stroke::new(1.0, edge), StrokeKind::Inside);
    let c = pos2(rect.left() + 17.0, rect.center().y);
    let s = Stroke::new(1.5, col);
    p.line_segment([c + vec2(-4.0, -4.0), c + vec2(4.0, 4.0)], s);
    p.line_segment([c + vec2(-4.0, 4.0), c + vec2(4.0, -4.0)], s);
    p.galley_with_override_text_color(pos2(rect.left() + 30.0, rect.center().y - g.size().y / 2.0), g, col);
    resp.clicked()
}

fn thousands(n: usize) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

// ---------------------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Photos,
    Files,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum KindFilter {
    All,
    Photos,
    Videos,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DateFilter {
    All,
    On(DateKey),
    Undated,
}

enum ScanState {
    Idle,
    Scanning { folders: usize },
    Done,
    Error(String),
}

enum Thumb {
    Requested,
    Ready(TextureHandle, u64),
    Failed,
}

#[derive(Clone, Copy, PartialEq)]
enum SettingsTab {
    Appearance,
    Text,
    Export,
}

/// The full-size viewer: one photo or video, opened by double-clicking a tile.
struct Viewer {
    /// The item shown. Its position is looked up in the current view each frame, so the
    /// arrows follow whatever filters and grouping are active.
    id: String,
    /// The decoded photo and its full resolution.
    image: Option<(TextureHandle, [u32; 2])>,
    /// Bytes read so far / total, while loading.
    loading: Option<(u64, u64)>,
    error: Option<String>,
    /// For videos: shown after the file was handed to the default player.
    note: Option<String>,
}

/// Recently viewed photos, so stepping back and forth doesn't reload them.
const VIEW_CACHE: usize = 8;

/// Filtered, sorted and grouped view of the library, rebuilt only when inputs change.
#[derive(Default)]
struct View {
    /// Indices into `items`, newest first.
    order: Vec<usize>,
    /// (label, range into `order`)
    groups: Vec<(String, std::ops::Range<usize>)>,
    bytes: u64,
}

#[derive(Default)]
struct DateTree {
    years: BTreeMap<i32, BTreeMap<u32, BTreeMap<u32, usize>>>,
    undated: usize,
}

struct ExportDialog {
    title: String,
    sources: Vec<Item>,
    format: Format,
    layout: Layout,
    from_files: bool,
    dest: Option<PathBuf>,
    device: String,
    /// The ZIP file name or the originals' folder name.
    name: String,
    /// The user typed a name: keep it when switching format.
    name_edited: bool,
}

pub struct MackupApp {
    devices: Vec<DeviceInfo>,
    device_error: Option<String>,
    watcher: DeviceWatcher,
    /// When the app started: a phone that shows up in the first few seconds is connected
    /// without asking (it was plugged in before Mackup opened).
    started: std::time::Instant,
    first_list: bool,
    /// "Check again" was pressed: connect to the first device the next list has.
    connect_next: bool,
    /// A phone that was just plugged in, waiting for "Use this iPhone" or "Not now".
    prompt: Option<DeviceInfo>,
    /// Phones the user said "Not now" to; asked again once they're unplugged and back.
    declined: Vec<DeviceInfo>,
    session: Option<Session>,
    tab: Tab,

    // Appearance
    settings: Settings,
    pal: Palette,
    fonts: Vec<&'static str>,
    /// The app icon, drawn next to the name in the sidebar.
    logo: TextureHandle,
    settings_open: bool,
    settings_tab: SettingsTab,

    // Photos
    items: Vec<Item>,
    scan: ScanState,
    unreadable: Vec<String>,
    kind_filter: KindFilter,
    group_by: GroupBy,
    date_filter: DateFilter,
    expanded_years: HashSet<i32>,
    expanded_months: HashSet<(i32, u32)>,
    selected: HashSet<String>,
    anchor: Option<usize>,
    view: View,
    tree: DateTree,
    dirty: bool,
    thumbs: HashMap<String, Thumb>,
    frame_no: u64,
    viewer: Option<Viewer>,
    view_cache: Vec<(String, TextureHandle, [u32; 2])>,

    // Files
    path: Vec<Item>,
    listing: Option<Result<Vec<Item>, String>>,
    file_sel: HashMap<String, Item>,

    // Export
    dialog: Option<ExportDialog>,
    job: Option<Arc<Progress>>,
    last_dest: Option<PathBuf>,
}

fn root_item(id: &str) -> Item {
    Item { id: id.into(), parent: String::new(), name: "Device".into(), size: 0, date: None, kind: Kind::Folder }
}

impl MackupApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        crate::viewer::clear_temp();
        let settings = Settings::load();
        let pal = Palette::from(&settings);
        settings::apply_fonts(&cc.egui_ctx, &settings.font);
        apply_style(&cc.egui_ctx, &pal, &settings);
        cc.egui_ctx.set_zoom_factor(settings.ui_scale);
        let app = MackupApp {
            devices: Vec::new(),
            device_error: None,
            watcher: DeviceWatcher::start(cc.egui_ctx.clone()),
            started: std::time::Instant::now(),
            first_list: true,
            connect_next: false,
            prompt: None,
            declined: Vec::new(),
            session: None,
            tab: Tab::Photos,
            settings,
            pal,
            fonts: settings::available_fonts(),
            logo: {
                let img = image::load_from_memory(include_bytes!(concat!(env!("OUT_DIR"), "/icon-64.png")))
                    .expect("bundled logo")
                    .to_rgba8();
                let size = [img.width() as usize, img.height() as usize];
                cc.egui_ctx.load_texture("mackup-logo", egui::ColorImage::from_rgba_unmultiplied(size, img.as_raw()), TextureOptions::LINEAR)
            },
            settings_open: false,
            settings_tab: SettingsTab::Appearance,
            items: Vec::new(),
            scan: ScanState::Idle,
            unreadable: Vec::new(),
            kind_filter: KindFilter::All,
            group_by: GroupBy::Month,
            date_filter: DateFilter::All,
            expanded_years: HashSet::new(),
            expanded_months: HashSet::new(),
            selected: HashSet::new(),
            anchor: None,
            view: View::default(),
            tree: DateTree::default(),
            dirty: true,
            thumbs: HashMap::new(),
            frame_no: 0,
            viewer: None,
            view_cache: Vec::new(),
            path: vec![root_item("DEVICE")],
            listing: None,
            file_sel: HashMap::new(),
            dialog: None,
            job: None,
            last_dest: None,
        };
        // The first device list connects automatically (see `on_devices`).
        app
    }

    /// A new device list from the watcher: notice phones being unplugged or plugged in.
    fn on_devices(&mut self, list: Result<Vec<DeviceInfo>, String>, ctx: &egui::Context) {
        let list = match list {
            Ok(l) => {
                self.device_error = None;
                l
            }
            Err(e) => {
                // Enumeration hiccup: keep what's on screen.
                self.device_error = Some(e);
                return;
            }
        };
        let old = std::mem::replace(&mut self.devices, list);
        let present = |d: &DeviceInfo, l: &[DeviceInfo]| l.iter().any(|x| x.same_as(d));

        // Unplugged: forget it everywhere.
        if let Some(s) = &self.session {
            if !present(&s.device, &self.devices) {
                self.disconnect();
            }
        }
        self.declined.retain(|d| present(d, &self.devices));
        if let Some(p) = &self.prompt {
            // Gone, or still there but now readable over AFC: drop or upgrade the question.
            self.prompt = self.devices.iter().find(|d| d.same_as(p)).cloned();
        }

        // Startup lasts until the first list with a device in it, or a few seconds.
        if self.first_list && !self.devices.is_empty() {
            self.first_list = false;
            if self.session.is_none() {
                self.connect_next = true;
            }
        }
        if self.first_list {
            return;
        }
        if std::mem::take(&mut self.connect_next) {
            if self.session.is_none() {
                self.prompt = None;
                if let Some(d) = self.devices.first().cloned() {
                    self.connect(d, ctx);
                }
            }
            return;
        }

        // Plugged in: ask whether to use it.
        let fresh = self.devices.iter().find(|d| {
            !present(d, &old)
                && !self.session.as_ref().is_some_and(|s| s.device.same_as(d))
                && !present(d, &self.declined)
        });
        if let (None, Some(d)) = (&self.prompt, fresh) {
            self.prompt = Some(d.clone());
        }
    }

    /// The phone went away: clear everything that came from it.
    fn disconnect(&mut self) {
        self.session = None;
        self.viewer = None;
        self.view_cache.clear();
        self.dialog = None;
        self.items.clear();
        self.unreadable.clear();
        self.thumbs.clear();
        self.selected.clear();
        self.file_sel.clear();
        self.anchor = None;
        self.scan = ScanState::Idle;
        self.date_filter = DateFilter::All;
        self.expanded_years.clear();
        self.expanded_months.clear();
        self.path = vec![root_item("DEVICE")];
        self.listing = None;
        self.dirty = true;
    }

    /// "iPhone connected": use it, or not now.
    fn device_prompt(&mut self, ctx: &egui::Context) {
        let Some(d) = self.prompt.clone() else { return };
        let (pal, st) = (self.pal, self.settings.clone());
        let mut answer: Option<bool> = None;
        let modal = egui::Modal::new(Id::unique("mackup-device-prompt"))
            .frame(modal_card(&pal, st.r_panel()))
            .show(ctx, |ui| {
                ui.set_width(420.0);
                ui.horizontal(|ui| {
                    let (r, _) = ui.allocate_exact_size(vec2(44.0, 44.0), Sense::hover());
                    let p = ui.painter();
                    p.rect_filled(r, CornerRadius::same(st.r_ctrl()), pal.accent_soft);
                    paint_icon(p, Icon::Phone, r.center(), pal.accent_text);
                    ui.add_space(6.0);
                    ui.vertical(|ui| {
                        let what = if d.name.to_lowercase().contains("ipad") { "iPad" } else { "iPhone" };
                        ui.label(RichText::new(format!("{what} connected")).font(bold(st.font_size * 1.3)));
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(&d.name).color(pal.fg));
                            protocol_badge(ui, &pal, &st, &d);
                        });
                    });
                });
                ui.add_space(10.0);
                let text = match &self.session {
                    Some(s) => format!("Switch from {} to this device?", s.device.name),
                    None => "Show its photos and videos?".to_string(),
                };
                ui.label(RichText::new(text).color(pal.muted));
                if self.job.is_some() {
                    ui.label(RichText::new("The export that's running carries on.").color(pal.muted).size(st.font_size * 0.9));
                }
                ui.add_space(18.0);
                ui.with_layout(ELayout::right_to_left(Align::Center), |ui| {
                    let label = if self.session.is_some() { "Switch" } else { "Use this device" };
                    if action_button(ui, &pal, &st, label, true, true).clicked() {
                        answer = Some(true);
                    }
                    if action_button(ui, &pal, &st, "Not now", false, true).clicked() {
                        answer = Some(false);
                    }
                });
            });
        if modal.should_close() && answer.is_none() {
            answer = Some(false);
        }
        match answer {
            Some(true) => {
                self.prompt = None;
                self.connect(d, ctx);
            }
            Some(false) => {
                self.prompt = None;
                self.declined.push(d);
            }
            None => {}
        }
    }

    fn connect(&mut self, device: DeviceInfo, ctx: &egui::Context) {
        self.viewer = None;
        self.view_cache.clear();
        let root = device.root_id();
        self.session = Some(Session::start(device, ctx.clone()));
        self.items.clear();
        self.unreadable.clear();
        self.thumbs.clear();
        self.selected.clear();
        self.file_sel.clear();
        self.anchor = None;
        self.scan = ScanState::Scanning { folders: 0 };
        self.date_filter = DateFilter::All;
        self.dirty = true;
        self.path = vec![root_item(root)];
        self.request_listing();
    }

    fn request_listing(&mut self) {
        self.listing = None;
        if let (Some(s), Some(cur)) = (&self.session, self.path.last()) {
            let _ = s.browse_tx.send(cur.id.clone());
        }
    }

    /// Drain all worker channels.
    fn pump(&mut self, ctx: &egui::Context) {
        // No phone during startup: anything plugged in later is asked about.
        if self.first_list && self.started.elapsed() > Duration::from_secs(8) {
            self.first_list = false;
        }
        if self.first_list {
            ctx.request_repaint_after(Duration::from_secs(1));
        }
        let lists: Vec<_> = self.watcher.rx.try_iter().collect();
        for l in lists {
            self.on_devices(l, ctx);
        }
        // AFC failed after connecting: switch to the same phone over WPD.
        let fallback = self.session.as_ref().and_then(|s| {
            let failed = s.device.proto == Protocol::Afc && matches!(self.scan, ScanState::Error(_));
            failed.then(|| s.device.fallback.clone()).flatten()
        });
        if let Some(mut fb) = fallback {
            if let ScanState::Error(e) = &self.scan {
                fb.note = Some(format!("AFC failed: {e}"));
            }
            self.connect(*fb, ctx);
        }
        let Some(s) = &self.session else { return };
        for msg in s.scan_rx.try_iter() {
            match msg {
                ScanMsg::Items(v) => {
                    self.items.extend(v);
                    self.dirty = true;
                }
                ScanMsg::Progress { folders } => self.scan = ScanState::Scanning { folders },
                ScanMsg::Unreadable(e) => self.unreadable.push(e),
                ScanMsg::Done => self.scan = ScanState::Done,
                ScanMsg::Error(e) => self.scan = ScanState::Error(e),
            }
        }
        for (id, img) in s.thumb_rx.try_iter() {
            match (img, self.thumbs.get_mut(&id)) {
                // A rotated replacement: update the existing texture in place.
                (Some(img), Some(Thumb::Ready(tex, _))) => tex.set(img, TextureOptions::LINEAR),
                (Some(img), _) => {
                    let tex = ctx.load_texture(&id, img, TextureOptions::LINEAR);
                    self.thumbs.insert(id, Thumb::Ready(tex, self.frame_no));
                }
                (None, _) => {
                    self.thumbs.insert(id, Thumb::Failed);
                }
            }
        }
        let view_msgs: Vec<ViewMsg> = s.view_rx.try_iter().collect();
        for msg in view_msgs {
            let Some(v) = self.viewer.as_mut() else { continue };
            match msg {
                ViewMsg::Progress { id, done, total } if id == v.id => v.loading = Some((done, total)),
                ViewMsg::Image { id, img, full } => {
                    let tex = ctx.load_texture(format!("view-{id}"), img, TextureOptions::LINEAR);
                    self.view_cache.retain(|(i, ..)| *i != id);
                    self.view_cache.push((id.clone(), tex.clone(), full));
                    if self.view_cache.len() > VIEW_CACHE {
                        drop(self.view_cache.remove(0));
                    }
                    if id == v.id {
                        v.image = Some((tex, full));
                        v.loading = None;
                    }
                }
                ViewMsg::Opened { id, path } if id == v.id => {
                    v.loading = None;
                    v.note = Some(format!("Opened in your default player (a copy in {})", path.parent().map(|p| p.display().to_string()).unwrap_or_default()));
                }
                ViewMsg::Error { id, error } if id == v.id => {
                    v.loading = None;
                    v.error = Some(error);
                }
                _ => {}
            }
        }
        let Some(s) = &self.session else { return };
        let current = self.path.last().map(|i| i.id.clone()).unwrap_or_default();
        for msg in s.browse_rx.try_iter() {
            match msg {
                BrowseMsg::Listed { parent, items } if parent == current => self.listing = Some(Ok(items)),
                BrowseMsg::Error { parent, error } if parent == current => self.listing = Some(Err(error)),
                _ => {}
            }
        }
        // Keep GPU memory bounded on huge libraries: drop textures unseen for a while.
        if self.thumbs.len() > 3000 {
            let cutoff = self.frame_no.saturating_sub(120);
            self.thumbs.retain(|_, t| !matches!(t, Thumb::Ready(_, seen) if *seen < cutoff));
        }
        // Thumbnails stay paused while an export runs.
        if let Some(job) = &self.job {
            s.pause_thumbs.store(!job.finished.load(Ordering::Relaxed), Ordering::Relaxed);
        }
    }

    fn rebuild_view(&mut self) {
        if !self.dirty {
            return;
        }
        self.dirty = false;
        let kind_ok = |k: Kind| match self.kind_filter {
            KindFilter::All => true,
            KindFilter::Photos => k == Kind::Image,
            KindFilter::Videos => k == Kind::Video,
        };
        // Date tree reflects the kind filter but not the date filter.
        let mut tree = DateTree::default();
        for it in self.items.iter().filter(|i| kind_ok(i.kind)) {
            match it.date {
                Some(d) => {
                    *tree.years.entry(d.year()).or_default().entry(d.month()).or_default().entry(d.day()).or_default() += 1
                }
                None => tree.undated += 1,
            }
        }
        self.tree = tree;

        let mut order: Vec<usize> = (0..self.items.len())
            .filter(|&i| {
                let it = &self.items[i];
                kind_ok(it.kind)
                    && match self.date_filter {
                        DateFilter::All => true,
                        DateFilter::On(k) => k.contains(it.date),
                        DateFilter::Undated => it.date.is_none(),
                    }
            })
            .collect();
        let items = &self.items;
        order.sort_by(|&a, &b| {
            let (a, b) = (&items[a], &items[b]);
            b.date.cmp(&a.date).then_with(|| a.name.cmp(&b.name))
        });
        let bytes = order.iter().map(|&i| items[i].size).sum();

        let mut groups: Vec<(String, std::ops::Range<usize>)> = Vec::new();
        let mut last: Option<DateKey> = None;
        for (pos, &i) in order.iter().enumerate() {
            let key = DateKey::of(items[i].date, self.group_by);
            if last != Some(key) {
                let undated = items[i].date.is_none() && self.group_by != GroupBy::None;
                groups.push((key.label(undated), pos..pos));
                last = Some(key);
            }
            groups.last_mut().unwrap().1.end = pos + 1;
        }
        self.view = View { order, groups, bytes };
    }

    fn selected_items(&self) -> Vec<Item> {
        self.items.iter().filter(|i| self.selected.contains(&i.id)).cloned().collect()
    }

    fn open_export(&mut self, title: &str, sources: Vec<Item>, from_files: bool) {
        let device = self.session.as_ref().map(|s| s.device.name.clone()).unwrap_or_default();
        self.dialog = Some(ExportDialog {
            title: title.into(),
            sources,
            format: Format::Zip,
            layout: if from_files { Layout::KeepFolders } else { Layout::Dated },
            from_files,
            dest: self.settings.output.clone().or_else(|| self.last_dest.clone()),
            name: export::default_name(Format::Zip, &device),
            device,
            name_edited: false,
        });
    }

    fn set_appearance(&mut self, ctx: &egui::Context, new: Settings, fonts: bool, scale: bool) {
        self.settings = new;
        self.pal = Palette::from(&self.settings);
        if fonts {
            settings::apply_fonts(ctx, &self.settings.font);
        }
        apply_style(ctx, &self.pal, &self.settings);
        if scale {
            ctx.set_zoom_factor(self.settings.ui_scale);
        }
        self.settings.save();
    }

    // ------------------------------------------------------------------ header

    fn header(&mut self, ui: &mut Ui) {
        let (pal, st) = (self.pal, self.settings.clone());
        ui.horizontal(|ui| {
            ui.set_height(BAR_H);
            ui.spacing_mut().item_spacing.x = 8.0;
            self.device_picker(ui, &pal, &st);
            if let Some(s) = &self.session {
                protocol_badge(ui, &pal, &st, &s.device);
            }
            if icon_button(ui, &pal, &st, Icon::Refresh, "Reconnect and rescan").clicked() {
                match self.session.as_ref().map(|s| s.device.clone()) {
                    Some(d) => self.connect(d, ui.ctx()),
                    None => self.connect_next = true,
                }
                self.watcher.refresh();
            }
            // Divider.
            let (r, _) = ui.allocate_exact_size(vec2(9.0, 20.0), Sense::hover());
            ui.painter().line_segment([r.center_top(), r.center_bottom()], Stroke::new(1.0, pal.border));
            segmented_h(ui, &pal, &st, &[(Tab::Photos, "Photos"), (Tab::Files, "Files")], &mut self.tab, false, BAR_H - 8.0);

            ui.with_layout(ELayout::right_to_left(Align::Center), |ui| {
                if icon_button(ui, &pal, &st, Icon::Gear, "Settings").clicked() {
                    self.settings_open = true;
                }
                if let ScanState::Error(_) = &self.scan {
                    ui.label(RichText::new("Could not read device").color(pal.danger));
                }
                let count = thousands(self.items.len());
                let status = match &self.scan {
                    ScanState::Scanning { folders } => Some((count, format!("items · scanning {folders} folders"), true)),
                    ScanState::Done => Some((count, "photos & videos".to_string(), false)),
                    _ => None,
                };
                if let Some((n, rest, spinning)) = status {
                    let fs = st.font_size * 0.95;
                    let gn = ui.painter().layout_no_wrap(n, bold(fs), pal.fg);
                    let gr = ui.painter().layout_no_wrap(rest, FontId::proportional(fs), pal.muted);
                    let spin = if spinning { 20.0 } else { 0.0 };
                    let w = 14.0 + spin + gn.size().x + 6.0 + gr.size().x + 14.0;
                    let (rect, _) = ui.allocate_exact_size(vec2(w, BAR_H), Sense::hover());
                    let p = ui.painter();
                    p.rect(rect, CornerRadius::same(st.r_ctrl()), pal.control, Stroke::new(1.0, pal.border), StrokeKind::Inside);
                    let mut x = rect.left() + 14.0;
                    if spinning {
                        let sr = Rect::from_center_size(pos2(x + 6.0, rect.center().y), vec2(12.0, 12.0));
                        egui::Spinner::new().color(pal.accent_text).paint_at(ui, sr);
                        x += spin;
                    }
                    let y = rect.center().y;
                    let p = ui.painter();
                    let wn = gn.size().x;
                    p.galley(pos2(x, y - gn.size().y / 2.0), gn, pal.fg);
                    p.galley(pos2(x + wn + 6.0, y - gr.size().y / 2.0), gr, pal.muted);
                }
                if !self.unreadable.is_empty() {
                    let shown: Vec<&str> = self.unreadable.iter().take(15).map(String::as_str).collect();
                    ui.label(
                        RichText::new(format!("{} unreadable folders", self.unreadable.len()))
                            .color(pal.danger)
                            .size(st.font_size * 0.92),
                    )
                    .on_hover_text(format!(
                        "Keep the iPhone unlocked and press Refresh.\n\n{}",
                        shown.join("\n")
                    ));
                }
            });
        });
    }

    /// The device button: a phone icon, the device name and a chevron; opens the device list.
    fn device_picker(&mut self, ui: &mut Ui, pal: &Palette, st: &Settings) {
        let name = self.session.as_ref().map(|s| s.device.name.clone()).unwrap_or_else(|| "No device".into());
        let g = ui.painter().layout_no_wrap(elide(&name, 32), bold(st.font_size * 0.95), pal.fg);
        let w = 12.0 + 12.0 + 8.0 + g.size().x + 10.0 + 10.0 + 12.0;
        let (rect, resp) = ui.allocate_exact_size(vec2(w, BAR_H), Sense::click());
        let fill = if resp.hovered() { pal.raised } else { pal.control };
        let p = ui.painter();
        p.rect(rect, CornerRadius::same(st.r_ctrl()), fill, Stroke::new(1.0, pal.border), StrokeKind::Inside);
        paint_icon(p, Icon::Phone, pos2(rect.left() + 18.0, rect.center().y), pal.muted);
        let tw = g.size().x;
        p.galley(pos2(rect.left() + 32.0, rect.center().y - g.size().y / 2.0), g, pal.fg);
        paint_chevron(p, pos2(rect.left() + 32.0 + tw + 14.0, rect.center().y), true, pal.muted);

        let mut pick: Option<DeviceInfo> = None;
        egui::Popup::menu(&resp).width(rect.width().max(260.0)).show(|ui| {
            for d in &self.devices {
                let on = self.session.as_ref().is_some_and(|s| s.device.id == d.id);
                let label = format!("{}  ·  {}", d.name, d.proto.short());
                let mut r = ui.selectable_label(on, label);
                if let Some(n) = &d.note {
                    r = r.on_hover_text(n);
                }
                if r.clicked() {
                    pick = Some(d.clone());
                }
            }
            if self.devices.is_empty() {
                ui.label("No devices found");
            }
        });
        if let Some(d) = pick {
            self.connect(d, ui.ctx());
        }
    }

    /// Hides or shows the left panel.
    fn sidebar_toggle(&mut self, ui: &mut Ui, pal: &Palette, st: &Settings) {
        let (icon, tip) = if self.settings.sidebar { (Icon::Expand, "Hide the side panel") } else { (Icon::Shrink, "Show the side panel") };
        if icon_button(ui, pal, st, icon, tip).clicked() {
            self.settings.sidebar = !self.settings.sidebar;
            self.settings.save();
        }
    }

    // ------------------------------------------------------------------ sidebar

    fn sidebar(&mut self, ui: &mut Ui) {
        let (pal, st) = (self.pal, self.settings.clone());
        ui.spacing_mut().item_spacing.y = 10.0;
        // The logo.
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 10.0;
            let side = (st.font_size * 2.2).round();
            ui.add(egui::Image::from_texture((self.logo.id(), vec2(side, side))).fit_to_exact_size(vec2(side, side)));
            ui.label(RichText::new("Mackup").font(bold(st.font_size * 1.45)).color(pal.fg));
        });
        ui.add_space(8.0);

        match self.tab {
            Tab::Photos => self.photo_filters(ui, &pal, &st),
            Tab::Files => self.files_sidebar(ui, &pal, &st),
        }
    }

    fn photo_filters(&mut self, ui: &mut Ui, pal: &Palette, st: &Settings) {
        let mut changed = false;
        section_label(ui, pal, st, "Show");
        changed |= segmented(
            ui,
            pal,
            st,
            &[(KindFilter::All, "All"), (KindFilter::Photos, "Photos"), (KindFilter::Videos, "Videos")],
            &mut self.kind_filter,
            true,
        );
        ui.add_space(6.0);
        section_label(ui, pal, st, "Group by");
        changed |= segmented(
            ui,
            pal,
            st,
            &[(GroupBy::None, "None"), (GroupBy::Year, "Year"), (GroupBy::Month, "Month"), (GroupBy::Day, "Day")],
            &mut self.group_by,
            true,
        );
        ui.add_space(6.0);
        section_label(ui, pal, st, "Dates");

        // Reserve room for the pinned sections below the date list.
        let bottom_h = 64.0 + st.font_size * 2.0 + 20.0;
        let total: usize = self.tree.years.values().flat_map(|m| m.values()).flat_map(|d| d.values()).sum::<usize>()
            + self.tree.undated;
        let (row, _) = list_row(
            ui,
            pal,
            st,
            Id::unique("all-dates"),
            0.0,
            None,
            "All dates",
            Some(thousands(total)),
            self.date_filter == DateFilter::All,
        );
        if row {
            self.date_filter = DateFilter::All;
            changed = true;
        }
        let list_h = (ui.available_height() - bottom_h).max(60.0);
        ScrollArea::vertical().id_salt("dates").max_height(list_h).auto_shrink([false, true]).show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 2.0;
            let years: Vec<i32> = self.tree.years.keys().rev().copied().collect();
            for y in years {
                let months = self.tree.years[&y].clone();
                let ycount: usize = months.values().flat_map(|d| d.values()).sum();
                let yopen = self.expanded_years.contains(&y);
                let key = DateKey { year: Some(y), month: None, day: None };
                let (row, chev) = list_row(
                    ui,
                    pal,
                    st,
                    Id::unique(("year", y)),
                    0.0,
                    Some(yopen),
                    &y.to_string(),
                    Some(thousands(ycount)),
                    self.date_filter == DateFilter::On(key),
                );
                if chev {
                    toggle(&mut self.expanded_years, y);
                }
                if row {
                    self.date_filter = DateFilter::On(key);
                    changed = true;
                }
                if !yopen {
                    continue;
                }
                for (m, days) in months.iter().rev() {
                    let mcount: usize = days.values().sum();
                    let mopen = self.expanded_months.contains(&(y, *m));
                    let key = DateKey { year: Some(y), month: Some(*m), day: None };
                    let (row, chev) = list_row(
                        ui,
                        pal,
                        st,
                        Id::unique(("month", y, *m)),
                        16.0,
                        Some(mopen),
                        crate::model::month_name(*m),
                        Some(thousands(mcount)),
                        self.date_filter == DateFilter::On(key),
                    );
                    if chev {
                        toggle(&mut self.expanded_months, (y, *m));
                    }
                    if row {
                        self.date_filter = DateFilter::On(key);
                        changed = true;
                    }
                    if !mopen {
                        continue;
                    }
                    for (d, n) in days.iter().rev() {
                        let key = DateKey { year: Some(y), month: Some(*m), day: Some(*d) };
                        let (row, _) = list_row(
                            ui,
                            pal,
                            st,
                            Id::unique(("day", y, *m, *d)),
                            40.0,
                            None,
                            &format!("{d} {}", crate::model::month_name(*m)),
                            Some(thousands(*n)),
                            self.date_filter == DateFilter::On(key),
                        );
                        if row {
                            self.date_filter = DateFilter::On(key);
                            changed = true;
                        }
                    }
                }
            }
            if self.tree.undated > 0 {
                let (row, _) = list_row(
                    ui,
                    pal,
                    st,
                    Id::unique("undated"),
                    0.0,
                    None,
                    "Unknown date",
                    Some(thousands(self.tree.undated)),
                    self.date_filter == DateFilter::Undated,
                );
                if row {
                    self.date_filter = DateFilter::Undated;
                    changed = true;
                }
            }
        });

        // Pinned to the bottom: tile size.
        ui.add_space((ui.available_height() - bottom_h + 16.0).max(0.0));
        let sep_y = ui.cursor().top();
        ui.painter().hline(ui.max_rect().x_range(), sep_y, Stroke::new(1.0, pal.border));
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            section_label(ui, pal, st, "Tile size");
            ui.with_layout(ELayout::right_to_left(Align::Center), |ui| {
                ui.label(RichText::new(format!("{} px", self.settings.tile as u32)).color(pal.muted).size(st.font_size * 0.85));
            });
        });
        let w = ui.available_width() - 12.0;
        let resp = flat_slider(ui, &pal, &mut self.settings.tile, 100.0..=260.0, 10.0, w);
        if resp.drag_stopped() || (resp.changed() && !resp.dragged()) {
            self.settings.save();
        }

        if changed {
            self.dirty = true;
            self.anchor = None;
        }
    }

    fn files_sidebar(&mut self, ui: &mut Ui, pal: &Palette, st: &Settings) {
        section_label(ui, pal, st, "Location");
        let mut nav: Option<usize> = None;
        ScrollArea::vertical().id_salt("loc").max_height((ui.available_height() - 140.0).max(60.0)).show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 2.0;
            for (i, p) in self.path.iter().enumerate() {
                let name = if i == 0 {
                    self.session.as_ref().map(|s| s.device.name.as_str()).unwrap_or("Device")
                } else {
                    p.name.as_str()
                };
                let (row, _) = list_row(
                    ui,
                    pal,
                    st,
                    Id::unique(("loc", i)),
                    (i as f32 * 14.0).min(120.0),
                    None,
                    name,
                    None,
                    i + 1 == self.path.len(),
                );
                if row {
                    nav = Some(i);
                }
            }
        });
        if let Some(i) = nav {
            self.path.truncate(i + 1);
            self.request_listing();
        }
    }

    // ------------------------------------------------------------------ photos

    fn view_title(&self) -> String {
        match self.date_filter {
            DateFilter::All => match self.kind_filter {
                KindFilter::All => "All photos & videos".into(),
                KindFilter::Photos => "All photos".into(),
                KindFilter::Videos => "All videos".into(),
            },
            DateFilter::On(k) => k.label(false),
            DateFilter::Undated => "Unknown date".into(),
        }
    }

    fn photos_main(&mut self, ui: &mut Ui) {
        let (pal, st) = (self.pal, self.settings.clone());
        // Title row.
        ui.horizontal(|ui| {
            ui.label(RichText::new(self.view_title()).font(bold(st.font_size * 1.7)));
            ui.add_space(8.0);
            Frame::new()
                .fill(pal.well)
                .corner_radius(CornerRadius::same(st.r_ctrl()))
                .inner_margin(Margin::symmetric(12, 5))
                .show(ui, |ui| {
                    ui.label(
                        RichText::new(format!("{} items · {}", thousands(self.view.order.len()), human_size(self.view.bytes)))
                            .color(pal.muted)
                            .size(st.font_size * 0.92),
                    );
                });
            ui.with_layout(ELayout::right_to_left(Align::Center), |ui| {
                ui.add_space(12.0);
                self.sidebar_toggle(ui, &pal, &st);
                // Right to left: Detailed is added first so Compact shows on the left.
                let mut detailed = self.settings.detailed;
                if icon_segmented(ui, &pal, &st, &[(true, Icon::GridLarge, "Detailed"), (false, Icon::GridSmall, "Compact")], &mut detailed) {
                    self.settings.detailed = detailed;
                    self.settings.save();
                }
            });
        });
        ui.add_space(10.0);

        if self.session.as_ref().is_some_and(|s| s.transfer_stuck.load(Ordering::Relaxed)) {
            Frame::new()
                .fill(pal.danger)
                .corner_radius(CornerRadius::same(st.r_ctrl()))
                .inner_margin(Margin::same(12))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width() - 12.0);
                    ui.label(
                        RichText::new(
                            "The iPhone is listing photos but not sending any data. Unplug it, plug it back in, unlock it, then press Refresh.",
                        )
                        .color(Color32::WHITE)
                        .family(bold_family()),
                    );
                });
            ui.add_space(8.0);
        }
        if self.session.is_none() {
            self.empty_state(ui);
            return;
        }
        if let ScanState::Error(e) = &self.scan {
            ui.label(RichText::new(format!("Could not read the device: {e}")).family(bold_family()));
            ui.label("Unlock the iPhone, tap “Trust”, then press Refresh.");
            return;
        }
        if self.items.is_empty() {
            ui.vertical_centered(|ui| {
                ui.add_space(80.0);
                if matches!(self.scan, ScanState::Done) {
                    ui.label("No photos found. Make sure the iPhone is unlocked and trusts this computer, then press Refresh.");
                } else {
                    ui.add(egui::Spinner::new().size(22.0).color(pal.accent_text));
                    ui.label("Reading your photo library… (keep the iPhone unlocked)");
                }
            });
            return;
        }
        self.photo_grid(ui);
    }

    /// One group header: title, count and size, and a Select/Deselect group button at the
    /// right. `stuck` when pinned over the tiles: it gets an opaque background and a divider.
    /// Returns true when the button was clicked.
    fn group_header(&self, ui: &mut Ui, pal: &Palette, st: &Settings, rect: Rect, gi: usize, stuck: bool) -> bool {
        let fs = st.font_size;
        let (label, range) = &self.view.groups[gi];
        let bytes: u64 = self.view.order[range.clone()].iter().map(|&i| self.items[i].size).sum();
        let all_sel = self.view.order[range.clone()].iter().all(|&i| self.selected.contains(&self.items[i].id));
        // Swallow clicks on the header itself, so they don't reach tiles scrolled underneath.
        ui.interact(rect, Id::unique(("group-header", gi, stuck)), Sense::click());
        let p = ui.painter();
        // Background spans the full scroll width, so tiles never peek out beside it.
        let mut bg = rect.with_max_x(ui.clip_rect().right()).with_min_x(rect.left() - 1.0);
        if stuck {
            // Pinned: cover everything above it too, up to the top of the visible area, so no
            // sliver of the tiles scrolled underneath shows through.
            bg.min.y = bg.min.y.min(ui.clip_rect().top());
        }
        p.rect_filled(bg, CornerRadius::ZERO, pal.panel);
        if stuck {
            p.hline(bg.x_range(), bg.bottom() - 0.5, Stroke::new(1.0, pal.border));
        }
        let cy = rect.center().y - 3.0;
        let g = p.layout_no_wrap(label.clone(), bold(fs * 1.3), pal.fg);
        let tw = g.size().x;
        p.galley(pos2(rect.left(), cy - g.size().y / 2.0), g, pal.fg);
        p.text(
            pos2(rect.left() + tw + 12.0, cy),
            Align2::LEFT_CENTER,
            format!("{} items · {}", thousands(range.len()), human_size(bytes)),
            FontId::proportional(fs * 0.88),
            pal.muted,
        );

        // A compact button with hover and press states.
        let text = if all_sel { "Deselect group" } else { "Select group" };
        let g = p.layout_no_wrap(text.to_string(), bold(fs * 0.9), pal.fg);
        let size = vec2(g.size().x + 28.0, 30.0);
        let btn = Rect::from_min_size(pos2(rect.right() - size.x, cy - size.y / 2.0), size);
        let resp = ui.interact(btn, Id::unique(("group-select", gi, stuck)), Sense::click());
        let (hovered, pressed) = (resp.hovered(), resp.is_pointer_button_down_on());
        let fill = if pressed {
            pal.hover
        } else if hovered {
            pal.raised
        } else if all_sel {
            pal.accent_soft
        } else {
            pal.control
        };
        let border = if hovered || all_sel { pal.accent.gamma_multiply(0.7) } else { pal.border };
        let p = ui.painter();
        p.rect(btn, CornerRadius::same(st.r_ctrl()), fill, Stroke::new(1.0, border), StrokeKind::Inside);
        let col = if all_sel { pal.accent_text } else { pal.fg };
        p.galley_with_override_text_color(btn.center() - g.size() / 2.0, g, col);
        resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked()
    }

    fn photo_grid(&mut self, ui: &mut Ui) {
        let (pal, st) = (self.pal, self.settings.clone());
        let detailed = st.detailed;
        let gap: f32 = if detailed { 12.0 } else { 8.0 };
        let pad: f32 = if detailed { 6.0 } else { 4.0 };
        let fs = st.font_size;
        let label_h = if detailed { fs * 0.9 + fs * 0.8 + 16.0 } else { pad };
        let header_h = fs * 1.3 + 26.0;
        let right_pad = 12.0;
        let width = ui.available_width() - right_pad;
        // Fit as many columns of the preferred size as possible, then stretch to fill.
        let cols = ((width + gap) / (st.tile + gap)).floor().max(1.0) as usize;
        // Not rounded: the last column then ends exactly at the right margin, in line with
        // the title row's buttons.
        let tile = (width - gap * (cols as f32 - 1.0)) / cols as f32;
        let thumb = tile - 2.0 * pad;
        let card_h = pad + thumb + label_h;
        let cell_w = tile + gap;
        let cell_h = card_h + gap;
        // Right edge of the last tile column: headers line up with it.
        let grid_w = cols as f32 * tile + (cols as f32 - 1.0) * gap;

        // Layout rows: (y, height, Header(group) | Tiles(start..end in order)).
        enum Row {
            Header(usize),
            Tiles(usize, usize),
        }
        let show_headers = self.group_by != GroupBy::None;
        let mut rows: Vec<(f32, f32, Row)> = Vec::new();
        let mut header_y: Vec<f32> = Vec::new();
        let mut y = 0.0;
        for (gi, (_, range)) in self.view.groups.iter().enumerate() {
            if show_headers {
                header_y.push(y);
                rows.push((y, header_h, Row::Header(gi)));
                y += header_h;
            }
            let mut s = range.start;
            while s < range.end {
                let e = (s + cols).min(range.end);
                rows.push((y, cell_h, Row::Tiles(s, e)));
                y += cell_h;
                s = e;
            }
        }
        let total_h = y + 16.0;

        let mut clicked: Option<(usize, egui::Modifiers)> = None;
        let mut group_toggle: Option<usize> = None;
        let mut open_view: Option<String> = None;
        let mut requests: Vec<Item> = Vec::new();
        let frame_no = self.frame_no;

        ScrollArea::vertical().id_salt("grid").auto_shrink(false).show_viewport(ui, |ui, vp| {
            ui.set_height(total_h);
            ui.set_width(width);
            let origin = ui.max_rect().min;
            // The group at the top of the view keeps its header pinned there, until the next
            // group's header pushes it up.
            let sticky = show_headers.then(|| header_y.partition_point(|&hy| hy <= vp.min.y).saturating_sub(1));
            let first = rows.partition_point(|(ry, rh, _)| ry + rh < vp.min.y);
            for (ry, rh, row) in &rows[first..] {
                if *ry > vp.max.y {
                    break;
                }
                match row {
                    // The current group's header is drawn pinned, after the tiles.
                    Row::Header(gi) if Some(*gi) == sticky => {}
                    Row::Header(gi) => {
                        let rect = Rect::from_min_size(origin + vec2(0.0, *ry), vec2(grid_w, *rh));
                        if self.group_header(ui, &pal, &st, rect, *gi, false) {
                            group_toggle = Some(*gi);
                        }
                    }
                    Row::Tiles(s, e) => {
                        for (col, pos) in (*s..*e).enumerate() {
                            let idx = self.view.order[pos];
                            let item = &self.items[idx];
                            let rect = Rect::from_min_size(origin + vec2(col as f32 * cell_w, *ry), vec2(tile, card_h));
                            let resp = ui.interact(rect, Id::unique(("tile", &item.id)), Sense::click());
                            let selected = self.selected.contains(&item.id);
                            let p = ui.painter();
                            let (fill, stroke) = if selected {
                                (pal.accent_soft, Stroke::new(2.0, pal.accent))
                            } else if resp.hovered() {
                                (pal.raised, Stroke::new(1.0, pal.border))
                            } else {
                                (pal.tile, Stroke::new(1.0, pal.border))
                            };
                            p.rect(rect, CornerRadius::same(st.r_tile()), fill, stroke, StrokeKind::Inside);
                            let img_area = Rect::from_min_size(rect.min + vec2(pad, pad), vec2(thumb, thumb));
                            let tr = CornerRadius::same(st.r_thumb());

                            match self.thumbs.get_mut(&item.id) {
                                Some(Thumb::Ready(tex, seen)) => {
                                    *seen = frame_no;
                                    // Fill the square (cover), cropping the long side.
                                    let sz = tex.resolution_vec2();
                                    let side = sz.x.min(sz.y);
                                    let (ux, uy) = ((sz.x - side) / 2.0 / sz.x, (sz.y - side) / 2.0 / sz.y);
                                    egui::Image::from_texture((tex.id(), sz))
                                        .uv(Rect::from_min_max(pos2(ux, uy), pos2(1.0 - ux, 1.0 - uy)))
                                        .corner_radius(tr)
                                        .paint_at(ui, img_area);
                                }
                                Some(Thumb::Requested) => placeholder(p, &pal, img_area, tr, &item.name, false),
                                Some(Thumb::Failed) => placeholder(p, &pal, img_area, tr, &item.name, true),
                                None => {
                                    placeholder(p, &pal, img_area, tr, &item.name, false);
                                    requests.push(item.clone());
                                }
                            }
                            let p = ui.painter();
                            if item.kind == Kind::Video {
                                let b = Rect::from_min_size(img_area.min + vec2(8.0, 8.0), vec2(58.0, 20.0));
                                p.rect_filled(b, CornerRadius::same(255), Color32::from_black_alpha(150));
                                let c = b.left_center() + vec2(12.0, 0.0);
                                p.add(Shape::convex_polygon(
                                    vec![c + vec2(-3.0, -4.5), c + vec2(4.5, 0.0), c + vec2(-3.0, 4.5)],
                                    Color32::WHITE,
                                    Stroke::NONE,
                                ));
                                p.text(b.left_center() + vec2(21.0, 0.0), Align2::LEFT_CENTER, "VIDEO", bold(10.0), Color32::WHITE);
                            }
                            // Selection check, top right.
                            let c = Pos2::new(img_area.right() - 16.0, img_area.top() + 16.0);
                            if selected {
                                p.circle(c, 11.0, pal.accent, Stroke::new(2.0, Color32::WHITE));
                                paint_check(p, c, Color32::WHITE);
                            } else if resp.hovered() {
                                p.circle(c, 11.0, Color32::from_black_alpha(110), Stroke::new(1.5, Color32::from_white_alpha(170)));
                            }
                            if detailed {
                                let max_chars = ((tile - 2.0 * pad - 8.0) / (fs * 0.48)) as usize;
                                let ty = img_area.bottom() + 8.0;
                                p.text(
                                    pos2(rect.left() + pad + 4.0, ty),
                                    Align2::LEFT_TOP,
                                    elide(&item.name, max_chars),
                                    FontId::proportional(fs * 0.9),
                                    pal.fg,
                                );
                                let ext = item.name.rsplit_once('.').map(|(_, e)| e.to_uppercase()).unwrap_or_default();
                                let date = item.date.map(|d| d.format("%d %b %Y").to_string()).unwrap_or_else(|| "Unknown date".into());
                                p.text(
                                    pos2(rect.left() + pad + 4.0, ty + fs * 0.9 + 4.0),
                                    Align2::LEFT_TOP,
                                    elide(&format!("{} · {ext} · {date}", human_size(item.size)), max_chars + 2),
                                    FontId::proportional(fs * 0.8),
                                    pal.muted,
                                );
                            }
                            let resp = resp.on_hover_text(format!(
                                "{}\n{}\n{}",
                                item.name,
                                human_size(item.size),
                                item.date.map(|d| d.format("%Y-%m-%d %H:%M").to_string()).unwrap_or_else(|| "Unknown date".into())
                            ));
                            if resp.clicked() {
                                clicked = Some((pos, ui.input(|i| i.modifiers)));
                            }
                            if resp.double_clicked() {
                                open_view = Some(item.id.clone());
                            }
                        }
                    }
                }
            }
            if let Some(gi) = sticky {
                let next = header_y.get(gi + 1).copied().unwrap_or(f32::INFINITY);
                let y = vp.min.y.max(header_y[gi]).min(next - header_h);
                let rect = Rect::from_min_size(origin + vec2(0.0, y), vec2(grid_w, header_h));
                let stuck = vp.min.y > header_y[gi] + 0.5;
                if self.group_header(ui, &pal, &st, rect, gi, stuck) {
                    group_toggle = Some(gi);
                }
            }
        });

        if let Some(s) = &self.session {
            for item in requests {
                let id = item.id.clone();
                if s.thumb_tx.send(item).is_ok() {
                    self.thumbs.insert(id, Thumb::Requested);
                }
            }
        }
        if let Some(id) = open_view {
            self.open_viewer(id);
        }
        if let Some(gi) = group_toggle {
            let range = self.view.groups[gi].1.clone();
            let ids: Vec<String> = self.view.order[range].iter().map(|&i| self.items[i].id.clone()).collect();
            if ids.iter().all(|id| self.selected.contains(id)) {
                for id in ids {
                    self.selected.remove(&id);
                }
            } else {
                self.selected.extend(ids);
            }
        }
        if let Some((pos, mods)) = clicked {
            match (mods.shift, self.anchor) {
                (true, Some(a)) => {
                    let (lo, hi) = (a.min(pos), a.max(pos));
                    for p in lo..=hi {
                        self.selected.insert(self.items[self.view.order[p]].id.clone());
                    }
                }
                _ => {
                    let id = self.items[self.view.order[pos]].id.clone();
                    if !self.selected.remove(&id) {
                        self.selected.insert(id);
                    }
                    self.anchor = Some(pos);
                }
            }
        }
    }

    // ------------------------------------------------------------------ viewer

    fn item_by_id(&self, id: &str) -> Option<&Item> {
        self.items.iter().find(|i| i.id == id)
    }

    /// Show `id` in the viewer, loading the full-size photo unless it is cached.
    fn open_viewer(&mut self, id: String) {
        let Some(item) = self.item_by_id(&id).cloned() else { return };
        let image = self.view_cache.iter().find(|(i, ..)| *i == id).map(|(_, t, f)| (t.clone(), *f));
        let mut v = Viewer { id, image, loading: None, error: None, note: None };
        if v.image.is_none() && item.kind == Kind::Image {
            if let Some(s) = &self.session {
                v.loading = Some((0, item.size));
                let _ = s.view_tx.send(ViewReq { item, play: false });
            }
        }
        self.viewer = Some(v);
    }

    fn play_video(&mut self) {
        let Some(v) = self.viewer.as_mut() else { return };
        let Some(item) = self.items.iter().find(|i| i.id == v.id).cloned() else { return };
        if let Some(s) = &self.session {
            v.error = None;
            v.note = None;
            v.loading = Some((0, item.size));
            let _ = s.view_tx.send(ViewReq { item, play: true });
        }
    }

    /// The full-window viewer. ←/→ step through the current view, Esc closes.
    fn viewer_ui(&mut self, ctx: &egui::Context) {
        let Some(v) = &self.viewer else { return };
        let pal = self.pal;
        let fs = self.settings.font_size;
        let pos = self.view.order.iter().position(|&i| self.items[i].id == v.id);
        let n = self.view.order.len();
        let prev = pos.filter(|&p| p > 0).map(|p| self.items[self.view.order[p - 1]].id.clone());
        let next = pos.filter(|&p| p + 1 < n).map(|p| self.items[self.view.order[p + 1]].id.clone());
        let Some(item) = self.item_by_id(&v.id).cloned() else {
            self.viewer = None;
            return;
        };

        let (mut go, mut close, mut play) = (None::<String>, false, false);
        ctx.input_mut(|i| {
            if i.consume_key(egui::Modifiers::NONE, egui::Key::Escape) {
                close = true;
            }
            if i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowLeft) {
                go = prev.clone();
            }
            if i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowRight) {
                go = next.clone();
            }
            if item.kind == Kind::Video
                && (i.consume_key(egui::Modifiers::NONE, egui::Key::Enter) || i.consume_key(egui::Modifiers::NONE, egui::Key::Space))
            {
                play = true;
            }
        });

        let screen = ctx.content_rect();
        egui::Area::new(Id::unique("mackup-viewer"))
            .order(egui::Order::Foreground)
            .fixed_pos(screen.min)
            .show(ctx, |ui| {
                // Covers the whole window and takes every click, so nothing behind reacts.
                let (rect, _) = ui.allocate_exact_size(screen.size(), Sense::click());
                let p = ui.painter();
                p.rect_filled(rect, CornerRadius::ZERO, Color32::from_gray(10));

                // Top bar: name, details, position, close.
                let white = Color32::from_gray(235);
                let dim = Color32::from_gray(150);
                p.text(rect.left_top() + vec2(28.0, 20.0), Align2::LEFT_TOP, &item.name, bold(fs * 1.15), white);
                let mut details = vec![
                    item.date.map(|d| d.format("%d %b %Y, %H:%M").to_string()).unwrap_or_else(|| "Unknown date".into()),
                    human_size(item.size),
                ];
                if let Some((_, [w, h])) = &v.image {
                    details.push(format!("{w} × {h}"));
                }
                if let Some(p0) = pos {
                    details.push(format!("{} of {}", thousands(p0 + 1), thousands(n)));
                }
                p.text(rect.left_top() + vec2(28.0, 24.0 + fs * 1.4), Align2::LEFT_TOP, details.join("  ·  "), FontId::proportional(fs * 0.9), dim);

                let close_r = Rect::from_center_size(pos2(rect.right() - 40.0, rect.top() + 40.0), vec2(40.0, 40.0));
                if round_button(ui, close_r, "viewer-close", "Close (Esc)", |p, c, col| {
                    let s = Stroke::new(2.0, col);
                    p.line_segment([c + vec2(-7.0, -7.0), c + vec2(7.0, 7.0)], s);
                    p.line_segment([c + vec2(7.0, -7.0), c + vec2(-7.0, 7.0)], s);
                }) {
                    close = true;
                }

                // The photo, fitted into the area between the bars and the arrows.
                let area = Rect::from_min_max(rect.min + vec2(96.0, 84.0), rect.max - vec2(96.0, 40.0));
                let thumb = match self.thumbs.get(&item.id) {
                    Some(Thumb::Ready(t, _)) => Some(t.clone()),
                    _ => None,
                };
                let shown = v.image.as_ref().map(|(t, _)| t.clone()).or(thumb);
                let mut img_rect = area;
                if let Some(tex) = &shown {
                    let sz = tex.resolution_vec2();
                    // Full photos fill the area; a thumbnail standing in is kept small-ish.
                    let max_scale = if v.image.is_some() { f32::INFINITY } else { 3.0 };
                    let scale = (area.width() / sz.x).min(area.height() / sz.y).min(max_scale);
                    img_rect = Rect::from_center_size(area.center(), sz * scale);
                    egui::Image::from_texture((tex.id(), sz)).corner_radius(CornerRadius::same(6)).paint_at(ui, img_rect);
                }
                let p = ui.painter();
                if let Some((done, total)) = v.loading {
                    let c = img_rect.center();
                    p.rect_filled(Rect::from_center_size(c, vec2(220.0, 64.0)), CornerRadius::same(12), Color32::from_black_alpha(190));
                    egui::Spinner::new().color(white).paint_at(ui, Rect::from_center_size(c - vec2(0.0, 10.0), vec2(20.0, 20.0)));
                    let what = if item.kind == Kind::Video { "Copying to this PC" } else { "Loading" };
                    let pct = if total > 0 { done * 100 / total } else { 0 };
                    ui.painter().text(c + vec2(0.0, 16.0), Align2::CENTER_CENTER, format!("{what}… {pct}%"), FontId::proportional(fs * 0.85), white);
                } else if item.kind == Kind::Video {
                    let c = img_rect.center();
                    let r = Rect::from_center_size(c, vec2(76.0, 76.0));
                    if round_button(ui, r, "viewer-play", "Play in your default player (Enter)", |p, c, col| {
                        p.add(Shape::convex_polygon(
                            vec![c + vec2(-8.0, -13.0), c + vec2(15.0, 0.0), c + vec2(-8.0, 13.0)],
                            col,
                            Stroke::NONE,
                        ));
                    }) {
                        play = true;
                    }
                }
                let msg = v.error.as_ref().map(|e| (format!("Couldn't open: {e}"), pal.danger)).or_else(|| v.note.clone().map(|n| (n, dim)));
                if let Some((text, col)) = msg {
                    ui.painter().text(pos2(rect.center().x, rect.bottom() - 22.0), Align2::CENTER_CENTER, text, FontId::proportional(fs * 0.9), col);
                }

                // Previous / next.
                let mid = rect.center().y;
                if let Some(id) = &prev {
                    let r = Rect::from_center_size(pos2(rect.left() + 48.0, mid), vec2(52.0, 52.0));
                    if round_button(ui, r, "viewer-prev", "Previous (←)", |p, c, col| {
                        p.add(Shape::line(vec![c + vec2(4.0, -10.0), c + vec2(-6.0, 0.0), c + vec2(4.0, 10.0)], Stroke::new(2.5, col)));
                    }) {
                        go = Some(id.clone());
                    }
                }
                if let Some(id) = &next {
                    let r = Rect::from_center_size(pos2(rect.right() - 48.0, mid), vec2(52.0, 52.0));
                    if round_button(ui, r, "viewer-next", "Next (→)", |p, c, col| {
                        p.add(Shape::line(vec![c + vec2(-4.0, -10.0), c + vec2(6.0, 0.0), c + vec2(-4.0, 10.0)], Stroke::new(2.5, col)));
                    }) {
                        go = Some(id.clone());
                    }
                }
            });

        if close {
            self.viewer = None;
        } else if let Some(id) = go {
            self.open_viewer(id);
        } else if play {
            self.play_video();
        }
    }

    // ------------------------------------------------------------------ files

    fn files_main(&mut self, ui: &mut Ui) {
        let (pal, st) = (self.pal, self.settings.clone());
        // Title + breadcrumb.
        let mut nav: Option<usize> = None;
        ui.horizontal(|ui| {
            let title = self.path.last().map(|p| p.name.clone()).filter(|_| self.path.len() > 1).unwrap_or_else(|| "Files".into());
            ui.label(RichText::new(title).font(bold(st.font_size * 1.7)));
            ui.with_layout(ELayout::right_to_left(Align::Center), |ui| {
                ui.add_space(12.0);
                self.sidebar_toggle(ui, &pal, &st);
                if ui.add(soft_button(&pal, &st, "Reload")).clicked() {
                    nav = Some(self.path.len() - 1);
                }
                if ui.add_enabled(self.path.len() > 1, soft_button(&pal, &st, "Up")).clicked() {
                    nav = Some(self.path.len() - 2);
                }
            });
        });
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            for (i, p) in self.path.iter().enumerate() {
                if i > 0 {
                    ui.label(RichText::new("›").color(pal.faint));
                }
                let name = if i == 0 {
                    self.session.as_ref().map(|s| s.device.name.as_str()).unwrap_or("Device")
                } else {
                    p.name.as_str()
                };
                let last = i + 1 == self.path.len();
                let text = RichText::new(name).color(if last { pal.fg } else { pal.muted });
                if ui.add(Button::new(text).frame(false)).clicked() {
                    nav = Some(i);
                }
            }
        });
        if let Some(i) = nav {
            self.path.truncate(i + 1);
            self.request_listing();
        }
        ui.add_space(6.0);
        if self.session.is_none() {
            self.empty_state(ui);
            return;
        }

        let items = match &self.listing {
            None => {
                ui.horizontal(|ui| {
                    ui.add(egui::Spinner::new().color(pal.accent_text));
                    ui.label("Loading…");
                });
                return;
            }
            Some(Err(e)) => {
                ui.label(format!("Could not list this folder: {e}"));
                return;
            }
            Some(Ok(items)) if items.is_empty() => {
                ui.label("This folder is empty. If you expected photos, unlock the iPhone and tap “Trust”.");
                return;
            }
            Some(Ok(items)) => items.clone(),
        };

        let fs = st.font_size;
        let right = 12.0;
        // Checkbox + four columns, with the item spacing between them.
        let spacing = ui.spacing().item_spacing.x * 4.0 + ui.spacing().interact_size.y;
        let name_w = (ui.available_width() - spacing - 80.0 - 110.0 - 150.0 - right - 8.0).max(80.0);
        // Header row.
        ui.horizontal(|ui| {
            let all = items.iter().all(|i| self.file_sel.contains_key(&i.id));
            let mut a = all;
            if ui.checkbox(&mut a, "").changed() {
                for it in &items {
                    if a {
                        self.file_sel.insert(it.id.clone(), it.clone());
                    } else {
                        self.file_sel.remove(&it.id);
                    }
                }
            }
            let nw = name_w;
            for (t, w) in [("TYPE", 80.0), ("NAME", nw), ("SIZE", 110.0), ("DATE", 150.0)] {
                cell(ui, [w, 18.0], egui::Label::new(RichText::new(t).font(bold(fs * 0.8)).color(pal.muted)));
            }
        });

        let mut open: Option<Item> = None;
        let row_h = (fs * 2.3).max(30.0);
        ScrollArea::vertical().id_salt("files").auto_shrink(false).show_rows(ui, row_h, items.len(), |ui, range| {
            for it in &items[range] {
                let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width() - right, row_h), Sense::hover());
                if ui.rect_contains_pointer(rect) {
                    ui.painter().rect_filled(rect, CornerRadius::same(st.r_ctrl()), pal.hover);
                }
                let mut child = ui.new_child(egui::UiBuilder::new().max_rect(rect).layout(ELayout::left_to_right(Align::Center)));
                let ui = &mut child;
                let mut on = self.file_sel.contains_key(&it.id);
                if ui.checkbox(&mut on, "").changed() {
                    if on {
                        self.file_sel.insert(it.id.clone(), it.clone());
                    } else {
                        self.file_sel.remove(&it.id);
                    }
                }
                let (tag, col) = match it.kind {
                    Kind::Folder => ("FOLDER", pal.accent_text),
                    Kind::Image => ("IMAGE", pal.muted),
                    Kind::Video => ("VIDEO", pal.muted),
                    Kind::File => ("FILE", pal.muted),
                };
                cell(ui, [80.0, row_h], egui::Label::new(RichText::new(tag).font(bold(fs * 0.8)).color(col)));
                let w = name_w;
                if it.kind == Kind::Folder {
                    if cell(ui, [w, row_h], Button::new(RichText::new(&it.name).family(bold_family())).frame(false)).clicked() {
                        open = Some(it.clone());
                    }
                } else {
                    cell(ui, [w, row_h], egui::Label::new(&it.name).truncate());
                }
                let size = if it.kind == Kind::Folder { String::new() } else { human_size(it.size) };
                cell(ui, [110.0, row_h], egui::Label::new(RichText::new(size).color(pal.muted)));
                let date = it.date.map(|d| d.format("%Y-%m-%d %H:%M").to_string()).unwrap_or_default();
                cell(ui, [150.0, row_h], egui::Label::new(RichText::new(date).color(pal.muted)));
            }
        });
        if let Some(it) = open {
            self.path.push(it);
            self.request_listing();
        }
    }

    // ------------------------------------------------------------------ footer

    fn footer(&mut self, ui: &mut Ui) {
        let (pal, st) = (self.pal, self.settings.clone());
        if let Some(job) = self.job.clone() {
            self.job_status(ui, &job);
            return;
        }
        ui.horizontal(|ui| {
            ui.set_min_height(40.0);
            let divider = |ui: &mut Ui| {
                let (r, _) = ui.allocate_exact_size(vec2(9.0, 18.0), Sense::hover());
                ui.painter().vline(r.center().x, r.y_range(), Stroke::new(1.0, pal.border));
            };
            match self.tab {
                Tab::Photos => {
                    let sel_bytes: u64 = self.items.iter().filter(|i| self.selected.contains(&i.id)).map(|i| i.size).sum();
                    ui.label(RichText::new(format!("{} shown", thousands(self.view.order.len()))).family(bold_family()));
                    ui.label(RichText::new(human_size(self.view.bytes)).color(pal.muted));
                    divider(ui);
                    let n = self.selected.len();
                    let col = if n > 0 { pal.accent_text } else { pal.fg };
                    ui.label(RichText::new(format!("{} selected", thousands(n))).family(bold_family()).color(col));
                    ui.label(RichText::new(human_size(sel_bytes)).color(pal.muted));
                    if n > 0 && clear_button(ui, &pal, &st) {
                        self.selected.clear();
                        self.anchor = None;
                    }
                    ui.with_layout(ELayout::right_to_left(Align::Center), |ui| {
                        let can = self.session.is_some() && !self.items.is_empty();
                        if action_button(ui, &pal, &st, "Backup All", true, can).clicked() {
                            let all = self.items.clone();
                            self.open_export(&format!("Back up all {} items", thousands(all.len())), all, false);
                        }
                        if action_button(ui, &pal, &st, "Export Selected", false, n > 0).clicked() {
                            let sel = self.selected_items();
                            self.open_export(&format!("Export {} selected {}", thousands(sel.len()), if sel.len() == 1 { "item" } else { "items" }), sel, false);
                        }
                    });
                }
                Tab::Files => {
                    let n = self.file_sel.len();
                    let col = if n > 0 { pal.accent_text } else { pal.fg };
                    ui.label(RichText::new(format!("{n} selected")).family(bold_family()).color(col));
                    if n > 0 && clear_button(ui, &pal, &st) {
                        self.file_sel.clear();
                    }
                    ui.with_layout(ELayout::right_to_left(Align::Center), |ui| {
                        if action_button(ui, &pal, &st, "Export Selected", true, n > 0).clicked() {
                            let sel: Vec<Item> = self.file_sel.values().cloned().collect();
                            self.open_export(&format!("Export {} selected {}", sel.len(), if sel.len() == 1 { "file or folder" } else { "files and folders" }), sel, true);
                        }
                    });
                }
            }
        });
    }

    fn job_status(&mut self, ui: &mut Ui, job: &Arc<Progress>) {
        let (pal, st) = (self.pal, self.settings.clone());
        let total = job.total_bytes.load(Ordering::Relaxed).max(1);
        let done_b = job.done_bytes.load(Ordering::Relaxed).min(total);
        let files = job.total_files.load(Ordering::Relaxed);
        let done = job.done_files.load(Ordering::Relaxed);
        let skipped = job.skipped_files.load(Ordering::Relaxed);
        let failed = job.failed_files.load(Ordering::Relaxed);
        let secs = job.started.elapsed().as_secs_f64().max(0.001);
        let speed = done_b as f64 / secs;

        if job.finished.load(Ordering::Relaxed) {
            let outcome = job.outcome.lock().unwrap();
            let o = outcome.as_ref();
            ui.horizontal(|ui| {
                ui.set_min_height(40.0);
                let (msg, col) = match o {
                    Some(o) if o.fatal.is_some() => {
                        (format!("Export failed: {}", o.fatal.as_deref().unwrap_or("")), pal.danger)
                    }
                    Some(o) if o.cancelled => ("Export cancelled. Everything copied so far was saved.".to_string(), pal.fg),
                    _ => (
                        format!(
                            "Done: {done} copied, {skipped} already backed up, {failed} failed · {} in {:.0}s ({}/s)",
                            human_size(done_b),
                            secs,
                            human_size(speed as u64)
                        ),
                        if failed > 0 { pal.danger } else { pal.fg },
                    ),
                };
                ui.label(RichText::new(msg).color(col).family(bold_family()));
                ui.with_layout(ELayout::right_to_left(Align::Center), |ui| {
                    if let Some(o) = o {
                        if ui.add(accent_button(&pal, &st, "Show in Explorer")).clicked() {
                            let arg = if o.output.is_file() {
                                format!("/select,{}", o.output.display())
                            } else {
                                o.output.display().to_string()
                            };
                            let _ = std::process::Command::new("explorer").arg(arg).spawn();
                        }
                        if let Some(log) = &o.log_file {
                            if ui.add(soft_button(&pal, &st, "Open error log").min_size(vec2(0.0, 40.0))).clicked() {
                                let _ = std::process::Command::new("notepad").arg(log).spawn();
                            }
                        }
                    }
                    if ui.add(soft_button(&pal, &st, "Dismiss").min_size(vec2(0.0, 40.0))).clicked() {
                        self.job = None;
                    }
                });
            });
            return;
        }

        let frac = done_b as f32 / total as f32;
        let remaining = (total - done_b) as f64 / speed.max(1.0);
        ui.horizontal(|ui| {
            ui.add(
                egui::ProgressBar::new(frac)
                    .fill(pal.accent)
                    .corner_radius(CornerRadius::same(255))
                    .desired_width(ui.available_width() - 110.0)
                    .text(RichText::new(format!("{:.0}%", frac * 100.0)).color(Color32::WHITE)),
            );
            if ui.add(soft_button(&pal, &st, "Cancel").min_size(vec2(96.0, 34.0))).clicked() {
                job.cancel.store(true, Ordering::SeqCst);
            }
        });
        let current = job.current.lock().map(|c| c.clone()).unwrap_or_default();
        ui.label(
            RichText::new(format!(
                "{}/{} files · {} of {} · {}/s · about {} left{}    {}",
                done + skipped + failed,
                files,
                human_size(done_b),
                human_size(total),
                human_size(speed as u64),
                fmt_secs(remaining),
                if failed > 0 { format!(" · {failed} failed") } else { String::new() },
                current
            ))
            .color(pal.muted),
        );
        ui.ctx().request_repaint_after(Duration::from_millis(150));
    }

    // ------------------------------------------------------------------ export dialog

    fn export_dialog(&mut self, ctx: &egui::Context) {
        let (pal, st) = (self.pal, self.settings.clone());
        let Some(d) = &mut self.dialog else { return };
        let mut start = false;
        let mut close = false;
        let modal = egui::Modal::new(Id::unique("mackup-export-dialog"))
            .frame(modal_card(&pal, st.r_panel()))
            .show(ctx, |ui| {
                ui.set_width(600.0);
                ui.label(RichText::new(&d.title).font(bold(st.font_size * 1.4)));
                let bytes: u64 = d.sources.iter().map(|i| i.size).sum();
                if !d.from_files {
                    ui.label(RichText::new(format!("{} total", human_size(bytes))).color(pal.muted));
                }
                ui.add_space(12.0);

                section_label(ui, &pal, &st, "Format");
                let formats = [
                    (Format::Zip, CardIcon::Zip, "ZIP archive", "One file, stored without recompression. Easy to move or upload."),
                    (Format::Originals, CardIcon::Files, "Original files", "HEIC, JPG, PNG and MOV exactly as on the device. Re-runs copy only new items."),
                ];
                if let Some(v) = option_cards(ui, &pal, &st, &formats, d.format) {
                    d.format = v;
                    if !d.name_edited {
                        d.name = export::default_name(v, &d.device);
                    }
                }
                ui.add_space(12.0);

                section_label(ui, &pal, &st, "Folder structure");
                let mut layouts = vec![
                    (Layout::Dated, CardIcon::Calendar, "By date", "Year / Year-Month / Year-Month-Day"),
                    (Layout::Flat, CardIcon::Flat, "Flat", "Everything in one folder"),
                ];
                if d.from_files {
                    layouts.push((Layout::KeepFolders, CardIcon::Tree, "As on device", "Keep the device's folder structure"));
                }
                if let Some(v) = option_cards(ui, &pal, &st, &layouts, d.layout) {
                    d.layout = v;
                }
                ui.add_space(12.0);

                section_label(ui, &pal, &st, "Destination");
                let chosen = d.dest.is_some();
                Frame::new()
                    .fill(pal.control)
                    .stroke(Stroke::new(1.0, pal.border))
                    .corner_radius(CornerRadius::same(st.r_ctrl()))
                    .inner_margin(Margin::symmetric(14, 10))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            let (r, _) = ui.allocate_exact_size(vec2(26.0, 26.0), Sense::hover());
                            paint_card_icon(ui.painter(), CardIcon::Folder, r.center(), if chosen { pal.accent_text } else { pal.muted });
                            ui.with_layout(ELayout::right_to_left(Align::Center), |ui| {
                                if action_button(ui, &pal, &st, if chosen { "Change…" } else { "Browse…" }, false, true).clicked() {
                                    let mut dlg = rfd::FileDialog::new().set_title("Choose where to save the backup");
                                    if let Some(p) = &d.dest {
                                        dlg = dlg.set_directory(p);
                                    }
                                    if let Some(p) = dlg.pick_folder() {
                                        d.dest = Some(p);
                                    }
                                }
                                ui.with_layout(ELayout::left_to_right(Align::Center), |ui| {
                                    let (text, col) = match &d.dest {
                                        Some(p) => (p.display().to_string(), pal.fg),
                                        None => ("No folder chosen".to_string(), pal.muted),
                                    };
                                    ui.add(egui::Label::new(RichText::new(text).color(col)).truncate());
                                });
                            });
                        });
                    });
                ui.add_space(12.0);

                let zip = d.format == Format::Zip;
                section_label(ui, &pal, &st, if zip { "File name" } else { "Folder name" });
                Frame::new()
                    .fill(pal.well)
                    .stroke(Stroke::new(1.0, pal.border))
                    .corner_radius(CornerRadius::same(st.r_ctrl()))
                    .inner_margin(Margin::symmetric(12, 9))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            let suffix_w = if zip { 40.0 } else { 0.0 };
                            let hint = if zip { "Archive name" } else { "Leave empty to save straight into the destination" };
                            let r = ui.add(
                                egui::TextEdit::singleline(&mut d.name)
                                    .frame(egui::Frame::NONE)
                                    .margin(Margin::ZERO)
                                    .align(Align2::LEFT_CENTER)
                                    .hint_text(hint)
                                    .desired_width(ui.available_width() - suffix_w),
                            );
                            if r.changed() {
                                d.name_edited = true;
                            }
                            if zip {
                                ui.label(RichText::new(".zip").color(pal.muted));
                            }
                        });
                    });
                if let Some(dest) = &d.dest {
                    let out = export::output_path(dest, d.format, &d.name);
                    let note = if zip { "Saves as" } else { "Saves into" };
                    ui.add_space(4.0);
                    ui.add(
                        egui::Label::new(RichText::new(format!("{note} {}", out.display())).color(pal.muted).size(st.font_size * 0.88))
                            .truncate(),
                    );
                }
                ui.add_space(20.0);

                ui.with_layout(ELayout::right_to_left(Align::Center), |ui| {
                    if action_button(ui, &pal, &st, "Start export", true, d.dest.is_some() && !d.sources.is_empty()).clicked() {
                        start = true;
                    }
                    if action_button(ui, &pal, &st, "Cancel", false, true).clicked() {
                        close = true;
                    }
                });
            });
        if modal.should_close() {
            close = true;
        }
        if start {
            let d = self.dialog.take().unwrap();
            if let (Some(dest), Some(s)) = (d.dest, &self.session) {
                self.last_dest = Some(dest.clone());
                let job = Job {
                    device: s.device.clone(),
                    sources: d.sources,
                    dest,
                    format: d.format,
                    layout: d.layout,
                    name: d.name.trim().to_string(),
                };
                let c = ctx.clone();
                s.pause_thumbs.store(true, Ordering::Relaxed);
                self.job = Some(export::start(job, move || c.request_repaint()));
            }
        } else if close {
            self.dialog = None;
        }
    }

    // ------------------------------------------------------------------ settings dialog

    fn settings_dialog(&mut self, ctx: &egui::Context) {
        if !self.settings_open {
            return;
        }
        let (pal, cur) = (self.pal, self.settings.clone());
        let mut s = cur.clone();
        let mut fonts_changed = false;
        let mut apply_scale = false;
        let mut close = false;
        let mut tab = self.settings_tab;
        let fonts = self.fonts.clone();
        let modal = egui::Modal::new(Id::unique("mackup-settings"))
            .frame(modal_card(&pal, cur.r_panel()).inner_margin(Margin::ZERO))
            .show(ctx, |ui| {
                let fs = cur.font_size;
                let r = cur.r_panel();
                let (rect, _) = ui.allocate_exact_size(vec2(740.0, 470.0), Sense::hover());
                // Left panel: title and sections, on a darker background.
                let left = rect.with_max_x(rect.left() + 190.0);
                ui.painter().rect_filled(left, CornerRadius { nw: r, sw: r, ne: 0, se: 0 }, pal.well);
                ui.painter().vline(left.right(), left.y_range(), Stroke::new(1.0, pal.border));
                let mut lui = ui.new_child(egui::UiBuilder::new().max_rect(left.shrink2(vec2(14.0, 20.0))).layout(ELayout::top_down(Align::Min)));
                lui.add_space(2.0);
                lui.label(RichText::new("   Settings").font(bold(fs * 1.3)));
                lui.add_space(14.0);
                for (t, name) in [(SettingsTab::Appearance, "Appearance"), (SettingsTab::Text, "Text"), (SettingsTab::Export, "Export")] {
                    let (row, resp) = lui.allocate_exact_size(vec2(lui.available_width(), (fs * 2.4).max(32.0)), Sense::click());
                    let on = tab == t;
                    let fill = if on { pal.raised } else if resp.hovered() { pal.hover } else { Color32::TRANSPARENT };
                    lui.painter().rect_filled(row, CornerRadius::same(cur.r_ctrl()), fill);
                    if on {
                        let bar = Rect::from_min_size(row.left_center() + vec2(0.0, -8.0), vec2(3.0, 16.0));
                        lui.painter().rect_filled(bar, CornerRadius::same(2), pal.accent);
                    }
                    let font = if on { bold(fs) } else { FontId::proportional(fs) };
                    lui.painter().text(row.left_center() + vec2(14.0, 0.0), Align2::LEFT_CENTER, name, font, if on { pal.fg } else { pal.muted });
                    if resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                        tab = t;
                    }
                    lui.add_space(4.0);
                }

                // Right: the chosen section's options, then the buttons at the bottom right.
                let right = rect.with_min_x(left.right() + 1.0).shrink2(vec2(28.0, 24.0));
                let mut rui = ui.new_child(egui::UiBuilder::new().max_rect(right).layout(ELayout::top_down(Align::Min)));
                let ui = &mut rui;
                let title = match tab {
                    SettingsTab::Appearance => "Appearance",
                    SettingsTab::Text => "Text",
                    SettingsTab::Export => "Export",
                };
                ui.label(RichText::new(title).font(bold(fs * 1.15)));
                ui.add_space(14.0);
                let grid = |id: &str| egui::Grid::new(id.to_string()).num_columns(2).spacing([18.0, 16.0]).min_col_width(120.0);
                match tab {
                    SettingsTab::Appearance => {
                        grid("appearance").show(ui, |ui| {
                            ui.label("Theme");
                            segmented(ui, &pal, &cur, &[(ThemeMode::Dark, "Dark"), (ThemeMode::Light, "Light")], &mut s.theme, false);
                            ui.end_row();

                            ui.label("Shade");
                            match s.theme {
                                ThemeMode::Dark => {
                                    let opts: Vec<(usize, &str)> = DARK_LEVELS.iter().enumerate().map(|(i, (n, _))| (i, *n)).collect();
                                    segmented(ui, &pal, &cur, &opts, &mut s.dark_level, false);
                                }
                                ThemeMode::Light => {
                                    let opts: Vec<(usize, &str)> = LIGHT_LEVELS.iter().enumerate().map(|(i, (n, _))| (i, *n)).collect();
                                    segmented(ui, &pal, &cur, &opts, &mut s.light_level, false);
                                }
                            }
                            ui.end_row();

                            ui.label("Accent colour");
                            ui.horizontal(|ui| {
                                for c in ACCENT_PRESETS {
                                    let (r, resp) = ui.allocate_exact_size(vec2(26.0, 26.0), Sense::click());
                                    let on = s.accent == c;
                                    ui.painter().circle_filled(r.center(), 11.0, c);
                                    if on {
                                        ui.painter().circle_stroke(r.center(), 13.0, Stroke::new(2.0, pal.fg));
                                    } else if resp.hovered() {
                                        ui.painter().circle_stroke(r.center(), 13.0, Stroke::new(1.0, pal.muted));
                                    }
                                    if resp.clicked() {
                                        s.accent = c;
                                    }
                                }
                                let mut rgb = [s.accent.r(), s.accent.g(), s.accent.b()];
                                if ui.color_edit_button_srgb(&mut rgb).on_hover_text("Custom colour").changed() {
                                    s.accent = Color32::from_rgb(rgb[0], rgb[1], rgb[2]);
                                }
                            });
                            ui.end_row();

                            ui.label("Border radius");
                            slider_row(ui, &pal, &mut s.radius, 0.0..=28.0, 1.0, |v| format!("{v:.0} px"));
                            ui.end_row();

                            ui.label("Panel gap");
                            slider_row(ui, &pal, &mut s.gap, 0.0..=32.0, 1.0, |v| format!("{v:.0} px"));
                            ui.end_row();
                        });
                    }
                    SettingsTab::Text => {
                        grid("text").show(ui, |ui| {
                            ui.label("Font");
                            egui::ComboBox::from_id_salt("font").selected_text(s.font.clone()).width(220.0).show_ui(ui, |ui| {
                                for f in &fonts {
                                    if ui.selectable_label(s.font == *f, *f).clicked() && s.font != *f {
                                        s.font = f.to_string();
                                        fonts_changed = true;
                                    }
                                }
                            });
                            ui.end_row();

                            ui.label("Font size");
                            slider_row(ui, &pal, &mut s.font_size, 10.0..=22.0, 1.0, |v| format!("{v:.0} px"));
                            ui.end_row();

                            ui.label("UI scale");
                            let resp = slider_row(ui, &pal, &mut s.ui_scale, 0.75..=2.0, 0.05, |v| format!("{:.0}%", v * 100.0));
                            // Apply the zoom once the slider is released, so it doesn't move under the cursor.
                            if resp.drag_stopped() || (resp.changed() && !resp.dragged()) {
                                apply_scale = true;
                            }
                            ui.end_row();
                        });
                    }
                    SettingsTab::Export => {
                        grid("export").show(ui, |ui| {
                            ui.label("Ask where to save");
                            ui.horizontal(|ui| {
                                let ask = s.output.is_none();
                                if toggle_switch(ui, &pal, ask).clicked() {
                                    if ask {
                                        // Turning it off needs a folder to use instead.
                                        if let Some(p) = rfd::FileDialog::new().set_title("Default folder for exports").pick_folder() {
                                            s.output = Some(p);
                                        }
                                    } else {
                                        s.output = None;
                                    }
                                }
                                ui.label(RichText::new(if ask { "Every time" } else { "Off: always use the folder below" }).color(pal.muted));
                            });
                            ui.end_row();

                            if let Some(out) = s.output.clone() {
                                ui.label("Default folder");
                                ui.horizontal(|ui| {
                                    if ui.add(soft_button(&pal, &cur, "Change…")).clicked() {
                                        if let Some(p) = rfd::FileDialog::new().set_title("Default folder for exports").set_directory(&out).pick_folder() {
                                            s.output = Some(p);
                                        }
                                    }
                                    ui.add(egui::Label::new(RichText::new(out.display().to_string()).color(pal.muted)).truncate());
                                });
                                ui.end_row();
                            }
                        });
                    }
                }

                // Buttons, bottom right.
                let bar = Rect::from_min_max(pos2(right.left(), right.bottom() - 40.0), right.max);
                let mut bui = ui.new_child(egui::UiBuilder::new().max_rect(bar).layout(ELayout::right_to_left(Align::Center)));
                if action_button(&mut bui, &pal, &cur, "Done", true, true).clicked() {
                    close = true;
                }
                if action_button(&mut bui, &pal, &cur, "Reset to defaults", false, true).clicked() {
                    let keep = (s.tile, s.detailed, s.sidebar);
                    s = Settings::default();
                    (s.tile, s.detailed, s.sidebar) = keep;
                    fonts_changed = true;
                    apply_scale = true;
                }
            });
        self.settings_tab = tab;
        if modal.should_close() {
            close = true;
        }
        // Commit the zoom on close too, in case the slider was still held.
        if close && s.ui_scale != cur.ui_scale {
            apply_scale = true;
        }
        if s != cur || fonts_changed || apply_scale {
            self.set_appearance(ctx, s, fonts_changed, apply_scale);
        }
        if close {
            self.settings_open = false;
        }
    }

    fn empty_state(&mut self, ui: &mut Ui) {
        let (pal, st) = (self.pal, self.settings.clone());
        ui.vertical_centered(|ui| {
            ui.add_space((ui.available_height() * 0.28).max(20.0));
            ui.label(RichText::new("Connect your iPhone").font(bold(st.font_size * 1.6)));
            ui.add_space(6.0);
            ui.label(RichText::new("Plug it in with a USB cable, unlock it and tap “Trust This Computer”.").color(pal.muted));
            ui.label(
                RichText::new("Windows needs Apple's device driver: install the Apple Devices app (or iTunes).").color(pal.muted),
            );
            if let Some(e) = &self.device_error {
                ui.label(RichText::new(e).small().color(pal.danger));
            }
            ui.add_space(12.0);
            if ui.add(accent_button(&pal, &st, "Check again")).clicked() {
                self.connect_next = true;
                self.watcher.refresh();
            }
        });
    }
}

impl eframe::App for MackupApp {
    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.frame_no += 1;
        self.pump(&ctx);
        self.rebuild_view();

        let pal = self.pal;
        let st = self.settings.clone();
        let g = st.gap.round() as i8;
        let bg = |m: Margin| Frame::new().fill(pal.bg).inner_margin(m);

        // Docked, always visible: sidebar (full height), then header and footer, then the viewer.
        // The sidebar slides in and out; its contents keep their full width while it moves.
        let t = ctx.animate_bool_with_time(Id::unique("mackup-sidebar"), st.sidebar, 0.18);
        if t > 0.0 {
            egui::Panel::left("sidebar")
            .resizable(false)
            .show_separator_line(false)
            .exact_size((SIDEBAR_W + st.gap) * t)
            .frame(bg(Margin { left: (st.gap * t).round() as i8, right: 0, top: g, bottom: g }))
            .show(ui, |ui| {
                // Painted by hand with an explicit content rect: the sidebar must never be wider
                // than its panel, whatever its widgets ask for.
                let m = ui.max_rect();
                let outer = Rect::from_min_max(pos2(m.right() - SIDEBAR_W, m.top()), pos2(m.right() - 1.0, m.bottom()));
                ui.set_clip_rect(ui.clip_rect().intersect(m.with_min_x(ui.clip_rect().left())));
                let radius = CornerRadius::same(st.r_panel());
                let p = ui.painter();
                p.add(Shadow { offset: [0, 8], blur: 24, spread: 0, color: pal.shadow }.as_shape(outer, radius));
                p.rect(outer, radius, pal.panel, Stroke::new(1.0, pal.border), StrokeKind::Inside);
                let inner = Rect::from_min_max(outer.min + vec2(18.0, 14.0), outer.max - vec2(18.0, 18.0));
                let mut child = ui.new_child(egui::UiBuilder::new().max_rect(inner).layout(ELayout::top_down(Align::Min)));
                child.set_clip_rect(outer.shrink(1.0).intersect(ui.clip_rect()));
                self.sidebar(&mut child);
                ui.allocate_rect(outer.intersect(m), Sense::hover());
            });
        }
        egui::Panel::top("header")
            .resizable(false)
            .show_separator_line(false)
            .frame(bg(Margin { left: g, right: g, top: g, bottom: 0 }))
            .show(ui, |ui| {
                card(&pal, st.r_bar(), Margin { left: 9, right: 9, top: 8, bottom: 8 }).show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    self.header(ui);
                });
            });
        egui::Panel::bottom("footer")
            .resizable(false)
            .show_separator_line(false)
            .frame(bg(Margin { left: g, right: g, top: 0, bottom: g }))
            .show(ui, |ui| {
                card(&pal, st.r_bar(), Margin { left: 20, right: 10, top: 10, bottom: 10 }).show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    self.footer(ui);
                });
            });
        egui::CentralPanel::default().frame(bg(Margin::same(g))).show(ui, |ui| {
            card(&pal, st.r_panel(), Margin { left: 22, right: 10, top: 18, bottom: 0 }).show(ui, |ui| {
                ui.set_min_size(ui.available_size());
                match self.tab {
                    Tab::Photos => self.photos_main(ui),
                    Tab::Files => self.files_main(ui),
                }
            });
        });
        self.export_dialog(&ctx);
        self.settings_dialog(&ctx);
        self.viewer_ui(&ctx);
        self.device_prompt(&ctx);
    }
}

/// A fixed-size, left-aligned table cell.
fn cell(ui: &mut Ui, size: [f32; 2], widget: impl egui::Widget) -> Response {
    ui.allocate_ui_with_layout(vec2(size[0], size[1]), ELayout::left_to_right(Align::Center), |ui| {
        ui.set_min_size(vec2(size[0], size[1]));
        ui.add(widget)
    })
    .inner
}

fn toggle<T: std::hash::Hash + Eq>(set: &mut HashSet<T>, v: T) {
    if !set.remove(&v) {
        set.insert(v);
    }
}

fn placeholder(p: &Painter, pal: &Palette, r: Rect, radius: CornerRadius, name: &str, failed: bool) {
    p.rect_filled(r, radius, pal.well);
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_uppercase()).unwrap_or_default();
    let col = if failed { pal.muted } else { pal.faint };
    p.text(r.center(), Align2::CENTER_CENTER, ext, bold(13.0), col);
}

fn elide(s: &str, max: usize) -> String {
    if s.chars().count() <= max || max < 4 {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max - 1).collect();
        out.push('…');
        out
    }
}

fn fmt_secs(s: f64) -> String {
    let s = s as u64;
    if s >= 3600 {
        format!("{}h {}m", s / 3600, (s % 3600) / 60)
    } else if s >= 60 {
        format!("{}m {}s", s / 60, s % 60)
    } else {
        format!("{s}s")
    }
}
