use std::{
    array,
    sync::{
        atomic::{AtomicBool, AtomicU32, Ordering::Relaxed},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

use arc_swap::ArcSwapOption;
use cpal::{
    traits::{DeviceTrait, HostTrait, StreamTrait},
    FromSample, SizedSample,
};
use crossbeam_queue::ArrayQueue;
use serde::Serialize;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

pub const SOURCES: usize = 4;
pub const RATE: u32 = 48_000;
pub const FRAMES: usize = 240;
pub const WIRE_BYTES: usize = 4 + FRAMES * 4;
const JITTER_SLOTS: usize = 32;

type Stereo = [f32; 2];
const SILENCE: Stereo = [0.0; 2];

pub struct Packet {
    sequence: u32,
    frames: [Stereo; FRAMES],
}

impl Packet {
    pub fn encode(&self) -> [u8; WIRE_BYTES] {
        let mut bytes = [0; WIRE_BYTES];
        bytes[..4].copy_from_slice(&self.sequence.to_be_bytes());
        for (frame, output) in self.frames.iter().zip(bytes[4..].chunks_exact_mut(4)) {
            for (value, output) in frame.iter().zip(output.chunks_exact_mut(2)) {
                let sample = (value.clamp(-1.0, 1.0) * f32::from(i16::MAX)).round() as i16;
                output.copy_from_slice(&sample.to_le_bytes());
            }
        }
        bytes
    }

    pub fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.len() != WIRE_BYTES {
            return None;
        }
        let mut frames = [SILENCE; FRAMES];
        for (frame, input) in frames.iter_mut().zip(bytes[4..].chunks_exact(4)) {
            frame[0] = f32::from(i16::from_le_bytes([input[0], input[1]])) / 32_768.0;
            frame[1] = f32::from(i16::from_le_bytes([input[2], input[3]])) / 32_768.0;
        }
        Some(Self {
            sequence: u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
            frames,
        })
    }
}

/// Interpolates between consecutive input frames, preserving the fractional
/// position across device callbacks. The resulting packets always span 5 ms.
pub struct Packetizer {
    previous: Option<Stereo>,
    next_position: f64,
    frames: [Stereo; FRAMES],
    len: usize,
    sequence: u32,
}

impl Packetizer {
    pub fn new() -> Self {
        Self {
            previous: None,
            next_position: 0.0,
            frames: [SILENCE; FRAMES],
            len: 0,
            sequence: 0,
        }
    }

    pub fn push(&mut self, frame: Stereo, rate: u32, emit: &mut impl FnMut(Packet)) {
        let frame = frame.map(|value| {
            if value.is_finite() {
                value.clamp(-1.0, 1.0)
            } else {
                0.0
            }
        });
        let step = f64::from(rate.max(8_000)) / f64::from(RATE);
        if let Some(previous) = self.previous.replace(frame) {
            while self.next_position <= 1.0 {
                self.add(
                    interpolate(previous, frame, self.next_position as f32),
                    emit,
                );
                self.next_position += step;
            }
            self.next_position -= 1.0;
        } else {
            self.add(frame, emit);
            self.next_position = step;
        }
    }

    fn add(&mut self, frame: Stereo, emit: &mut impl FnMut(Packet)) {
        self.frames[self.len] = frame;
        self.len += 1;
        if self.len == FRAMES {
            emit(Packet {
                sequence: self.sequence,
                frames: self.frames,
            });
            self.len = 0;
            self.sequence = self.sequence.wrapping_add(1);
        }
    }
}

fn interpolate(a: Stereo, b: Stereo, t: f32) -> Stereo {
    [a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t]
}

pub struct SourcePipe {
    id: u64,
    queue: ArrayQueue<Packet>,
    pub volume: AtomicU32,
    pub muted: AtomicBool,
    pub level: AtomicU32,
    pub active: AtomicBool,
    pub buffer_ms: AtomicU32,
    pub drops: AtomicU32,
    initial: usize,
    min: usize,
    max: usize,
}

impl SourcePipe {
    pub fn new(id: u64, direct: bool) -> Self {
        let initial = if direct { 2 } else { 4 };
        Self {
            id,
            queue: ArrayQueue::new(16),
            volume: AtomicU32::new(100),
            muted: AtomicBool::new(false),
            level: AtomicU32::new(0),
            active: AtomicBool::new(false),
            buffer_ms: AtomicU32::new((initial * 5) as u32),
            drops: AtomicU32::new(0),
            initial,
            min: initial,
            max: if direct { 5 } else { 12 },
        }
    }

    pub fn push(&self, packet: Packet) {
        self.active.store(true, Relaxed);
        if self.queue.force_push(packet).is_some() {
            self.drops.fetch_add(1, Relaxed);
        }
    }
}

pub type Slots = [ArcSwapOption<SourcePipe>; SOURCES];

struct Playout {
    source: u64,
    slots: [Option<Packet>; JITTER_SLOTS],
    expected: Option<u32>,
    playing: bool,
    packet: Option<Packet>,
    frame: usize,
    target: usize,
    good: usize,
    missing: usize,
    current: Stereo,
    next: Stereo,
    position: f64,
    ratio: f64,
    gain: f32,
    peak: f32,
}

impl Playout {
    fn new() -> Self {
        Self {
            source: 0,
            slots: array::from_fn(|_| None),
            expected: None,
            playing: false,
            packet: None,
            frame: FRAMES,
            target: 2,
            good: 0,
            missing: 0,
            current: SILENCE,
            next: SILENCE,
            position: 0.0,
            ratio: 1.0,
            gain: 0.0,
            peak: 0.0,
        }
    }

    fn receive(&mut self, source: &SourcePipe, output_rate: u32) {
        if self.source != source.id {
            *self = Self::new();
            self.source = source.id;
            self.target = source.initial;
        }
        for _ in 0..source.queue.capacity() {
            let Some(packet) = source.queue.pop() else {
                break;
            };
            let mut expected = *self.expected.get_or_insert(packet.sequence);
            let ahead = packet.sequence.wrapping_sub(expected) as i32;
            if ahead < 0 {
                if self.playing || ahead <= -(JITTER_SLOTS as i32) {
                    source.drops.fetch_add(1, Relaxed);
                    continue;
                }
                expected = packet.sequence;
                self.expected = Some(expected);
            }
            if packet.sequence.wrapping_sub(expected) as usize >= JITTER_SLOTS {
                self.slots.fill_with(|| None);
                self.expected = Some(packet.sequence);
                self.playing = false;
                self.packet = None;
                self.frame = FRAMES;
                self.current = SILENCE;
                self.next = SILENCE;
            }
            let i = packet.sequence as usize % JITTER_SLOTS;
            self.slots[i] = Some(packet);
        }
        let queued = self.slots.iter().filter(|packet| packet.is_some()).count();
        if !self.playing && queued >= self.target {
            self.playing = true;
        }
        // Nudge playout according to queue fill so independent audio clocks do not drift.
        let correction = ((queued as f64 - self.target as f64) * 0.0008).clamp(-0.006, 0.006);
        self.ratio = f64::from(RATE) / f64::from(output_rate) * (1.0 + correction);
        self.peak = 0.0;
    }

    fn pop_frame(&mut self, source: &SourcePipe) -> Stereo {
        if !self.playing {
            return SILENCE;
        }
        if self.frame == FRAMES {
            let Some(sequence) = self.expected else {
                return SILENCE;
            };
            self.expected = Some(sequence.wrapping_add(1));
            self.packet = self.slots[sequence as usize % JITTER_SLOTS].take();
            self.frame = 0;
            if self.packet.is_some() {
                self.missing = 0;
                self.good += 1;
                if self.good >= 2_000 {
                    self.target = self.target.saturating_sub(1).max(source.min);
                    self.good = 0;
                }
            } else {
                source.drops.fetch_add(1, Relaxed);
                self.missing += 1;
                self.good = 0;
                if self.missing == 2 {
                    self.target = (self.target + 1).min(source.max);
                }
                if self.missing >= 3 {
                    self.playing = false;
                    self.expected = None;
                    self.slots.fill_with(|| None);
                    self.frame = FRAMES;
                    self.missing = 0;
                    return SILENCE;
                }
            }
        }
        let result = self
            .packet
            .as_ref()
            .map(|packet| packet.frames[self.frame])
            .unwrap_or(SILENCE);
        self.frame += 1;
        result
    }

    fn render(&mut self, source: &SourcePipe, target_gain: f32) -> Stereo {
        while self.position >= 1.0 {
            self.current = self.next;
            self.next = self.pop_frame(source);
            self.position -= 1.0;
        }
        let output = interpolate(self.current, self.next, self.position as f32);
        self.position += self.ratio;
        self.peak = self.peak.max(output[0].abs()).max(output[1].abs());
        self.gain += (target_gain - self.gain) * 0.012;
        output.map(|sample| sample * self.gain)
    }

    fn report(&self, source: &SourcePipe) {
        let previous = f32::from_bits(source.level.load(Relaxed));
        source
            .level
            .store(self.peak.max(previous * 0.89).to_bits(), Relaxed);
        source.buffer_ms.store((self.target * 5) as u32, Relaxed);
    }
}

struct MixLimiter {
    gain: f32,
    release: f32,
}

impl MixLimiter {
    fn new(rate: u32) -> Self {
        Self {
            gain: 1.0,
            release: 1.0 - (-1.0 / (f64::from(rate) * 0.05)).exp() as f32,
        }
    }

    fn apply(&mut self, frame: Stereo) -> Stereo {
        let peak = frame[0].abs().max(frame[1].abs());
        let allowed = if peak > 1.0 { 1.0 / peak } else { 1.0 };
        self.gain = (self.gain + (1.0 - self.gain) * self.release).min(allowed);
        frame.map(|sample| (sample * self.gain).clamp(-1.0, 1.0))
    }
}

#[derive(Serialize)]
pub struct Input {
    pub id: String,
    pub name: String,
    pub channels: u16,
}

const MICROPHONE_NAME: &str = "SpeakUp Microphone";
#[cfg(any(not(target_os = "macos"), test))]
const MICROPHONE_FEED_NAME: &str = "SpeakUp Microphone Feed";
#[cfg(target_os = "macos")]
const MICROPHONE_UID: &str = "com.mattmodecode.speakup.microphone";

fn is_virtual_microphone(device: &cpal::Device) -> bool {
    #[cfg(target_os = "macos")]
    {
        device
            .id()
            .is_ok_and(|id| id.to_string().ends_with(MICROPHONE_UID))
    }
    #[cfg(not(target_os = "macos"))]
    {
        is_windows_endpoint(device, MICROPHONE_NAME)
    }
}

// The adapter name from SpeakUpMic.inx. The driver has one render and one capture
// endpoint, so within one direction it identifies them if Windows keeps a generic name.
#[cfg(any(not(target_os = "macos"), test))]
const DRIVER_ADAPTER_NAME: &str = "SpeakUp Audio";

#[cfg(any(not(target_os = "macos"), test))]
fn is_speakup_endpoint<'a>(names: impl IntoIterator<Item = &'a str>, target: &str) -> bool {
    let suffix = format!("({target})");
    names
        .into_iter()
        .any(|name| name == target || name == DRIVER_ADAPTER_NAME || name.ends_with(&suffix))
}

// cpal reports the short endpoint name first and keeps the other Windows names aside.
#[cfg(not(target_os = "macos"))]
fn is_windows_endpoint(device: &cpal::Device, target: &str) -> bool {
    device.description().is_ok_and(|description| {
        let names = [Some(description.name()), description.driver()]
            .into_iter()
            .flatten()
            .chain(description.extended().iter().map(String::as_str));
        is_speakup_endpoint(names, target)
    })
}

pub fn microphones() -> Result<Vec<Input>, String> {
    let default_id = cpal::default_host()
        .default_input_device()
        .and_then(|device| device.id().ok())
        .map(|id| id.to_string());
    let mut devices = input_devices(1)?;
    devices.sort_by_key(|device| Some(&device.id) != default_id.as_ref());
    Ok(devices)
}

pub fn inputs() -> Result<Vec<Input>, String> {
    input_devices(2)
}

fn input_devices(min_channels: u16) -> Result<Vec<Input>, String> {
    let devices = cpal::default_host()
        .input_devices()
        .map_err(|e| e.to_string())?;
    Ok(devices
        .filter(|device| !is_virtual_microphone(device))
        .filter_map(|device| {
            let id = device.id().ok()?.to_string();
            let name = device.description().ok()?.name().to_owned();
            let channels = device.default_input_config().ok()?.channels();
            (channels >= min_channels).then_some(Input { id, name, channels })
        })
        .collect())
}

fn device_name(device: &cpal::Device) -> String {
    device
        .description()
        .map(|description| description.name().to_owned())
        .unwrap_or_else(|_| "System audio".into())
}

pub async fn open_wired(
    device_id: String,
    pair: usize,
    pipe: Arc<SourcePipe>,
    stop: CancellationToken,
) -> Result<oneshot::Receiver<String>, String> {
    let (opened, ready) = oneshot::channel();
    let (failed, ended) = oneshot::channel();
    thread::Builder::new()
        .name("speakup-line-in".into())
        .spawn(move || {
            let fault = Arc::new(Mutex::new(None));
            let stream = cpal::default_host()
                .input_devices()
                .map_err(|e| e.to_string())
                .and_then(|mut devices| {
                    devices
                        .find(|device| device.id().is_ok_and(|id| id.to_string() == device_id))
                        .ok_or_else(|| "The selected input is no longer available.".to_owned())
                })
                .and_then(|device| {
                    open_input(&device, Some(pair), move |p| pipe.push(p), fault.clone())
                });
            match stream {
                Ok(stream) => {
                    if opened.send(Ok(())).is_err() {
                        return;
                    }
                    while !stop.is_cancelled() {
                        if let Some(error) = fault.lock().unwrap().take() {
                            let _ = failed.send(format!("Wired input stopped. {error}"));
                            break;
                        }
                        thread::sleep(Duration::from_millis(80));
                    }
                    drop(stream);
                }
                Err(error) => {
                    let _ = opened.send(Err(error));
                }
            }
        })
        .map_err(|e| e.to_string())?;
    ready
        .await
        .map_err(|_| "Could not start the wired input.".to_owned())??;
    Ok(ended)
}

pub fn start_microphone(
    device_id: Option<String>,
    stop: CancellationToken,
) -> Result<crate::capture::Capture, String> {
    let packets = Arc::new(ArrayQueue::new(8));
    let queue = packets.clone();
    let (done, ended) = oneshot::channel();
    thread::Builder::new()
        .name("speakup-microphone".into())
        .spawn(move || {
            let run = || -> Result<(), String> {
                if stop.is_cancelled() {
                    return Ok(());
                }
                let host = cpal::default_host();
                let device = match device_id {
                    Some(id) => host
                        .input_devices()
                        .map_err(|e| e.to_string())?
                        .find(|d| d.id().is_ok_and(|key| key.to_string() == id)),
                    None => host.default_input_device(),
                }
                .filter(|device| !is_virtual_microphone(device))
                .ok_or("The selected microphone is unavailable. Choose a physical microphone.")?;
                let name = device_name(&device);
                let fault = Arc::new(Mutex::new(None));
                let _stream = open_input(
                    &device,
                    None,
                    move |packet| {
                        queue.force_push(packet);
                    },
                    fault.clone(),
                )
                .map_err(|e| format!("{name}: {e}"))?;
                while !stop.is_cancelled() {
                    if let Some(error) = fault.lock().unwrap().take() {
                        return Err(format!("Microphone {name} stopped. {error}"));
                    }
                    thread::sleep(Duration::from_millis(25));
                }
                Ok(())
            };
            let _ = done.send(run());
        })
        .map_err(|e| e.to_string())?;
    Ok(crate::capture::Capture { packets, ended })
}

fn open_input(
    device: &cpal::Device,
    pair: Option<usize>,
    emit: impl FnMut(Packet) + Send + 'static,
    fault: Arc<Mutex<Option<String>>>,
) -> Result<cpal::Stream, String> {
    let supported = device.default_input_config().map_err(|e| e.to_string())?;
    let config = supported.config();
    let channels = usize::from(config.channels);
    let (left, right) = match pair {
        Some(pair) => {
            let left = pair
                .checked_mul(2)
                .filter(|left| *left < channels.saturating_sub(1))
                .ok_or("The selected stereo channels are unavailable.")?;
            (left, left + 1)
        }
        None if channels > 0 => (0, (channels - 1).min(1)),
        None => return Err("The selected microphone has no input channels.".into()),
    };
    let stream = match supported.sample_format() {
        cpal::SampleFormat::F32 => input_stream::<f32>(device, &config, left, right, emit, fault),
        cpal::SampleFormat::I16 => input_stream::<i16>(device, &config, left, right, emit, fault),
        cpal::SampleFormat::I32 => input_stream::<i32>(device, &config, left, right, emit, fault),
        cpal::SampleFormat::U16 => input_stream::<u16>(device, &config, left, right, emit, fault),
        _ => return Err("The selected input uses an unsupported sample format.".into()),
    }
    .map_err(|e| format!("Could not open the audio input. Check microphone permissions. {e}"))?;
    stream.play().map_err(|e| e.to_string())?;
    Ok(stream)
}

fn input_stream<T: SizedSample>(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    left: usize,
    right: usize,
    mut emit: impl FnMut(Packet) + Send + 'static,
    fault: Arc<Mutex<Option<String>>>,
) -> Result<cpal::Stream, cpal::BuildStreamError>
where
    f32: FromSample<T>,
{
    let rate = config.sample_rate;
    let channels = usize::from(config.channels);
    let mut packetizer = Packetizer::new();
    device.build_input_stream(
        config,
        move |samples: &[T], _| {
            for frame in samples.chunks_exact(channels) {
                packetizer.push(
                    [frame[left].to_sample(), frame[right].to_sample()],
                    rate,
                    &mut emit,
                );
            }
        },
        move |error| *fault.lock().unwrap() = Some(error.to_string()),
        None,
    )
}

fn microphone_feed() -> Option<cpal::Device> {
    cpal::default_host()
        .output_devices()
        .ok()?
        .find(is_microphone_feed)
}

fn is_microphone_feed(device: &cpal::Device) -> bool {
    #[cfg(target_os = "macos")]
    {
        is_virtual_microphone(device)
    }
    #[cfg(not(target_os = "macos"))]
    {
        is_windows_endpoint(device, MICROPHONE_FEED_NAME)
    }
}

pub fn microphone_ready() -> bool {
    microphone_feed().is_some()
}

pub async fn start_microphone_output(
    slots: Arc<Slots>,
    stop: CancellationToken,
) -> Result<oneshot::Receiver<String>, String> {
    let (opened, ready) = oneshot::channel();
    let (failed, ended) = oneshot::channel();
    thread::Builder::new()
        .name("speakup-mic-mix".into())
        .spawn(move || {
            let fault = Arc::new(Mutex::new(None));
            let stream = microphone_feed()
                .ok_or_else(|| {
                    format!("Install {MICROPHONE_NAME} on this computer to receive microphones.")
                })
                .and_then(|device| open_output(&device, slots, fault.clone()));
            match stream {
                Ok(_stream) => {
                    if opened.send(Ok(())).is_err() {
                        return;
                    }
                    while !stop.is_cancelled() {
                        if let Some(error) = fault.lock().unwrap().take() {
                            let _ = failed.send(format!("Virtual microphone stopped. {error}"));
                            break;
                        }
                        thread::sleep(Duration::from_millis(25));
                    }
                }
                Err(error) => {
                    let _ = opened.send(Err(error));
                }
            }
        })
        .map_err(|e| e.to_string())?;
    ready
        .await
        .map_err(|_| "Could not start the virtual microphone.".to_owned())??;
    Ok(ended)
}

pub async fn start_output(
    slots: Arc<Slots>,
    stop: CancellationToken,
    report: impl Fn(Option<String>, Option<String>) + Send + 'static,
) -> Result<(), String> {
    let (opened, ready) = oneshot::channel();
    thread::Builder::new()
        .name("speakup-output".into())
        .spawn(move || {
            let host = cpal::default_host();
            let mut current = None;
            let mut opened = Some(opened);
            let mut last_check = Instant::now();
            let fault = Arc::new(Mutex::new(None));
            while !stop.is_cancelled() {
                let error = fault.lock().unwrap().take();
                if current.is_none()
                    || error.is_some()
                    || last_check.elapsed() >= Duration::from_millis(750)
                {
                    last_check = Instant::now();
                    let output = host
                        .default_output_device()
                        .filter(|device| !is_microphone_feed(device));
                    let id = output.as_ref().and_then(|device| device.id().ok());
                    if error.is_some()
                        || current
                            .as_ref()
                            .is_none_or(|(old, _)| id.as_ref() != Some(old))
                    {
                        current = None;
                        let attempt = match (output, id) {
                            (Some(device), Some(id)) => {
                                open_output(&device, slots.clone(), fault.clone()).map(|stream| {
                                    let name = device_name(&device);
                                    current = Some((id, stream));
                                    name
                                })
                            }
                            _ => Err(
                                "Connect an output device or select one in system sound settings."
                                    .into(),
                            ),
                        };
                        match attempt {
                            Ok(name) => {
                                report(Some(name), None);
                                if let Some(opened) = opened.take() {
                                    let _ = opened.send(Ok(()));
                                }
                            }
                            Err(error) => {
                                if let Some(opened) = opened.take() {
                                    let _ = opened.send(Err(error));
                                    return;
                                }
                                report(None, Some(error));
                                for _ in 0..10 {
                                    if stop.is_cancelled() {
                                        return;
                                    }
                                    thread::sleep(Duration::from_millis(75));
                                }
                            }
                        }
                    }
                }
                thread::sleep(Duration::from_millis(75));
            }
        })
        .map_err(|e| e.to_string())?;
    ready
        .await
        .map_err(|_| "Could not start the speaker output.".to_owned())?
}

fn open_output(
    device: &cpal::Device,
    slots: Arc<Slots>,
    fault: Arc<Mutex<Option<String>>>,
) -> Result<cpal::Stream, String> {
    let supported = device.default_output_config().map_err(|e| e.to_string())?;
    let config = supported.config();
    let stream = match supported.sample_format() {
        cpal::SampleFormat::F32 => output_stream::<f32>(device, &config, slots, fault),
        cpal::SampleFormat::I16 => output_stream::<i16>(device, &config, slots, fault),
        cpal::SampleFormat::I32 => output_stream::<i32>(device, &config, slots, fault),
        cpal::SampleFormat::U16 => output_stream::<u16>(device, &config, slots, fault),
        _ => return Err("The current speaker uses an unsupported sample format.".into()),
    }
    .map_err(|e| format!("Could not open the system speaker output. {e}"))?;
    stream.play().map_err(|e| e.to_string())?;
    Ok(stream)
}

fn output_stream<T: SizedSample + FromSample<f32>>(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    slots: Arc<Slots>,
    fault: Arc<Mutex<Option<String>>>,
) -> Result<cpal::Stream, cpal::BuildStreamError> {
    let channels = usize::from(config.channels);
    let rate = config.sample_rate;
    let mut players = (0..SOURCES).map(|_| Playout::new()).collect::<Vec<_>>();
    let mut limiter = MixLimiter::new(rate);
    device.build_output_stream(
        config,
        move |output: &mut [T], _| {
            let sources: [_; SOURCES] = array::from_fn(|i| slots[i].load());
            let mut gains = [0.0; SOURCES];
            for (i, source) in sources.iter().enumerate() {
                if let Some(source) = source.as_ref() {
                    players[i].receive(source, rate);
                    if !source.muted.load(Relaxed) {
                        gains[i] = source.volume.load(Relaxed) as f32 / 100.0;
                    }
                }
            }
            for frame in output.chunks_exact_mut(channels) {
                let mut mix = SILENCE;
                for (i, source) in sources.iter().enumerate() {
                    if let Some(source) = source.as_ref() {
                        let sample = players[i].render(source, gains[i]);
                        mix[0] += sample[0];
                        mix[1] += sample[1];
                    }
                }
                let mix = limiter.apply(mix);
                frame.fill(T::EQUILIBRIUM);
                if channels == 1 {
                    frame[0] = T::from_sample(0.5 * (mix[0] + mix[1]));
                } else {
                    frame[0] = T::from_sample(mix[0]);
                    frame[1] = T::from_sample(mix[1]);
                }
            }
            for (i, source) in sources.iter().enumerate() {
                if let Some(source) = source.as_ref() {
                    players[i].report(source);
                }
            }
        },
        move |error| *fault.lock().unwrap() = Some(error.to_string()),
        None,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_windows_virtual_endpoints_under_any_name_windows_reports() {
        const FEED: &str = MICROPHONE_FEED_NAME;
        assert!(is_speakup_endpoint([FEED], FEED));
        assert!(is_speakup_endpoint(
            ["Speakers", "Speakers (SpeakUp Microphone Feed)"],
            FEED
        ));
        assert!(is_speakup_endpoint(["Speakers", "SpeakUp Audio"], FEED));
        assert!(!is_speakup_endpoint([MICROPHONE_NAME], FEED));
        assert!(!is_speakup_endpoint([FEED], MICROPHONE_NAME));
        assert!(!is_speakup_endpoint(
            ["Speakers", "Realtek Audio", "Speakers (Realtek Audio)"],
            FEED
        ));
    }

    #[test]
    fn limiter_prevents_clipping_without_changing_stereo_balance() {
        let mut limiter = MixLimiter::new(RATE);
        assert_eq!(limiter.apply([0.8, -0.4]), [0.8, -0.4]);
        assert_eq!(limiter.apply([2.0, -1.0]), [1.0, -0.5]);
        let quiet = limiter.apply([0.4, -0.2]);
        assert!(quiet[0] > 0.2 && quiet[0] < 0.4);
        assert_eq!(quiet[1], -quiet[0] / 2.0);
    }

    #[test]
    fn packetizer_resamples_and_preserves_packet_boundaries() {
        let mut packetizer = Packetizer::new();
        let mut packets = Vec::new();
        for _ in 0..4_411 {
            packetizer.push([0.25, -0.5], 44_100, &mut |packet| packets.push(packet));
        }
        assert_eq!(packets.len(), 20);
        for (i, packet) in packets.iter().enumerate() {
            let encoded = packet.encode();
            let decoded = Packet::decode(&encoded).unwrap();
            assert_eq!(decoded.sequence, i as u32);
            for frame in decoded.frames {
                assert!((frame[0] - 0.25).abs() < 0.0001);
                assert!((frame[1] + 0.5).abs() < 0.0001);
            }
        }
        assert!(Packet::decode(&[0; WIRE_BYTES - 1]).is_none());
    }

    #[test]
    fn playout_reorders_initial_packets_and_reports_missing_frames() {
        let source = SourcePipe::new(1, true);
        let mut playout = Playout::new();
        let packet = |sequence, sample| Packet {
            sequence,
            frames: [[sample, sample]; FRAMES],
        };
        source.push(packet(5, 0.5));
        source.push(packet(4, 0.4));
        playout.receive(&source, RATE);
        for _ in 0..FRAMES {
            assert_eq!(playout.pop_frame(&source), [0.4; 2]);
        }
        for _ in 0..FRAMES {
            assert_eq!(playout.pop_frame(&source), [0.5; 2]);
        }
        assert_eq!(playout.pop_frame(&source), SILENCE);
        assert_eq!(source.drops.load(Relaxed), 1);
    }
}
