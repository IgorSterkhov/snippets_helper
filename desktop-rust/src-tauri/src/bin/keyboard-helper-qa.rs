#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

fn main() {
    if let Err(message) = keyboard_helper::portable_qa::run() {
        eprintln!("{message}");
        std::process::exit(1);
    }
}
