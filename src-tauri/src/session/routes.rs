use super::*;
use serde::Deserialize;
use std::collections::BTreeMap;
use tokio::sync::mpsc;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Media {
    Speaker,
    Microphone,
    Camera,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Direction {
    Send,
    Receive,
}
impl Direction {
    fn reverse(self) -> Self {
        match self {
            Self::Send => Self::Receive,
            Self::Receive => Self::Send,
        }
    }
}

#[derive(Deserialize, Serialize)]
enum Control {
    Offer {
        wire: u64,
        kind: Media,
        direction: Direction,
    },
    Accept(u64),
    End {
        wire: u64,
        reason: Option<String>,
    },
}

#[derive(Clone)]
struct Peer {
    id: u64,
    name: String,
    host_side: bool,
    camera: Option<network::CameraMode>,
    conn: Connection,
    control: mpsc::Sender<Control>,
    stop: CancellationToken,
}

impl Peer {
    fn tell(&self, message: Control) -> Result<(), String> {
        self.control.try_send(message).map_err(|_| {
            self.stop.cancel();
            "The device connection stopped responding.".into()
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
enum Status {
    Requested,
    Approval,
    Active,
}

struct Route {
    peer: u64,
    wire: u64,
    kind: Media,
    direction: Direction,
    status: Status,
    pipe: Arc<SourcePipe>,
    device_id: Option<String>,
    slot: Option<usize>,
    video: Option<Arc<camera::Video>>,
    prompt: Option<String>,
    stop: CancellationToken,
}

#[derive(Serialize)]
pub(super) struct PeerView {
    #[serde(rename = "rttMs")]
    rtt_ms: u128,
    id: String,
    name: String,
    camera: bool,
    audio: bool,
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct RouteView {
    flowing: bool,
    prompt: Option<String>,
    id: String,
    peer_id: String,
    device_id: Option<String>,
    kind: Media,
    direction: Direction,
    status: Status,
    volume: u32,
    muted: bool,
    level: f32,
    buffer_ms: u32,
    drops: u32,
}

#[derive(Default)]
pub(super) struct Book {
    peers: BTreeMap<u64, Peer>,
    routes: BTreeMap<u64, Route>,
    message: Option<String>,
}

pub(super) struct Router {
    book: Mutex<Book>,
    mic_slots: Arc<Slots>,
    mic_worker: tokio::sync::Mutex<Option<audio::Feed>>,
    #[cfg(test)]
    test_capture: Mutex<Option<mpsc::UnboundedSender<(u64, Arc<capture::PacketQueue>)>>>,
}

impl Default for Router {
    fn default() -> Self {
        Self {
            book: Default::default(),
            mic_slots: Arc::new(array::from_fn(|_| Default::default())),
            mic_worker: Default::default(),
            #[cfg(test)]
            test_capture: Default::default(),
        }
    }
}

impl Router {
    pub(super) fn reserve_legacy_speaker(&self) -> Result<std::sync::MutexGuard<'_, Book>, String> {
        let book = self.book.lock().unwrap();
        if book
            .routes
            .values()
            .any(|r| r.kind == Media::Speaker && r.direction == Direction::Send)
        {
            return Err(
                "Stop sharing this device’s system audio before playing incoming audio.".into(),
            );
        }
        Ok(book)
    }

    pub(super) fn message(&self, message: String) {
        self.book.lock().unwrap().message = Some(message);
    }

    pub(super) fn snapshot(&self, view: &mut Snapshot) {
        let book = self.book.lock().unwrap();
        if let Some(message) = &book.message {
            view.message = Some(message.clone());
        }
        view.peers.extend(book.peers.values().map(|p| PeerView {
            id: p.id.to_string(),
            rtt_ms: p.conn.rtt().as_millis(),
            name: p.name.clone(),
            camera: p.camera.is_some(),
            audio: !cfg!(mobile) && p.camera != Some(network::CameraMode::Mobile),
        }));
        view.routes
            .extend(book.routes.iter().map(|(id, r)| RouteView {
                id: id.to_string(),
                flowing: r.pipe.flowing(),
                prompt: r.prompt.clone(),
                peer_id: r.peer.to_string(),
                device_id: if r.direction == Direction::Send && r.kind != Media::Speaker {
                    r.device_id.clone()
                } else {
                    None
                },
                kind: r.kind,
                direction: r.direction,
                status: r.status,
                volume: r.pipe.volume.load(Relaxed),
                muted: r.pipe.muted.load(Relaxed),
                level: f32::from_bits(r.pipe.level.load(Relaxed)),
                buffer_ms: r.pipe.buffer_ms.load(Relaxed),
                drops: r.pipe.drops.load(Relaxed),
            }));
    }

    pub(super) fn video(&self, id: u64, receive_only: bool) -> Result<Arc<camera::Video>, String> {
        self.book
            .lock()
            .unwrap()
            .routes
            .get(&id)
            .filter(|r| {
                !r.stop.is_cancelled() && (!receive_only || r.direction == Direction::Receive)
            })
            .and_then(|r| r.video.clone())
            .ok_or_else(|| "That camera is no longer shared.".into())
    }

    pub(super) fn set(&self, id: u64, volume: u32, muted: bool) -> Result<(), String> {
        let book = self.book.lock().unwrap();
        let route = book
            .routes
            .get(&id)
            .filter(|r| r.direction == Direction::Receive && r.kind != Media::Camera)
            .ok_or("That incoming route has ended.")?;
        route.pipe.volume.store(volume.min(100), Relaxed);
        route.pipe.muted.store(muted, Relaxed);
        Ok(())
    }
}

fn selected_camera(id: &Option<String>) -> Result<(), String> {
    if id.as_ref().is_none_or(|s| s.is_empty() || s.contains('\0')) {
        return Err("Select a camera before sharing.".into());
    }
    Ok(())
}

fn reserve(
    host: &Arc<Host>,
    peer_id: u64,
    kind: Media,
    direction: Direction,
    incoming: Option<u64>,
    device_id: Option<String>,
) -> Result<(u64, u64, Peer), String> {
    let mut book = host.router.book.lock().unwrap();
    let peer = book
        .peers
        .get(&peer_id)
        .cloned()
        .ok_or("That device disconnected.")?;
    if book
        .routes
        .values()
        .any(|r| r.peer == peer_id && r.kind == kind && r.direction == direction)
    {
        return Err("This route already exists.".into());
    }
    if kind == Media::Camera {
        if peer.camera.is_none() {
            return Err("Update SpeakUp! on both devices to share cameras.".into());
        }
        if book
            .routes
            .values()
            .any(|r| r.kind == kind && r.direction == direction)
        {
            return Err("Stop the current camera route in this direction first.".into());
        }
        if incoming.is_none() && direction == Direction::Send {
            selected_camera(&device_id)?;
        }
    } else if cfg!(mobile) || peer.camera == Some(network::CameraMode::Mobile) {
        return Err("The phone supports camera sharing only.".into());
    }
    if kind == Media::Speaker {
        let already_sending = book
            .routes
            .values()
            .any(|r| r.kind == kind && r.direction == Direction::Send);
        // Both native capture backends exclude SpeakUp playback. Paired
        // return audio is safe, but never mix in an unrelated legacy source.
        if direction == Direction::Send
            && (already_sending
                || host
                    .state
                    .lock()
                    .unwrap()
                    .sources
                    .iter()
                    .flatten()
                    .any(|s| s.kind != "route"))
        {
            return Err(
                "Stop the other system share or wired input before sending system audio.".into(),
            );
        }
    }
    if direction == Direction::Receive {
        let mut count = book
            .routes
            .values()
            .filter(|r| r.kind == kind && r.direction == direction)
            .count();
        if kind == Media::Speaker {
            count += host
                .state
                .lock()
                .unwrap()
                .sources
                .iter()
                .flatten()
                .filter(|s| s.kind != "route")
                .count();
        }
        if count >= SOURCES {
            return Err("This mixer already has four sources.".into());
        }
    }
    // Never let a delayed approval or preview read target a later session.
    static NEXT_ROUTE: AtomicU64 = AtomicU64::new(1 << 32);
    let id = NEXT_ROUTE.fetch_add(1, Relaxed);
    let wire = incoming.unwrap_or(id * 2 + u64::from(peer.host_side));
    if incoming.is_some()
        && ((wire % 2 == 1) == peer.host_side
            || book
                .routes
                .values()
                .any(|r| r.peer == peer_id && r.wire == wire))
    {
        return Err("Invalid route identifier.".into());
    }
    let stop = peer.stop.child_token();
    book.routes.insert(
        id,
        Route {
            peer: peer_id,
            wire,
            kind,
            direction,
            device_id,
            stop: stop.clone(),
            pipe: Arc::new(SourcePipe::new(id, host.direct.load(Relaxed))),
            slot: None,
            video: None,
            prompt: None,
            status: if incoming.is_some() {
                Status::Approval
            } else {
                Status::Requested
            },
        },
    );
    book.message = None;
    let host = Arc::downgrade(host);
    tauri::async_runtime::spawn(async move {
        tokio::select! {
            _ = stop.cancelled() => {},
            _ = tokio::time::sleep(JOIN_TIMEOUT) => {
                if let Some(host) = host.upgrade() { end(&host, id, Some("The route request timed out.".into()), true, true); }
            },
        }
    });
    Ok((id, wire, peer))
}

pub(super) fn request(
    host: Arc<Host>,
    peer: u64,
    kind: Media,
    direction: Direction,
    device_id: Option<String>,
) -> Result<(), String> {
    let (id, wire, peer) = reserve(&host, peer, kind, direction, None, device_id)?;
    if let Err(error) = peer.tell(Control::Offer {
        wire,
        kind,
        direction,
    }) {
        stop(&host, id, None);
        return Err(error);
    }
    Ok(())
}

pub(super) fn decide(
    host: Arc<Host>,
    id: u64,
    allow: bool,
    device_id: Option<String>,
) -> Result<(), String> {
    if !allow {
        end(
            &host,
            id,
            Some("The route request was declined.".into()),
            true,
            true,
        );
        return Ok(());
    }
    activate(host, id, Status::Approval, device_id)
}

pub(super) fn stop(host: &Arc<Host>, id: u64, reason: Option<String>) {
    end(host, id, reason, true, false)
}

fn end(host: &Arc<Host>, id: u64, reason: Option<String>, tell: bool, pending_only: bool) {
    let mut book = host.router.book.lock().unwrap();
    if pending_only
        && book
            .routes
            .get(&id)
            .is_some_and(|r| r.status == Status::Active)
    {
        return;
    }
    let Some(route) = book.routes.remove(&id) else {
        return;
    };
    route.stop.cancel();
    if let Some(slot) = route.slot {
        host.router.mic_slots[slot].store(None);
    }
    if route.kind == Media::Speaker && route.direction == Direction::Receive {
        host.remove(id);
    }
    let peer = book.peers.get(&route.peer).cloned();
    if let Some(reason) = reason.as_ref() {
        book.message = Some(reason.clone());
    }
    drop(book);
    if tell {
        if let Some(peer) = peer {
            let _ = peer.tell(Control::End {
                wire: route.wire,
                reason: reason.map(|s| s.chars().take(80).collect()),
            });
        }
    }
}

fn activate(
    host: Arc<Host>,
    id: u64,
    expected: Status,
    device_id: Option<String>,
) -> Result<(), String> {
    let (peer, kind, direction, wire, stop_token, device, pipe) = {
        let mut book = host.router.book.lock().unwrap();
        let peer_id = book.routes.get(&id).ok_or("That request ended.")?.peer;
        let peer = book
            .peers
            .get(&peer_id)
            .cloned()
            .ok_or("That device disconnected.")?;
        let route = book.routes.get_mut(&id).unwrap();
        if route.status != expected {
            return Err("This route is no longer waiting for approval.".into());
        }
        if expected == Status::Approval {
            route.device_id = device_id;
        }
        if route.kind == Media::Camera {
            if route.direction == Direction::Send {
                selected_camera(&route.device_id)?;
            }
            route.video = Some(Arc::new(camera::Video::new(route.stop.clone())));
        }
        route.status = Status::Active;
        (
            peer,
            route.kind,
            route.direction,
            route.wire,
            route.stop.clone(),
            route.device_id.clone(),
            route.pipe.clone(),
        )
    };
    if expected == Status::Approval {
        if let Err(error) = peer.tell(Control::Accept(wire)) {
            stop(&host, id, Some(error.clone()));
            return Err(error);
        }
    }
    tauri::async_runtime::spawn(async move {
        let result = if kind == Media::Camera {
            if direction == Direction::Receive {
                return;
            }
            let Ok(video) = host.router.video(id, false) else {
                return;
            };
            video
                .send(&peer.conn, wire, device.expect("validated camera"))
                .await
        } else if direction == Direction::Send {
            transmit(&host, &peer, wire, kind, device, stop_token, pipe).await
        } else {
            open_receiver(&host, id, &peer, kind, device).await
        };
        if let Err(error) = result {
            stop(&host, id, Some(error));
        }
    });
    Ok(())
}

async fn open_receiver(
    host: &Arc<Host>,
    id: u64,
    peer: &Peer,
    kind: Media,
    device: Option<String>,
) -> Result<(), String> {
    if kind == Media::Speaker {
        host.ensure_speakers().await?;
        let book = host.router.book.lock().unwrap();
        let Some(route) = book.routes.get(&id) else {
            return Ok(());
        };
        return host.add(Source {
            id,
            name: peer.name.clone(),
            kind: "route",
            pipe: route.pipe.clone(),
            stop: route.stop.clone(),
            wired: None,
        });
    }
    // Never reroute a live mix to another device after a hot plug.
    let feed = match device.as_deref() {
        None | Some("speakup") => audio::Feed::SpeakUp,
        Some("cable") => audio::Feed::Cable,
        _ => return Err("Unknown virtual microphone.".into()),
    };
    let mut running = host.router.mic_worker.lock().await;
    if running.is_some_and(|current| current != feed) {
        return Err("Restart the session to change virtual microphones.".into());
    }
    if running.is_none() {
        let ended = audio::start_microphone_output(
            feed,
            host.router.mic_slots.clone(),
            host.lifetime.clone(),
        )
        .await?;
        *running = Some(feed);
        let weak = Arc::downgrade(host);
        tokio::spawn(async move {
            let result = ended.await;
            if let Some(host) = weak.upgrade() {
                let mut running = host.router.mic_worker.lock().await;
                *running = None;
                let ids = host
                    .router
                    .book
                    .lock()
                    .unwrap()
                    .routes
                    .iter()
                    .filter(|(_, r)| {
                        r.kind == Media::Microphone
                            && r.direction == Direction::Receive
                            && r.status == Status::Active
                    })
                    .map(|(id, _)| *id)
                    .collect::<Vec<_>>();
                for id in ids {
                    stop(
                        &host,
                        id,
                        Some(
                            result
                                .as_ref()
                                .cloned()
                                .unwrap_or_else(|_| "SpeakUp Microphone disconnected.".into()),
                        ),
                    );
                }
            }
        });
    }
    let mut book = host.router.book.lock().unwrap();
    let Some(route) = book.routes.get_mut(&id) else {
        return Ok(());
    };
    let slot = host
        .router
        .mic_slots
        .iter()
        .position(|s| s.load().is_none())
        .ok_or("The microphone mixer is full.")?;
    host.router.mic_slots[slot].store(Some(route.pipe.clone()));
    route.slot = Some(slot);
    Ok(())
}

async fn transmit(
    host: &Arc<Host>,
    peer: &Peer,
    wire: u64,
    kind: Media,
    device: Option<String>,
    stop: CancellationToken,
    pipe: Arc<SourcePipe>,
) -> Result<(), String> {
    // A previous session's watchdog must restore the device before reuse.
    static SYSTEM_CAPTURE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    #[cfg(test)]
    let test_tx = host.router.test_capture.lock().unwrap().clone();
    #[cfg(test)]
    if let Some(tx) = test_tx {
        let packets = Arc::new(capture::PacketQueue::new());
        let (done, ended) = oneshot::channel();
        let token = stop.clone();
        tokio::spawn(async move {
            token.cancelled().await;
            let _ = done.send(Ok(()));
        });
        tx.send((wire, packets.clone())).unwrap();
        return send_packets(peer, wire, stop, pipe, capture::Capture { packets, ended }).await;
    }
    let _exclusive = if kind == Media::Speaker {
        Some(
            tokio::select! { _ = stop.cancelled() => return Ok(()), lock = SYSTEM_CAPTURE.lock() => lock },
        )
    } else {
        None
    };
    if stop.is_cancelled() {
        return Ok(());
    }
    let capture = match kind {
        Media::Speaker => {
            let weak = Arc::downgrade(host);
            let id = peer.id;
            capture::start(
                #[cfg(windows)]
                Some(host.slots.clone()),
                stop.clone(),
                move |status| {
                    if let Some(host) = weak.upgrade() {
                        let mut book = host.router.book.lock().unwrap();
                        if let Some(route) = book
                            .routes
                            .values_mut()
                            .find(|r| r.peer == id && r.wire == wire)
                        {
                            route.prompt = (status != "ready").then(|| status.to_owned());
                        }
                    }
                },
            )?
        }
        Media::Microphone => audio::start_microphone(device, stop.clone())?,
        Media::Camera => unreachable!("camera uses a separate stream"),
    };
    send_packets(peer, wire, stop, pipe, capture).await
}

async fn send_packets(
    peer: &Peer,
    wire: u64,
    stop: CancellationToken,
    pipe: Arc<SourcePipe>,
    mut capture: capture::Capture,
) -> Result<(), String> {
    let mut bytes = [0u8; WIRE_BYTES + 8];
    bytes[..8].copy_from_slice(&wire.to_be_bytes());
    let result = loop {
        tokio::select! {
            biased;
            _ = stop.cancelled() => break Ok(()),
            result = &mut capture.ended => return result.map_err(|_| "The capture worker stopped.")?.and(Err("Audio capture ended.".into())),
            packet = capture.packets.next() => {
                bytes[8..].copy_from_slice(&packet.encode());
                if let Err(e) = peer.conn.send_datagram(bytes::Bytes::copy_from_slice(&bytes)) {
                    break Err(e.to_string());
                }
                pipe.mark_packet();
                let peak = packet.peak().max(f32::from_bits(pipe.level.load(Relaxed)) * 0.95);
                pipe.level.store(peak.to_bits(), Relaxed);
            }
        }
    };
    stop.cancel();
    capture
        .ended
        .await
        .map_err(|_| "The capture worker stopped.")??;
    result
}

pub(super) async fn serve(
    host: Arc<Host>,
    id: u64,
    name: String,
    conn: Connection,
    mut send: quinn::SendStream,
    mut recv: quinn::RecvStream,
    session: CancellationToken,
    host_side: bool,
    camera: Option<network::CameraMode>,
) -> Result<(), String> {
    if conn.max_datagram_size().is_none_or(|n| n < WIRE_BYTES + 8) {
        return Err("This link cannot carry real-time audio packets.".into());
    }
    let (tx, mut rx) = mpsc::channel(32);
    let peer = Peer {
        id,
        name,
        host_side,
        camera,
        conn: conn.clone(),
        control: tx,
        stop: session.child_token(),
    };
    host.router
        .book
        .lock()
        .unwrap()
        .peers
        .insert(id, peer.clone());
    let control_writer = async {
        while let Some(message) = rx.recv().await {
            network::write(&mut send, &message).await?;
        }
        Ok::<(), String>(())
    };
    let control_reader = async {
        loop {
            let message = network::read::<Control>(&mut recv).await?;
            match message {
                Control::Offer {
                    wire,
                    kind,
                    direction,
                } => {
                    if (wire % 2 == 1) == host_side || find_wire(&host, id, wire).is_some() {
                        return Err("The peer sent an invalid route request.".into());
                    }
                    if let Err(reason) =
                        reserve(&host, id, kind, direction.reverse(), Some(wire), None)
                    {
                        peer.tell(Control::End {
                            wire,
                            reason: Some(reason),
                        })?;
                    }
                }
                Control::Accept(wire) => {
                    if let Some(route) = find_wire(&host, id, wire) {
                        // Only a locally requested route can be accepted remotely.
                        let _ = activate(host.clone(), route, Status::Requested, None);
                    }
                }
                Control::End { wire, reason } => {
                    if let Some(route) = find_wire(&host, id, wire) {
                        end(&host, route, reason, false, false);
                    }
                }
            }
        }
    };
    let datagrams = async {
        loop {
            let bytes = conn.read_datagram().await.map_err(|e| e.to_string())?;
            if bytes.len() != WIRE_BYTES + 8 {
                continue;
            }
            let wire = u64::from_be_bytes(bytes[..8].try_into().unwrap());
            let pipe = {
                let book = host.router.book.lock().unwrap();
                book.routes
                    .values()
                    .find(|r| {
                        r.peer == id
                            && r.kind != Media::Camera
                            && r.wire == wire
                            && r.direction == Direction::Receive
                            && r.status == Status::Active
                    })
                    .map(|r| r.pipe.clone())
            };
            if let Some(pipe) = pipe {
                if let Some(packet) = Packet::decode(&bytes[8..]) {
                    pipe.push(packet);
                }
            }
        }
        #[allow(unreachable_code)]
        Ok::<(), String>(())
    };
    let video = async {
        loop {
            let mut stream = conn.accept_uni().await.map_err(|e| e.to_string())?;
            let read = async {
                let mut header = [0; 8];
                if stream.read_exact(&mut header).await.is_err() {
                    return;
                }
                let wire = u64::from_be_bytes(header);
                let video = {
                    let book = host.router.book.lock().unwrap();
                    book.routes
                        .values()
                        .find(|r| {
                            r.peer == id && r.wire == wire && r.direction == Direction::Receive
                        })
                        .and_then(|r| r.video.clone())
                };
                if let Some(video) = video {
                    video.read(stream).await;
                }
            };
            let _ = tokio::time::timeout(Duration::from_secs(1), read).await;
        }
        #[allow(unreachable_code)]
        Ok::<(), String>(())
    };
    let result = tokio::select! {
        _ = peer.stop.cancelled() => Ok(()),
        result = control_writer => result,
        result = control_reader => result,
        result = datagrams => result,
        result = video => result,
    };
    peer.stop.cancel();
    conn.close(0u8.into(), b"Pair disconnected");
    let abandoned = {
        let mut book = host.router.book.lock().unwrap();
        book.peers.remove(&id);
        book.routes
            .iter()
            .filter(|(_, r)| r.peer == id)
            .map(|(id, _)| *id)
            .collect::<Vec<_>>()
    };
    for route in abandoned {
        end(&host, route, None, false, false);
    }
    if session.is_cancelled() {
        Ok(())
    } else {
        result.map_err(|_| format!("{} disconnected.", peer.name))
    }
}

fn find_wire(host: &Host, peer: u64, wire: u64) -> Option<u64> {
    host.router
        .book
        .lock()
        .unwrap()
        .routes
        .iter()
        .find(|(_, r)| r.peer == peer && r.wire == wire)
        .map(|(id, _)| *id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, SocketAddrV4};

    async fn eventually(check: impl Fn() -> bool) {
        tokio::time::timeout(Duration::from_secs(2), async {
            while !check() {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .expect("route state transition");
    }

    #[tokio::test]
    async fn paired_routes_keep_consent_audio_and_cancellation_independent() {
        let (listener, invite) =
            network::make_host(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).unwrap();
        let host = Arc::new(Host::new(true));
        *host.speaker_worker.lock().await = true;
        let remote_host = host.clone();
        let token = invite.token;
        let server = tokio::spawn(async move {
            let attempt = listener.accept().await.unwrap();
            receive_sender(remote_host, CancellationToken::new(), attempt, token, 1).await;
        });
        let (_endpoint, conn) = network::connect_from(&invite, Ipv4Addr::LOCALHOST)
            .await
            .unwrap();
        let (mut send, mut recv) = conn.open_bi().await.unwrap();
        network::write(
            &mut send,
            &Request {
                ethernet_hint: false,
                token,
                routing: Some(1),
                camera: None,
                name: "MacBook".into(),
            },
        )
        .await
        .unwrap();
        assert!(matches!(
            network::read::<Reply>(&mut recv).await.unwrap(),
            Reply::Waiting
        ));
        let request = host.take_request(1).unwrap();
        assert!(request.pairing);
        request.reply.send(true).unwrap();
        assert!(matches!(
            network::read::<Reply>(&mut recv).await.unwrap(),
            Reply::Paired(_)
        ));
        eventually(|| host.router.book.lock().unwrap().peers.contains_key(&1)).await;
        assert!(host.router.book.lock().unwrap().routes.is_empty());

        // Device sends its system audio and asks to receive the host microphone.
        for (wire, kind, direction) in [
            (2, Media::Speaker, Direction::Send),
            (4, Media::Microphone, Direction::Receive),
        ] {
            network::write(
                &mut send,
                &Control::Offer {
                    wire,
                    kind,
                    direction,
                },
            )
            .await
            .unwrap();
        }
        eventually(|| host.router.book.lock().unwrap().routes.len() == 2).await;
        let speakers = find_wire(&host, 1, 2).unwrap();
        let mic = find_wire(&host, 1, 4).unwrap();
        let pipe = host.router.book.lock().unwrap().routes[&speakers]
            .pipe
            .clone();
        let mut packet = vec![0u8; WIRE_BYTES + 8];
        packet[..8].copy_from_slice(&2u64.to_be_bytes());
        conn.send_datagram(bytes::Bytes::from(packet.clone()))
            .unwrap();

        network::write(&mut send, &Control::Accept(4))
            .await
            .unwrap();
        network::write(
            &mut send,
            &Control::Offer {
                wire: 6,
                kind: Media::Speaker,
                direction: Direction::Send,
            },
        )
        .await
        .unwrap();
        assert!(matches!(
            network::read::<Control>(&mut recv).await.unwrap(),
            Control::End { wire: 6, .. }
        ));
        assert!(!pipe.flowing());
        assert!(host.router.book.lock().unwrap().routes[&mic].status == Status::Approval);

        decide(host.clone(), speakers, true, None).unwrap();
        assert!(matches!(
            network::read::<Control>(&mut recv).await.unwrap(),
            Control::Accept(2)
        ));
        conn.send_datagram(bytes::Bytes::from(packet)).unwrap();
        eventually(|| pipe.flowing()).await;
        host.router.set(speakers, 40, true).unwrap();
        assert_eq!(pipe.volume.load(Relaxed), 40);
        assert!(pipe.muted.load(Relaxed));
        decide(host.clone(), mic, false, None).unwrap();
        assert!(matches!(
            network::read::<Control>(&mut recv).await.unwrap(),
            Control::End { wire: 4, .. }
        ));
        assert!(host
            .router
            .book
            .lock()
            .unwrap()
            .routes
            .contains_key(&speakers));

        // Reuse this connection to request microphone reception from the host UI.
        super::request(host.clone(), 1, Media::Microphone, Direction::Receive, None).unwrap();
        let Control::Offer {
            wire,
            kind: Media::Microphone,
            direction: Direction::Receive,
        } = network::read(&mut recv).await.unwrap()
        else {
            panic!("microphone offer")
        };
        assert_eq!(wire % 2, 1);
        network::write(&mut send, &Control::End { wire, reason: None })
            .await
            .unwrap();
        eventually(|| find_wire(&host, 1, wire).is_none()).await;
        assert!(host
            .router
            .book
            .lock()
            .unwrap()
            .routes
            .contains_key(&speakers));
        conn.close(0u8.into(), b"test complete");
        server.await.unwrap();
        assert!(host.router.book.lock().unwrap().routes.is_empty());
        assert!(host.slots.iter().all(|s| s.load().is_none()));
    }
}

#[cfg(test)]
mod camera_tests;
#[cfg(test)]
mod duplex_test;
