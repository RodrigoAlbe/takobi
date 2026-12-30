//! Menu bar (macOS) or notification area (Windows) app, Takobi, that turns
//! lan-mouse on and off. Off means that the daemon does not run at all.
#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(any(windows, target_os = "macos"))]
mod app;
#[cfg(any(windows, target_os = "macos"))]
mod autostart;
#[cfg(any(windows, target_os = "macos"))]
mod daemon;
#[cfg(any(windows, target_os = "macos"))]
mod link;

fn main() {
    #[cfg(any(windows, target_os = "macos"))]
    app::run();
    #[cfg(not(any(windows, target_os = "macos")))]
    eprintln!("only available on macOS and Windows");
}
