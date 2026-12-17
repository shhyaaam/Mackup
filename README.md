# Mackup

Fast, reliable iPhone photo backup for Windows, written entirely in Rust.

Connect an iPhone over USB, browse its photos and videos grouped by date, and back them up
to any folder as a ZIP archive or as the original files.

## Features

- **Photos view**: thumbnail grid of every photo and video on the connected iPhone.
  - Group by **Year / Month / Day** (or no grouping).
  - Filter by date using the Year › Month › Day tree, and by type (photos / videos).
  - Click to select, Shift+click to select a range, or select a whole date group at once.
- **Files view**: browse the device's file system and export any files or folders.
- **Export** (*Back up all*, *Export selected*, *Export shown*):
  - **ZIP**: a single archive. Entries are *stored*, not recompressed, because photos are
    already compressed and this keeps the export as fast as the disk can write.
  - **Original files**: HEIC / JPG / PNG / MOV, byte-for-byte as they are on the device.
  - Folder structure: by date (`2024/2024-03/2024-03-15/`), flat, or the device's own folders.
  - The destination is chosen with the native Windows folder picker.

## Speed and reliability

| Concern | What Mackup does |
|---|---|
| Throughput | The device reader and the disk writer run on separate threads joined by a bounded ~64 MB pipeline, so USB and disk work overlap. Reads use multi-MB requests. Thumbnail loading pauses during an export. |
| Partial files | Originals are written as `*.mackup-part`, then fsynced and renamed. A ZIP is built as `*.zip.part` and renamed only once complete. |
| Transfer errors | Each file's byte count is checked against the size the device reports. Failed or short reads are retried 3 times, with a reconnect after the 2nd failure. A failed ZIP entry is rolled back. |
| Re-running a backup | When exporting originals, files already present with the same size are skipped (incremental backup). |
| Cancel | A cancelled ZIP is still finalised as a valid `(partial).zip`. |
| Errors | Anything that failed is listed in `Mackup errors <time>.txt` in the destination folder. |
| Timestamps | Exported files keep the photo's capture date as their modified time. ZIP entries carry it too. |

## Requirements

- Windows 10/11.
- Apple's USB driver: install **Apple Devices** (Microsoft Store) or **iTunes**.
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
cargo run --release -- --probe C:\temp\mackup-probe
```

Runs a headless self-test against the connected device. It scans the library, times
thumbnails and raw reads, then runs real ZIP and originals exports and verifies the ZIP.

## Code layout

| File | Purpose |
|---|---|
| `src/wpd.rs` | Windows Portable Devices (COM) access: enumerate, list, read properties, stream files. |
| `src/workers.rs` | Background scan, thumbnail and file-browser threads (one device connection each). |
| `src/export.rs` | The export engine: pipelined, verified, retried and atomic. |
| `src/model.rs` | Data types, date grouping, naming helpers. |
| `src/app.rs` | egui UI and the flat theme (`#CACACA` / `#252525` / `#22AADD`, each layer 10 units darker). |
| `src/probe.rs` | `--probe` self-test. |
