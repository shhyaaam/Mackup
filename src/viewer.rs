//! Full-size viewing: a background thread that reads one file from the device (read only)
//! and either decodes it for the in-app viewer or, for videos, copies it to a temporary
//! folder on this PC so the default player can open it.
//!
//! Only the newest request matters: when the user flicks through photos, a read in progress
//! is abandoned as soon as a newer request arrives.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use crossbeam_channel::{Receiver, Sender};
use eframe::egui;
use image::metadata::Orientation;

use crate::model::{Item, Kind, exif_orientation};
use crate::source::{Conn, DeviceInfo};

/// Largest side of a decoded image. Bigger photos (48 MP) are scaled down to fit a GPU
/// texture comfortably; this is still sharper than any screen.
const MAX_SIDE: u32 = 4096;

pub struct ViewReq {
    pub item: Item,
    /// Videos: copy to a temporary file and open it in the default player.
    pub play: bool,
}

pub enum ViewMsg {
    Progress { id: String, done: u64, total: u64 },
    Image { id: String, img: egui::ColorImage, full: [u32; 2] },
    /// The video was copied here and opened.
    Opened { id: String, path: PathBuf },
    Error { id: String, error: String },
}

/// The folder videos are copied to for playback. Emptied when Mackup starts.
pub fn temp_dir() -> PathBuf {
    std::env::temp_dir().join("Mackup").join("viewer")
}

pub fn clear_temp() {
    let _ = std::fs::remove_dir_all(temp_dir());
}

pub fn thread(dev: &DeviceInfo, stop: &AtomicBool, rx: &Receiver<ViewReq>, tx: &Sender<ViewMsg>, ctx: &egui::Context) {
    crate::wpd::com_init(); // WIC (HEIC decoding) needs COM on this thread.
    let mut conn: Option<Conn> = None;
    while let Ok(mut req) = rx.recv() {
        // Skip to the newest request.
        while let Ok(r) = rx.try_recv() {
            req = r;
        }
        if stop.load(Ordering::Relaxed) {
            return;
        }
        let id = req.item.id.clone();
        let msg = match handle(dev, &mut conn, &req, rx, tx, ctx) {
            Ok(Some(m)) => m,
            Ok(None) => continue, // superseded by a newer request
            Err(e) => {
                // The connection may have dropped (phone locked); start afresh next time.
                conn = None;
                ViewMsg::Error { id, error: format!("{e:#}") }
            }
        };
        if tx.send(msg).is_err() {
            return;
        }
        ctx.request_repaint();
    }
}

fn handle(
    dev: &DeviceInfo,
    conn: &mut Option<Conn>,
    req: &ViewReq,
    rx: &Receiver<ViewReq>,
    tx: &Sender<ViewMsg>,
    ctx: &egui::Context,
) -> Result<Option<ViewMsg>> {
    let item = &req.item;
    let id = item.id.clone();
    // Videos copied earlier in this session are reused.
    let video_path = temp_dir().join(&item.name);
    if req.play && std::fs::metadata(&video_path).is_ok_and(|m| m.len() == item.size) {
        open_external(&video_path)?;
        return Ok(Some(ViewMsg::Opened { id, path: video_path }));
    }

    if conn.is_none() {
        *conn = Some(Conn::open(dev)?);
    }
    let c = conn.as_mut().unwrap();
    let mut bytes = Vec::with_capacity(item.size as usize);
    let superseded = AtomicBool::new(false);
    let never = AtomicBool::new(false);
    let mut last = Instant::now();
    let res = c.read_file(&item.id, &never, |b| {
        bytes.extend_from_slice(b);
        // Abandon this read when the user has already moved on.
        if !rx.is_empty() {
            superseded.store(true, Ordering::Relaxed);
            bail!("superseded");
        }
        if last.elapsed() > Duration::from_millis(100) {
            last = Instant::now();
            let _ = tx.send(ViewMsg::Progress { id: id.clone(), done: bytes.len() as u64, total: item.size });
            ctx.request_repaint();
        }
        Ok(())
    });
    if superseded.load(Ordering::Relaxed) {
        return Ok(None);
    }
    res.context("reading from the device")?;

    if req.play || item.kind == Kind::Video {
        std::fs::create_dir_all(temp_dir())?;
        let part = video_path.with_extension("mackup-part");
        std::fs::write(&part, &bytes)?;
        std::fs::rename(&part, &video_path)?;
        open_external(&video_path)?;
        return Ok(Some(ViewMsg::Opened { id, path: video_path }));
    }
    let (img, full) = decode(&bytes)?;
    Ok(Some(ViewMsg::Image { id, img, full }))
}

fn open_external(path: &std::path::Path) -> Result<()> {
    std::process::Command::new("explorer").arg(path).spawn().context("opening the default player")?;
    Ok(())
}

/// Decode a photo, upright (EXIF orientation applied) and at most [`MAX_SIDE`] pixels on
/// its longest side. Returns the image and the photo's full size.
fn decode(bytes: &[u8]) -> Result<(egui::ColorImage, [u32; 2])> {
    let mut img = match image::load_from_memory(bytes) {
        Ok(i) => i,
        // HEIC, TIFF, DNG, WebP, GIF, BMP…: Windows' own codecs.
        Err(_) => wic_decode(bytes)?,
    };
    let mut full = [img.width(), img.height()];
    if img.width().max(img.height()) > MAX_SIDE {
        img = img.resize(MAX_SIDE, MAX_SIDE, image::imageops::FilterType::Triangle);
    }
    let head = &bytes[..bytes.len().min(256 * 1024)];
    if let Some(o) = exif_orientation(head).and_then(|v| Orientation::from_exif(v as u8)) {
        img.apply_orientation(o);
        if (5..=8).contains(&o.to_exif()) {
            full.swap(0, 1);
        }
    }
    let rgba = img.to_rgba8();
    let size = [rgba.width() as usize, rgba.height() as usize];
    Ok((egui::ColorImage::from_rgba_unmultiplied(size, rgba.as_raw()), full))
}

/// Decode with the Windows Imaging Component, which handles HEIC when the HEIF extension
/// (installed with Windows 10/11 by default) is present. Scales down while decoding.
fn wic_decode(bytes: &[u8]) -> Result<image::DynamicImage> {
    use windows::Win32::Graphics::Imaging::*;
    use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
    use windows::Win32::UI::Shell::SHCreateMemStream;
    unsafe {
        let factory: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
        let stream = SHCreateMemStream(Some(bytes)).ok_or_else(|| anyhow!("out of memory"))?;
        let decoder = factory
            .CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnDemand)
            .context("this format can't be decoded on this PC (for HEIC, install HEIF Image Extensions from the Microsoft Store)")?;
        let frame = decoder.GetFrame(0)?;
        let (mut w, mut h) = (0u32, 0u32);
        frame.GetSize(&mut w, &mut h)?;
        if w == 0 || h == 0 {
            bail!("empty image");
        }
        let scale = (MAX_SIDE as f64 / w.max(h) as f64).min(1.0);
        let (sw, sh) = (((w as f64 * scale).round() as u32).max(1), ((h as f64 * scale).round() as u32).max(1));
        let source: IWICBitmapSource = if scale < 1.0 {
            let scaler = factory.CreateBitmapScaler()?;
            scaler.Initialize(&frame, sw, sh, WICBitmapInterpolationModeFant)?;
            scaler.into()
        } else {
            frame.into()
        };
        let rgba = WICConvertBitmapSource(&GUID_WICPixelFormat32bppRGBA, &source)?;
        let mut buf = vec![0u8; (sw * sh * 4) as usize];
        rgba.CopyPixels(std::ptr::null(), sw * 4, &mut buf)?;
        let img = image::RgbaImage::from_raw(sw, sh, buf).ok_or_else(|| anyhow!("bad pixel buffer"))?;
        Ok(image::DynamicImage::ImageRgba8(img))
    }
}
