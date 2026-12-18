// Hide the console window in release builds.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod afc;
mod app;
mod export;
mod model;
mod probe;
mod settings;
mod source;
mod viewer;
mod workers;
mod wpd;

fn main() -> eframe::Result {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("--bench-read") {
        if let Err(e) = probe::bench_read(&args[2..]) {
            eprintln!("bench failed: {e:#}");
        }
        return Ok(());
    }
    if args.get(1).map(String::as_str) == Some("--probe") {
        let rest = &args[2..];
        let out = rest
            .iter()
            .find(|a| !a.starts_with("--"))
            .map(Into::into)
            .unwrap_or_else(|| std::env::temp_dir().join("mackup-probe"));
        if let Err(e) = probe::run(out, rest) {
            eprintln!("probe failed: {e:#}");
            std::process::exit(1);
        }
        return Ok(());
    }
    // The app icon, rendered from assets/mackup.svg by build.rs.
    let icon = image::load_from_memory(include_bytes!(concat!(env!("OUT_DIR"), "/icon-256.png")))
        .map(|i| {
            let i = i.to_rgba8();
            eframe::egui::IconData { width: i.width(), height: i.height(), rgba: i.into_raw() }
        })
        .unwrap_or_default();
    let options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_title("Mackup")
            .with_icon(std::sync::Arc::new(icon))
            .with_inner_size([1280.0, 820.0])
            .with_min_inner_size([960.0, 600.0]),
        ..Default::default()
    };
    eframe::run_native("Mackup", options, Box::new(|cc| Ok(Box::new(app::MackupApp::new(cc)))))
}
