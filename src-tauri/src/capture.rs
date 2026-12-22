#[cfg(desktop)]
use std::{
    cell::UnsafeCell,
    ffi::{c_char, c_int, c_void, CStr},
    slice,
    sync::atomic::{AtomicBool, Ordering},
};

use crossbeam_queue::ArrayQueue;
use std::sync::Arc;
use tokio::sync::{oneshot, Notify};
use tokio_util::sync::CancellationToken;

use crate::audio::Packet;
#[cfg(desktop)]
use crate::audio::Packetizer;

#[cfg(any(target_os = "macos", target_os = "windows"))]
extern "C" {
    fn speakup_capture_run(
        context: *mut c_void,
        frames: extern "C" fn(*mut c_void, *const f32, usize, u32),
        should_stop: extern "C" fn(*mut c_void) -> c_int,
        status: extern "C" fn(*mut c_void, *const c_char),
        error: *mut c_char,
        error_len: usize,
        #[cfg(windows)] receiving: extern "C" fn(*mut c_void) -> c_int,
    ) -> c_int;
}

#[cfg(target_os = "windows")]
extern "C" {
    fn speakup_mute_watchdog() -> c_int;
}

pub fn watchdog() {
    #[cfg(target_os = "windows")]
    if std::env::args_os().nth(1).as_deref()
        == Some(std::ffi::OsStr::new("--speakup-mute-watchdog"))
    {
        std::process::exit(unsafe { speakup_mute_watchdog() });
    }
}

/// One capture worker and one sender. A notification is retained even
/// when the sender is between select calls. Never wait for network capacity.
pub struct PacketQueue {
    queue: ArrayQueue<Packet>,
    ready: Notify,
}

impl PacketQueue {
    pub fn new() -> Self {
        Self {
            queue: ArrayQueue::new(8),
            ready: Notify::new(),
        }
    }

    pub fn push(&self, packet: Packet) {
        self.queue.force_push(packet);
        self.ready.notify_one();
    }

    pub async fn next(&self) -> Packet {
        loop {
            if let Some(packet) = self.queue.pop() {
                return packet;
            }
            self.ready.notified().await;
        }
    }
}

#[cfg(desktop)]
struct Context {
    #[cfg(windows)]
    speakers: Option<Arc<crate::audio::Slots>>,
    stop: CancellationToken,
    report: Box<dyn Fn(&str) + Send + Sync>,
    queue: Arc<PacketQueue>,
    ready: Arc<AtomicBool>,
    // Only the single native capture callback writes the packetizer.
    packetizer: UnsafeCell<Packetizer>,
}

#[cfg(desktop)]
extern "C" fn frames(context: *mut c_void, input: *const f32, count: usize, sample_rate: u32) {
    let context = unsafe { &*context.cast::<Context>() };
    if input.is_null() || count == 0 || count > 65_536 || !context.ready.load(Ordering::Acquire) {
        return;
    }
    let packetizer = unsafe { &mut *context.packetizer.get() };
    let samples = unsafe { slice::from_raw_parts(input, count * 2) };
    for pair in samples.chunks_exact(2) {
        packetizer.push([pair[0], pair[1]], sample_rate, &mut |packet| {
            context.queue.push(packet);
        });
    }
}

#[cfg(windows)]
extern "C" fn receiving(context: *mut c_void) -> c_int {
    let context = unsafe { &*context.cast::<Context>() };
    c_int::from(
        context
            .speakers
            .as_ref()
            .is_some_and(|slots| slots.iter().any(|slot| slot.load().is_some())),
    )
}

#[cfg(desktop)]
extern "C" fn should_stop(context: *mut c_void) -> c_int {
    let context = unsafe { &*context.cast::<Context>() };
    c_int::from(context.stop.is_cancelled())
}

#[cfg(desktop)]
extern "C" fn status(context: *mut c_void, value: *const c_char) {
    let context = unsafe { &*context.cast::<Context>() };
    if let Ok(value) = unsafe { CStr::from_ptr(value) }.to_str() {
        if matches!(value, "armed" | "ready") {
            context.ready.store(true, Ordering::Release);
        }
        if value != "armed" {
            (context.report)(value);
        }
    }
}

pub struct Capture {
    pub packets: Arc<PacketQueue>,
    pub ended: oneshot::Receiver<Result<(), String>>,
}

#[cfg(desktop)]
pub fn start(
    #[cfg(windows)] speakers: Option<Arc<crate::audio::Slots>>,
    stop: CancellationToken,
    report: impl Fn(&str) + Send + Sync + 'static,
) -> Result<Capture, String> {
    let packets = Arc::new(PacketQueue::new());
    let queue = packets.clone();
    let ready = Arc::new(AtomicBool::new(false));
    let (done, ended) = oneshot::channel();
    std::thread::Builder::new()
        .name("speakup-system-capture".into())
        .spawn(move || {
            let mut context = Context {
                #[cfg(windows)]
                speakers,
                stop,
                report: Box::new(report),
                queue,
                ready,
                packetizer: UnsafeCell::new(Packetizer::new()),
            };
            let mut error = [0 as c_char; 512];
            #[cfg(any(target_os = "macos", target_os = "windows"))]
            let result = unsafe {
                speakup_capture_run(
                    (&mut context as *mut Context).cast(),
                    frames,
                    should_stop,
                    status,
                    error.as_mut_ptr(),
                    error.len(),
                    #[cfg(windows)]
                    receiving,
                )
            };
            #[cfg(not(any(target_os = "macos", target_os = "windows")))]
            let result = -1;
            let error = unsafe { CStr::from_ptr(error.as_ptr()) }.to_string_lossy();
            let result = match result {
                0 => Ok(()),
                _ if error.is_empty() => {
                    Err("System audio capture stopped or is unavailable on this computer.".into())
                }
                _ => Err(error.into_owned()),
            };
            let _ = done.send(result);
        })
        .map_err(|e| e.to_string())?;
    Ok(Capture { packets, ended })
}

#[cfg(mobile)]
pub fn start(
    _: CancellationToken,
    _: impl Fn(&str) + Send + Sync + 'static,
) -> Result<Capture, String> {
    Err("System audio capture requires a desktop.".into())
}
