//! The Mackup user interface (egui).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Align, Align2, Button, Color32, CornerRadius, FontId, Frame, Id, Layout as ELayout, Margin,
    Pos2, Rect, RichText, ScrollArea, Sense, Shadow, Stroke, TextureHandle, TextureOptions,
    pos2, vec2,
};

use chrono::Datelike;

use crate::export::{self, Format, Job, Layout, Progress};
use crate::model::{DateKey, GroupBy, Item, Kind, human_size};
use crate::workers::{BrowseMsg, ScanMsg, Session};
use crate::wpd::{self, DeviceInfo};

// ---------------------------------------------------------------------------------------
// Theme: minimal and flat. Every layer of depth is 5 RGB units darker than its parent.

pub const FG: Color32 = Color32::from_rgb(0x25, 0x25, 0x25);
pub const ACCENT: Color32 = Color32::from_rgb(0x22, 0xAA, 0xDD);
const BASE: u8 = 0xDA;
const STEP: u8 = 5;

/// Background colour for nesting depth `d` (0 = window background #DADADA).
pub fn layer(d: u8) -> Color32 {
    let v = BASE.saturating_sub(STEP * d);
    Color32::from_rgb(v, v, v)
}

pub fn apply_theme(ctx: &egui::Context) {
    ctx.set_theme(egui::ThemePreference::Light);
    ctx.all_styles_mut(|style| {
        let v = &mut style.visuals;
        v.dark_mode = false;
        v.override_text_color = Some(FG);
        v.panel_fill = layer(0);
        v.window_fill = layer(1);
        v.window_stroke = Stroke::NONE;
        v.window_shadow = Shadow::NONE;
        v.popup_shadow = Shadow::NONE;
        v.window_corner_radius = CornerRadius::same(8);
        v.menu_corner_radius = CornerRadius::same(6);
        v.faint_bg_color = layer(1);
        v.extreme_bg_color = layer(2);
        v.hyperlink_color = ACCENT;
        v.selection.bg_fill = ACCENT;
        v.selection.stroke = Stroke::new(1.0, Color32::WHITE);
        let w = &mut v.widgets;
        for (wv, fill) in [
            (&mut w.noninteractive, layer(1)),
            (&mut w.inactive, layer(2)),
            (&mut w.hovered, layer(3)),
            (&mut w.active, ACCENT),
            (&mut w.open, layer(3)),
        ] {
            wv.bg_fill = fill;
            wv.weak_bg_fill = fill;
            wv.bg_stroke = Stroke::NONE;
            wv.corner_radius = CornerRadius::same(4);
            wv.fg_stroke = Stroke::new(1.5, FG);
            wv.expansion = 0.0;
        }
        w.active.fg_stroke = Stroke::new(1.5, Color32::WHITE);
        style.spacing.item_spacing = vec2(8.0, 6.0);
        style.spacing.button_padding = vec2(10.0, 5.0);
    });
}

fn panel_frame(depth: u8) -> Frame {
    Frame::new().fill(layer(depth)).inner_margin(Margin::symmetric(12, 8))
}

fn accent_button(text: &str) -> Button<'static> {
    Button::new(RichText::new(text.to_string()).color(Color32::WHITE).strong()).fill(ACCENT)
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
}

pub struct MackupApp {
    devices: Vec<DeviceInfo>,
    device_error: Option<String>,
    last_device_poll: Instant,
    session: Option<Session>,
    tab: Tab,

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
    tile: f32,

    // Files
    path: Vec<Item>,
    listing: Option<Result<Vec<Item>, String>>,
    file_sel: HashMap<String, Item>,

    // Export
    dialog: Option<ExportDialog>,
    job: Option<Arc<Progress>>,
    last_dest: Option<PathBuf>,
}

fn root_item() -> Item {
    Item { id: "DEVICE".into(), parent: String::new(), name: "Device".into(), size: 0, date: None, kind: Kind::Folder }
}

fn poll_devices() -> Result<Vec<DeviceInfo>, String> {
    // Run on a fresh MTA thread: the UI thread is an OLE STA owned by the windowing layer.
    std::thread::spawn(|| {
        wpd::com_init();
        wpd::list_devices().map_err(|e| format!("{e:#}"))
    })
    .join()
    .unwrap_or_else(|_| Err("device enumeration crashed".into()))
}

impl MackupApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        apply_theme(&cc.egui_ctx);
        let mut app = MackupApp {
            devices: Vec::new(),
            device_error: None,
            last_device_poll: Instant::now(),
            session: None,
            tab: Tab::Photos,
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
            tile: 140.0,
            path: vec![root_item()],
            listing: None,
            file_sel: HashMap::new(),
            dialog: None,
            job: None,
            last_dest: None,
        };
        app.refresh_devices(&cc.egui_ctx);
        app
    }

    fn refresh_devices(&mut self, ctx: &egui::Context) {
        self.last_device_poll = Instant::now();
        match poll_devices() {
            Ok(d) => {
                self.devices = d;
                self.device_error = None;
            }
            Err(e) => self.device_error = Some(e),
        }
        let still_there = self
            .session
            .as_ref()
            .is_some_and(|s| self.devices.iter().any(|d| d.id == s.device.id));
        if !still_there {
            self.session = None;
            if let Some(d) = self.devices.first().cloned() {
                self.connect(d, ctx);
            }
        }
    }

    fn connect(&mut self, device: DeviceInfo, ctx: &egui::Context) {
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
        self.path = vec![root_item()];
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
        // Export finished?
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
        self.dialog = Some(ExportDialog {
            title: title.into(),
            sources,
            format: Format::Zip,
            layout: if from_files { Layout::KeepFolders } else { Layout::Dated },
            from_files,
            dest: self.last_dest.clone(),
        });
    }

    // ------------------------------------------------------------------ top bar

    fn top_bar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label(RichText::new("Mackup").size(20.0).strong().color(ACCENT));
            ui.add_space(12.0);

            let current = self.session.as_ref().map(|s| s.device.name.clone()).unwrap_or_else(|| "No device".into());
            let mut pick: Option<DeviceInfo> = None;
            egui::ComboBox::from_id_salt("device").selected_text(current).width(200.0).show_ui(ui, |ui| {
                for d in &self.devices {
                    let on = self.session.as_ref().is_some_and(|s| s.device.id == d.id);
                    if ui.selectable_label(on, &d.name).clicked() {
                        pick = Some(d.clone());
                    }
                }
            });
            if let Some(d) = pick {
                self.connect(d, ui.ctx());
            }
            if ui.button("Refresh").clicked() {
                self.session = None;
                self.refresh_devices(ui.ctx());
            }

            ui.add_space(16.0);
            ui.selectable_value(&mut self.tab, Tab::Photos, "Photos");
            ui.selectable_value(&mut self.tab, Tab::Files, "Files");

            let unreadable = &self.unreadable;
            ui.with_layout(ELayout::right_to_left(Align::Center), |ui| {
                if !unreadable.is_empty() {
                    let shown: Vec<&str> = unreadable.iter().take(15).map(String::as_str).collect();
                    ui.label(
                        RichText::new(format!("{} unreadable, keep the iPhone unlocked and press Refresh", unreadable.len()))
                            .color(Color32::from_rgb(0xB0, 0x30, 0x30)),
                    )
                    .on_hover_text(shown.join("
"));
                }
                match &self.scan {
                ScanState::Scanning { folders } => {
                    ui.label(format!("Scanning… {} items in {folders} folders", self.items.len()));
                    ui.spinner();
                }
                ScanState::Done => {
                    ui.label(format!("{} photos & videos", self.items.len()));
                }
                ScanState::Error(_) => {
                    ui.label(RichText::new("Could not read device").color(Color32::from_rgb(0xB0, 0x30, 0x30)));
                }
                ScanState::Idle => {}
                }
            });
        });
    }

    // ------------------------------------------------------------------ photos

    fn filters_panel(&mut self, ui: &mut egui::Ui) {
        ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
            let mut changed = false;
            ui.label(RichText::new("SHOW").small().strong());
            ui.horizontal(|ui| {
                for (k, t) in [(KindFilter::All, "All"), (KindFilter::Photos, "Photos"), (KindFilter::Videos, "Videos")] {
                    changed |= ui.selectable_value(&mut self.kind_filter, k, t).changed();
                }
            });
            ui.add_space(8.0);
            ui.label(RichText::new("GROUP BY").small().strong());
            ui.horizontal_wrapped(|ui| {
                for (g, t) in [(GroupBy::None, "None"), (GroupBy::Year, "Year"), (GroupBy::Month, "Month"), (GroupBy::Day, "Day")] {
                    changed |= ui.selectable_value(&mut self.group_by, g, t).changed();
                }
            });
            ui.add_space(8.0);
            ui.label(RichText::new("DATES").small().strong());

            let total: usize = self.tree.years.values().flat_map(|m| m.values()).flat_map(|d| d.values()).sum::<usize>()
                + self.tree.undated;
            if ui.selectable_label(self.date_filter == DateFilter::All, format!("All dates  ({total})")).clicked() {
                self.date_filter = DateFilter::All;
                changed = true;
            }
            let years: Vec<i32> = self.tree.years.keys().rev().copied().collect();
            for y in years {
                let months = self.tree.years[&y].clone();
                let ycount: usize = months.values().flat_map(|d| d.values()).sum();
                let yopen = self.expanded_years.contains(&y);
                ui.horizontal(|ui| {
                    if ui.small_button(if yopen { "-" } else { "+" }).clicked() {
                        toggle(&mut self.expanded_years, y);
                    }
                    let key = DateKey { year: Some(y), month: None, day: None };
                    if ui.selectable_label(self.date_filter == DateFilter::On(key), format!("{y}  ({ycount})")).clicked() {
                        self.date_filter = DateFilter::On(key);
                        changed = true;
                    }
                });
                if !yopen {
                    continue;
                }
                for (m, days) in months.iter().rev() {
                    let mcount: usize = days.values().sum();
                    let mopen = self.expanded_months.contains(&(y, *m));
                    ui.horizontal(|ui| {
                        ui.add_space(18.0);
                        if ui.small_button(if mopen { "-" } else { "+" }).clicked() {
                            toggle(&mut self.expanded_months, (y, *m));
                        }
                        let key = DateKey { year: Some(y), month: Some(*m), day: None };
                        let label = format!("{}  ({mcount})", crate::model::month_name(*m));
                        if ui.selectable_label(self.date_filter == DateFilter::On(key), label).clicked() {
                            self.date_filter = DateFilter::On(key);
                            changed = true;
                        }
                    });
                    if !mopen {
                        continue;
                    }
                    for (d, n) in days.iter().rev() {
                        ui.horizontal(|ui| {
                            ui.add_space(52.0);
                            let key = DateKey { year: Some(y), month: Some(*m), day: Some(*d) };
                            if ui.selectable_label(self.date_filter == DateFilter::On(key), format!("{d}  ({n})")).clicked() {
                                self.date_filter = DateFilter::On(key);
                                changed = true;
                            }
                        });
                    }
                }
            }
            if self.tree.undated > 0
                && ui
                    .selectable_label(self.date_filter == DateFilter::Undated, format!("Unknown date  ({})", self.tree.undated))
                    .clicked()
            {
                self.date_filter = DateFilter::Undated;
                changed = true;
            }

            ui.add_space(12.0);
            ui.label(RichText::new("SELECTION").small().strong());
            ui.horizontal(|ui| {
                if ui.button("Select shown").clicked() {
                    for &i in &self.view.order {
                        self.selected.insert(self.items[i].id.clone());
                    }
                }
                if ui.button("Clear").clicked() {
                    self.selected.clear();
                }
            });
            ui.add_space(12.0);
            ui.label(RichText::new("TILE SIZE").small().strong());
            ui.add(egui::Slider::new(&mut self.tile, 90.0..=260.0).show_value(false).trailing_fill(true));
            if changed {
                self.dirty = true;
                self.anchor = None;
            }
        });
    }

    fn photo_grid(&mut self, ui: &mut egui::Ui) {
        const GAP: f32 = 8.0;
        const HEADER_H: f32 = 40.0;
        const LABEL_H: f32 = 18.0;
        let width = ui.available_width() - 12.0;
        // Fit as many columns of the preferred size as possible, then stretch to fill.
        let cols = ((width + GAP) / (self.tile + GAP)).floor().max(1.0) as usize;
        let tile = ((width - GAP * (cols as f32 - 1.0)) / cols as f32).floor();
        let cell_w = tile + GAP;
        let cell_h = tile + LABEL_H + GAP;

        // Layout rows: (y, height, Header(group) | Tiles(start..end in order)).
        enum Row {
            Header(usize),
            Tiles(usize, usize),
        }
        let show_headers = self.group_by != GroupBy::None;
        let mut rows: Vec<(f32, f32, Row)> = Vec::new();
        let mut y = 0.0;
        for (gi, (_, range)) in self.view.groups.iter().enumerate() {
            if show_headers {
                rows.push((y, HEADER_H, Row::Header(gi)));
                y += HEADER_H;
            }
            let mut s = range.start;
            while s < range.end {
                let e = (s + cols).min(range.end);
                rows.push((y, cell_h, Row::Tiles(s, e)));
                y += cell_h;
                s = e;
            }
        }
        let total_h = y + 8.0;

        let mut clicked: Option<(usize, egui::Modifiers)> = None;
        let mut group_toggle: Option<usize> = None;
        let mut requests: Vec<(String, String)> = Vec::new();
        let frame_no = self.frame_no;

        ScrollArea::vertical().auto_shrink(false).show_viewport(ui, |ui, vp| {
            ui.set_height(total_h);
            ui.set_width(width);
            let origin = ui.max_rect().min;
            let first = rows.partition_point(|(ry, rh, _)| ry + rh < vp.min.y);
            for (ry, rh, row) in &rows[first..] {
                if *ry > vp.max.y {
                    break;
                }
                match row {
                    Row::Header(gi) => {
                        let (label, range) = &self.view.groups[*gi];
                        let rect = Rect::from_min_size(origin + vec2(0.0, *ry), vec2(width, *rh));
                        let bytes: u64 = self.view.order[range.clone()].iter().map(|&i| self.items[i].size).sum();
                        let p = ui.painter();
                        p.text(
                            rect.left_center() + vec2(2.0, 4.0),
                            Align2::LEFT_CENTER,
                            label,
                            FontId::proportional(17.0),
                            FG,
                        );
                        let all_sel = self.view.order[range.clone()].iter().all(|&i| self.selected.contains(&self.items[i].id));
                        let btn = Rect::from_min_size(rect.right_center() + vec2(-110.0, -10.0), vec2(110.0, 24.0));
                        let info = Rect::from_min_size(rect.right_center() + vec2(-330.0, -10.0), vec2(210.0, 24.0));
                        ui.put(info, egui::Label::new(RichText::new(format!("{} · {}", range.len(), human_size(bytes))).small()));
                        if ui.put(btn, Button::new(if all_sel { "Deselect" } else { "Select group" })).clicked() {
                            group_toggle = Some(*gi);
                        }
                    }
                    Row::Tiles(s, e) => {
                        for (col, pos) in (*s..*e).enumerate() {
                            let idx = self.view.order[pos];
                            let item = &self.items[idx];
                            let rect = Rect::from_min_size(
                                origin + vec2(col as f32 * cell_w, *ry),
                                vec2(tile, tile + LABEL_H),
                            );
                            let resp = ui.interact(rect, Id::unique(("tile", &item.id)), Sense::click());
                            let selected = self.selected.contains(&item.id);
                            let fill = if selected {
                                ACCENT
                            } else if resp.hovered() {
                                layer(3)
                            } else {
                                layer(2)
                            };
                            let p = ui.painter();
                            p.rect_filled(rect, CornerRadius::same(6), fill);
                            let img_area = Rect::from_min_size(rect.min + vec2(5.0, 5.0), vec2(tile - 10.0, tile - 10.0));

                            match self.thumbs.get_mut(&item.id) {
                                Some(Thumb::Ready(tex, seen)) => {
                                    *seen = frame_no;
                                    let sz = tex.resolution_vec2();
                                    let scale = (img_area.width() / sz.x).min(img_area.height() / sz.y);
                                    let r = Rect::from_center_size(img_area.center(), sz * scale);
                                    p.image(tex.id(), r, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), Color32::WHITE);
                                }
                                Some(Thumb::Requested) => placeholder(p, img_area, &item.name, false),
                                Some(Thumb::Failed) => placeholder(p, img_area, &item.name, true),
                                None => {
                                    placeholder(p, img_area, &item.name, false);
                                    requests.push((item.id.clone(), item.name.clone()));
                                }
                            }
                            if item.kind == Kind::Video {
                                let b = Rect::from_min_size(img_area.min + vec2(4.0, 4.0), vec2(42.0, 16.0));
                                p.rect_filled(b, CornerRadius::same(3), ACCENT);
                                p.text(b.center(), Align2::CENTER_CENTER, "VIDEO", FontId::proportional(10.0), Color32::WHITE);
                            }
                            if selected {
                                let c = Pos2::new(img_area.right() - 12.0, img_area.top() + 12.0);
                                p.circle_filled(c, 10.0, ACCENT);
                                p.text(c, Align2::CENTER_CENTER, "✔", FontId::proportional(12.0), Color32::WHITE);
                            }
                            let text_col = if selected { Color32::WHITE } else { FG };
                            p.text(
                                pos2(rect.left() + 6.0, rect.bottom() - 11.0),
                                Align2::LEFT_CENTER,
                                elide(&item.name, ((tile - 12.0) / 6.2) as usize),
                                FontId::proportional(11.0),
                                text_col,
                            );
                            let resp = resp.on_hover_text(format!(
                                "{}\n{}\n{}",
                                item.name,
                                human_size(item.size),
                                item.date.map(|d| d.format("%Y-%m-%d %H:%M").to_string()).unwrap_or_else(|| "Unknown date".into())
                            ));
                            if resp.clicked() {
                                clicked = Some((pos, ui.input(|i| i.modifiers)));
                            }
                        }
                    }
                }
            }
        });

        if let Some(s) = &self.session {
            for (id, name) in requests {
                if s.thumb_tx.send((id.clone(), name)).is_ok() {
                    self.thumbs.insert(id, Thumb::Requested);
                }
            }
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

    // ------------------------------------------------------------------ files

    fn files_view(&mut self, ui: &mut egui::Ui) {
        // Breadcrumb bar (depth 1).
        let mut nav: Option<usize> = None;
        Frame::new().fill(layer(1)).corner_radius(CornerRadius::same(6)).inner_margin(Margin::same(6)).show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                if ui.add_enabled(self.path.len() > 1, Button::new("Up")).clicked() {
                    nav = Some(self.path.len() - 2);
                }
                for (i, p) in self.path.iter().enumerate() {
                    if i > 0 {
                        ui.label("›");
                    }
                    let name = if i == 0 {
                        self.session.as_ref().map(|s| s.device.name.as_str()).unwrap_or("Device")
                    } else {
                        p.name.as_str()
                    };
                    if ui.selectable_label(i + 1 == self.path.len(), name).clicked() {
                        nav = Some(i);
                    }
                }
                ui.with_layout(ELayout::right_to_left(Align::Center), |ui| {
                    if ui.button("Reload").clicked() {
                        nav = Some(self.path.len() - 1);
                    }
                });
            });
        });
        if let Some(i) = nav {
            self.path.truncate(i + 1);
            self.request_listing();
        }
        ui.add_space(6.0);

        let items = match &self.listing {
            None => {
                ui.horizontal(|ui| {
                    ui.spinner();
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
            ui.add_sized([60.0, 18.0], egui::Label::new(RichText::new("TYPE").small().strong()));
            ui.add_sized([ui.available_width() - 260.0, 18.0], egui::Label::new(RichText::new("NAME").small().strong()));
            ui.add_sized([100.0, 18.0], egui::Label::new(RichText::new("SIZE").small().strong()));
            ui.add_sized([140.0, 18.0], egui::Label::new(RichText::new("DATE").small().strong()));
        });

        let mut open: Option<Item> = None;
        ScrollArea::vertical().auto_shrink(false).show_rows(ui, 28.0, items.len(), |ui, range| {
            for it in &items[range] {
                ui.horizontal(|ui| {
                    ui.set_height(24.0);
                    let mut on = self.file_sel.contains_key(&it.id);
                    if ui.checkbox(&mut on, "").changed() {
                        if on {
                            self.file_sel.insert(it.id.clone(), it.clone());
                        } else {
                            self.file_sel.remove(&it.id);
                        }
                    }
                    let (tag, col) = match it.kind {
                        Kind::Folder => ("FOLDER", ACCENT),
                        Kind::Image => ("IMAGE", FG),
                        Kind::Video => ("VIDEO", FG),
                        Kind::File => ("FILE", FG),
                    };
                    ui.add_sized([60.0, 20.0], egui::Label::new(RichText::new(tag).small().color(col)));
                    let w = ui.available_width() - 260.0;
                    if it.kind == Kind::Folder {
                        if ui.add_sized([w, 20.0], Button::new(RichText::new(&it.name).strong()).frame(false)).clicked() {
                            open = Some(it.clone());
                        }
                    } else {
                        ui.add_sized([w, 20.0], egui::Label::new(&it.name).truncate());
                    }
                    let size = if it.kind == Kind::Folder { String::new() } else { human_size(it.size) };
                    ui.add_sized([100.0, 20.0], egui::Label::new(size));
                    let date = it.date.map(|d| d.format("%Y-%m-%d %H:%M").to_string()).unwrap_or_default();
                    ui.add_sized([140.0, 20.0], egui::Label::new(date));
                });
            }
        });
        if let Some(it) = open {
            self.path.push(it);
            self.request_listing();
        }
    }

    // ------------------------------------------------------------------ bottom bar

    fn bottom_bar(&mut self, ui: &mut egui::Ui) {
        if let Some(job) = self.job.clone() {
            self.job_status(ui, &job);
            return;
        }
        ui.horizontal(|ui| match self.tab {
            Tab::Photos => {
                let sel_bytes: u64 = self.items.iter().filter(|i| self.selected.contains(&i.id)).map(|i| i.size).sum();
                ui.label(format!(
                    "{} shown · {}    |    {} selected · {}",
                    self.view.order.len(),
                    human_size(self.view.bytes),
                    self.selected.len(),
                    human_size(sel_bytes)
                ));
                ui.with_layout(ELayout::right_to_left(Align::Center), |ui| {
                    let can = self.session.is_some() && !self.items.is_empty();
                    if ui.add_enabled(can, accent_button("Back up all…")).clicked() {
                        let all = self.items.clone();
                        self.open_export(&format!("Back up all {} items", all.len()), all, false);
                    }
                    if ui.add_enabled(!self.selected.is_empty(), Button::new("Export selected…")).clicked() {
                        let sel = self.selected_items();
                        self.open_export(&format!("Export {} selected items", sel.len()), sel, false);
                    }
                    if ui.add_enabled(!self.view.order.is_empty(), Button::new("Export shown…")).clicked() {
                        let shown: Vec<Item> = self.view.order.iter().map(|&i| self.items[i].clone()).collect();
                        self.open_export(&format!("Export {} shown items", shown.len()), shown, false);
                    }
                });
            }
            Tab::Files => {
                ui.label(format!("{} selected", self.file_sel.len()));
                ui.with_layout(ELayout::right_to_left(Align::Center), |ui| {
                    if ui.add_enabled(!self.file_sel.is_empty(), accent_button("Export selected…")).clicked() {
                        let sel: Vec<Item> = self.file_sel.values().cloned().collect();
                        self.open_export(&format!("Export {} selected files/folders", sel.len()), sel, true);
                    }
                    if ui.add_enabled(!self.file_sel.is_empty(), Button::new("Clear")).clicked() {
                        self.file_sel.clear();
                    }
                });
            }
        });
    }

    fn job_status(&mut self, ui: &mut egui::Ui, job: &Arc<Progress>) {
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
                let (msg, col) = match o {
                    Some(o) if o.fatal.is_some() => (format!("Export failed: {}", o.fatal.as_deref().unwrap_or("")), Color32::from_rgb(0xB0, 0x30, 0x30)),
                    Some(o) if o.cancelled => ("Export cancelled. Everything copied so far was saved.".to_string(), FG),
                    _ => (
                        format!(
                            "Done: {done} copied, {skipped} already backed up, {failed} failed, {} in {:.0}s ({}/s)",
                            human_size(done_b),
                            secs,
                            human_size(speed as u64)
                        ),
                        FG,
                    ),
                };
                ui.label(RichText::new(msg).color(col));
                ui.with_layout(ELayout::right_to_left(Align::Center), |ui| {
                    if ui.button("Dismiss").clicked() {
                        self.job = None;
                    }
                    if let Some(o) = o {
                        if let Some(log) = &o.log_file {
                            if ui.button("Open error log").clicked() {
                                let _ = std::process::Command::new("notepad").arg(log).spawn();
                            }
                        }
                        if ui.add(accent_button("Show in Explorer")).clicked() {
                            let arg = if o.output.is_file() {
                                format!("/select,{}", o.output.display())
                            } else {
                                o.output.display().to_string()
                            };
                            let _ = std::process::Command::new("explorer").arg(arg).spawn();
                        }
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
                    .fill(ACCENT)
                    .desired_width(ui.available_width() - 110.0)
                    .text(RichText::new(format!("{:.0}%", frac * 100.0)).color(FG)),
            );
            if ui.button("Cancel").clicked() {
                job.cancel.store(true, Ordering::SeqCst);
            }
        });
        let current = job.current.lock().map(|c| c.clone()).unwrap_or_default();
        ui.label(format!(
            "{}/{} files · {} of {} · {}/s · about {} left{}    {}",
            done + skipped + failed,
            files,
            human_size(done_b),
            human_size(total),
            human_size(speed as u64),
            fmt_secs(remaining),
            if failed > 0 { format!(" · {failed} failed") } else { String::new() },
            current
        ));
        ui.ctx().request_repaint_after(Duration::from_millis(150));
    }

    // ------------------------------------------------------------------ export dialog

    fn export_dialog(&mut self, ctx: &egui::Context) {
        let Some(d) = &mut self.dialog else { return };
        let mut start = false;
        let mut close = false;
        let modal = egui::Modal::new(Id::unique("mackup-export-dialog"))
            .frame(Frame::new().fill(layer(1)).corner_radius(CornerRadius::same(10)).inner_margin(Margin::same(20)))
            .show(ctx, |ui| {
                ui.set_width(460.0);
                ui.label(RichText::new(&d.title).size(18.0).strong());
                let bytes: u64 = d.sources.iter().map(|i| i.size).sum();
                if !d.from_files {
                    ui.label(format!("{} total", human_size(bytes)));
                }
                ui.add_space(10.0);

                ui.label(RichText::new("FORMAT").small().strong());
                Frame::new().fill(layer(2)).corner_radius(CornerRadius::same(6)).inner_margin(Margin::same(8)).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.radio_value(&mut d.format, Format::Zip, "ZIP archive (single file, stored without recompression)");
                    ui.radio_value(&mut d.format, Format::Originals, "Original files (HEIC / JPG / PNG / MOV, exactly as on the device)");
                    if d.format == Format::Originals {
                        ui.label(RichText::new("Files already in the destination are skipped, so running it again only copies new items.").small());
                    }
                });
                ui.add_space(8.0);
                ui.label(RichText::new("FOLDER STRUCTURE").small().strong());
                Frame::new().fill(layer(2)).corner_radius(CornerRadius::same(6)).inner_margin(Margin::same(8)).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.radio_value(&mut d.layout, Layout::Dated, "By date: Year / Year-Month / Year-Month-Day");
                    ui.radio_value(&mut d.layout, Layout::Flat, "Flat: everything in one folder");
                    if d.from_files {
                        ui.radio_value(&mut d.layout, Layout::KeepFolders, "Keep the device's folder structure");
                    }
                });
                ui.add_space(8.0);
                ui.label(RichText::new("DESTINATION").small().strong());
                ui.horizontal(|ui| {
                    let text = d.dest.as_ref().map(|p| p.display().to_string()).unwrap_or_else(|| "No folder chosen".into());
                    if ui.button("Browse…").clicked() {
                        let mut dlg = rfd::FileDialog::new().set_title("Choose where to save the backup");
                        if let Some(p) = &d.dest {
                            dlg = dlg.set_directory(p);
                        }
                        if let Some(p) = dlg.pick_folder() {
                            d.dest = Some(p);
                        }
                    }
                    ui.add(egui::Label::new(text).truncate());
                });
                ui.add_space(14.0);
                ui.horizontal(|ui| {
                    if ui.add_enabled(d.dest.is_some() && !d.sources.is_empty(), accent_button("Start export")).clicked() {
                        start = true;
                    }
                    if ui.button("Cancel").clicked() {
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
                    device_id: s.device.id.clone(),
                    device_name: s.device.name.clone(),
                    sources: d.sources,
                    dest,
                    format: d.format,
                    layout: d.layout,
                };
                let c = ctx.clone();
                s.pause_thumbs.store(true, Ordering::Relaxed);
                self.job = Some(export::start(job, move || c.request_repaint()));
            }
        } else if close {
            self.dialog = None;
        }
    }

    fn empty_state(&mut self, ui: &mut egui::Ui) {
        ui.vertical_centered(|ui| {
            ui.add_space(ui.available_height() * 0.3);
            ui.label(RichText::new("Connect your iPhone").size(22.0).strong());
            ui.add_space(6.0);
            ui.label("Plug it in with a USB cable, unlock it and tap “Trust This Computer”.");
            ui.label("Windows needs Apple's device driver: install the Apple Devices app (or iTunes).");
            if let Some(e) = &self.device_error {
                ui.label(RichText::new(e).small());
            }
            ui.add_space(10.0);
            if ui.add(accent_button("Check again")).clicked() {
                self.refresh_devices(ui.ctx());
            }
        });
    }
}

impl eframe::App for MackupApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.frame_no += 1;
        self.pump(&ctx);
        if self.session.is_none() && self.last_device_poll.elapsed() > Duration::from_secs(3) {
            self.refresh_devices(&ctx);
        }
        if self.session.is_none() {
            ctx.request_repaint_after(Duration::from_secs(3));
        }
        self.rebuild_view();

        egui::Panel::top("top").frame(panel_frame(1)).show(ui, |ui| self.top_bar(ui));
        egui::Panel::bottom("bottom").frame(panel_frame(1)).show(ui, |ui| self.bottom_bar(ui));

        if self.session.is_none() {
            egui::CentralPanel::default().frame(panel_frame(0)).show(ui, |ui| self.empty_state(ui));
            return;
        }
        match self.tab {
            Tab::Photos => {
                egui::Panel::left("filters")
                    .resizable(false)
                    .exact_size(230.0)
                    .frame(panel_frame(1))
                    .show(ui, |ui| self.filters_panel(ui));
                egui::CentralPanel::default()
                    .frame(Frame::new().fill(layer(0)).inner_margin(Margin::same(12)))
                    .show(ui, |ui| {
                        if self.session.as_ref().is_some_and(|s| s.transfer_stuck.load(Ordering::Relaxed)) {
                            Frame::new()
                                .fill(Color32::from_rgb(0xB0, 0x30, 0x30))
                                .corner_radius(CornerRadius::same(6))
                                .inner_margin(Margin::same(10))
                                .show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    ui.label(
                                        RichText::new(
                                            "The iPhone is listing photos but not sending any data. Unplug it, plug it back in,                                              unlock it, then press Refresh.",
                                        )
                                        .color(Color32::WHITE)
                                        .strong(),
                                    );
                                });
                            ui.add_space(8.0);
                        }
                        if let ScanState::Error(e) = &self.scan {
                            ui.label(RichText::new(format!("Could not read the device: {e}")).strong());
                            ui.label("Unlock the iPhone, tap “Trust”, then press Refresh.");
                            return;
                        }
                        if self.items.is_empty() {
                            ui.vertical_centered(|ui| {
                                ui.add_space(80.0);
                                if matches!(self.scan, ScanState::Done) {
                                    ui.label("No photos found. Make sure the iPhone is unlocked and trusts this computer, then press Refresh.");
                                } else {
                                    ui.spinner();
                                    ui.label("Reading your photo library… (keep the iPhone unlocked)");
                                }
                            });
                            return;
                        }
                        self.photo_grid(ui);
                    });
            }
            Tab::Files => {
                egui::CentralPanel::default()
                    .frame(Frame::new().fill(layer(0)).inner_margin(Margin::same(12)))
                    .show(ui, |ui| self.files_view(ui));
            }
        }
        self.export_dialog(&ctx);
    }
}

fn toggle<T: std::hash::Hash + Eq>(set: &mut HashSet<T>, v: T) {
    if !set.remove(&v) {
        set.insert(v);
    }
}

fn placeholder(p: &egui::Painter, r: Rect, name: &str, failed: bool) {
    p.rect_filled(r, CornerRadius::same(4), layer(3));
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_uppercase()).unwrap_or_default();
    let col = if failed { FG } else { FG.gamma_multiply(0.5) };
    p.text(r.center(), Align2::CENTER_CENTER, ext, FontId::proportional(14.0), col);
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
