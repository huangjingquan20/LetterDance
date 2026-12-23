//! LetterDance 程序入口：按目标平台分派。

#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

// 以下模块与 Windows 版共用；Linux 只用到其中一部分。
#[cfg_attr(not(windows), allow(dead_code))]
mod animator;
#[cfg_attr(not(windows), allow(dead_code))]
mod capture;
#[cfg_attr(not(windows), allow(dead_code))]
mod config;
mod events;

#[cfg(windows)]
mod caret_locator;
#[cfg(windows)]
mod debug_log;
#[cfg(windows)]
mod env_check;
#[cfg(windows)]
mod input_hook;
#[cfg(windows)]
mod overlay;
#[cfg(windows)]
mod settings_ui;
#[cfg(windows)]
mod tray;
#[cfg(windows)]
mod win_raii;
#[cfg(windows)]
mod windows_app;

#[cfg(target_os = "linux")]
mod linux;

#[cfg(windows)]
fn main() {
    windows_app::main();
}

#[cfg(target_os = "linux")]
fn main() {
    std::process::exit(linux::run());
}

#[cfg(not(any(windows, target_os = "linux")))]
fn main() {
    eprintln!("LetterDance supports Windows and Linux (X11) only.");
}
