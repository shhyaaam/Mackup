//! Thin, safe-ish wrapper over the Windows Portable Devices (WPD) COM API.
//!
//! iPhones connected over USB (with Apple Mobile Device Support / the Apple Devices app
//! installed) appear as WPD devices exposing `Internal Storage\DCIM\...`.
//!
//! Every thread that talks to a device must call [`com_init`] and open its *own*
//! [`Device`]; COM objects are never shared across threads.
//!
//! # Read only
//! Devices are opened with `GENERIC_READ` only (never the driver's default read/write
//! access), and only enumeration, property reads and resource *reads* are used. Nothing
//! creates, deletes, renames or writes objects.

use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result, anyhow, bail};
use chrono::{DateTime, Duration, Local, NaiveDate, NaiveDateTime};
use windows::Win32::Devices::PortableDevices::*;
use windows::Win32::Foundation::PROPERTYKEY;
use windows::Win32::System::Com::StructuredStorage::{PROPVARIANT, PropVariantClear};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    IStream,
};
use windows::Win32::System::Variant::{VT_DATE, VT_FILETIME};
use windows::core::{PCWSTR, PWSTR, w};

use crate::model::{Item, Kind};

const GENERIC_READ: u32 = 0x8000_0000;

/// Initialise COM (multithreaded apartment) for the calling thread. Safe to call repeatedly.
pub fn com_init() {
    // Ignoring the result: S_FALSE (already initialised) and RPC_E_CHANGED_MODE are both fine.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Convert a COM-allocated string to `String` and free it.
unsafe fn take_pwstr(p: PWSTR) -> String {
    if p.is_null() {
        return String::new();
    }
    let s = unsafe { p.to_string() }.unwrap_or_default();
    unsafe { CoTaskMemFree(Some(p.0 as _)) };
    s
}

#[derive(Clone, Debug)]
pub struct DeviceInfo {
    pub id: String,
    pub name: String,
}

/// List every WPD device currently attached. Apple devices are sorted first.
pub fn list_devices() -> Result<Vec<DeviceInfo>> {
    unsafe {
        let mgr: IPortableDeviceManager =
            CoCreateInstance(&PortableDeviceManager, None, CLSCTX_INPROC_SERVER)
                .context("creating PortableDeviceManager")?;
        // Pick up devices plugged in since the manager was last asked.
        let _ = mgr.RefreshDeviceList();
        let mut count = 0u32;
        mgr.GetDevices(std::ptr::null_mut(), &mut count)?;
        if count == 0 {
            return Ok(Vec::new());
        }
        let mut ids = vec![PWSTR::null(); count as usize];
        mgr.GetDevices(ids.as_mut_ptr(), &mut count)?;
        let mut out = Vec::new();
        for id in ids.into_iter().take(count as usize) {
            let mut len = 0u32;
            let _ = mgr.GetDeviceFriendlyName(PCWSTR(id.0), PWSTR::null(), &mut len);
            let name = if len > 0 {
                let mut buf = vec![0u16; len as usize];
                if mgr
                    .GetDeviceFriendlyName(PCWSTR(id.0), PWSTR(buf.as_mut_ptr()), &mut len)
                    .is_ok()
                {
                    String::from_utf16_lossy(&buf[..buf.iter().position(|&c| c == 0).unwrap_or(buf.len())])
                } else {
                    String::new()
                }
            } else {
                String::new()
            };
            let id = take_pwstr(id);
            let name = if name.is_empty() { "Portable device".to_string() } else { name };
            out.push(DeviceInfo { id, name });
        }
        out.sort_by_key(|d| {
            let n = d.name.to_lowercase();
            !(n.contains("iphone") || n.contains("ipad") || n.contains("apple"))
        });
        Ok(out)
    }
}

/// An open connection to one device. Not `Send`: create one per thread.
pub struct Device {
    _dev: IPortableDevice,
    content: IPortableDeviceContent,
    props: IPortableDeviceProperties,
    res: IPortableDeviceResources,
    keys: IPortableDeviceKeyCollection,
}

impl Device {
    pub fn open(device_id: &str) -> Result<Device> {
        unsafe {
            let client: IPortableDeviceValues =
                CoCreateInstance(&PortableDeviceValues, None, CLSCTX_INPROC_SERVER)?;
            client.SetStringValue(&WPD_CLIENT_NAME, w!("Mackup"))?;
            client.SetUnsignedIntegerValue(&WPD_CLIENT_DESIRED_ACCESS, GENERIC_READ)?;

            let dev: IPortableDevice =
                CoCreateInstance(&PortableDeviceFTM, None, CLSCTX_INPROC_SERVER)?;
            let id = wide(device_id);
            // Read-only access, always. If a driver refused it we would rather fail than
            // fall back to its default (read/write) access.
            dev.Open(PCWSTR(id.as_ptr()), &client)
                .context("opening device read-only (is the iPhone unlocked and trusted?)")?;
            let content = dev.Content()?;
            let props = content.Properties()?;
            let res = content.Transfer()?;

            let keys: IPortableDeviceKeyCollection =
                CoCreateInstance(&PortableDeviceKeyCollection, None, CLSCTX_INPROC_SERVER)?;
            for k in [
                &WPD_OBJECT_ID,
                &WPD_OBJECT_PARENT_ID,
                &WPD_OBJECT_NAME,
                &WPD_OBJECT_ORIGINAL_FILE_NAME,
                &WPD_OBJECT_SIZE,
                &WPD_OBJECT_CONTENT_TYPE,
                &WPD_OBJECT_DATE_CREATED,
                &WPD_OBJECT_DATE_AUTHORED,
                &WPD_OBJECT_DATE_MODIFIED,
            ] {
                keys.Add(k)?;
            }
            Ok(Device { _dev: dev, content, props, res, keys })
        }
    }

    /// Object ids of the direct children of `parent` (use `"DEVICE"` for the root).
    pub fn children(&self, parent: &str) -> Result<Vec<String>> {
        unsafe {
            let p = wide(parent);
            let en = self.content.EnumObjects(0, PCWSTR(p.as_ptr()), None)?;
            let mut out = Vec::new();
            let mut buf = [PWSTR::null(); 128];
            loop {
                let mut fetched = 0u32;
                let hr = en.Next(&mut buf, &mut fetched);
                for slot in buf.iter_mut().take(fetched as usize) {
                    out.push(take_pwstr(*slot));
                    *slot = PWSTR::null();
                }
                if hr.is_err() {
                    return Err(anyhow!(windows::core::Error::from(hr)));
                }
                // S_FALSE (1) or a short batch means the enumeration is complete.
                if hr.0 != 0 || fetched == 0 {
                    break;
                }
            }
            Ok(out)
        }
    }

    /// Read the properties Mackup cares about for one object.
    pub fn item(&self, id: &str, parent: &str) -> Result<Item> {
        unsafe {
            let p = wide(id);
            let vals = self.props.GetValues(PCWSTR(p.as_ptr()), &self.keys)?;
            Ok(item_from_values(&vals, Some(id), Some(parent)))
        }
    }

    fn open_stream(&self, id: &str, key: &PROPERTYKEY) -> Result<(IStream, u32)> {
        unsafe {
            let p = wide(id);
            let mut optimal = 0u32;
            let mut stream: Option<IStream> = None;
            self.res.GetStream(PCWSTR(p.as_ptr()), key, 0 /* STGM_READ */, &mut optimal, &mut stream)?;
            let stream = stream.ok_or_else(|| anyhow!("device returned no stream"))?;
            Ok((stream, optimal))
        }
    }

    /// Fetch the device-generated thumbnail (usually a small JPEG).
    pub fn thumbnail(&self, id: &str) -> Result<Vec<u8>> {
        let mut out = Vec::with_capacity(32 * 1024);
        let never = AtomicBool::new(false);
        self.read_resource(id, &WPD_RESOURCE_THUMBNAIL, &never, |b| {
            out.extend_from_slice(b);
            Ok(())
        })?;
        if out.is_empty() {
            bail!("empty thumbnail");
        }
        Ok(out)
    }

    /// Stream the original file bytes to `sink` in large chunks. Returns bytes read.
    ///
    /// Always reads to the end unless cancelled: abandoning an Apple stream part-way makes
    /// the driver fail the next couple of requests.
    pub fn read_file(
        &self,
        id: &str,
        cancel: &AtomicBool,
        sink: impl FnMut(&[u8]) -> Result<()>,
    ) -> Result<u64> {
        self.read_resource(id, &WPD_RESOURCE_DEFAULT, cancel, sink)
    }

    fn read_resource(
        &self,
        id: &str,
        key: &PROPERTYKEY,
        cancel: &AtomicBool,
        mut sink: impl FnMut(&[u8]) -> Result<()>,
    ) -> Result<u64> {
        let (stream, optimal) = self.open_stream(id, key)?;
        // Large reads amortise the per-request USB round trip; keep a multiple of the
        // driver's optimal size.
        let optimal = (optimal as usize).max(64 * 1024);
        let size = optimal * (2 * 1024 * 1024 / optimal).max(1);
        let mut buf = vec![0u8; size];
        let mut total = 0u64;
        loop {
            if cancel.load(Ordering::Relaxed) {
                bail!("cancelled");
            }
            let mut n = 0u32;
            let hr = unsafe { stream.Read(buf.as_mut_ptr() as _, buf.len() as u32, Some(&mut n)) };
            if hr.is_err() {
                return Err(anyhow!(windows::core::Error::from(hr))).context("reading from device");
            }
            if n == 0 {
                break;
            }
            sink(&buf[..n as usize])?;
            total += n as u64;
        }
        Ok(total)
    }
}

/// Build an [`Item`] from a WPD property bag. `id`/`parent` override the values in the bag.
unsafe fn item_from_values(vals: &IPortableDeviceValues, id: Option<&str>, parent: Option<&str>) -> Item {
    unsafe {
        let get_str = |k: &PROPERTYKEY| vals.GetStringValue(k).ok().map(|s| take_pwstr(s));
        let id = id.map(str::to_string).or_else(|| get_str(&WPD_OBJECT_ID)).unwrap_or_default();
        let parent = parent.map(str::to_string).or_else(|| get_str(&WPD_OBJECT_PARENT_ID)).unwrap_or_default();
        let name = get_str(&WPD_OBJECT_ORIGINAL_FILE_NAME)
            .filter(|s| !s.is_empty())
            .or_else(|| get_str(&WPD_OBJECT_NAME))
            .unwrap_or_else(|| id.clone());
        let size = vals.GetUnsignedLargeIntegerValue(&WPD_OBJECT_SIZE).unwrap_or(0);
        let ctype = vals.GetGuidValue(&WPD_OBJECT_CONTENT_TYPE).ok();
        let date = [&WPD_OBJECT_DATE_CREATED, &WPD_OBJECT_DATE_AUTHORED, &WPD_OBJECT_DATE_MODIFIED]
            .into_iter()
            .find_map(|k| vals.GetValue(k).ok().and_then(|mut v| propvariant_date(&mut v)));
        let kind = match ctype {
            Some(g) if g == WPD_CONTENT_TYPE_FOLDER || g == WPD_CONTENT_TYPE_FUNCTIONAL_OBJECT => Kind::Folder,
            Some(g) if g == WPD_CONTENT_TYPE_IMAGE => Kind::Image,
            Some(g) if g == WPD_CONTENT_TYPE_VIDEO => Kind::Video,
            _ => Kind::from_name(&name),
        };
        Item { id, parent, name, size, date, kind }
    }
}

/// A device connection that retries failed operations, reconnecting when needed.
/// iPhones abort in-flight requests (`0x800703E3`) when they lock or the USB link
/// hiccups, and a fresh connection usually recovers.
pub struct Conn {
    id: String,
    dev: Device,
}

impl Conn {
    pub fn open(device_id: &str) -> Result<Conn> {
        let dev = retry_open(device_id)?;
        Ok(Conn { id: device_id.to_string(), dev })
    }

    pub fn dev(&self) -> &Device {
        &self.dev
    }

    pub fn reconnect(&mut self) -> Result<()> {
        self.dev = retry_open(&self.id)?;
        Ok(())
    }

    pub fn retry<T>(&mut self, f: impl Fn(&Device) -> Result<T>) -> Result<T> {
        const ATTEMPTS: u64 = 4;
        let mut attempt = 1;
        loop {
            match f(&self.dev) {
                Ok(v) => return Ok(v),
                Err(e) if attempt >= ATTEMPTS => return Err(e),
                Err(_) => {
                    std::thread::sleep(std::time::Duration::from_millis(500 * attempt));
                    let _ = self.reconnect();
                    attempt += 1;
                }
            }
        }
    }
}

fn retry_open(id: &str) -> Result<Device> {
    let mut last = None;
    for attempt in 0..3u64 {
        match Device::open(id) {
            Ok(d) => return Ok(d),
            Err(e) => last = Some(e),
        }
        std::thread::sleep(std::time::Duration::from_millis(700 * (attempt + 1)));
    }
    Err(last.unwrap())
}

/// Decode a WPD date property (VT_DATE in local time, or VT_FILETIME in UTC).
unsafe fn propvariant_date(v: &mut PROPVARIANT) -> Option<NaiveDateTime> {
    let out = unsafe {
        let inner = &v.Anonymous.Anonymous;
        if inner.vt == VT_DATE {
            ole_date(inner.Anonymous.date)
        } else if inner.vt == VT_FILETIME {
            let ft = inner.Anonymous.filetime;
            let ticks = ((ft.dwHighDateTime as i64) << 32) | ft.dwLowDateTime as i64;
            let secs = ticks / 10_000_000 - 11_644_473_600;
            DateTime::from_timestamp(secs, 0).map(|d| d.with_timezone(&Local).naive_local())
        } else {
            None
        }
    };
    unsafe {
        let _ = PropVariantClear(v);
    }
    out
}

fn ole_date(d: f64) -> Option<NaiveDateTime> {
    if !d.is_finite() || d <= 1.0 {
        return None;
    }
    let base = NaiveDate::from_ymd_opt(1899, 12, 30)?.and_hms_opt(0, 0, 0)?;
    let dt = base + Duration::milliseconds((d * 86_400_000.0).round() as i64);
    // Reject obviously bogus device timestamps.
    if dt.date().year_ce().1 < 1990 { None } else { Some(dt) }
}

use chrono::Datelike;
