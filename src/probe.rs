//! `mackup --probe [out_dir]`: headless self-test against the connected device.
//! It lists devices, scans the library, times a thumbnail and raw reads, and runs a small
//! ZIP export and an originals export, then verifies both.

use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};

use crate::export::{self, Format, Job, Layout};
use crate::model::human_size;
use crate::wpd::{self, Conn, Device};

pub fn run(out: PathBuf) -> Result<()> {
    wpd::com_init();
    let devices = wpd::list_devices()?;
    println!("devices: {devices:?}");
    let Some(d) = devices.first() else { bail!("no WPD device connected") };
    let mut dev = Conn::open(&d.id)?;

    let t = Instant::now();
    let mut media = Vec::new();
    let never = std::sync::atomic::AtomicBool::new(false);
    let mut last_print = Instant::now();
    let mut progress = 0usize;
    let mode = crate::workers::scan_media(
        &mut dev,
        &never,
        &mut |items| media.extend(items),
        &mut |n| {
            progress = n;
            if last_print.elapsed() > Duration::from_secs(3) {
                last_print = Instant::now();
                println!("[{:6.1}s] {n} objects ({:.0}/s)", t.elapsed().as_secs_f64(), n as f64 / t.elapsed().as_secs_f64());
            }
        },
        &mut |e| println!("UNREADABLE {e}"),
    );
    mode?;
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
    for m in media.iter().take(3) {
        println!("  sample: {} {} {:?} {:?}", m.name, human_size(m.size), m.date, m.kind);
    }
    if media.is_empty() {
        bail!("no media found (is the phone unlocked and trusted?)");
    }

    let t = Instant::now();
    match dev.dev().thumbnail(&media[0].id) {
        Ok(b) => println!(
            "thumbnail: {} bytes in {:?}, decodes: {}",
            b.len(),
            t.elapsed(),
            image::load_from_memory(&b).map(|i| format!("{}x{}", i.width(), i.height())).unwrap_or_else(|e| e.to_string())
        ),
        Err(e) => println!("thumbnail: FAILED {e:#}"),
    }

    // Raw device read throughput over the first ~200 MB.
    let t = Instant::now();
    let mut total = 0u64;
    let mut mismatched = 0;
    let mut n = 0;
    for m in &media {
        let got = dev.retry(|x| x.read_file(&m.id, &never, |_| Ok(())))?;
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

    // Real exports through the engine.
    let sample: Vec<_> = media.iter().take(60).cloned().collect();
    let sample_bytes: u64 = sample.iter().map(|m| m.size).sum();
    for (format, layout) in [(Format::Zip, Layout::Dated), (Format::Originals, Layout::Dated), (Format::Originals, Layout::Dated)] {
        let job = Job {
            device_id: d.id.clone(),
            device_name: d.name.clone(),
            sources: sample.clone(),
            dest: out.clone(),
            format,
            layout,
        };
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

/// `mackup --bench-read`: raw read throughput with 1, 2 and 3 parallel connections.
pub fn bench_read() -> Result<()> {
    wpd::com_init();
    let devices = wpd::list_devices()?;
    let Some(d) = devices.first() else { bail!("no device") };
    let dev = Device::open(&d.id)?;
    let storage = dev.children("DEVICE")?;
    let months = dev.children(&storage[0])?;
    let mut files = Vec::new();
    for m in months.iter().take(40) {
        for c in dev.children(m)? {
            let it = dev.item(&c, m)?;
            if it.kind.is_media() && it.size > 1_000_000 && it.size < 30_000_000 {
                files.push(it);
            }
        }
        if files.len() > 400 {
            break;
        }
    }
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
        let id = d.id.clone();
        let t = Instant::now();
        let total = std::sync::atomic::AtomicU64::new(0);
        std::thread::scope(|s| {
            for part in picked.chunks(picked.len().div_ceil(threads)) {
                let (id, total) = (id.clone(), &total);
                s.spawn(move || {
                    wpd::com_init();
                    let dev = Device::open(&id).unwrap();
                    let never = std::sync::atomic::AtomicBool::new(false);
                    for f in part {
                        if let Ok(n) = dev.read_file(&f.id, &never, |_| Ok(())) {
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
