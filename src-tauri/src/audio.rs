use std::{
    array,
    sync::{
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed},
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
    pub fn peak(&self) -> f32 {
        self.frames
            .iter()
            .flatten()
            .fold(0.0_f32, |peak, s| peak.max(s.abs()))
    }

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
    created: Instant,
    last_packet_ms: AtomicU64,
    pub buffer_ms: AtomicU32,
    pub drops: AtomicU32,
    initial: usize,
    max: usize,
}

impl SourcePipe {
    pub fn new(id: u64, direct: bool) -> Self {
        let initial = if direct { 1 } else { 2 };
        Self {
            id,
            queue: ArrayQueue::new(16),
            volume: AtomicU32::new(100),
            muted: AtomicBool::new(false),
            level: AtomicU32::new(0),
            created: Instant::now(),
            last_packet_ms: AtomicU64::new(0),
            buffer_ms: AtomicU32::new((initial * 5) as u32),
            drops: AtomicU32::new(0),
            initial,
            max: if direct { 5 } else { 12 },
        }
    }

    #[cfg(test)]
    pub fn test_sequence(&self) -> Option<u32> {
        self.queue.pop().map(|p| p.sequence)
    }

    pub fn mark_packet(&self) {
        self.last_packet_ms
            .store(self.created.elapsed().as_millis() as u64 + 1, Relaxed);
    }

    pub fn flowing(&self) -> bool {
        let last = self.last_packet_ms.load(Relaxed);
        last != 0 && (self.created.elapsed().as_millis() as u64 + 1).saturating_sub(last) < 500
    }

    pub fn push(&self, packet: Packet) {
        self.mark_packet();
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
    floor: usize,
    // Replay the previous 5 ms once on loss, fading into and out of concealment.
    concealing: bool,
    refilling: bool,
    last: Stereo,
    blend_from: Stereo,
    blend: usize,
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
            floor: 1,
            concealing: false,
            refilling: false,
            last: SILENCE,
            blend_from: SILENCE,
            blend: 0,
            current: SILENCE,
            next: SILENCE,
            position: 0.0,
            ratio: 1.0,
            gain: 0.0,
            peak: 0.0,
        }
    }

    fn receive(&mut self, source: &SourcePipe, output_rate: u32, frames: usize) {
        if self.source != source.id {
            *self = Self::new();
            self.source = source.id;
            self.target = source.initial;
        }
        // A 512-frame hardware callback consumes more than two wire packets.
        // Wait for the entire block before starting either output device.
        let callback = frames.max(1) * RATE as usize;
        let packet = output_rate as usize * FRAMES;
        let block = callback.div_ceil(packet);
        // If the two clocks don't divide evenly, a partially consumed
        // packet may run out before the next callback can drain the queue.
        let margin = usize::from(callback % packet != 0 && packet % callback != 0);
        self.floor = (block + margin + source.initial - 1).min(JITTER_SLOTS / 2);
        self.target = self.target.max(self.floor);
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
            let distance = packet.sequence.wrapping_sub(expected) as usize;
            if distance >= JITTER_SLOTS {
                source.drops.fetch_add(distance as u32, Relaxed);
                self.slots.fill_with(|| None);
                self.expected = Some(packet.sequence);
                self.playing = false;
                self.packet = None;
                self.frame = FRAMES;
                self.refilling = false;
                self.start_blend();
            }
            let i = packet.sequence as usize % JITTER_SLOTS;
            self.slots[i] = Some(packet);
        }
        // Skip stale audio after a scheduling stall instead of spending seconds
        // draining the backlog through the much smaller clock correction.
        if let Some(expected) = self.expected {
            let span = self
                .slots
                .iter()
                .flatten()
                .map(|p| p.sequence.wrapping_sub(expected) as usize + 1)
                .max()
                .unwrap_or(0);
            if span > self.target + self.floor.max(4) {
                let skip = span - self.target;
                for offset in 0..skip {
                    self.slots[expected.wrapping_add(offset as u32) as usize % JITTER_SLOTS] = None;
                }
                self.expected = Some(expected.wrapping_add(skip as u32));
                source.drops.fetch_add(skip as u32, Relaxed);
                self.frame = FRAMES;
                self.refilling = false;
                self.start_blend();
            }
        }
        let queued = self.slots.iter().flatten().count();
        if !self.playing && queued >= self.target {
            self.playing = true;
        }
        // Include partial packets so small callbacks don't spuriously slow playback.
        let fill = queued as f64 + (FRAMES - self.frame) as f64 / FRAMES as f64;
        let correction = ((fill - self.target as f64) * 0.0008).clamp(-0.006, 0.006);
        self.ratio = f64::from(RATE) / f64::from(output_rate) * (1.0 + correction);
        self.peak = 0.0;
    }

    fn start_blend(&mut self) {
        self.blend_from = self.last;
        self.blend = RATE as usize / 1000;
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
            self.frame = 0;
            let next = self.slots[sequence as usize % JITTER_SLOTS].take();
            if next.is_some() {
                if self.concealing {
                    self.start_blend();
                }
                self.concealing = false;
                self.packet = next;
                self.good += 1;
                if self.good >= 2_000 {
                    self.target = self.target.saturating_sub(1).max(self.floor);
                    self.good = 0;
                }
            } else {
                source.drops.fetch_add(1, Relaxed);
                self.good = 0;
                if self.concealing {
                    self.packet = None;
                }
                self.concealing = true;
                self.start_blend();
                // A hole with later packets already present is loss. An empty
                // queue needs a real refill, not just a larger reported target.
                if self.slots.iter().all(Option::is_none) {
                    self.target = (self.target + 1).min(source.max.max(self.floor));
                    self.expected = None;
                    self.refilling = true;
                }
            }
        }
        let mut result = self
            .packet
            .as_ref()
            .map(|p| p.frames[self.frame])
            .unwrap_or(SILENCE);
        if self.concealing {
            let gain = (FRAMES - 1 - self.frame) as f32 / FRAMES as f32;
            result = result.map(|sample| sample * gain);
        }
        if self.blend > 0 {
            self.blend -= 1;
            result = interpolate(
                self.blend_from,
                result,
                1.0 - self.blend as f32 / (RATE / 1000) as f32,
            );
        }
        self.last = result;
        self.frame += 1;
        if self.frame == FRAMES && self.refilling {
            self.refilling = false;
            self.playing = self.slots.iter().flatten().count() >= self.target;
        }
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
        is_windows_endpoint(device, MICROPHONE_NAME) || is_cable(device, "CABLE Output")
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

// A virtual cable reverses the app-facing naming. We play into Input,
// and the recording app opens Output. Require the vendor and direction.
#[cfg(any(not(target_os = "macos"), test))]
fn cable_endpoint<'a>(names: impl IntoIterator<Item = &'a str>, target: &str) -> bool {
    let adapter = "VB-Audio Virtual Cable";
    let full = format!("{target} ({adapter})");
    let mut endpoint = false;
    let mut vendor = false;
    for name in names {
        if name == full {
            return true;
        }
        vendor |= name == adapter;
        endpoint |= name == target;
    }
    vendor && endpoint
}

#[cfg(not(target_os = "macos"))]
fn is_cable(device: &cpal::Device, target: &str) -> bool {
    device.description().is_ok_and(|description| {
        cable_endpoint(
            [Some(description.name()), description.driver()]
                .into_iter()
                .flatten()
                .chain(description.extended().iter().map(String::as_str)),
            target,
        )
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

pub fn output_name() -> Option<String> {
    cpal::default_host()
        .default_output_device()
        .filter(|device| !is_microphone_feed(device))
        .map(|device| device_name(&device))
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
                        .find(|device| {
                            !is_virtual_microphone(device)
                                && device.id().is_ok_and(|id| id.to_string() == device_id)
                        })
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
    let packets = Arc::new(crate::capture::PacketQueue::new());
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
                        queue.push(packet);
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

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Feed {
    SpeakUp,
    Cable,
}

fn is_speakup_feed(device: &cpal::Device) -> bool {
    #[cfg(target_os = "macos")]
    {
        is_virtual_microphone(device)
    }
    #[cfg(not(target_os = "macos"))]
    {
        is_windows_endpoint(device, MICROPHONE_FEED_NAME)
    }
}

fn is_microphone_feed(device: &cpal::Device) -> bool {
    #[cfg(not(target_os = "macos"))]
    if is_cable(device, "CABLE Input") {
        return true;
    }
    is_speakup_feed(device)
}

fn microphone_feed(feed: Feed) -> Option<cpal::Device> {
    let host = cpal::default_host();
    let mut inputs = host.input_devices().ok()?;
    let mut outputs = host.output_devices().ok()?;
    match feed {
        Feed::SpeakUp => {
            #[cfg(target_os = "macos")]
            inputs.find(is_virtual_microphone)?;
            #[cfg(not(target_os = "macos"))]
            inputs.find(|device| is_windows_endpoint(device, MICROPHONE_NAME))?;
            outputs.find(is_speakup_feed)
        }
        #[cfg(not(target_os = "macos"))]
        Feed::Cable => {
            inputs.find(|device| is_cable(device, "CABLE Output"))?;
            outputs.find(|device| is_cable(device, "CABLE Input"))
        }
        #[cfg(target_os = "macos")]
        Feed::Cable => None,
    }
}

pub fn available_feed() -> Option<Feed> {
    [Feed::SpeakUp, Feed::Cable]
        .into_iter()
        .find(|&feed| microphone_feed(feed).is_some())
}

pub async fn start_microphone_output(
    feed: Feed,
    slots: Arc<Slots>,
    stop: CancellationToken,
) -> Result<oneshot::Receiver<String>, String> {
    let (opened, ready) = oneshot::channel();
    let (failed, ended) = oneshot::channel();
    thread::Builder::new()
        .name("speakup-mic-mix".into())
        .spawn(move || {
            let fault = Arc::new(Mutex::new(None));
            let stream = microphone_feed(feed)
                .ok_or_else(|| format!("The selected microphone input is unavailable. Refresh devices or install {MICROPHONE_NAME}."))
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
                    players[i].receive(source, rate, output.len() / channels);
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
    fn flow_expires_and_resumes_with_new_audio() {
        let mut pipe = SourcePipe::new(42, false);
        assert!(!pipe.flowing());
        pipe.mark_packet();
        assert!(pipe.flowing());
        pipe.created -= Duration::from_secs(1);
        assert!(!pipe.flowing());
        pipe.mark_packet();
        assert!(pipe.flowing());
    }

    #[test]
    fn virtual_cable_requires_matching_vendor_and_direction() {
        assert!(cable_endpoint(
            ["CABLE Input (VB-Audio Virtual Cable)"],
            "CABLE Input"
        ));
        assert!(cable_endpoint(
            ["CABLE Output", "VB-Audio Virtual Cable"],
            "CABLE Output"
        ));
        assert!(!cable_endpoint(
            ["CABLE Output", "VB-Audio Virtual Cable"],
            "CABLE Input"
        ));
        assert!(!cable_endpoint(["CABLE Input", "USB Audio"], "CABLE Input"));
        assert!(!cable_endpoint(
            ["Speakers", "VB-Audio Virtual Cable"],
            "CABLE Input"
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
        playout.receive(&source, RATE, FRAMES);
        for _ in 0..FRAMES {
            assert_eq!(playout.pop_frame(&source), [0.4; 2]);
        }
        for _ in 0..FRAMES {
            assert_eq!(playout.pop_frame(&source), [0.5; 2]);
        }
        assert!(playout.pop_frame(&source)[0] > 0.49);
        assert_eq!(source.drops.load(Relaxed), 1);
    }

    fn tone(sequence: u32) -> Packet {
        Packet {
            sequence,
            frames: [[0.5, -0.5]; FRAMES],
        }
    }

    #[test]
    fn steady_packet_clock_survives_common_output_blocks() {
        for (rate, block) in [
            (48_000, 128),
            (48_000, 240),
            (48_000, 480),
            (48_000, 512),
            (44_100, 256),
        ] {
            for direct in [true, false] {
                let source = SourcePipe::new(1, direct);
                let mut player = Playout::new();
                let mut sent = 0;
                for callback in 0..500 {
                    let due = callback * block * RATE as usize / (rate as usize * FRAMES);
                    while sent <= due {
                        source.push(tone(sent as u32));
                        sent += 1;
                    }
                    player.receive(&source, rate, block);
                    for _ in 0..block {
                        let [left, right] = player.render(&source, 1.0);
                        if callback > 20 {
                            assert!(
                                left > 0.48 && right < -0.48,
                                "{rate} {block} {direct} {callback}"
                            );
                        }
                    }
                }
                assert_eq!(source.drops.load(Relaxed), 0, "{rate} {block} {direct}");
            }
        }
    }

    #[test]
    fn one_packet_of_jitter_across_wrap_preserves_continuous_playback() {
        let source = SourcePipe::new(1, false);
        let mut player = Playout::new();
        for sequence in [0, u32::MAX] {
            source.push(tone(sequence));
        }
        for tick in 0..100 {
            if tick > 0 && tick % 2 == 0 {
                source.push(tone(tick));
                source.push(tone(tick - 1));
            }
            player.receive(&source, RATE, FRAMES);
            for _ in 0..FRAMES {
                assert_eq!(player.pop_frame(&source), [0.5, -0.5]);
            }
        }
        assert_eq!(source.drops.load(Relaxed), 0);
    }

    #[test]
    fn isolated_loss_fades_out_then_back_in_without_rebuffering() {
        let source = SourcePipe::new(1, false);
        let mut player = Playout::new();
        source.push(tone(1));
        source.push(tone(3));
        player.receive(&source, RATE, FRAMES);
        let mut previous = 0.5;
        for i in 0..3 * FRAMES {
            let sample = player.pop_frame(&source)[0];
            assert!((sample - previous).abs() < 0.02);
            if i == 2 * FRAMES - 1 {
                assert_eq!(sample, 0.0);
            }
            previous = sample;
        }
        assert_eq!(previous, 0.5);
        assert_eq!(source.drops.load(Relaxed), 1);
        assert_eq!(player.target, 2);
    }

    #[test]
    fn prolonged_outage_falls_silent_and_recovers_at_live_edge() {
        let source = SourcePipe::new(1, true);
        let mut player = Playout::new();
        source.push(tone(0));
        player.receive(&source, RATE, FRAMES);
        for _ in 0..2 * FRAMES {
            player.pop_frame(&source);
        }
        for _ in 0..30 {
            player.receive(&source, RATE, FRAMES);
            for _ in 0..FRAMES {
                assert_eq!(player.pop_frame(&source), SILENCE);
            }
        }
        assert_eq!(player.target, 2);
        for sequence in 100..115 {
            source.push(tone(sequence));
        }
        player.receive(&source, RATE, FRAMES);
        assert_eq!(player.expected, Some(113));
        for _ in 0..FRAMES {
            player.pop_frame(&source);
        }
        assert_eq!(player.pop_frame(&source), [0.5, -0.5]);
    }

    #[test]
    fn packet_arriving_mid_concealment_does_not_bypass_refill() {
        let source = SourcePipe::new(1, true);
        let mut player = Playout::new();
        source.push(tone(0));
        player.receive(&source, RATE, FRAMES / 2);
        for _ in 0..FRAMES + FRAMES / 2 {
            player.pop_frame(&source);
        }
        source.push(tone(2));
        player.receive(&source, RATE, FRAMES / 2);
        for _ in 0..FRAMES / 2 {
            player.pop_frame(&source);
        }
        player.receive(&source, RATE, FRAMES / 2);
        assert!(!player.playing);
        source.push(tone(3));
        player.receive(&source, RATE, FRAMES / 2);
        assert!(player.playing);
    }
}

#[cfg(test)]
mod device_tests {
    use super::*;

    #[tokio::test]
    #[ignore = "requires an installed virtual microphone"]
    async fn installed_microphone_opens_and_renders_silence() {
        let feed = available_feed().expect("No virtual microphone pair found");
        let slots: Arc<Slots> = Arc::new(array::from_fn(|_| Default::default()));
        let pipe = Arc::new(SourcePipe::new(1, false));
        slots[0].store(Some(pipe.clone()));
        let stop = CancellationToken::new();
        let _guard = stop.clone().drop_guard();
        let mut ended = start_microphone_output(feed, slots, stop.clone())
            .await
            .unwrap();
        for sequence in 0..100 {
            pipe.push(Packet {
                sequence,
                frames: [SILENCE; FRAMES],
            });
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(ended.try_recv().is_err());
        assert!(
            pipe.queue.len() < pipe.queue.capacity(),
            "no render callbacks"
        );
        stop.cancel();
        assert!(tokio::time::timeout(Duration::from_secs(2), ended)
            .await
            .unwrap()
            .is_err());
    }
}
