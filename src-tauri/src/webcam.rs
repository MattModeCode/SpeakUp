//! The desktop camera receives only the approved incoming route. Native handles
//! are thread-affine, and must be closed before a replacement route opens.
use crate::camera::Video;
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex};
#[cfg(any(test, windows, target_os = "macos"))]
use std::time::{Duration, Instant};

#[derive(Deserialize, PartialEq, Clone, Copy)]
#[serde(rename_all = "camelCase")]
pub enum Action {
    Check,
    Install,
    Remove,
}

#[derive(Serialize, Clone, Copy, PartialEq)]
#[serde(rename_all = "camelCase")]
enum Setup {
    Checking,
    Missing,
    #[cfg(any(windows, target_os = "macos"))]
    Ready,
    #[cfg(target_os = "macos")]
    Approval,
    #[cfg(target_os = "macos")]
    Restart,
    #[cfg(any(windows, target_os = "macos"))]
    Unavailable,
    #[cfg(target_os = "macos")]
    Move,
    #[cfg(not(any(windows, target_os = "macos")))]
    Unsupported,
}

#[derive(Serialize, Clone)]
pub struct State {
    setup: Setup,
    live: bool,
    error: Option<String>,
}

static STATE: Mutex<State> = Mutex::new(State {
    setup: Setup::Checking,
    live: false,
    error: None,
});
pub fn state() -> State {
    STATE.lock().unwrap().clone()
}

#[tauri::command]
pub async fn manage_camera(app: tauri::AppHandle, action: Action) -> Result<(), String> {
    tokio::task::spawn_blocking(move || {
        static SETUP: Mutex<()> = Mutex::new(());
        let _guard = SETUP.lock().unwrap();
        if action != Action::Check {
            STATE.lock().unwrap().setup = Setup::Checking;
        }
        let result = manage(&app, action);
        let mut state = STATE.lock().unwrap();
        match result {
            Ok(setup) => {
                state.setup = setup;
                if !state.live {
                    state.error = None;
                }
                Ok(())
            }
            Err(error) => {
                state.setup = Setup::Missing;
                state.error = Some(error.clone());
                Err(error)
            }
        }
    })
    .await
    .map_err(|e| e.to_string())?
}

#[cfg(any(windows, target_os = "macos"))]
extern "C" {
    fn speakup_webcam_ready() -> i32;
}

#[cfg(target_os = "macos")]
fn manage(_: &tauri::AppHandle, action: Action) -> Result<Setup, String> {
    extern "C" {
        fn speakup_webcam_setup(action: i32, error: *mut std::ffi::c_char, len: usize) -> i32;
    }
    let mut error = [0; 512];
    let request = match action {
        Action::Check => 0,
        Action::Install => 1,
        Action::Remove => 2,
    };
    // This call submits requests asynchronously. Subsequent checks read the delegate's result.
    match unsafe { speakup_webcam_setup(request, error.as_mut_ptr(), error.len()) } {
        0 if unsafe { speakup_webcam_ready() } == 1 => Ok(Setup::Ready),
        0 => Ok(Setup::Missing),
        1 => Ok(Setup::Approval),
        2 => Ok(Setup::Restart),
        3 => Ok(Setup::Unavailable),
        4 => Ok(Setup::Move),
        _ => Err(unsafe { std::ffi::CStr::from_ptr(error.as_ptr()) }
            .to_string_lossy()
            .into_owned()),
    }
}

#[cfg(windows)]
fn manage(app: &tauri::AppHandle, action: Action) -> Result<Setup, String> {
    use std::{os::windows::process::CommandExt, process::Command};
    use tauri::Manager;
    let helper = app
        .path()
        .resource_dir()
        .map_err(|e| e.to_string())?
        .join("windows-camera/SpeakUpCameraSetup.exe");
    if !helper.is_file() {
        return Ok(Setup::Unavailable);
    }
    if action != Action::Check {
        let status = Command::new(helper)
            .arg(if action == Action::Install {
                "install"
            } else {
                "remove"
            })
            .creation_flags(0x08000000)
            .status()
            .map_err(|e| format!("Could not launch SpeakUp Camera setup. {e}"))?;
        if !status.success() {
            return Err(format!("Camera setup did not finish ({status}). Check camera access in Windows Settings and try again."));
        }
    }
    if unsafe { speakup_webcam_ready() } == 1 {
        Ok(Setup::Ready)
    } else if action == Action::Install {
        Err("Windows has not listed SpeakUp Camera yet. Refresh devices or retry setup.".into())
    } else {
        Ok(Setup::Missing)
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
fn manage(_: &tauri::AppHandle, _: Action) -> Result<Setup, String> {
    Ok(Setup::Unsupported)
}

pub fn start(video: Arc<Video>) {
    #[cfg(any(windows, target_os = "macos"))]
    if !cfg!(test) {
        tokio::task::spawn_blocking(move || {
            static OUTPUT: Mutex<()> = Mutex::new(());
            let _guard = OUTPUT.lock().unwrap();
            drive::<native::Publisher>(
                &video,
                || STATE.lock().unwrap().setup == Setup::Ready,
                |status| {
                    let mut state = STATE.lock().unwrap();
                    state.live = matches!(status, Some(Ok(())));
                    state.error = status.and_then(Result::err);
                },
            );
        });
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    drop(video);
}

#[cfg(any(test, windows, target_os = "macos"))]
pub(crate) trait Sink: Sized {
    fn open() -> Result<Self, String>;
    fn write(&mut self, jpeg: &[u8]) -> Result<(), String>;
}

#[cfg(any(test, windows, target_os = "macos"))]
pub(crate) fn drive<S: Sink>(
    video: &Video,
    enabled: impl Fn() -> bool,
    report: impl Fn(Option<Result<(), String>>),
) {
    let mut output: Option<S> = None;
    let mut last = None;
    let mut retry = Instant::now();
    while !video.stopped() {
        std::thread::sleep(Duration::from_millis(20));
        let Some((timestamp, _)) = video.frame().filter(|_| enabled()) else {
            if last.take().is_some() {
                output = None;
                report(None);
            }
            continue;
        };
        if Some(timestamp) == last || Instant::now() < retry {
            continue;
        }
        last = Some(timestamp);
        let opening = output.is_none();
        let result = (|| {
            if opening {
                output = Some(S::open()?);
            }
            // Opening the device can block. Recheck approval and sample the latest frame.
            if let Some((time, jpeg)) = video.frame().filter(|_| enabled()) {
                last = Some(time);
                output.as_mut().unwrap().write(&jpeg)?;
                if opening {
                    report(Some(Ok(())));
                }
            } else {
                output = None;
            }
            Ok(())
        })();
        if let Err(error) = result {
            output = None;
            report(Some(Err(error)));
            retry = Instant::now() + Duration::from_secs(2);
        }
    }
    drop(output);
    report(None);
}

#[cfg(any(windows, target_os = "macos"))]
mod native {
    use super::Sink;
    use std::ffi::{c_char, c_void, CStr};
    extern "C" {
        fn speakup_webcam_open(error: *mut c_char, len: usize) -> *mut c_void;
        fn speakup_webcam_write(ctx: *mut c_void, jpeg: *const u8, len: usize) -> i32;
        fn speakup_webcam_close(ctx: *mut c_void);
    }

    pub struct Publisher(*mut c_void);

    impl Sink for Publisher {
        fn open() -> Result<Self, String> {
            let mut error = [0; 512];
            let ctx = unsafe { speakup_webcam_open(error.as_mut_ptr(), error.len()) };
            if ctx.is_null() {
                return Err(unsafe { CStr::from_ptr(error.as_ptr()) }
                    .to_string_lossy()
                    .into_owned());
            }
            Ok(Self(ctx))
        }

        fn write(&mut self, jpeg: &[u8]) -> Result<(), String> {
            // The native writer consumes the bytes synchronously and retains no slice.
            if unsafe { speakup_webcam_write(self.0, jpeg.as_ptr(), jpeg.len()) } == 0 {
                Ok(())
            } else {
                Err("SpeakUp Camera could not deliver video. Retrying…".into())
            }
        }
    }

    impl Drop for Publisher {
        fn drop(&mut self) {
            unsafe { speakup_webcam_close(self.0) };
        }
    }
}
