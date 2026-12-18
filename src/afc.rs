//! Direct access to iPhones over Apple's own protocols: usbmux → lockdown → AFC
//! (Apple File Conduit), the same path iTunes, Finder and the Apple Devices app use.
//!
//! Compared with WPD/PTP this lists the library with plain directory reads (no driver-side
//! metadata paging), reads files with ordinary 1 MB requests, and tolerates partial reads.
//!
//! # Read only
//! Everything here is read only, by construction:
//! * usbmux: lists devices and *reads* the existing pairing record. It never pairs, saves
//!   or deletes a pairing record; an untrusted phone simply falls back to WPD.
//! * lockdown: starts a session with that record, reads `DeviceName`, starts `com.apple.afc`.
//! * AFC: only `ReadDir`, `GetFileInfo`, `FileOpen` with [`AfcFopenMode::RdOnly`], `Read`
//!   and `FileClose`. Nothing that creates, writes, renames, links or removes is called.
//!
//! The `idevice` client is async; each [`Conn`] owns a small single-threaded Tokio runtime
//! so callers stay synchronous, one connection per thread like the WPD code.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use chrono::{DateTime, Local, NaiveDateTime};
use idevice::IdeviceService;
use idevice::afc::AfcClient;
use idevice::afc::opcode::AfcFopenMode;
use idevice::lockdown::LockdownClient;
use idevice::provider::{IdeviceProvider, UsbmuxdProvider};
use idevice::usbmuxd::{Connection, UsbmuxdAddr};
use tokio::runtime::Runtime;
use tokio::time::timeout;

use crate::model::{Item, Kind};

/// One AFC read request. libimobiledevice uses the same size.
const CHUNK: usize = 1 << 20;
const LABEL: &str = "mackup";
/// Generous: a phone that has just been unlocked can take a few seconds to answer.
const OP_TIMEOUT: Duration = Duration::from_secs(30);
const PROBE_TIMEOUT: Duration = Duration::from_secs(6);

fn runtime() -> Result<Runtime> {
    tokio::runtime::Builder::new_current_thread().enable_all().build().context("starting the AFC runtime")
}

/// An iPhone reachable over AFC.
#[derive(Clone, Debug)]
pub struct AfcDevice {
    pub udid: String,
    pub name: String,
}

/// List iPhones that can be read over AFC right now.
///
/// `Err` means AFC is unavailable altogether (e.g. Apple Mobile Device Service isn't
/// running). Phones that are attached but can't be used (not trusted, locked) come back
/// in the second list as human-readable reasons.
pub fn list_devices() -> std::result::Result<(Vec<AfcDevice>, Vec<String>), String> {
    let rt = runtime().map_err(|e| format!("{e:#}"))?;
    rt.block_on(async {
        let addr = UsbmuxdAddr::default();
        let mut mux = match timeout(Duration::from_secs(2), addr.connect(1)).await {
            Ok(Ok(m)) => m,
            Ok(Err(_)) | Err(_) => {
                return Err("Apple Mobile Device Service isn't running (install the Apple Devices app or iTunes)".into());
            }
        };
        let devices = mux.get_devices().await.map_err(|e| format!("Apple Mobile Device Service: {e}"))?;
        let mut ok = Vec::new();
        let mut problems = Vec::new();
        // Names of phones already read, so the device watcher's frequent polls stay cheap.
        static NAMES: std::sync::Mutex<Vec<(String, String)>> = std::sync::Mutex::new(Vec::new());
        for d in devices.into_iter().filter(|d| d.connection_type == Connection::Usb) {
            let cached = NAMES.lock().unwrap().iter().find(|(u, _)| *u == d.udid).map(|(_, n)| n.clone());
            if let Some(name) = cached {
                ok.push(AfcDevice { udid: d.udid, name });
                continue;
            }
            let provider = d.to_provider(addr.clone(), LABEL);
            match timeout(PROBE_TIMEOUT, device_name(&provider)).await {
                Ok(Ok(name)) => {
                    NAMES.lock().unwrap().push((d.udid.clone(), name.clone()));
                    ok.push(AfcDevice { udid: d.udid, name })
                }
                Ok(Err(e)) => problems.push(explain(&e.to_string())),
                Err(_) => problems.push("the iPhone didn't answer (unlock it)".into()),
            }
        }
        Ok((ok, problems))
    })
}

async fn device_name(p: &UsbmuxdProvider) -> std::result::Result<String, idevice::IdeviceError> {
    let mut lockdown = LockdownClient::connect(p).await?;
    // Reads the pairing record the computer already has; never creates one.
    let pairing = p.get_pairing_file().await?;
    lockdown.start_session(&pairing).await?;
    let v = lockdown.get_value(Some("DeviceName"), None).await?;
    Ok(v.as_string().unwrap_or("iPhone").to_string())
}

fn explain(e: &str) -> String {
    let l = e.to_lowercase();
    if l.contains("pair") || l.contains("record") {
        "the iPhone hasn't trusted this computer yet (unlock it and tap Trust)".into()
    } else if l.contains("lock") || l.contains("passcode") {
        "the iPhone is locked (unlock it)".into()
    } else {
        format!("AFC unavailable: {e}")
    }
}

async fn connect(udid: &str) -> Result<AfcClient> {
    let addr = UsbmuxdAddr::default();
    let mut mux = addr.connect(1).await.context("connecting to Apple Mobile Device Service")?;
    let dev = mux.get_device(udid).await.context("finding the iPhone")?;
    let provider = dev.to_provider(addr, LABEL);
    AfcClient::connect(&provider).await.map_err(|e| anyhow!("starting AFC: {}", explain(&e.to_string())))
}

/// A read-only AFC connection to one iPhone. Paths are AFC paths such as
/// `/DCIM/100APPLE/IMG_0001.HEIC` (the AFC root is the phone's Media folder).
pub struct Conn {
    rt: Runtime,
    udid: String,
    afc: AfcClient,
}

impl Conn {
    pub fn open(udid: &str) -> Result<Conn> {
        let rt = runtime()?;
        let afc = rt.block_on(async { timeout(OP_TIMEOUT, connect(udid)).await.map_err(|_| anyhow!("timed out"))? })?;
        Ok(Conn { rt, udid: udid.to_string(), afc })
    }

    pub fn reconnect(&mut self) -> Result<()> {
        let udid = self.udid.clone();
        self.afc =
            self.rt.block_on(async { timeout(OP_TIMEOUT, connect(&udid)).await.map_err(|_| anyhow!("timed out"))? })?;
        Ok(())
    }

    /// Run `f`, reconnecting and retrying on failure (a lock or USB hiccup drops the session).
    pub fn retry<T>(&mut self, mut f: impl FnMut(&mut Conn) -> Result<T>) -> Result<T> {
        const ATTEMPTS: u64 = 3;
        let mut attempt = 1;
        loop {
            match f(self) {
                Ok(v) => return Ok(v),
                Err(e) if attempt >= ATTEMPTS => return Err(e),
                Err(_) => {
                    std::thread::sleep(Duration::from_millis(400 * attempt));
                    let _ = self.reconnect();
                    attempt += 1;
                }
            }
        }
    }

    /// The entries of one folder. Entries whose attributes can't be read are returned as
    /// errors rather than dropped.
    pub fn list(&mut self, dir: &str) -> Result<(Vec<Item>, Vec<String>)> {
        let (rt, afc) = (&self.rt, &mut self.afc);
        let names = rt
            .block_on(async { timeout(OP_TIMEOUT, afc.list_dir(dir)).await })
            .map_err(|_| anyhow!("listing {dir} timed out"))?
            .map_err(|e| anyhow!("listing {dir}: {e}"))?;
        let mut items = Vec::with_capacity(names.len());
        let mut errors = Vec::new();
        for name in names.into_iter().filter(|n| n != "." && n != "..") {
            let path = join(dir, &name);
            match self.stat(&path, &name, dir) {
                Ok(it) => items.push(it),
                Err(e) => errors.push(format!("{path}: {e:#}")),
            }
        }
        Ok((items, errors))
    }

    fn stat(&mut self, path: &str, name: &str, parent: &str) -> Result<Item> {
        let (rt, afc) = (&self.rt, &mut self.afc);
        let kv: HashMap<String, String> = rt
            .block_on(async { timeout(OP_TIMEOUT, afc.get_file_info_raw(path)).await })
            .map_err(|_| anyhow!("timed out"))?
            .map_err(|e| anyhow!("{e}"))?;
        let num = |k: &str| kv.get(k).and_then(|v| v.parse::<i64>().ok());
        let is_dir = kv.get("st_ifmt").is_some_and(|t| t == "S_IFDIR");
        // Prefer the birth time (when the photo was saved on the phone); fall back to mtime.
        let ns = num("st_birthtime").filter(|&t| t > 0).or_else(|| num("st_mtime").filter(|&t| t > 0));
        Ok(Item {
            id: path.to_string(),
            parent: parent.to_string(),
            name: name.to_string(),
            size: if is_dir { 0 } else { num("st_size").unwrap_or(0).max(0) as u64 },
            date: ns.map(local_time),
            kind: if is_dir { Kind::Folder } else { Kind::from_name(name) },
        })
    }

    /// Stream a whole file to `sink` in 1 MB reads. Returns the number of bytes read.
    pub fn read_file(&mut self, path: &str, cancel: &AtomicBool, mut sink: impl FnMut(&[u8]) -> Result<()>) -> Result<u64> {
        let (rt, afc) = (&self.rt, &mut self.afc);
        rt.block_on(async {
            let mut f = timeout(OP_TIMEOUT, afc.open(path, AfcFopenMode::RdOnly))
                .await
                .map_err(|_| anyhow!("opening {path} timed out"))?
                .map_err(|e| anyhow!("opening {path}: {e}"))?;
            let mut total = 0u64;
            let res: Result<u64> = async {
                loop {
                    if cancel.load(Ordering::Relaxed) {
                        bail!("cancelled");
                    }
                    let buf = timeout(OP_TIMEOUT, f.read_n(CHUNK))
                        .await
                        .map_err(|_| anyhow!("reading {path} timed out"))?
                        .map_err(|e| anyhow!("reading {path}: {e}"))?;
                    if buf.is_empty() {
                        return Ok(total);
                    }
                    total += buf.len() as u64;
                    sink(&buf)?;
                }
            }
            .await;
            let _ = f.close().await;
            res
        })
    }

    /// The first `n` bytes of a file (AFC handles partial reads fine).
    pub fn read_head(&mut self, path: &str, n: usize) -> Result<Vec<u8>> {
        let (rt, afc) = (&self.rt, &mut self.afc);
        rt.block_on(async {
            let mut f = timeout(OP_TIMEOUT, afc.open(path, AfcFopenMode::RdOnly))
                .await
                .map_err(|_| anyhow!("opening {path} timed out"))?
                .map_err(|e| anyhow!("opening {path}: {e}"))?;
            let res = timeout(OP_TIMEOUT, f.read_n(n)).await;
            let _ = f.close().await;
            res.map_err(|_| anyhow!("reading {path} timed out"))?.map_err(|e| anyhow!("reading {path}: {e}"))
        })
    }

    /// The Photos app's own thumbnail for a camera-roll file, if it has one:
    /// `/PhotoData/Thumbnails/V2/DCIM/100APPLE/IMG_0001.HEIC/5005.JPG`.
    pub fn photos_thumbnail(&mut self, path: &str) -> Result<Vec<u8>> {
        if !path.starts_with("/DCIM/") {
            bail!("not a camera-roll file");
        }
        let thumb = format!("/PhotoData/Thumbnails/V2{path}/5005.JPG");
        let mut out = Vec::new();
        let never = AtomicBool::new(false);
        self.read_file(&thumb, &never, |b| {
            if out.len() + b.len() > 4 << 20 {
                bail!("thumbnail unexpectedly large");
            }
            out.extend_from_slice(b);
            Ok(())
        })?;
        if out.is_empty() {
            bail!("empty thumbnail");
        }
        Ok(out)
    }
}

fn join(dir: &str, name: &str) -> String {
    if dir.ends_with('/') { format!("{dir}{name}") } else { format!("{dir}/{name}") }
}

/// AFC times are nanoseconds since the Unix epoch, in UTC.
fn local_time(ns: i64) -> NaiveDateTime {
    DateTime::from_timestamp_nanos(ns).with_timezone(&Local).naive_local()
}
