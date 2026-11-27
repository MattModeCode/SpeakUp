#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod audio;
mod capture;
mod network;
mod session;
mod setup;

fn main() {
    capture::watchdog();
    session::run();
}
