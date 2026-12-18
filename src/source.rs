//! One interface over the two ways Mackup can read a device:
//!
//! * [`Protocol::Afc`]: Apple's own protocol (usbmux → lockdown → AFC). Preferred for
//!   iPhones: fast listing, plain file reads, partial reads allowed.
//! * [`Protocol::Wpd`]: Windows Portable Devices (PTP for iPhones). The fallback when AFC
//!   isn't available (service not running, phone not trusted), and the only option for
//!   non-Apple devices.
//!
//! Both are strictly read only; see the module docs of [`crate::afc`] and [`crate::wpd`].

use std::sync::atomic::AtomicBool;

use anyhow::Result;

use crate::model::Item;
use crate::{afc, wpd};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Protocol {
    Afc,
    Wpd,
}

impl Protocol {
    pub fn short(self) -> &'static str {
        match self {
            Protocol::Afc => "AFC",
            Protocol::Wpd => "WPD",
        }
    }

    pub fn describe(self) -> &'static str {
        match self {
            Protocol::Afc => "Direct AFC connection (Apple File Conduit over usbmux). Read only.",
            Protocol::Wpd => "Windows Portable Devices (PTP through Apple's driver). Read only. Slower to scan.",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct DeviceInfo {
    /// AFC: the UDID. WPD: the device path.
    pub id: String,
    pub name: String,
    pub proto: Protocol,
    /// For an Apple device on WPD: why AFC isn't being used.
    pub note: Option<String>,
    /// The same device over WPD, used if AFC fails after connecting.
    pub fallback: Option<Box<DeviceInfo>>,
}

impl DeviceInfo {
    /// Every id this device is known by: its own and its WPD twin's.
    pub fn ids(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.id.as_str()).chain(self.fallback.as_deref().map(|f| f.id.as_str()))
    }

    /// Whether `other` is the same physical device (possibly over the other protocol).
    pub fn same_as(&self, other: &DeviceInfo) -> bool {
        self.ids().any(|a| other.ids().any(|b| a == b))
    }

    /// The id of the top folder shown in the Files tab.
    pub fn root_id(&self) -> &'static str {
        match self.proto {
            Protocol::Afc => "/",
            Protocol::Wpd => "DEVICE",
        }
    }

    /// Where the photo library scan starts.
    pub fn media_root(&self) -> &'static str {
        match self.proto {
            // The camera roll. The rest of the Media folder (PhotoData, Books, ...) holds
            // thumbnails and databases that must not be counted as photos.
            Protocol::Afc => "/DCIM",
            Protocol::Wpd => "DEVICE",
        }
    }

    pub fn is_apple(&self) -> bool {
        self.proto == Protocol::Afc || is_apple_name(&self.name)
    }
}

fn is_apple_name(name: &str) -> bool {
    let n = name.to_lowercase();
    n.contains("iphone") || n.contains("ipad") || n.contains("ipod") || n.contains("apple")
}

/// Every readable device, iPhones over AFC first. Must run on a thread with COM
/// initialised (see [`wpd::com_init`]).
pub fn list_devices() -> std::result::Result<Vec<DeviceInfo>, String> {
    let wpd_devices = wpd::list_devices().map_err(|e| format!("{e:#}"))?;
    let (apple_wpd, other_wpd): (Vec<_>, Vec<_>) = wpd_devices.into_iter().partition(|d| is_apple_name(&d.name));
    let to_info = |d: wpd::DeviceInfo, note: Option<String>| DeviceInfo {
        id: d.id,
        name: d.name,
        proto: Protocol::Wpd,
        note,
        fallback: None,
    };

    let mut out = Vec::new();
    match afc::list_devices() {
        Ok((afc_devices, problems)) => {
            // WPD can't tell us which phone is which, so a WPD twin is only attached as a
            // fallback when the pairing is unambiguous.
            let single = afc_devices.len() == 1 && apple_wpd.len() == 1;
            let afc_count = afc_devices.len();
            for d in afc_devices {
                let fallback = single.then(|| Box::new(to_info(apple_wpd[0].clone(), Some("AFC failed after connecting".into()))));
                out.push(DeviceInfo { id: d.udid, name: d.name, proto: Protocol::Afc, note: None, fallback });
            }
            // Apple devices WPD sees beyond those AFC can read stay available over WPD.
            if apple_wpd.len() > afc_count {
                let reason = if problems.is_empty() { "AFC unavailable for this device".to_string() } else { problems.join("; ") };
                for d in apple_wpd.into_iter().skip(afc_count) {
                    out.push(to_info(d, Some(reason.clone())));
                }
            }
        }
        Err(reason) => out.extend(apple_wpd.into_iter().map(|d| to_info(d, Some(reason.clone())))),
    }
    out.extend(other_wpd.into_iter().map(|d| to_info(d, None)));
    Ok(out)
}

/// A read-only connection to one device, over either protocol.
pub enum Conn {
    Afc(afc::Conn),
    Wpd(wpd::Conn),
}

impl Conn {
    pub fn open(d: &DeviceInfo) -> Result<Conn> {
        match d.proto {
            Protocol::Afc => afc::Conn::open(&d.id).map(Conn::Afc),
            Protocol::Wpd => {
                wpd::com_init();
                wpd::Conn::open(&d.id).map(Conn::Wpd)
            }
        }
    }

    pub fn reconnect(&mut self) -> Result<()> {
        match self {
            Conn::Afc(c) => c.reconnect(),
            Conn::Wpd(c) => c.reconnect(),
        }
    }

    /// The entries of one folder, retrying with reconnects. Entries that still can't be
    /// read come back as errors instead of being dropped.
    pub fn list(&mut self, parent: &str) -> Result<(Vec<Item>, Vec<String>)> {
        match self {
            Conn::Afc(c) => c.retry(|c| c.list(parent)),
            Conn::Wpd(c) => {
                let ids = c.retry(|d| d.children(parent))?;
                let mut items = Vec::with_capacity(ids.len());
                let mut errors = Vec::new();
                for id in ids {
                    match c.retry(|d| d.item(&id, parent)) {
                        Ok(it) => items.push(it),
                        Err(e) => errors.push(format!("{id}: {e:#}")),
                    }
                }
                Ok((items, errors))
            }
        }
    }

    /// Stream a whole file to `sink`. One attempt; callers decide how to retry.
    pub fn read_file(&mut self, id: &str, cancel: &AtomicBool, sink: impl FnMut(&[u8]) -> Result<()>) -> Result<u64> {
        match self {
            Conn::Afc(c) => c.read_file(id, cancel, sink),
            Conn::Wpd(c) => c.dev().read_file(id, cancel, sink),
        }
    }

    /// Whether reading only the start of a file is cheap and safe. Apple's WPD driver
    /// misbehaves after an abandoned stream, so on WPD a "head" costs a whole file read.
    pub fn cheap_partial_reads(&self) -> bool {
        matches!(self, Conn::Afc(_))
    }

    /// The first `n` bytes of a file.
    pub fn read_head(&mut self, id: &str, n: usize) -> Result<Vec<u8>> {
        match self {
            Conn::Afc(c) => c.read_head(id, n),
            Conn::Wpd(c) => {
                let mut head = Vec::with_capacity(n);
                let never = AtomicBool::new(false);
                c.dev().read_file(id, &never, |b| {
                    let room = n.saturating_sub(head.len());
                    head.extend_from_slice(&b[..b.len().min(room)]);
                    Ok(()) // keep reading to the end: never abandon a WPD stream part-way
                })?;
                Ok(head)
            }
        }
    }
}
