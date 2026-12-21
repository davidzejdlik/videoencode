#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod models;
mod theme;
mod worker;

use std::sync::Arc;

use eframe::egui;
use videoencode_core::probe_tools;

use crate::app::VideoEncodeApp;

const WINDOW_ICON_PNG: &[u8] = include_bytes!("../../../assets/icons/videoencode-256.png");

fn load_window_icon() -> Option<egui::IconData> {
    let img = image::load_from_memory_with_format(WINDOW_ICON_PNG, image::ImageFormat::Png).ok()?;
    let rgba = img.to_rgba8();
    let (width, height) = rgba.dimensions();
    Some(egui::IconData {
        rgba: rgba.into_raw(),
        width,
        height,
    })
}

fn main() -> eframe::Result {
    let smoke_test = std::env::args().any(|arg| arg == "--smoke-test");
    let tools = probe_tools();

    let mut viewport = egui::ViewportBuilder::default()
        .with_title("VideoEncode")
        .with_inner_size([640.0, 820.0])
        .with_min_inner_size([580.0, 680.0])
        .with_drag_and_drop(true);

    if let Some(icon) = load_window_icon() {
        viewport = viewport.with_icon(Arc::new(icon));
    }

    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };

    eframe::run_native(
        "VideoEncode",
        options,
        Box::new(move |cc| Ok(Box::new(VideoEncodeApp::new(cc, tools, smoke_test)))),
    )
}
