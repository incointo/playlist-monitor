#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod downloader;
mod edge_bridge;
mod media_files;
#[cfg(windows)]
mod notifications;
mod storage;

fn main() {
    app::run();
}
