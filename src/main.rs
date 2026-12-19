#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod gui;
mod preview;

use eframe::egui;

fn main() -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([850.0, 730.0])
            .with_min_inner_size([560.0, 470.0]),
        ..Default::default()
    };
    eframe::run_native(
        "WavFrame",
        options,
        Box::new(|cc| {
            gui::install_fonts(&cc.egui_ctx);
            Ok(Box::<gui::App>::default())
        }),
    )
}
