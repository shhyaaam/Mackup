//! Background threads for one connected device: library scan, thumbnails and the file browser.
//! Each thread owns its own WPD connection so the UI never blocks on USB I/O.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use crossbeam_channel::{Receiver, Sender, TryRecvError, unbounded};
use eframe::egui;

use image::metadata::Orientation;

use crate::model::{Item, Kind, exif_orientation};
use crate::wpd::{self, Conn, DeviceInfo};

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
    /// (object id, file name) of a tile that needs a thumbnail.
    pub thumb_tx: Sender<(String, String)>,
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
            let (id, stop, ctx, scanning) = (device.id.clone(), stop.clone(), ctx.clone(), scanning.clone());
            thread::Builder::new()
                .name("mackup-scan".into())
                .spawn(move || {
                    scan_thread(&id, &stop, &scan_tx, &ctx);
                    scanning.store(false, Ordering::Relaxed);
                })
                .expect("spawn scan thread");
        }

        let (thumb_tx, thumb_req_rx) = unbounded::<(String, String)>();
        let (thumb_res_tx, thumb_rx) = unbounded();
        {
            let (id, stop, pause, ctx, scanning, stuck) =
                (device.id.clone(), stop.clone(), pause_thumbs.clone(), ctx.clone(), scanning.clone(), transfer_stuck.clone());
            thread::Builder::new()
                .name("mackup-thumbs".into())
                .spawn(move || thumb_thread(&id, &stop, &pause, &scanning, &stuck, &thumb_req_rx, &thumb_res_tx, &ctx))
                .expect("spawn thumbnail thread");
        }

        let (browse_tx, browse_req_rx) = unbounded::<String>();
        let (browse_res_tx, browse_rx) = unbounded();
        {
            let (id, ctx) = (device.id.clone(), ctx.clone());
            thread::Builder::new()
                .name("mackup-browse".into())
                .spawn(move || browse_thread(&id, &browse_req_rx, &browse_res_tx, &ctx))
                .expect("spawn browse thread");
        }

        Session { device, scan_rx, thumb_tx, thumb_rx, browse_tx, browse_rx, pause_thumbs, transfer_stuck, stop }
    }
}

/// Walk the whole device tree and stream every photo/video to the UI in batches.
fn scan_thread(id: &str, stop: &AtomicBool, tx: &Sender<ScanMsg>, ctx: &egui::Context) {
    wpd::com_init();
    let mut conn = match Conn::open(id) {
        Ok(c) => c,
        Err(e) => {
            let _ = tx.send(ScanMsg::Error(format!("{e:#}")));
            ctx.request_repaint();
            return;
        }
    };
    let res = scan_media(
        &mut conn,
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
    stop: &AtomicBool,
    on_items: &mut dyn FnMut(Vec<Item>),
    on_progress: &mut dyn FnMut(usize),
    on_unreadable: &mut dyn FnMut(String),
) -> anyhow::Result<()> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut stack = vec![("DEVICE".to_string(), "Device".to_string())];
    let mut batch = Vec::new();
    let mut folders = 0usize;
    while let Some((folder, folder_name)) = stack.pop() {
        if stop.load(Ordering::Relaxed) {
            anyhow::bail!("cancelled");
        }
        folders += 1;
        let children = match conn.retry(|d| d.children(&folder)) {
            Ok(c) => c,
            Err(e) if folder == "DEVICE" => return Err(e),
            Err(e) => {
                on_unreadable(format!("{folder_name}: {e:#}"));
                continue;
            }
        };
        // Apple's driver pages object metadata in from the phone lazily. Asking for the
        // *last* child first makes it load the whole folder in one go; asking front to back
        // pages it in slowly (~13 items/s vs thousands/s).
        if let Some(last) = children.last() {
            let _ = conn.dev().item(last, &folder);
        }
        for child in children {
            if stop.load(Ordering::Relaxed) {
                anyhow::bail!("cancelled");
            }
            if seen.contains(&child) {
                continue;
            }
            let item = match conn.retry(|d| d.item(&child, &folder)) {
                Ok(i) => i,
                Err(e) => {
                    on_unreadable(format!("{folder_name}/{child}: {e:#}"));
                    continue;
                }
            };
            match item.kind {
                Kind::Folder => stack.push((item.id, item.name)),
                k if k.is_media() => {
                    seen.insert(item.id.clone());
                    batch.push(item);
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
/// Apple's thumbnails are in sensor orientation with no EXIF tag. The rotation exists only
/// in the original file, and partial reads upset the driver, so it is fixed in a second,
/// lower-priority phase: when no thumbnails are waiting, read the whole original (at USB
/// speed), parse its orientation, and send a rotated replacement.
fn thumb_thread(
    id: &str,
    stop: &AtomicBool,
    pause: &AtomicBool,
    scanning: &AtomicBool,
    stuck: &AtomicBool,
    rx: &Receiver<(String, String)>,
    tx: &Sender<(String, Option<egui::ColorImage>)>,
    ctx: &egui::Context,
) {
    wpd::com_init();
    let Ok(mut conn) = Conn::open(id) else { return };
    let mut pending: Vec<(String, String)> = Vec::new();
    let mut to_orient: Vec<(String, image::DynamicImage)> = Vec::new();
    let mut orientations: HashMap<String, Orientation> = HashMap::new();
    let mut consecutive_failures = 0;
    let mut failures_since_success = 0;
    loop {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        // Orientation reads move whole files over USB, so hold them back while the library
        // scan is still running.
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
        if let Some((obj, name)) = pending.pop() {
            let mut bytes = conn.dev().thumbnail(&obj);
            if bytes.is_err() {
                // Some items have no thumbnail, but a run of failures means the
                // connection died (the phone locked, say). Reconnect and try once more.
                consecutive_failures += 1;
                if consecutive_failures >= 3 && conn.reconnect().is_ok() {
                    consecutive_failures = 0;
                    bytes = conn.dev().thumbnail(&obj);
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
                match orientations.get(&obj) {
                    Some(o) => {
                        let mut r = img;
                        r.apply_orientation(*o);
                        out = Some(to_color_image(&r));
                    }
                    None if has_exif_orientation(&name) => {
                        to_orient.push((obj.clone(), img));
                        if to_orient.len() > 400 {
                            to_orient.remove(0);
                        }
                    }
                    None => {}
                }
            }
            if tx.send((obj, out)).is_err() {
                return;
            }
            ctx.request_repaint();
            continue;
        }

        // Phase 2: idle, so fix the orientation of recently shown photos.
        if !can_orient {
            continue;
        }
        if let Some((obj, mut img)) = to_orient.pop() {
            let mut head = Vec::with_capacity(128 * 1024);
            let never = AtomicBool::new(false);
            let read = conn.dev().read_file(&obj, &never, |b| {
                let room = (128 * 1024usize).saturating_sub(head.len());
                head.extend_from_slice(&b[..b.len().min(room)]);
                Ok(()) // keep reading to the end: never abandon a stream part-way
            });
            let o = read
                .ok()
                .and_then(|_| exif_orientation(&head))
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

fn browse_thread(id: &str, rx: &Receiver<String>, tx: &Sender<BrowseMsg>, ctx: &egui::Context) {
    wpd::com_init();
    let mut conn = match Conn::open(id) {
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
        let msg = match conn.retry(|d| d.children(&parent)) {
            Ok(ids) => {
                let mut items: Vec<Item> = ids.iter().filter_map(|c| conn.retry(|d| d.item(c, &parent)).ok()).collect();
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
