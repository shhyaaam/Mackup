//! Background threads for one connected device: library scan, thumbnails and the file browser.
//! Each thread owns its own connection (AFC or WPD) so the UI never blocks on USB I/O.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use crossbeam_channel::{Receiver, Sender, TryRecvError, unbounded};
use eframe::egui;

use image::metadata::Orientation;

use crate::afc;
use crate::model::{Item, Kind, exif_orientation, exif_thumbnail};
use crate::source::{Conn, DeviceInfo};

pub enum ScanMsg {
    Items(Vec<Item>),
    /// Objects (bulk) or folders (walk) processed so far.
    Progress { folders: usize },
    /// A folder still failed after retries; its contents are missing from the view.
    Unreadable(String),
    Done,
    Error(String),
}

pub enum BrowseMsg {
    Listed { parent: String, items: Vec<Item> },
    Error { parent: String, error: String },
}

pub struct Session {
    pub device: DeviceInfo,
    pub scan_rx: Receiver<ScanMsg>,
    /// A tile that needs a thumbnail.
    pub thumb_tx: Sender<Item>,
    /// (object id, image). The same id can arrive twice: first the raw thumbnail, then
    /// a rotated one once the photo's EXIF orientation is known.
    pub thumb_rx: Receiver<(String, Option<egui::ColorImage>)>,
    pub browse_tx: Sender<String>,
    pub browse_rx: Receiver<BrowseMsg>,
    /// Set while an export runs so thumbnails don't compete for USB bandwidth.
    pub pause_thumbs: Arc<AtomicBool>,
    /// Set when the device lists files but won't send any data, even after reconnecting.
    /// Apple's driver can get stuck like this; only unplugging the iPhone clears it.
    pub transfer_stuck: Arc<AtomicBool>,
    /// Full-size viewer: requests and results (see `viewer.rs`).
    pub view_tx: Sender<crate::viewer::ViewReq>,
    pub view_rx: Receiver<crate::viewer::ViewMsg>,
    stop: Arc<AtomicBool>,
}

impl Drop for Session {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

impl Session {
    pub fn start(device: DeviceInfo, ctx: egui::Context) -> Session {
        let stop = Arc::new(AtomicBool::new(false));
        let pause_thumbs = Arc::new(AtomicBool::new(false));
        let scanning = Arc::new(AtomicBool::new(true));
        let transfer_stuck = Arc::new(AtomicBool::new(false));

        let (scan_tx, scan_rx) = unbounded();
        {
            let (dev, stop, ctx, scanning) = (device.clone(), stop.clone(), ctx.clone(), scanning.clone());
            thread::Builder::new()
                .name("mackup-scan".into())
                .spawn(move || {
                    scan_thread(&dev, &stop, &scan_tx, &ctx);
                    scanning.store(false, Ordering::Relaxed);
                })
                .expect("spawn scan thread");
        }

        let (thumb_tx, thumb_req_rx) = unbounded::<Item>();
        let (thumb_res_tx, thumb_rx) = unbounded();
        {
            let (dev, stop, pause, ctx, scanning, stuck) =
                (device.clone(), stop.clone(), pause_thumbs.clone(), ctx.clone(), scanning.clone(), transfer_stuck.clone());
            thread::Builder::new()
                .name("mackup-thumbs".into())
                .spawn(move || thumb_thread(&dev, &stop, &pause, &scanning, &stuck, &thumb_req_rx, &thumb_res_tx, &ctx))
                .expect("spawn thumbnail thread");
        }

        let (browse_tx, browse_req_rx) = unbounded::<String>();
        let (browse_res_tx, browse_rx) = unbounded();
        {
            let (dev, ctx) = (device.clone(), ctx.clone());
            thread::Builder::new()
                .name("mackup-browse".into())
                .spawn(move || browse_thread(&dev, &browse_req_rx, &browse_res_tx, &ctx))
                .expect("spawn browse thread");
        }

        let (view_tx, view_req_rx) = unbounded();
        let (view_res_tx, view_rx) = unbounded();
        {
            let (dev, stop, ctx) = (device.clone(), stop.clone(), ctx.clone());
            thread::Builder::new()
                .name("mackup-viewer".into())
                .spawn(move || crate::viewer::thread(&dev, &stop, &view_req_rx, &view_res_tx, &ctx))
                .expect("spawn viewer thread");
        }

        Session { device, scan_rx, thumb_tx, thumb_rx, browse_tx, browse_rx, pause_thumbs, transfer_stuck, view_tx, view_rx, stop }
    }
}

/// Walk the whole device tree and stream every photo/video to the UI in batches.
fn scan_thread(dev: &DeviceInfo, stop: &AtomicBool, tx: &Sender<ScanMsg>, ctx: &egui::Context) {
    let mut conn = match Conn::open(dev) {
        Ok(c) => c,
        Err(e) => {
            let _ = tx.send(ScanMsg::Error(format!("{e:#}")));
            ctx.request_repaint();
            return;
        }
    };
    let res = scan_media(
        &mut conn,
        dev.media_root(),
        stop,
        &mut |items| {
            let _ = tx.send(ScanMsg::Items(items));
            ctx.request_repaint();
        },
        &mut |folders| {
            let _ = tx.send(ScanMsg::Progress { folders });
        },
        &mut |err| {
            let _ = tx.send(ScanMsg::Unreadable(err));
        },
    );
    let _ = tx.send(match res {
        Ok(_) => ScanMsg::Done,
        Err(e) => ScanMsg::Error(format!("{e:#}")),
    });
    ctx.request_repaint();
}

/// Find every photo and video on the device.
///
/// Walks every folder. A folder that fails even after retries goes to `on_unreadable`
/// instead of being silently dropped. Every media item is reported exactly once.
pub fn scan_media(
    conn: &mut Conn,
    root: &str,
    stop: &AtomicBool,
    on_items: &mut dyn FnMut(Vec<Item>),
    on_progress: &mut dyn FnMut(usize),
    on_unreadable: &mut dyn FnMut(String),
) -> anyhow::Result<()> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut stack = vec![(root.to_string(), root.to_string())];
    let mut batch = Vec::new();
    let mut folders = 0usize;
    while let Some((folder, folder_name)) = stack.pop() {
        if stop.load(Ordering::Relaxed) {
            anyhow::bail!("cancelled");
        }
        folders += 1;
        let (children, errors) = match conn.list(&folder) {
            Ok(c) => c,
            Err(e) if folder == root => return Err(e),
            Err(e) => {
                on_unreadable(format!("{folder_name}: {e:#}"));
                continue;
            }
        };
        for e in errors {
            on_unreadable(format!("{folder_name}/{e}"));
        }
        for item in children {
            if stop.load(Ordering::Relaxed) {
                anyhow::bail!("cancelled");
            }
            match item.kind {
                Kind::Folder => stack.push((item.id, item.name)),
                k if k.is_media() => {
                    if seen.insert(item.id.clone()) {
                        batch.push(item);
                    }
                }
                _ => {}
            }
            if batch.len() >= 200 {
                on_items(std::mem::take(&mut batch));
                on_progress(folders);
            }
        }
        if !batch.is_empty() {
            on_items(std::mem::take(&mut batch));
        }
        on_progress(folders);
    }
    Ok(())
}

/// Serve thumbnail requests newest-first, so whatever is on screen right now loads first.
///
/// * AFC: the Photos app's own thumbnail (`PhotoData/Thumbnails/V2/.../5005.JPG`), with the
///   orientation checked from the first 64 KB of the original. Partial reads are fine here.
/// * WPD: Apple's PTP thumbnails are in sensor orientation with no EXIF tag, and partial
///   reads upset the driver, so the rotation is fixed in a second, lower-priority phase:
///   when no thumbnails are waiting, read the whole original, parse its orientation, and
///   send a rotated replacement.
fn thumb_thread(
    dev: &DeviceInfo,
    stop: &AtomicBool,
    pause: &AtomicBool,
    scanning: &AtomicBool,
    stuck: &AtomicBool,
    rx: &Receiver<Item>,
    tx: &Sender<(String, Option<egui::ColorImage>)>,
    ctx: &egui::Context,
) {
    let Ok(mut conn) = Conn::open(dev) else { return };
    let mut pending: Vec<Item> = Vec::new();
    let mut to_orient: Vec<(String, image::DynamicImage)> = Vec::new();
    let mut orientations: HashMap<String, Orientation> = HashMap::new();
    let mut consecutive_failures = 0;
    let mut failures_since_success = 0;
    loop {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        // WPD orientation reads move whole files over USB, so hold them back while the
        // library scan is still running.
        let can_orient = !to_orient.is_empty() && !scanning.load(Ordering::Relaxed);
        if pending.is_empty() && !can_orient {
            match rx.recv_timeout(Duration::from_millis(250)) {
                Ok(r) => pending.push(r),
                Err(crossbeam_channel::RecvTimeoutError::Timeout) => continue,
                Err(_) => return,
            }
        }
        loop {
            match rx.try_recv() {
                Ok(r) => pending.push(r),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return,
            }
        }
        while pause.load(Ordering::Relaxed) && !stop.load(Ordering::Relaxed) {
            thread::sleep(Duration::from_millis(200));
        }

        // Phase 1: thumbnails, newest request first.
        if let Some(item) = pending.pop() {
            let out = match &mut conn {
                Conn::Afc(c) => {
                    let mut img = afc_thumb(c, &item);
                    if img.is_none() {
                        consecutive_failures += 1;
                        // A run of failures usually means the session dropped (phone locked).
                        if consecutive_failures >= 3 && c.reconnect().is_ok() {
                            consecutive_failures = 0;
                            img = afc_thumb(c, &item);
                        }
                    } else {
                        consecutive_failures = 0;
                    }
                    img.as_ref().map(to_color_image)
                }
                Conn::Wpd(c) => {
                    let mut bytes = c.dev().thumbnail(&item.id);
                    if bytes.is_err() {
                        // Some items have no thumbnail, but a run of failures means the
                        // connection died (the phone locked, say). Reconnect and try once more.
                        consecutive_failures += 1;
                        if consecutive_failures >= 3 && c.reconnect().is_ok() {
                            consecutive_failures = 0;
                            bytes = c.dev().thumbnail(&item.id);
                        }
                    } else {
                        consecutive_failures = 0;
                    }
                    if bytes.is_ok() {
                        failures_since_success = 0;
                        stuck.store(false, Ordering::Relaxed);
                    } else {
                        failures_since_success += 1;
                        if failures_since_success >= 12 {
                            stuck.store(true, Ordering::Relaxed);
                            ctx.request_repaint();
                        }
                    }
                    let img = bytes.ok().and_then(|b| decode_thumb(&b));
                    let mut out = img.as_ref().map(to_color_image);
                    if let Some(img) = img {
                        match orientations.get(&item.id) {
                            Some(o) => {
                                let mut r = img;
                                r.apply_orientation(*o);
                                out = Some(to_color_image(&r));
                            }
                            None if has_exif_orientation(&item.name) => {
                                to_orient.push((item.id.clone(), img));
                                if to_orient.len() > 400 {
                                    to_orient.remove(0);
                                }
                            }
                            None => {}
                        }
                    }
                    out
                }
            };
            if tx.send((item.id, out)).is_err() {
                return;
            }
            ctx.request_repaint();
            continue;
        }

        // Phase 2 (WPD only): idle, so fix the orientation of recently shown photos.
        if !can_orient {
            continue;
        }
        if let Some((obj, mut img)) = to_orient.pop() {
            let o = conn
                .read_head(&obj, 128 * 1024)
                .ok()
                .and_then(|head| exif_orientation(&head))
                .and_then(|v| Orientation::from_exif(v as u8))
                .unwrap_or(Orientation::NoTransforms);
            orientations.insert(obj.clone(), o);
            if o != Orientation::NoTransforms {
                img.apply_orientation(o);
                if tx.send((obj, Some(to_color_image(&img)))).is_err() {
                    return;
                }
                ctx.request_repaint();
            }
        }
    }
}

/// An upright thumbnail over AFC.
fn afc_thumb(c: &mut afc::Conn, item: &Item) -> Option<image::DynamicImage> {
    let ext = item.name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
    if let Some(mut img) = c.photos_thumbnail(&item.id).ok().and_then(|b| decode_thumb(&b)) {
        // The Photos app renders these upright. Guard anyway: if the photo is rotated 90°
        // but the thumbnail is still landscape, it is in sensor orientation, so rotate it.
        if has_exif_orientation(&item.name) && img.width() > img.height() {
            if let Some(o) = c.read_head(&item.id, 64 * 1024).ok().and_then(|h| exif_orientation(&h)) {
                if (5..=8).contains(&o) {
                    if let Some(o) = Orientation::from_exif(o as u8) {
                        img.apply_orientation(o);
                    }
                }
            }
        }
        return Some(img);
    }
    // No Photos thumbnail (a file outside the camera roll, say): make one from the file.
    match ext.as_str() {
        "jpg" | "jpeg" => {
            let head = c.read_head(&item.id, 256 * 1024).ok()?;
            let mut img = decode_thumb(exif_thumbnail(&head)?)?;
            // EXIF thumbnails are stored in sensor orientation.
            if let Some(o) = exif_orientation(&head).and_then(|v| Orientation::from_exif(v as u8)) {
                img.apply_orientation(o);
            }
            Some(img)
        }
        "png" if item.size <= 8 << 20 => {
            let mut bytes = Vec::with_capacity(item.size as usize);
            let never = AtomicBool::new(false);
            c.read_file(&item.id, &never, |b| {
                bytes.extend_from_slice(b);
                Ok(())
            })
            .ok()?;
            decode_thumb(&bytes)
        }
        _ => None,
    }
}

fn has_exif_orientation(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    n.ends_with(".heic") || n.ends_with(".heif") || n.ends_with(".jpg") || n.ends_with(".jpeg")
}

pub const THUMB_PX: u32 = 192;

fn decode_thumb(bytes: &[u8]) -> Option<image::DynamicImage> {
    use image::ImageDecoder;
    let mut decoder =
        image::ImageReader::new(std::io::Cursor::new(bytes)).with_guessed_format().ok()?.into_decoder().ok()?;
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let mut img = image::DynamicImage::from_decoder(decoder).ok()?;
    img.apply_orientation(orientation);
    Some(if img.width() > THUMB_PX || img.height() > THUMB_PX { img.thumbnail(THUMB_PX, THUMB_PX) } else { img })
}

fn to_color_image(img: &image::DynamicImage) -> egui::ColorImage {
    let rgba = img.to_rgba8();
    egui::ColorImage::from_rgba_unmultiplied([rgba.width() as usize, rgba.height() as usize], rgba.as_raw())
}

fn browse_thread(dev: &DeviceInfo, rx: &Receiver<String>, tx: &Sender<BrowseMsg>, ctx: &egui::Context) {
    let mut conn = match Conn::open(dev) {
        Ok(c) => c,
        Err(e) => {
            // Report the failure for every request so the UI isn't left waiting.
            while let Ok(parent) = rx.recv() {
                let _ = tx.send(BrowseMsg::Error { parent, error: format!("{e:#}") });
                ctx.request_repaint();
            }
            return;
        }
    };
    while let Ok(parent) = rx.recv() {
        let msg = match conn.list(&parent) {
            Ok((mut items, _)) => {
                items.sort_by(|a, b| {
                    (a.kind != Kind::Folder, a.name.to_lowercase()).cmp(&(b.kind != Kind::Folder, b.name.to_lowercase()))
                });
                BrowseMsg::Listed { parent, items }
            }
            Err(e) => BrowseMsg::Error { parent, error: format!("{e:#}") },
        };
        if tx.send(msg).is_err() {
            return;
        }
        ctx.request_repaint();
    }
}

/// Watches for iPhones being plugged in or unplugged: lists devices about once a second on
/// its own thread and sends the list whenever it changes (and always the first time).
pub struct DeviceWatcher {
    pub rx: Receiver<Result<Vec<DeviceInfo>, String>>,
    /// Ask for a fresh list now.
    kick: Sender<()>,
}

impl DeviceWatcher {
    pub fn start(ctx: egui::Context) -> DeviceWatcher {
        let (tx, rx) = crossbeam_channel::unbounded();
        let (kick, kick_rx) = crossbeam_channel::unbounded::<()>();
        std::thread::Builder::new()
            .name("device-watcher".into())
            .spawn(move || {
                crate::wpd::com_init();
                let mut last: Option<Result<Vec<DeviceInfo>, String>> = None;
                loop {
                    let now = crate::source::list_devices();
                    if last.as_ref() != Some(&now) {
                        if tx.send(now.clone()).is_err() {
                            return;
                        }
                        ctx.request_repaint();
                        last = Some(now);
                    }
                    match kick_rx.recv_timeout(std::time::Duration::from_millis(1000)) {
                        // A kick always sends, so "Check again" visibly does something.
                        Ok(()) => {
                            while kick_rx.try_recv().is_ok() {}
                            last = None;
                        }
                        Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
                        Err(crossbeam_channel::RecvTimeoutError::Disconnected) => return,
                    }
                }
            })
            .expect("spawn device watcher");
        DeviceWatcher { rx, kick }
    }

    pub fn refresh(&self) {
        let _ = self.kick.send(());
    }
}
