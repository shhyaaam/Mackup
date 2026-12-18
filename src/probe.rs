//! Headless self-tests against the connected device. Everything here is read only on the
//! device; exports are written to the given output folder on this PC.
//!
//! * `mackup --probe [out_dir] [--afc|--wpd]`: scan, thumbnail, header read, raw read
//!   speed, a ZIP export (verified) and an originals export run twice (incremental).
//! * `mackup --bench-read [--afc|--wpd]`: raw read throughput with 1, 2 and 3 connections.
//!
//! Without `--afc`/`--wpd` the first device is used, which is the iPhone over AFC when
//! AFC is available. Run once with each flag to compare the two protocols.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};

use crate::export::{self, Format, Job, Layout};
use crate::model::{Item, exif_orientation, human_size};
use crate::source::{self, Conn, DeviceInfo, Protocol};
use crate::wpd;

/// Pick the device to test, honouring `--afc` / `--wpd`.
fn pick_device(args: &[String]) -> Result<DeviceInfo> {
    wpd::com_init();
    let devices = source::list_devices().map_err(anyhow::Error::msg)?;
    for d in &devices {
        println!(
            "device: {} [{}] {}{}",
            d.name,
            d.proto.short(),
            d.id,
            d.note.as_ref().map(|n| format!("  (why not AFC: {n})")).unwrap_or_default()
        );
    }
    let want = if args.iter().any(|a| a == "--wpd") {
        Some(Protocol::Wpd)
    } else if args.iter().any(|a| a == "--afc") {
        Some(Protocol::Afc)
    } else {
        None
    };
    let pick = match want {
        // An iPhone over AFC also exists over WPD, as its fallback.
        Some(Protocol::Wpd) => devices
            .iter()
            .find_map(|d| d.fallback.as_deref().cloned())
            .or_else(|| devices.iter().find(|d| d.proto == Protocol::Wpd && d.is_apple()).cloned())
            .or_else(|| devices.iter().find(|d| d.proto == Protocol::Wpd).cloned()),
        Some(p) => devices.iter().find(|d| d.proto == p).cloned(),
        None => devices.first().cloned(),
    };
    match pick {
        Some(d) => {
            println!("using: {} over {}", d.name, d.proto.short());
            Ok(d)
        }
        None => bail!("no matching device connected"),
    }
}

pub fn run(out: PathBuf, args: &[String]) -> Result<()> {
    let d = pick_device(args)?;
    let mut conn = Conn::open(&d)?;

    let t = Instant::now();
    let mut media: Vec<Item> = Vec::new();
    let never = AtomicBool::new(false);
    let mut last_print = Instant::now();
    crate::workers::scan_media(
        &mut conn,
        d.media_root(),
        &never,
        &mut |items| media.extend(items),
        &mut |n| {
            if last_print.elapsed() > Duration::from_secs(3) {
                last_print = Instant::now();
                println!("[{:6.1}s] {n} folders", t.elapsed().as_secs_f64());
            }
        },
        &mut |e| println!("UNREADABLE {e}"),
    )?;
    let dt = t.elapsed().as_secs_f64();
    let bytes: u64 = media.iter().map(|m| m.size).sum();
    println!(
        "scan: {} media ({}), {:.1}s ({:.0} items/s)",
        media.len(),
        human_size(bytes),
        dt,
        media.len() as f64 / dt
    );
    let dated = media.iter().filter(|m| m.date.is_some()).count();
    println!("dated: {dated}/{}", media.len());
    // Newest first, as the UI shows them.
    media.sort_by(|a, b| b.date.cmp(&a.date).then_with(|| a.name.cmp(&b.name)));
    for m in media.iter().take(3) {
        println!("  sample: {} {} {:?} {:?}", m.id, human_size(m.size), m.date, m.kind);
    }
    if media.is_empty() {
        bail!("no media found (is the phone unlocked and trusted?)");
    }

    // Thumbnails.
    let t = Instant::now();
    let thumb = match &mut conn {
        Conn::Afc(c) => c.photos_thumbnail(&media[0].id),
        Conn::Wpd(c) => c.dev().thumbnail(&media[0].id),
    };
    match thumb {
        Ok(b) => println!(
            "thumbnail: {} bytes in {:?}, decodes: {}",
            b.len(),
            t.elapsed(),
            image::load_from_memory(&b).map(|i| format!("{}x{}", i.width(), i.height())).unwrap_or_else(|e| e.to_string())
        ),
        Err(e) => println!("thumbnail: FAILED {e:#}"),
    }

    // Header reads (orientation): cheap on AFC only.
    if conn.cheap_partial_reads() {
        let t = Instant::now();
        let mut found = 0;
        let sample: Vec<&Item> = media.iter().filter(|m| m.kind == crate::model::Kind::Image).take(20).collect();
        for m in &sample {
            if let Ok(h) = conn.read_head(&m.id, 64 * 1024) {
                if exif_orientation(&h).is_some() {
                    found += 1;
                }
            }
        }
        println!("header reads: {} files in {:?}, orientation found in {found}", sample.len(), t.elapsed());
    }

    // Raw device read throughput over the first ~200 MB.
    let t = Instant::now();
    let (mut total, mut mismatched, mut n) = (0u64, 0, 0);
    for m in &media {
        let got = conn.read_file(&m.id, &never, |_| Ok(()))?;
        if got != m.size {
            mismatched += 1;
        }
        total += got;
        n += 1;
        if total > 200 << 20 {
            break;
        }
    }
    let dt = t.elapsed().as_secs_f64();
    println!(
        "raw read: {n} files, {} in {dt:.1}s = {}/s, size mismatches: {mismatched}",
        human_size(total),
        human_size((total as f64 / dt) as u64)
    );
    // Release this connection before the exports open their own: on WPD, files this
    // connection just read can be reported "in use" to another one.
    drop(conn);

    // Real exports through the engine.
    let sample: Vec<_> = media.iter().take(60).cloned().collect();
    let sample_bytes: u64 = sample.iter().map(|m| m.size).sum();
    for (format, layout) in [(Format::Zip, Layout::Dated), (Format::Originals, Layout::Dated), (Format::Originals, Layout::Dated)] {
        let job = Job { device: d.clone(), sources: sample.clone(), dest: out.clone(), format, layout, name: crate::export::default_name(format, &d.name) };
        let p = export::start(job, || {});
        while !p.finished.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(50));
        }
        let secs = p.started.elapsed().as_secs_f64();
        let o = p.outcome.lock().unwrap();
        let o = o.as_ref().unwrap();
        println!(
            "export {format:?}: done={} skipped={} failed={} {} in {secs:.1}s = {}/s -> {} fatal={:?} errors={:?}",
            p.done_files.load(Ordering::SeqCst),
            p.skipped_files.load(Ordering::SeqCst),
            p.failed_files.load(Ordering::SeqCst),
            human_size(sample_bytes),
            human_size((p.done_bytes.load(Ordering::SeqCst) as f64 / secs) as u64),
            o.output.display(),
            o.fatal,
            o.errors.iter().take(3).collect::<Vec<_>>()
        );
        if format == Format::Zip {
            let f = std::fs::File::open(&o.output)?;
            let mut z = zip::ZipArchive::new(f)?;
            let mut ok = 0;
            for i in 0..z.len() {
                let mut e = z.by_index(i)?;
                let mut sink = std::io::sink();
                let n = std::io::copy(&mut e, &mut sink)?;
                if n == e.size() {
                    ok += 1;
                }
            }
            println!("  zip verify: {} entries, {ok} read back OK (CRC checked)", z.len());
        }
    }
    Ok(())
}

/// Raw read throughput with 1, 2 and 3 parallel connections.
pub fn bench_read(args: &[String]) -> Result<()> {
    let d = pick_device(args)?;
    let mut conn = Conn::open(&d)?;
    let mut files: Vec<Item> = Vec::new();
    let never = AtomicBool::new(false);
    crate::workers::scan_media(
        &mut conn,
        d.media_root(),
        &never,
        &mut |items| files.extend(items.into_iter().filter(|it| it.size > 1_000_000 && it.size < 30_000_000)),
        &mut |_| {},
        &mut |_| {},
    )?;
    drop(conn);
    println!("{} files between 1 and 30 MB", files.len());
    let mut off = 0;
    for threads in [1usize, 2, 3, 1] {
        let budget: u64 = 150 << 20;
        let mut picked = Vec::new();
        let mut sum = 0;
        while sum < budget && off < files.len() {
            sum += files[off].size;
            picked.push(files[off].clone());
            off += 1;
        }
        if picked.is_empty() {
            println!("not enough files left for {threads} reader(s)");
            break;
        }
        let t = Instant::now();
        let total = AtomicU64::new(0);
        std::thread::scope(|s| {
            for part in picked.chunks(picked.len().div_ceil(threads)) {
                let (d, total) = (&d, &total);
                s.spawn(move || {
                    let Ok(mut c) = Conn::open(d) else { return };
                    let never = AtomicBool::new(false);
                    for f in part {
                        if let Ok(n) = c.read_file(&f.id, &never, |_| Ok(())) {
                            total.fetch_add(n, Ordering::Relaxed);
                        }
                    }
                });
            }
        });
        let dt = t.elapsed().as_secs_f64();
        let n = total.load(Ordering::Relaxed);
        println!("{threads} reader(s): {} in {dt:.1}s = {}/s", human_size(n), human_size((n as f64 / dt) as u64));
    }
    Ok(())
}
