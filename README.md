# Mackup

Fast, reliable iPhone photo backup for Windows, written entirely in Rust.

Connect an iPhone over USB, browse its photos and videos grouped by date, and back them up
to any folder as a ZIP archive or as the original files.

## How it reads the iPhone (read only)

Mackup never changes anything on the device. It has two ways in, chosen automatically and
shown as a badge next to the device picker:

| Protocol | When | What it is |
|---|---|---|
| **AFC · direct** (preferred) | Apple Mobile Device Service is running and the iPhone trusts this PC | Apple's own file protocol (usbmux → lockdown → AFC), the path iTunes/Finder use. Fast directory listing, plain 1 MB reads, partial reads allowed (cheap orientation checks). Thumbnails come from the Photos app's own `PhotoData/Thumbnails/V2/.../5005.JPG`. Implemented with the pure-Rust [`idevice`](https://crates.io/crates/idevice) crate. |
| **WPD · fallback** (amber) | AFC isn't available, or fails after connecting | Windows Portable Devices: PTP through Apple's driver. Hover the badge to see why AFC wasn't used. Also used for non-Apple devices (shown as plain **WPD**). |

Read-only guarantees:

- **AFC**: only `ReadDir`, `GetFileInfo`, `FileOpen` in read-only mode, `Read` and `FileClose`.
  Mackup never pairs: it uses the pairing record Windows already has, so an untrusted phone
  falls back to WPD instead of being paired.
- **WPD**: devices are opened with `GENERIC_READ` only (there is no fallback to read/write
  access); only enumeration, property reads and resource reads are used.

## Features

- **Layout**: a docked sidebar (filters), header (device, Photos/Files, scan status, settings)
  and footer (counts and export actions), always visible around a scrollable viewer.
- **Photos view**: thumbnail grid of every photo and video on the connected iPhone, in a
  *Detailed* (name, size, type, date) or *Compact* view, with an adjustable tile size.
  - Group by **Year / Month / Day** (or no grouping).
  - Filter by date using the Year › Month › Day tree, and by type (photos / videos).
  - Click to select, Shift+click to select a range, or select a whole date group at once.
- **Files view**: browse the device's file system and export any files or folders.
- **Viewer**: double-click a photo or video to open it full size; **←/→** step through the
  current view, **Esc** closes. Photos are decoded at full resolution (HEIC via Windows'
  HEIF codec). Videos play in your default player from a temporary copy on this PC
  (`%TEMP%\Mackup\viewer`, cleared when Mackup starts); the phone is still only read.
- **Export** (*Backup All*, *Export Selected*):
  - **ZIP**: a single archive. Entries are *stored*, not recompressed, because photos are
    already compressed and this keeps the export as fast as the disk can write.
  - **Original files**: HEIC / JPG / PNG / MOV, byte-for-byte as they are on the device.
  - Folder structure: by date (`2024/2024-03/2024-03-15/`), flat, or the device's own folders.
  - The destination is chosen with the native Windows folder picker, or set once as the
    default output folder in Settings.
- **Settings** (gear button, saved to `%APPDATA%\Mackup\settings.ini`): theme (Dark or Light,
  each in four shades: Midnight / Charcoal / Graphite / Slate and Paper / Mist / Silver / Ash),
  accent colour (presets or any colour), border radius, panel gap, font (installed Windows
  fonts), font size, UI scale and the default output folder. The default look is Charcoal
  with a `#0077B6` accent.

## Speed and reliability

| Concern | What Mackup does |
|---|---|
| Throughput | The device reader and the disk writer run on separate threads joined by a bounded ~64 MB pipeline, so USB and disk work overlap. Reads use multi-MB requests. Thumbnail loading pauses during an export. |
| Partial files | Originals are written as `*.mackup-part`, then fsynced and renamed. A ZIP is built as `*.zip.part` and renamed only once complete. |
| Transfer errors | Each file's byte count is checked against the size the device reports. Failed or short reads are retried 3 times, with a reconnect after the 2nd failure. A failed ZIP entry is rolled back. Files the iPhone reports as busy (`0x800700AA`) are set aside and retried after the rest, after 10, 20 and 30 s pauses. |
| Re-running a backup | When exporting originals, files already present with the same size are skipped (incremental backup). |
| Cancel | A cancelled ZIP is still finalised as a valid `(partial).zip`. |
| Errors | Anything that failed is listed in `Mackup errors <time>.txt` in the destination folder. |
| Timestamps | Exported files keep the photo's capture date as their modified time. ZIP entries carry it too. |

## Install

No installer is needed: Mackup is a single portable `mackup.exe` (about 12 MB) with no DLLs
or runtimes to install.

1. Download `mackup.exe` from the [Releases](https://github.com/shhyaaam/Mackup/releases) page
   (or build it, see below).
2. Put it anywhere, e.g. `C:\Program Files\Mackup\` or your Desktop, and run it.
   Pin it to Start or the taskbar if you like.

Settings are kept in `%APPDATA%\Mackup\settings.ini`. To uninstall, delete the exe and that
folder. Windows SmartScreen may warn on first run because the exe isn't code-signed:
choose *More info › Run anyway*.

## Requirements

- Windows 10/11.
- Apple's USB driver: install **Apple Devices** (Microsoft Store) or **iTunes**. This also
  provides Apple Mobile Device Service, which the AFC protocol needs.
- The iPhone must be **unlocked** and must **trust** this computer.

Tip: on the iPhone, *Settings › Photos › Transfer to Mac or PC › Keep Originals* exports HEIC
files untouched. *Automatic* makes iOS convert them to JPEG on the fly, which is slower.

## Build

```powershell
cargo run --release
```

Build tooling (configured in `.cargo/config.toml`):

- **sccache** (`winget install Mozilla.sccache`): caches compiled crates across clean builds and projects.
- **rust-lld**: a much faster linker than MSVC `link.exe`. It ships with rustup.
- Dependencies are optimised even in dev builds (`[profile.dev.package."*"]`), so debug
  builds still decode thumbnails and write ZIPs at full speed.

Further speed-up (optional, needs admin): exclude the project folder, `%USERPROFILE%\.cargo`
and the sccache folder from Microsoft Defender real-time scanning, or put them on a Dev Drive.

## Diagnostics

```powershell
cargo run --release -- --probe C:\temp\mackup-probe          # scan + thumbnail + read speed + ZIP/originals exports, ZIP verified
cargo run --release -- --probe C:\temp\mackup-probe --afc    # force AFC
cargo run --release -- --probe C:\temp\mackup-probe --wpd    # force WPD, to compare
cargo run --release -- --bench-read [--afc|--wpd]             # raw read throughput, 1-3 parallel connections
```

Both list every device with its protocol and, for an iPhone on WPD, why AFC wasn't used.
Everything they do on the phone is read only; exports go to the given folder.

## Measured on an iPhone 13 Pro (24,854 items, 117.6 GB)

| | |
|---|---|
| Export speed (ZIP or originals) | 18.5-21 MB/s, the same as the raw device read speed (~25 MB/s USB 2.0 Lightning ceiling) |
| Re-running a backup of 60 existing files | 0.1 s (all skipped) |
| Library scan, driver cache warm | a few seconds |
| Library scan, first time after plugging in | ~5 min. Apple's driver loads each folder's metadata from the phone; photos appear progressively while it runs |
| Parallel readers | no gain (1 reader: 25.5 MB/s, 3 readers: 23.1 MB/s), so the exporter uses one pipelined reader |

## Measured on a second iPhone (5,064 items, 30.1 GB)

| | |
|---|---|
| Raw read speed | 27-35 MB/s with one reader; 2-3 readers no faster |
| Export speed | ZIP 19.3 MB/s, originals 33.9 MB/s |
| ZIP check | every entry read back with a correct CRC |
| Library scan, first time after plugging in | 6.6 min |

## Notes on Apple's Windows driver (WPD)

- **Keep the iPhone unlocked.** A locked phone makes the driver stall requests or abort them
  (`0x800703E3`). Mackup retries and reconnects, but setting Auto-Lock to *Never* during a
  backup avoids the pauses entirely.
- **Never abandon a file stream part-way.** After a partial read, the driver fails the next
  few requests (`0x8007001E` / `0x80042007`) and can lose its metadata cache. Mackup always
  reads files to the end.
- **Thumbnails come in sensor orientation, with no EXIF tag.** Mackup shows them immediately,
  then, once the scan has finished, reads each visible photo's original to learn its EXIF
  orientation and rotates the tile.
- **A file just read on one connection is briefly "in use" on another** (`0x800700AA`), for
  tens of seconds. Mackup defers those files to the end of the export instead of failing them.

## Code layout

| File | Purpose |
|---|---|
| `src/source.rs` | One read-only interface over both protocols: device discovery (AFC first, WPD fallback) and `Conn`. |
| `src/afc.rs` | Read-only AFC access over usbmux/lockdown (`idevice` crate): list, stat, stream, header reads, Photos thumbnails. |
| `src/wpd.rs` | Read-only Windows Portable Devices (COM) access: enumerate, list, read properties, stream files. |
| `src/workers.rs` | Background scan, thumbnail and file-browser threads (one device connection each). |
| `src/viewer.rs` | Full-size viewer worker: reads one file, decodes it (image crate, or WIC for HEIC), or copies a video for playback. |
| `src/export.rs` | The export engine: pipelined, verified, retried and atomic. |
| `src/model.rs` | Data types, date grouping, naming helpers. |
| `src/app.rs` | egui UI: docked panels, photo grid, Files browser, export and settings dialogs. |
| `src/settings.rs` | Settings (load/save), the palette derived from theme + shade + accent, and font loading. |
| `assets/mackup.svg`, `build.rs` | The app icon ("Photo Drop"); `build.rs` renders it to the window icon, the sidebar logo and the exe's `.ico`. |
| `src/probe.rs` | `--probe` self-test. |

## License

[PolyForm Noncommercial 1.0.0](LICENSE.md): free to use, modify and share for any
noncommercial purpose (personal use, research, hobby projects, nonprofits, education).
Commercial use requires separate permission from the author.
