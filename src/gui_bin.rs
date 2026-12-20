#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]
//! `handfree-gui`: the optional desktop window (WinUI 3 / Fluent components on GPUI).
fn main() {
    handfree::platform::prepare_process();
    std::process::exit(handfree::gui::run());
}
