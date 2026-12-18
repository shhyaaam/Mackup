//! The export engine: the part of Mackup that has to be fast and must never lose data.
//!
//! Design:
//! * **Pipelined.** A reader thread pulls bytes off the iPhone while a writer thread
//!   writes to disk, joined by a bounded channel (about 64 MB in flight). USB and disk
//!   work overlap instead of taking turns.
//! * **Atomic.** Originals are written to `*.mackup-part`, flushed, fsynced and then
//!   renamed. A ZIP is built as `*.zip.part` and renamed only once its central directory
//!   is written. A crash or unplug never leaves a half-written file under a real name.
//! * **Verified and retried.** Each file's byte count is checked against the size the
//!   device reports. A failed or short read is retried up to 3 times, reconnecting to
//!   the device if needed. A failed ZIP entry is rolled back with `abort_file`.
//! * **Incremental.** When exporting originals, files already in the destination with
//!   the same size are skipped, so running a backup again only copies new photos.
//! * **No recompression.** ZIP entries are *stored*: photos and videos are already
//!   compressed, and deflate would only burn CPU.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, anyhow, bail};
use chrono::{Datelike, Local, NaiveDateTime, TimeZone, Timelike};
use crossbeam_channel::{Receiver, Sender, bounded};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

use crate::model::{Item, Kind, dated_dir, sanitize};
use crate::source::{Conn, DeviceInfo};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Zip,
    Originals,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Layout {
    /// Everything in one folder.
    Flat,
    /// `YYYY/YYYY-MM/YYYY-MM-DD/`
    Dated,
    /// Mirror the device's folder structure (used by the Files tab).
    KeepFolders,
}

pub struct Job {
    pub device: DeviceInfo,
    /// Files and/or folders. Folders are expanded recursively.
    pub sources: Vec<Item>,
    pub dest: PathBuf,
    pub format: Format,
    pub layout: Layout,
    /// ZIP: the archive's file name (without `.zip`). Originals: a folder created inside
    /// `dest` for the files; empty puts them straight into `dest`.
    pub name: String,
}

/// The name the export dialog suggests: a dated archive name for ZIP, the device's name
/// for originals (a stable folder, so running the backup again only adds new files).
pub fn default_name(format: Format, device: &str) -> String {
    match format {
        Format::Zip => format!("Mackup {} {}", device, Local::now().format("%Y-%m-%d")),
        Format::Originals => device.to_string(),
    }
}

/// Where the export will be written, for showing in the dialog.
pub fn output_path(dest: &Path, format: Format, name: &str) -> PathBuf {
    let name = name.trim();
    match format {
        Format::Zip => dest.join(format!("{}.zip", sanitize(if name.is_empty() { "Mackup" } else { name }))),
        Format::Originals if name.is_empty() => dest.to_path_buf(),
        Format::Originals => dest.join(sanitize(name)),
    }
}

#[derive(Default)]
pub struct Outcome {
    pub output: PathBuf,
    pub errors: Vec<String>,
    pub cancelled: bool,
    pub fatal: Option<String>,
    pub log_file: Option<PathBuf>,
}

pub struct Progress {
    pub total_files: AtomicUsize,
    pub done_files: AtomicUsize,
    pub skipped_files: AtomicUsize,
    pub failed_files: AtomicUsize,
    pub total_bytes: AtomicU64,
    pub done_bytes: AtomicU64,
    pub current: Mutex<String>,
    pub cancel: AtomicBool,
    pub finished: AtomicBool,
    pub outcome: Mutex<Option<Outcome>>,
    pub started: Instant,
}

impl Progress {
    fn new() -> Progress {
        Progress {
            total_files: AtomicUsize::new(0),
            done_files: AtomicUsize::new(0),
            skipped_files: AtomicUsize::new(0),
            failed_files: AtomicUsize::new(0),
            total_bytes: AtomicU64::new(0),
            done_bytes: AtomicU64::new(0),
            current: Mutex::new("Preparing…".into()),
            cancel: AtomicBool::new(false),
            finished: AtomicBool::new(false),
            outcome: Mutex::new(None),
            started: Instant::now(),
        }
    }

    fn set_current(&self, s: impl Into<String>) {
        if let Ok(mut c) = self.current.lock() {
            *c = s.into();
        }
    }
}

/// Start an export on background threads and return a handle for watching its progress.
pub fn start(job: Job, on_update: impl Fn() + Send + Sync + 'static) -> Arc<Progress> {
    let progress = Arc::new(Progress::new());
    let p = progress.clone();
    thread::Builder::new()
        .name("mackup-export".into())
        .spawn(move || {
            let outcome = run(&job, &p, &on_update).unwrap_or_else(|e| Outcome {
                fatal: Some(format!("{e:#}")),
                ..Default::default()
            });
            *p.outcome.lock().unwrap() = Some(outcome);
            p.finished.store(true, Ordering::SeqCst);
            on_update();
        })
        .expect("spawn export thread");
    progress
}

struct Planned {
    item: Item,
    /// Relative output path using `/` separators.
    rel: String,
}

enum Msg {
    Begin { rel: String, size: u64, date: Option<NaiveDateTime> },
    Chunk(Vec<u8>),
    End { ok: bool },
}

fn run(job: &Job, p: &Progress, notify: &(impl Fn() + Send + Sync)) -> Result<Outcome> {
    fs::create_dir_all(&job.dest).with_context(|| format!("creating {}", job.dest.display()))?;
    let mut dev = Conn::open(&job.device)?;

    // 1. Expand folders into a flat list of files, keeping each file's relative folder.
    p.set_current("Listing files…");
    let mut files: Vec<(Item, String)> = Vec::new();
    for src in &job.sources {
        if src.kind == Kind::Folder {
            collect(&mut dev, src, &sanitize(&src.name), &mut files, p)?;
        } else {
            files.push((src.clone(), String::new()));
        }
    }

    // 2. Plan output paths: unique (case-insensitively, as Windows requires) and sanitised.
    let mut used: HashSet<String> = HashSet::new();
    let mut plan = Vec::with_capacity(files.len());
    for (item, folder) in files {
        let dir = match job.layout {
            Layout::Flat => String::new(),
            Layout::Dated => dated_dir(item.date),
            Layout::KeepFolders => folder,
        };
        let name = sanitize(&item.name);
        let mut rel = join(&dir, &name);
        let mut n = 1;
        while !used.insert(rel.to_lowercase()) {
            let (stem, ext) = split_ext(&name);
            rel = join(&dir, &format!("{stem} ({n}){ext}"));
            n += 1;
        }
        plan.push(Planned { item, rel });
    }
    p.total_files.store(plan.len(), Ordering::Relaxed);
    p.total_bytes.store(plan.iter().map(|x| x.item.size).sum(), Ordering::Relaxed);
    notify();

    // 3. Start the writer.
    let stamp = Local::now().format("%Y-%m-%d %H%M%S").to_string();
    let (tx, rx) = bounded::<Msg>(32);
    let (sink, output) = match job.format {
        Format::Originals => {
            let root = output_path(&job.dest, job.format, &job.name);
            fs::create_dir_all(&root).with_context(|| format!("creating {}", root.display()))?;
            (Sink::Files { root: root.clone(), cur: None }, root)
        }
        Format::Zip => {
            let final_path = unique_path(&output_path(&job.dest, job.format, &job.name));
            let part = final_path.with_extension("zip.part");
            let f = File::create(&part).with_context(|| format!("creating {}", part.display()))?;
            let zip = ZipWriter::new(BufWriter::with_capacity(8 << 20, f));
            (Sink::Zip { zip: Some(zip), part, final_path: final_path.clone() }, final_path)
        }
    };
    let errors: Mutex<Vec<String>> = Mutex::new(Vec::new());
    // 4. Read from the device and feed the writer (scoped: both threads end here).
    let (write_failed, writer_result) = thread::scope(|s| {
        let writer = s.spawn(|| writer_loop(sink, rx, p, &errors));
        let wf = read_loop(job, p, &mut dev, &plan, tx, &errors, notify);
        p.set_current("Finalising…");
        notify();
        (wf, writer.join())
    });
    let writer_result = writer_result.map_err(|_| anyhow!("writer thread panicked"))?;

    let cancelled = p.cancel.load(Ordering::Relaxed);
    let mut outcome = Outcome { output, cancelled, ..Default::default() };
    match writer_result {
        Ok(Some(final_zip)) => outcome.output = final_zip,
        Ok(None) => {}
        Err(e) => outcome.fatal = Some(format!("{e:#}")),
    }
    if write_failed && outcome.fatal.is_none() {
        outcome.fatal = Some("the writer stopped unexpectedly".into());
    }
    outcome.errors = std::mem::take(&mut *errors.lock().unwrap());
    if !outcome.errors.is_empty() || outcome.fatal.is_some() {
        let log = job.dest.join(format!("Mackup errors {stamp}.txt"));
        let mut text = format!("Mackup export {stamp}\nDevice: {} (read over {})\n\n", job.device.name, job.device.proto.short());
        if let Some(f) = &outcome.fatal {
            text += &format!("FATAL: {f}\n\n");
        }
        for e in &outcome.errors {
            text += e;
            text.push('\n');
        }
        if fs::write(&log, text).is_ok() {
            outcome.log_file = Some(log);
        }
    }
    Ok(outcome)
}

/// Pull every planned file off the device and stream it to the writer. Returns true if
/// the writer went away (a fatal write error).
///
/// Apple's driver refuses a file with "resource is in use" (0x800700AA) for a while after
/// another connection has read it (the thumbnail worker reads originals for orientation).
/// Such files are set aside and retried after the rest, with growing pauses in between.
fn read_loop(
    job: &Job,
    p: &Progress,
    dev: &mut Conn,
    plan: &[Planned],
    tx: Sender<Msg>,
    errors: &Mutex<Vec<String>>,
    notify: &(impl Fn() + Send + Sync),
) -> bool {
    let mut pending: Vec<&Planned> = plan.iter().collect();
    // Pauses before each retry round of files the device reported as busy.
    let rounds = [0u64, 10, 20, 30];
    for (round, wait) in rounds.iter().enumerate() {
        if pending.is_empty() || p.cancel.load(Ordering::Relaxed) {
            break;
        }
        if *wait > 0 {
            p.set_current(format!("Waiting for the iPhone to release {} busy file(s)…", pending.len()));
            notify();
            if !sleep_unless_cancelled(p, Duration::from_secs(*wait)) {
                break;
            }
            let _ = dev.reconnect();
        }
        let last_round = round + 1 == rounds.len();
        let mut busy = Vec::new();
        for f in pending {
            if p.cancel.load(Ordering::Relaxed) {
                return false;
            }
            match fetch_one(job, p, dev, f, &tx, notify) {
                Fetch::Done => {}
                Fetch::WriterGone => return true,
                Fetch::Cancelled => return false,
                Fetch::Busy(_) if !last_round => busy.push(f),
                Fetch::Busy(e) | Fetch::Failed(e) => {
                    p.failed_files.fetch_add(1, Ordering::Relaxed);
                    p.done_bytes.fetch_add(f.item.size, Ordering::Relaxed); // keep the progress bar moving
                    errors.lock().unwrap().push(format!("{}: {}", f.rel, e));
                }
            }
        }
        pending = busy;
    }
    false
}

enum Fetch {
    Done,
    Busy(String),
    Failed(String),
    Cancelled,
    WriterGone,
}

fn is_busy(err: &str) -> bool {
    err.contains("0x800700AA")
}

fn sleep_unless_cancelled(p: &Progress, total: Duration) -> bool {
    let until = Instant::now() + total;
    while Instant::now() < until {
        if p.cancel.load(Ordering::Relaxed) {
            return false;
        }
        thread::sleep(Duration::from_millis(100));
    }
    true
}

/// Copy one file, retrying transient failures. A "busy" answer returns at once so the
/// caller can come back to the file later instead of blocking the whole export.
fn fetch_one(
    job: &Job,
    p: &Progress,
    dev: &mut Conn,
    f: &Planned,
    tx: &Sender<Msg>,
    notify: &(impl Fn() + Send + Sync),
) -> Fetch {
    p.set_current(f.item.name.clone());
    notify();

    // Incremental: an original already present with the same size is up to date.
    if job.format == Format::Originals && f.item.size > 0 {
        let target = job.dest.join(&f.rel);
        if fs::metadata(&target).map(|m| m.len() == f.item.size).unwrap_or(false) {
            p.skipped_files.fetch_add(1, Ordering::Relaxed);
            p.done_bytes.fetch_add(f.item.size, Ordering::Relaxed);
            return Fetch::Done;
        }
    }

    let mut last_err = String::new();
    let mut last_short: Option<u64> = None;
    for attempt in 1..=4u32 {
        if p.cancel.load(Ordering::Relaxed) {
            return Fetch::Cancelled;
        }
        if tx.send(Msg::Begin { rel: f.rel.clone(), size: f.item.size, date: f.item.date }).is_err() {
            return Fetch::WriterGone;
        }
        let mut sent = 0u64;
        let res = dev.read_file(&f.item.id, &p.cancel, |b| {
            tx.send(Msg::Chunk(b.to_vec())).map_err(|_| anyhow!("writer stopped"))?;
            sent += b.len() as u64;
            p.done_bytes.fetch_add(b.len() as u64, Ordering::Relaxed);
            Ok(())
        });
        let verdict = match res {
            // A short read is retried. If two attempts return the same byte count it is
            // what the device actually serves (e.g. an on-the-fly format conversion), so
            // accept it.
            Ok(n) if f.item.size > 0 && n < f.item.size && last_short != Some(n) => {
                last_short = Some(n);
                Err(format!("short read: got {n} of {} bytes", f.item.size))
            }
            Ok(_) => Ok(()),
            Err(e) => Err(format!("{e:#}")),
        };
        match verdict {
            Ok(()) => {
                if tx.send(Msg::End { ok: true }).is_err() {
                    return Fetch::WriterGone;
                }
                // Keep the byte counter honest when the device served a different size.
                let diff = sent as i64 - f.item.size as i64;
                if diff > 0 {
                    p.total_bytes.fetch_add(diff as u64, Ordering::Relaxed);
                } else if diff < 0 {
                    p.total_bytes.fetch_sub((-diff) as u64, Ordering::Relaxed);
                }
                return Fetch::Done;
            }
            Err(e) => {
                let _ = tx.send(Msg::End { ok: false });
                p.done_bytes.fetch_sub(sent, Ordering::Relaxed);
                if p.cancel.load(Ordering::Relaxed) {
                    return Fetch::Cancelled;
                }
                if is_busy(&e) {
                    return Fetch::Busy(e);
                }
                last_err = e;
                thread::sleep(Duration::from_millis(400 * attempt as u64));
                // The connection may be wedged after a lock or USB hiccup; reopen it.
                let _ = dev.reconnect();
            }
        }
    }
    Fetch::Failed(last_err)
}

fn collect(dev: &mut Conn, folder: &Item, rel: &str, out: &mut Vec<(Item, String)>, p: &Progress) -> Result<()> {
    if p.cancel.load(Ordering::Relaxed) {
        return Ok(());
    }
    p.set_current(format!("Listing {rel}…"));
    let (items, errors) = dev.list(&folder.id).with_context(|| format!("listing {rel}"))?;
    if let Some(e) = errors.first() {
        bail!("reading {rel}: {e}");
    }
    for item in items {
        if item.kind == Kind::Folder {
            let sub = join(rel, &sanitize(&item.name));
            collect(dev, &item, &sub, out, p)?;
        } else {
            out.push((item, rel.to_string()));
        }
    }
    Ok(())
}

enum Sink {
    Files { root: PathBuf, cur: Option<OpenFile> },
    Zip { zip: Option<ZipWriter<BufWriter<File>>>, part: PathBuf, final_path: PathBuf },
}

struct OpenFile {
    w: BufWriter<File>,
    part: PathBuf,
    target: PathBuf,
    date: Option<NaiveDateTime>,
}

/// Returns the final ZIP path in ZIP mode. An `Err` is fatal: the disk is full, the
/// destination was removed, and so on. Cancelling the job stops the reader.
fn writer_loop(
    mut sink: Sink,
    rx: Receiver<Msg>,
    p: &Progress,
    errors: &Mutex<Vec<String>>,
) -> Result<Option<PathBuf>> {
    let fatal = |e: anyhow::Error| -> anyhow::Error {
        p.cancel.store(true, Ordering::SeqCst);
        e
    };
    let mut current_rel = String::new();
    for msg in rx.iter() {
        match (&mut sink, msg) {
            (Sink::Files { root, cur }, Msg::Begin { rel, date, .. }) => {
                let target = root.join(rel.replace('/', "\\"));
                if let Some(parent) = target.parent() {
                    fs::create_dir_all(parent).map_err(|e| fatal(anyhow!("creating folder: {e}")))?;
                }
                let part = PathBuf::from(format!("{}.mackup-part", target.display()));
                let f = File::create(&part).map_err(|e| fatal(anyhow!("creating {}: {e}", part.display())))?;
                *cur = Some(OpenFile { w: BufWriter::with_capacity(4 << 20, f), part, target, date });
                current_rel = rel;
            }
            (Sink::Files { cur, .. }, Msg::Chunk(b)) => {
                if let Some(o) = cur {
                    o.w.write_all(&b).map_err(|e| fatal(anyhow!("writing {}: {e}", o.part.display())))?;
                }
            }
            (Sink::Files { cur, .. }, Msg::End { ok }) => {
                let Some(o) = cur.take() else { continue };
                if !ok {
                    drop(o.w);
                    let _ = fs::remove_file(&o.part);
                    continue;
                }
                match commit_file(o) {
                    Ok(()) => {
                        p.done_files.fetch_add(1, Ordering::Relaxed);
                    }
                    Err(e) => {
                        p.failed_files.fetch_add(1, Ordering::Relaxed);
                        errors.lock().unwrap().push(format!("{current_rel}: {e:#}"));
                    }
                }
            }
            (Sink::Zip { zip, .. }, Msg::Begin { rel, size, date }) => {
                let z = zip.as_mut().unwrap();
                let mut opts = SimpleFileOptions::default()
                    .compression_method(CompressionMethod::Stored)
                    .large_file(size == 0 || size >= 0xF000_0000);
                if let Some(dt) = date.and_then(zip_time) {
                    opts = opts.last_modified_time(dt);
                }
                z.start_file(rel.clone(), opts).map_err(|e| fatal(anyhow!("zip entry {rel}: {e}")))?;
                current_rel = rel;
            }
            (Sink::Zip { zip, .. }, Msg::Chunk(b)) => {
                zip.as_mut().unwrap().write_all(&b).map_err(|e| fatal(anyhow!("writing zip: {e}")))?;
            }
            (Sink::Zip { zip, .. }, Msg::End { ok }) => {
                if ok {
                    p.done_files.fetch_add(1, Ordering::Relaxed);
                } else {
                    zip.as_mut().unwrap().abort_file().map_err(|e| fatal(anyhow!("rolling back {current_rel}: {e}")))?;
                }
            }
        }
    }

    // Channel closed: the reader is done or cancelled. Finalise.
    match sink {
        Sink::Files { cur, .. } => {
            if let Some(o) = cur {
                drop(o.w);
                let _ = fs::remove_file(&o.part);
            }
            Ok(None)
        }
        Sink::Zip { mut zip, part, final_path } => {
            let z = zip.take().unwrap();
            let bw = z.finish().map_err(|e| anyhow!("finishing zip: {e}"))?;
            let f = bw.into_inner().map_err(|e| anyhow!("flushing zip: {}", e.error()))?;
            f.sync_all().context("syncing zip to disk")?;
            drop(f);
            // A cancelled backup is still a valid archive of everything copied so far.
            let final_path = if p.cancel.load(Ordering::Relaxed) {
                let stem = final_path.file_stem().unwrap_or_default().to_string_lossy().to_string();
                unique_path(&final_path.with_file_name(format!("{stem} (partial).zip")))
            } else {
                final_path
            };
            fs::rename(&part, &final_path).context("renaming finished zip")?;
            Ok(Some(final_path))
        }
    }
}

fn commit_file(o: OpenFile) -> Result<()> {
    let f = o.w.into_inner().map_err(|e| anyhow!("flushing: {}", e.error()))?;
    f.sync_all().context("syncing to disk")?;
    if let Some(t) = o.date.and_then(to_system_time) {
        let _ = f.set_modified(t);
    }
    drop(f);
    fs::rename(&o.part, &o.target).with_context(|| format!("renaming to {}", o.target.display()))?;
    Ok(())
}

fn to_system_time(d: NaiveDateTime) -> Option<SystemTime> {
    Local.from_local_datetime(&d).earliest().map(SystemTime::from)
}

fn zip_time(d: NaiveDateTime) -> Option<zip::DateTime> {
    zip::DateTime::from_date_and_time(
        u16::try_from(d.year()).ok()?,
        d.month() as u8,
        d.day() as u8,
        d.hour() as u8,
        d.minute() as u8,
        d.second() as u8,
    )
    .ok()
}

fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() { name.to_string() } else { format!("{dir}/{name}") }
}

fn split_ext(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i..]),
        _ => (name, ""),
    }
}

fn unique_path(p: &Path) -> PathBuf {
    if !p.exists() {
        return p.to_path_buf();
    }
    let stem = p.file_stem().unwrap_or_default().to_string_lossy().to_string();
    let ext = p.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    (2..)
        .map(|n| p.with_file_name(format!("{stem} ({n}){ext}")))
        .find(|c| !c.exists())
        .unwrap()
}
