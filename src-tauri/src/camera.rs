//! A camera route owns just its latest frame. Slow consumers skip frames.
use bytes::Bytes;
use quinn::Connection;
use serde::Serialize;
use std::{
    ffi::{c_char, c_int, c_void, CStr, CString},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

pub const MAX_FRAME: usize = 512 * 1024;
const FRESH: Duration = Duration::from_secs(1);

#[derive(Serialize)]
pub struct Device {
    id: String,
    name: String,
}

#[cfg(any(target_vendor = "apple", windows))]
extern "C" {
    fn speakup_cameras(
        ctx: *mut c_void,
        device: extern "C" fn(*mut c_void, *const c_char, *const c_char),
    );
    fn speakup_camera_run(
        id: *const c_char,
        ctx: *mut c_void,
        jpeg: extern "C" fn(*mut c_void, *const u8, usize),
        stopped: extern "C" fn(*mut c_void) -> c_int,
        error: *mut c_char,
        error_len: usize,
    ) -> c_int;
}

pub fn devices() -> Vec<Device> {
    extern "C" fn add(ctx: *mut c_void, id: *const c_char, label: *const c_char) {
        // Enumeration is synchronous and serial. Strings are valid for this call.
        unsafe {
            let devices = &mut *ctx.cast::<Vec<Device>>();
            devices.push(Device {
                id: CStr::from_ptr(id).to_string_lossy().into_owned(),
                name: CStr::from_ptr(label).to_string_lossy().into_owned(),
            });
        }
    }
    let mut result = Vec::new();
    #[cfg(any(target_vendor = "apple", windows))]
    unsafe {
        speakup_cameras(std::ptr::from_mut(&mut result).cast(), add)
    };
    result
}

pub struct Video {
    stop: CancellationToken,
    latest: watch::Sender<Option<(Instant, Bytes)>>,
}

impl Video {
    pub fn new(stop: CancellationToken) -> Self {
        Self {
            stop,
            latest: watch::Sender::new(None),
        }
    }

    pub fn publish(&self, jpeg: Bytes) {
        if !self.stop.is_cancelled() && valid_frame(&jpeg) {
            self.latest.send_replace(Some((Instant::now(), jpeg)));
        }
    }

    pub fn current(&self) -> Option<Bytes> {
        self.frame().map(|(_, jpeg)| jpeg)
    }

    #[cfg(any(test, windows, target_os = "macos"))]
    pub fn stopped(&self) -> bool {
        self.stop.is_cancelled()
    }

    pub fn frame(&self) -> Option<(Instant, Bytes)> {
        self.latest
            .borrow()
            .as_ref()
            .filter(|(time, _)| time.elapsed() < FRESH && !self.stop.is_cancelled())
            .cloned()
    }

    fn capture(&self, device: String) -> Result<(), String> {
        // The native worker drains its callbacks before returning. Only shared
        // references to Video are used from the platform capture queue.
        extern "C" fn stopped(ctx: *mut c_void) -> c_int {
            c_int::from(unsafe { &*ctx.cast::<Video>() }.stop.is_cancelled())
        }
        extern "C" fn frame(ctx: *mut c_void, data: *const u8, len: usize) {
            if !data.is_null() && len <= MAX_FRAME {
                unsafe {
                    (&*ctx.cast::<Video>()).publish(Bytes::copy_from_slice(
                        std::slice::from_raw_parts(data, len),
                    ));
                }
            }
        }
        let id = CString::new(device).map_err(|_| "Invalid camera device.")?;
        let mut error = [0 as c_char; 512];
        if self.stop.is_cancelled() {
            return Ok(());
        }
        #[cfg(any(target_vendor = "apple", windows))]
        unsafe {
            speakup_camera_run(
                id.as_ptr(),
                std::ptr::from_ref(self).cast_mut().cast(),
                frame,
                stopped,
                error.as_mut_ptr(),
                error.len(),
            );
        }
        if self.stop.is_cancelled() {
            return Ok(());
        }
        let reason = unsafe { CStr::from_ptr(error.as_ptr()) }.to_string_lossy();
        Err(if reason.is_empty() {
            "Camera capture stopped.".into()
        } else {
            reason.into_owned()
        })
    }

    pub async fn send(
        self: Arc<Self>,
        conn: &Connection,
        wire: u64,
        device: String,
    ) -> Result<(), String> {
        let worker = self.clone();
        let capture = tokio::task::spawn_blocking(move || worker.capture(device));
        tokio::select! {
            biased;
            _ = self.stop.cancelled() => Ok(()),
            result = capture => result.map_err(|_| "Camera worker stopped.")?,
            result = self.transmit(conn, wire) => result,
        }
    }

    pub async fn transmit(&self, conn: &Connection, wire: u64) -> Result<(), String> {
        let mut frames = self.latest.subscribe();
        frames.mark_changed();
        while frames.changed().await.is_ok() {
            if self.current().is_none() {
                continue;
            }
            let mut stream = conn.open_uni().await.map_err(|e| e.to_string())?;
            // Wait for stream credit before sampling, so backpressure skips old frames.
            let jpeg = frames.borrow_and_update().clone();
            let Some((time, jpeg)) = jpeg.filter(|(time, _)| time.elapsed() < FRESH) else {
                continue;
            };
            if self.stop.is_cancelled() {
                return Ok(());
            }
            let _ = stream.set_priority(-1);
            let write = async {
                stream.write_all(&wire.to_be_bytes()).await?;
                stream.write_all(&jpeg).await
            };
            // The receiver can skip a slow frame, or one that raced ahead of approval.
            match tokio::time::timeout(FRESH.saturating_sub(time.elapsed()), write).await {
                Ok(Ok(())) => stream.finish().map_err(|e| e.to_string())?,
                Ok(Err(quinn::WriteError::Stopped(_))) => continue,
                Err(_) => {
                    let _ = stream.reset(0u8.into());
                }
                Ok(Err(error)) => return Err(error.to_string()),
            }
        }
        Ok(())
    }

    pub async fn read(&self, mut stream: quinn::RecvStream) {
        tokio::select! {
            biased;
            _ = self.stop.cancelled() => {},
            data = stream.read_to_end(MAX_FRAME) => {
                if let Ok(jpeg) = data { self.publish(jpeg.into()); }
            }
        }
    }
}

// Accept bounded baseline JPEGs only. Reject huge dimensions before handing
// data to either webview, even when a paired device sends a tiny compressed file.
fn valid_frame(mut data: &[u8]) -> bool {
    if data.len() > MAX_FRAME || !data.starts_with(&[0xff, 0xd8]) || !data.ends_with(&[0xff, 0xd9])
    {
        return false;
    }
    data = &data[2..];
    while data.len() >= 4 && data[0] == 0xff {
        let size = u16::from_be_bytes([data[2], data[3]]) as usize;
        if size < 2 || size + 2 > data.len() {
            return false;
        }
        match data[1] {
            0xc0 if size >= 8 => {
                let h = u16::from_be_bytes([data[5], data[6]]);
                let w = u16::from_be_bytes([data[7], data[8]]);
                return data[4] == 8 && (1..=1280).contains(&h) && (1..=1280).contains(&w);
            }
            0xe0..=0xef | 0xfe | 0xdb | 0xc4 | 0xdd => data = &data[size + 2..],
            _ => return false,
        }
    }
    false
}
