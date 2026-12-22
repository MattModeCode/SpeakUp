mod audio;
mod camera;
mod capture;
mod network;
mod session;
mod setup;
mod webcam;

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    capture::watchdog();
    session::run();
}
