use std::{
    array,
    net::SocketAddr,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
        Arc, Mutex,
    },
    time::Duration,
};

use quinn::{Connection, Endpoint, Incoming};
use serde::Serialize;
use tauri::{Manager, State};
use tokio::{
    sync::{oneshot, Semaphore},
    task::JoinSet,
};
use tokio_util::sync::CancellationToken;

use crate::{
    audio::{self, Packet, Slots, SourcePipe, SOURCES, WIRE_BYTES},
    camera, capture,
    network::{self, Invite, Reply, Request},
};

mod routes;
use routes::{Direction, Media, PeerView, RouteView, Router};

const HANDSHAKES: usize = 12;
const PENDING: usize = 8;
const JOIN_TIMEOUT: Duration = Duration::from_secs(35);

#[derive(Clone, Default)]
struct App(Arc<AppInner>);

#[derive(Default)]
struct AppInner {
    sequence: AtomicU64,
    state: Mutex<AppState>,
}

#[derive(Default)]
struct AppState {
    active: Option<Active>,
    message: Option<String>,
}

struct Active {
    id: u64,
    kind: Role,
    phase: &'static str,
    message: Option<String>,
    stop: CancellationToken,
}

enum Role {
    Host(Arc<Host>),
    Sender,
    Peer(Arc<Host>),
}

struct Host {
    state: Mutex<HostState>,
    slots: Arc<Slots>,
    direct: AtomicBool,
    router: Router,
    name: String,
    speaker_worker: tokio::sync::Mutex<bool>,
    lifetime: CancellationToken,
}

#[derive(Default)]
struct HostState {
    invite: Option<String>,
    output: Option<String>,
    sources: [Option<Source>; SOURCES],
    pending: Vec<Pending>,
}

struct Pending {
    id: u64,
    name: String,
    pairing: bool,
    reply: oneshot::Sender<bool>,
}

struct Source {
    id: u64,
    name: String,
    kind: &'static str,
    pipe: Arc<SourcePipe>,
    stop: CancellationToken,
    wired: Option<(String, usize)>,
}

impl Drop for Source {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

impl App {
    fn next_id(&self) -> u64 {
        self.0.sequence.fetch_add(1, Relaxed) + 1
    }

    fn start(&self, kind: Role, phase: &'static str) -> Result<(u64, CancellationToken), String> {
        let mut state = self.0.state.lock().unwrap();
        if state.active.is_some() {
            return Err("Stop the current audio session first.".into());
        }
        let id = self.next_id();
        let stop = CancellationToken::new();
        state.message = None;
        state.active = Some(Active {
            id,
            kind,
            phase,
            stop: stop.clone(),
            message: None,
        });
        Ok((id, stop))
    }

    fn update(&self, id: u64, phase: Option<&'static str>, message: Option<String>) {
        let mut state = self.0.state.lock().unwrap();
        if let Some(active) = state
            .active
            .as_mut()
            .filter(|active| active.id == id && !active.stop.is_cancelled())
        {
            if let Some(phase) = phase {
                active.phase = phase;
            }
            active.message = message;
        }
    }

    fn finish(&self, id: u64, error: Option<String>) {
        let mut state = self.0.state.lock().unwrap();
        if state.active.as_ref().is_some_and(|active| active.id == id) {
            if let Some(active) = state.active.take() {
                active.stop.cancel();
            }
            state.message = error;
        }
    }

    fn stop(&self) {
        if let Some(active) = self.0.state.lock().unwrap().active.as_mut() {
            active.phase = "stopping";
            active.message = None;
            active.stop.cancel();
        }
    }

    fn host(&self) -> Result<(u64, Arc<Host>, CancellationToken), String> {
        let state = self.0.state.lock().unwrap();
        match &state.active {
            Some(Active {
                id,
                kind: Role::Host(host),
                phase: "hosting",
                stop,
                ..
            }) if !stop.is_cancelled() => Ok((*id, host.clone(), stop.clone())),
            _ => Err("Start hosting audio first.".into()),
        }
    }
}

impl Host {
    fn new(direct: bool) -> Self {
        Self {
            state: Mutex::new(HostState::default()),
            slots: Arc::new(array::from_fn(|_| Default::default())),
            direct: AtomicBool::new(direct),
            router: Router::default(),
            name: std::env::var("COMPUTERNAME")
                .or_else(|_| std::env::var("HOSTNAME"))
                .ok()
                .filter(|n| network::valid_name(n))
                .unwrap_or_else(|| "Host computer".into()),
            speaker_worker: Default::default(),
            lifetime: CancellationToken::new(),
        }
    }

    async fn ensure_speakers(self: &Arc<Self>) -> Result<(), String> {
        let mut running = self.speaker_worker.lock().await;
        if !*running {
            let host = Arc::downgrade(self);
            audio::start_output(
                self.slots.clone(),
                self.lifetime.clone(),
                move |output, error| {
                    if let Some(host) = host.upgrade() {
                        host.state.lock().unwrap().output = output;
                        if let Some(error) = error {
                            host.router.message(error);
                        }
                    }
                },
            )
            .await?;
            *running = true;
        }
        Ok(())
    }

    fn add(&self, source: Source) -> Result<(), String> {
        let _reservation = if source.kind == "route" {
            None
        } else {
            Some(self.router.reserve_legacy_speaker()?)
        };
        let mut state = self.state.lock().unwrap();
        if source.stop.is_cancelled() {
            return Err("This audio session has ended.".into());
        }
        if source.wired.as_ref().is_some_and(|candidate| {
            state
                .sources
                .iter()
                .flatten()
                .any(|other| other.wired.as_ref() == Some(candidate))
        }) {
            return Err("That stereo input is already in the mixer.".into());
        }
        let i = state
            .sources
            .iter()
            .position(Option::is_none)
            .ok_or_else(|| "The mixer is full. Disconnect a source and try again.".to_owned())?;
        self.slots[i].store(Some(source.pipe.clone()));
        state.sources[i] = Some(source);
        Ok(())
    }

    fn remove(&self, id: u64) -> bool {
        let mut state = self.state.lock().unwrap();
        if let Some(i) = state
            .sources
            .iter()
            .position(|source| source.as_ref().is_some_and(|source| source.id == id))
        {
            self.slots[i].store(None);
            state.sources[i].take();
            true
        } else {
            false
        }
    }

    fn request(&self, pending: Pending) -> Result<(), String> {
        let mut state = self.state.lock().unwrap();
        if (!pending.pairing && state.sources.iter().all(Option::is_some))
            || state.pending.len() >= PENDING
        {
            return Err(
                "The speaker laptop is busy. Try again after a source is disconnected.".into(),
            );
        }
        state.pending.push(pending);
        Ok(())
    }

    fn take_request(&self, id: u64) -> Option<Pending> {
        let mut state = self.state.lock().unwrap();
        let i = state.pending.iter().position(|pending| pending.id == id)?;
        Some(state.pending.remove(i))
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Snapshot {
    role: &'static str,
    phase: &'static str,
    message: Option<String>,
    invite: Option<String>,
    output: Option<String>,
    sources: Vec<SourceView>,
    pending: Vec<PendingView>,
    peers: Vec<PeerView>,
    routes: Vec<RouteView>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SourceView {
    id: String,
    name: String,
    kind: &'static str,
    status: &'static str,
    volume: u32,
    muted: bool,
    level: f32,
    buffer_ms: u32,
    drops: u32,
}

#[derive(Serialize)]
struct PendingView {
    pairing: bool,
    id: String,
    name: String,
}

#[tauri::command]
fn get_state(app: State<'_, App>) -> Snapshot {
    let state = app.0.state.lock().unwrap();
    let mut view = Snapshot {
        role: "idle",
        phase: "idle",
        message: state.message.clone(),
        invite: None,
        output: None,
        sources: Vec::new(),
        pending: Vec::new(),
        peers: Vec::new(),
        routes: Vec::new(),
    };
    if let Some(active) = &state.active {
        view.phase = active.phase;
        view.message.clone_from(&active.message);
        match &active.kind {
            Role::Sender => view.role = "sender",
            Role::Host(host) | Role::Peer(host) => {
                view.role = if matches!(active.kind, Role::Host(_)) {
                    "host"
                } else {
                    "peer"
                };
                host.router.snapshot(&mut view);
                let host = host.state.lock().unwrap();
                view.invite.clone_from(&host.invite);
                view.output.clone_from(&host.output);
                view.sources.extend(
                    host.sources
                        .iter()
                        .flatten()
                        .filter(|s| s.kind != "route")
                        .map(|source| SourceView {
                            id: source.id.to_string(),
                            name: source.name.clone(),
                            kind: source.kind,
                            status: if source.pipe.flowing() {
                                "connected"
                            } else {
                                "checking"
                            },
                            volume: source.pipe.volume.load(Relaxed),
                            muted: source.pipe.muted.load(Relaxed),
                            level: f32::from_bits(source.pipe.level.load(Relaxed)),
                            buffer_ms: source.pipe.buffer_ms.load(Relaxed),
                            drops: source.pipe.drops.load(Relaxed),
                        }),
                );
                view.pending
                    .extend(host.pending.iter().map(|pending| PendingView {
                        id: pending.id.to_string(),
                        pairing: pending.pairing,
                        name: pending.name.clone(),
                    }));
            }
        }
    }
    view
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Devices {
    mobile: bool,
    cameras: Vec<camera::Device>,
    microphones: Vec<audio::Input>,
    microphone_feed: Option<audio::Feed>,
    windows: bool,
    output_name: Option<String>,
    interfaces: Vec<network::Interface>,
    inputs: Vec<audio::Input>,
}

#[tauri::command]
async fn get_devices() -> Result<Devices, String> {
    tokio::task::spawn_blocking(|| Devices {
        mobile: cfg!(mobile),
        cameras: camera::devices(),
        microphones: if cfg!(mobile) {
            vec![]
        } else {
            audio::microphones().unwrap_or_default()
        },
        microphone_feed: if cfg!(mobile) {
            None
        } else {
            audio::available_feed()
        },
        windows: cfg!(windows),
        output_name: if cfg!(mobile) {
            None
        } else {
            audio::output_name()
        },
        interfaces: network::interfaces(),
        inputs: if cfg!(mobile) {
            vec![]
        } else {
            audio::inputs().unwrap_or_default()
        },
    })
    .await
    .map_err(|e| e.to_string())
}

#[tauri::command]
fn start_host(
    app: State<'_, App>,
    address: String,
    direct: bool,
    routed: bool,
    name: Option<String>,
) -> Result<(), String> {
    let app = app.inner().clone();
    if cfg!(mobile) {
        return Err("Join a desktop session to share a camera.".into());
    }
    let mut host = Host::new(direct);
    if let Some(name) = name {
        if !network::valid_name(&name) {
            return Err("Enter a host name of up to 48 characters.".into());
        }
        host.name = name.trim().into();
    }
    let host = Arc::new(host);
    let (id, stop) = app.start(Role::Host(host.clone()), "starting")?;
    tauri::async_runtime::spawn(async move {
        let result = run_host(app.clone(), id, host, address, routed, stop).await;
        app.finish(id, result.err());
    });
    Ok(())
}

async fn run_host(
    app: App,
    id: u64,
    host: Arc<Host>,
    address: String,
    routed: bool,
    stop: CancellationToken,
) -> Result<(), String> {
    let _lifetime = host.lifetime.clone().drop_guard();
    if address.is_empty() {
        host.ensure_speakers().await?;
    }
    if stop.is_cancelled() {
        return Ok(());
    }
    if address.is_empty() {
        app.update(id, Some("hosting"), None);
        stop.cancelled().await;
        return Ok(());
    }
    let (endpoints, invite) = network::host(&address, routed)?;
    let listeners = endpoints
        .into_iter()
        .map(|endpoint| endpoint.local_addr().map(|address| (endpoint, address)))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|err| format!("Could not read the listening address. {err}"))?;
    host.state.lock().unwrap().invite = Some(invite.encode());
    app.update(id, Some("hosting"), None);
    let admission = Admission {
        token: invite.token,
        routed,
        available: Arc::new(Semaphore::new(HANDSHAKES)),
    };
    let mut workers = JoinSet::new();
    for (endpoint, address) in listeners {
        workers.spawn(accept_senders(
            app.clone(),
            host.clone(),
            stop.clone(),
            endpoint,
            address,
            admission.clone(),
        ));
    }
    let _ = workers.join_next().await;
    let was_stopped = stop.is_cancelled();
    stop.cancel();
    while workers.join_next().await.is_some() {}
    if !was_stopped {
        return Err(
            "A network listener stopped. Start hosting again and copy a fresh invite.".into(),
        );
    }
    Ok(())
}

#[derive(Clone)]
struct Admission {
    token: [u8; 32],
    routed: bool,
    available: Arc<Semaphore>,
}

async fn accept_senders(
    app: App,
    host: Arc<Host>,
    stop: CancellationToken,
    endpoint: Endpoint,
    address: SocketAddr,
    admission: Admission,
) {
    loop {
        let attempt = tokio::select! {
            _ = stop.cancelled() => break,
            attempt = endpoint.accept() => match attempt { Some(attempt) => attempt, None => break },
        };
        if !admission.routed && !network::is_local_peer(address, attempt.remote_address()) {
            attempt.refuse();
            continue;
        }
        let Ok(permit) = admission.available.clone().try_acquire_owned() else {
            attempt.refuse();
            continue;
        };
        let host = host.clone();
        let stop = stop.child_token();
        let id = app.next_id();
        let token = admission.token;
        tokio::spawn(async move {
            let _permit = permit;
            receive_sender(host, stop, attempt, token, id).await;
        });
    }
    endpoint.close(0u8.into(), b"Host stopped");
}

async fn receive_sender(
    host: Arc<Host>,
    stop: CancellationToken,
    incoming: Incoming,
    token: [u8; 32],
    id: u64,
) {
    let handshake = async {
        let conn = incoming.await.map_err(|e| e.to_string())?;
        let (send, mut recv) = conn.accept_bi().await.map_err(|e| e.to_string())?;
        let request = network::read::<Request>(&mut recv).await?;
        Ok::<_, String>((conn, send, recv, request))
    };
    let (conn, mut send, recv, request) = tokio::select! {
        _ = stop.cancelled() => return,
        result = tokio::time::timeout(Duration::from_secs(5), handshake) => match result {
            Ok(Ok(value)) => value,
            _ => return,
        }
    };
    let invalid_token = request
        .token
        .iter()
        .zip(token)
        .fold(0, |difference, (a, b)| difference | (a ^ b))
        != 0;
    if invalid_token {
        reject(
            &mut send,
            "The speaker laptop could not validate the invite. Copy a fresh one.".into(),
        )
        .await;
        return;
    }
    if !network::valid_name(&request.name) {
        reject(
            &mut send,
            "The speaker laptop rejected the device name.".into(),
        )
        .await;
        return;
    }
    if request.routing.is_some_and(|version| version != 1) {
        reject(&mut send, "Update SpeakUp to pair these versions.".into()).await;
        return;
    }
    let pairing = request.routing.is_some();
    let (reply, decision) = oneshot::channel();
    let name = request.name.trim().to_owned();
    if let Err(error) = host.request(Pending {
        id,
        name: name.clone(),
        pairing,
        reply,
    }) {
        reject(&mut send, error).await;
        return;
    }
    let approved = async {
        network::write(&mut send, &Reply::Waiting).await?;
        match tokio::time::timeout(JOIN_TIMEOUT, decision).await {
            Ok(Ok(true)) => Ok(()),
            Ok(_) => Err("The speaker laptop declined the request.".to_owned()),
            Err(_) => {
                Err("The request timed out. Ask the host to approve a new request.".to_owned())
            }
        }
    };
    let result = tokio::select! {
        _ = stop.cancelled() => Err("The speaker laptop stopped hosting.".into()),
        _ = conn.closed() => Err("The sender disconnected.".into()),
        result = approved => result,
    };
    host.take_request(id);
    if let Err(error) = result {
        reject(&mut send, error).await;
        return;
    }
    if pairing {
        let reply = if request.camera.is_some() {
            Reply::CameraPaired(host.name.clone(), host.direct.load(Relaxed))
        } else if request.ethernet_hint && host.direct.load(Relaxed) {
            Reply::PairedEthernet(host.name.clone())
        } else {
            Reply::Paired(host.name.clone())
        };
        if network::write(&mut send, &reply).await.is_ok() {
            let _ =
                routes::serve(host, id, name, conn, send, recv, stop, true, request.camera).await;
        }
        return;
    }
    if let Err(error) = host.ensure_speakers().await {
        reject(&mut send, error).await;
        return;
    }
    let pipe = Arc::new(SourcePipe::new(id, host.direct.load(Relaxed)));
    let result = host.add(Source {
        id,
        name,
        kind: "network",
        pipe: pipe.clone(),
        stop: stop.clone(),
        wired: None,
    });
    if let Err(error) = result {
        reject(&mut send, error).await;
        return;
    }
    if network::write(&mut send, &Reply::Accepted).await.is_ok() {
        receive_audio(&conn, &stop, &pipe).await;
    }
    conn.close(0u8.into(), b"Source removed");
    host.remove(id);
}

async fn reject(send: &mut quinn::SendStream, error: String) {
    if network::write(send, &Reply::Rejected(error)).await.is_ok() && send.finish().is_ok() {
        let _ = tokio::time::timeout(Duration::from_secs(1), send.stopped()).await;
    }
}

async fn receive_audio(conn: &Connection, stop: &CancellationToken, pipe: &SourcePipe) {
    loop {
        tokio::select! {
            _ = stop.cancelled() => break,
            attempt = conn.read_datagram() => match attempt {
                Ok(bytes) => {
                    if let Some(packet) = Packet::decode(&bytes) { pipe.push(packet); }
                }
                Err(_) => break,
            }
        }
    }
}

#[tauri::command]
fn start_sender(app: State<'_, App>, invite: String, name: String) -> Result<(), String> {
    let invite = Invite::parse(&invite)?;
    if cfg!(mobile) {
        return Err("Join a camera-enabled session.".into());
    }
    let name = name.trim().to_owned();
    if !network::valid_name(&name) {
        return Err("Enter a device name of up to 48 characters.".into());
    }
    let app = app.inner().clone();
    let (id, stop) = app.start(Role::Sender, "connecting")?;
    tauri::async_runtime::spawn(async move {
        let result = run_sender(app.clone(), id, stop, invite, name).await;
        app.finish(id, result.err());
    });
    Ok(())
}

async fn run_sender(
    app: App,
    id: u64,
    stop: CancellationToken,
    invite: Invite,
    name: String,
) -> Result<(), String> {
    let paired = async {
        let (endpoint, conn) = network::connect(&invite).await?;
        let (mut send, mut recv) = conn.open_bi().await.map_err(|e| e.to_string())?;
        network::write(
            &mut send,
            &Request {
                ethernet_hint: false,
                routing: None,
                camera: None,
                token: invite.token,
                name,
            },
        )
        .await?;
        let mut waiting = false;
        loop {
            match network::read::<Reply>(&mut recv).await? {
                Reply::Waiting if !waiting => {
                    waiting = true;
                    app.update(id, Some("waiting"), None);
                }
                Reply::Accepted if waiting => break,
                Reply::Rejected(error) => return Err(format!("Pairing request rejected. {error}")),
                _ => return Err("The speaker laptop sent an invalid pairing response.".into()),
            }
        }
        Ok::<_, String>((endpoint, conn))
    };
    let (_endpoint, conn) = tokio::select! {
        _ = stop.cancelled() => return Ok(()),
        result = tokio::time::timeout(JOIN_TIMEOUT + Duration::from_secs(10), paired) => {
            result.map_err(|_| "The speaker laptop did not approve the request in time.".to_owned())??
        }
    };
    if conn
        .max_datagram_size()
        .is_none_or(|size| size < WIRE_BYTES)
    {
        return Err("This link cannot carry real-time audio packets.".into());
    }
    if stop.is_cancelled() {
        return Ok(());
    }
    app.update(id, Some("checking"), None);
    let report_app = app.clone();
    let capture_stop = stop.child_token();
    let mut capture = capture::start(
        #[cfg(windows)]
        None,
        capture_stop.clone(),
        move |status| {
            if status == "ready" {
                report_app.update(id, Some("streaming"), None);
            } else {
                report_app.update(id, Some("checking"), Some(status.to_owned()));
            }
        },
    )?;
    let result = loop {
        tokio::select! {
            biased;
            _ = stop.cancelled() => break Ok(()),
            result = &mut capture.ended => {
                conn.close(0u8.into(), b"Sender stopped");
                return result.unwrap_or_else(|_| Err("The audio capture worker stopped unexpectedly.".into()));
            }
            _ = conn.closed() => break Err("The speaker laptop disconnected.".into()),
            packet = capture.packets.next() => {
                if let Err(error) = conn.send_datagram(bytes::Bytes::copy_from_slice(&packet.encode())) {
                    break Err(error.to_string());
                }
            }
        }
    };
    capture_stop.cancel();
    conn.close(0u8.into(), b"Sender stopped");
    let cleanup = capture
        .ended
        .await
        .unwrap_or_else(|_| Err("The audio capture worker stopped unexpectedly.".into()));
    cleanup.and(result)
}

#[tauri::command]
fn start_pair(app: State<'_, App>, invite: String, name: String) -> Result<(), String> {
    let invite = Invite::parse(&invite)?;
    let name = name.trim().to_string();
    if !network::valid_name(&name) {
        return Err("Enter a device name of up to 48 characters.".into());
    }
    let app = app.inner().clone();
    let host = Arc::new(Host::new(false));
    let (id, stop) = app.start(Role::Peer(host.clone()), "connecting")?;
    tauri::async_runtime::spawn(async move {
        let _lifetime = host.lifetime.clone().drop_guard();
        let handshake = async {
            let (endpoint, conn) = network::connect(&invite).await?;
            let (mut send, mut recv) = conn.open_bi().await.map_err(|e| e.to_string())?;
            network::write(
                &mut send,
                &Request {
                    ethernet_hint: true,
                    routing: Some(1),
                    camera: Some(if cfg!(mobile) {
                        network::CameraMode::Mobile
                    } else {
                        network::CameraMode::Desktop
                    }),
                    token: invite.token,
                    name,
                },
            )
            .await?;
            let first = network::read::<Reply>(&mut recv).await?;
            if let Reply::Rejected(error) = first {
                return Err(error);
            }
            if !matches!(first, Reply::Waiting) {
                return Err("The pairing response was invalid.".into());
            }
            app.update(id, Some("waiting"), None);
            match network::read::<Reply>(&mut recv).await? {
                Reply::CameraPaired(name, direct) if network::valid_name(&name) => {
                    host.direct.store(direct, Relaxed);
                    Ok((endpoint, conn, send, recv, name, Some(network::CameraMode::Desktop)))
                }
                Reply::PairedEthernet(name) if !cfg!(mobile) && network::valid_name(&name) => {
                    host.direct.store(true, Relaxed);
                    Ok((endpoint, conn, send, recv, name, None))
                }
                Reply::Paired(name) if !cfg!(mobile) && network::valid_name(&name) => Ok((endpoint, conn, send, recv, name, None)),
                Reply::Paired(_) | Reply::PairedEthernet(_) => Err("Update SpeakUp! on the host for camera sharing.".into()),
                Reply::Rejected(error) => Err(error),
                _ => Err("Update SpeakUp on the host for microphone and speaker routes, or use legacy speaker sharing.".into()),
            }
        };
        let result = tokio::select! {
            _ = stop.cancelled() => Ok(()),
            result = tokio::time::timeout(JOIN_TIMEOUT + Duration::from_secs(10), handshake) => match result {
                Ok(Ok((_endpoint, conn, send, recv, name, camera))) => {
                    app.update(id, Some("paired"), None);
                    routes::serve(host, id, name, conn, send, recv, stop.clone(), false, camera).await
                }
                Ok(Err(error)) => Err(error),
                Err(_) => Err("Pairing timed out. Try the invite again.".into()),
            },
        };
        app.finish(id, result.err());
    });
    Ok(())
}

impl App {
    fn routing(&self) -> Result<Arc<Host>, String> {
        let state = self.0.state.lock().unwrap();
        match &state.active {
            Some(Active {
                kind: Role::Host(host) | Role::Peer(host),
                stop,
                ..
            }) if !stop.is_cancelled() => Ok(host.clone()),
            _ => Err("Pair two devices first.".into()),
        }
    }
}

#[tauri::command]
fn request_route(
    app: State<'_, App>,
    peer_id: String,
    kind: Media,
    direction: Direction,
    device_id: Option<String>,
) -> Result<(), String> {
    routes::request(
        app.routing()?,
        source_id(&peer_id)?,
        kind,
        direction,
        device_id,
    )
}

#[tauri::command]
fn decide_route(
    app: State<'_, App>,
    id: String,
    allow: bool,
    device_id: Option<String>,
) -> Result<(), String> {
    routes::decide(app.routing()?, source_id(&id)?, allow, device_id)
}

#[tauri::command]
fn camera_frame(app: State<'_, App>, id: String) -> Result<tauri::ipc::Response, String> {
    let video = app.routing()?.router.video(source_id(&id)?, false)?;
    Ok(tauri::ipc::Response::new(
        video
            .current()
            .map(|jpeg| jpeg.to_vec())
            .unwrap_or_default(),
    ))
}

#[tauri::command]
async fn camera_output(app: State<'_, App>, id: String) -> Result<String, String> {
    if cfg!(mobile) {
        return Err("Webcam output requires a desktop.".into());
    }
    let video = app.routing()?.router.video(source_id(&id)?, true)?;
    crate::webcam::open(video)
        .await
        .map_err(|err| format!("Could not open the local camera output. {err}"))
}

#[tauri::command]
fn stop_route(app: State<'_, App>, id: String) -> Result<(), String> {
    routes::stop(&app.routing()?, source_id(&id)?, None);
    Ok(())
}

#[tauri::command]
fn set_route(app: State<'_, App>, id: String, volume: u32, muted: bool) -> Result<(), String> {
    app.routing()?.router.set(source_id(&id)?, volume, muted)
}

#[tauri::command]
fn stop_session(app: State<'_, App>) -> Result<(), String> {
    app.stop();
    Ok(())
}

fn source_id(id: &str) -> Result<u64, String> {
    id.parse()
        .map_err(|_| "That source is no longer available.".into())
}

#[tauri::command]
fn decide_sender(app: State<'_, App>, id: String, allow: bool) -> Result<(), String> {
    let (_, host, _) = app.host()?;
    let request = host
        .take_request(source_id(&id)?)
        .ok_or_else(|| "That sender request has ended.".to_owned())?;
    request
        .reply
        .send(allow)
        .map_err(|_| "The sender has disconnected.".to_owned())
}

#[tauri::command]
fn set_source(app: State<'_, App>, id: String, volume: u32, muted: bool) -> Result<(), String> {
    let (_, host, _) = app.host()?;
    let id = source_id(&id)?;
    let state = host.state.lock().unwrap();
    let source = state
        .sources
        .iter()
        .flatten()
        .find(|source| source.id == id)
        .ok_or_else(|| "That source is no longer connected.".to_owned())?;
    source.pipe.volume.store(volume.min(100), Relaxed);
    source.pipe.muted.store(muted, Relaxed);
    Ok(())
}

#[tauri::command]
fn remove_source(app: State<'_, App>, id: String) -> Result<(), String> {
    let (_, host, _) = app.host()?;
    host.remove(source_id(&id)?);
    Ok(())
}

#[tauri::command]
async fn add_input(
    app: State<'_, App>,
    device_id: String,
    pair: usize,
    name: String,
) -> Result<(), String> {
    if !network::valid_name(&name) {
        return Err("Enter an input name of up to 48 characters.".into());
    }
    let app = app.inner().clone();
    let (session, host, parent) = app.host()?;
    host.ensure_speakers().await?;
    let id = app.next_id();
    let stop = parent.child_token();
    let pipe = Arc::new(SourcePipe::new(id, true));
    host.add(Source {
        id,
        name: name.trim().into(),
        kind: "wired",
        pipe: pipe.clone(),
        stop: stop.clone(),
        wired: Some((device_id.clone(), pair)),
    })?;
    match audio::open_wired(device_id, pair, pipe, stop).await {
        Ok(ended) => {
            tokio::spawn(async move {
                if let Ok(error) = ended.await {
                    if host.remove(id) {
                        app.update(session, None, Some(error));
                    }
                }
            });
            Ok(())
        }
        Err(error) => {
            host.remove(id);
            Err(error)
        }
    }
}

pub fn run() {
    tauri::Builder::default()
        .manage(App::default())
        .invoke_handler(tauri::generate_handler![
            get_state,
            get_devices,
            start_host,
            start_sender,
            stop_session,
            decide_sender,
            set_source,
            remove_source,
            add_input,
            start_pair,
            request_route,
            decide_route,
            stop_route,
            camera_frame,
            camera_output,
            set_route,
            crate::setup::install_microphone
        ])
        .build(tauri::generate_context!())
        .expect("could not build SpeakUp!")
        .run(|handle, event| {
            if matches!(event, tauri::RunEvent::ExitRequested { .. }) {
                handle.state::<App>().stop();
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mixer_limit_and_duplicate_stereo_inputs_are_enforced() {
        let host = Host::new(true);
        let source = |id, pair| Source {
            id,
            name: format!("Source {id}"),
            kind: "wired",
            pipe: Arc::new(SourcePipe::new(id, true)),
            stop: CancellationToken::new(),
            wired: Some(("interface".into(), pair)),
        };
        for id in 1..=4 {
            host.add(source(id, id as usize)).unwrap();
        }
        assert!(host.add(source(5, 5)).is_err());
        assert!(host.remove(4));
        assert!(host.add(source(5, 1)).is_err());
        host.add(source(5, 5)).unwrap();
        assert!(!host.remove(4));
    }

    #[tokio::test]
    async fn a_waiting_sender_gets_no_mixer_slot_until_approved() {
        use std::net::{Ipv4Addr, SocketAddrV4};

        let (endpoint, invite) =
            network::make_host(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).unwrap();
        let host = Arc::new(Host::new(true));
        *host.speaker_worker.lock().await = true;
        let host_worker = host.clone();
        let token = invite.token;
        let server = tokio::spawn(async move {
            for id in 1..=2 {
                let attempt = endpoint.accept().await.unwrap();
                receive_sender(
                    host_worker.clone(),
                    CancellationToken::new(),
                    attempt,
                    token,
                    id,
                )
                .await;
            }
        });
        let (_client, conn) = network::connect_from(&invite, Ipv4Addr::LOCALHOST)
            .await
            .unwrap();
        let (mut send, mut recv) = conn.open_bi().await.unwrap();
        network::write(
            &mut send,
            &Request {
                ethernet_hint: false,
                routing: None,
                camera: None,
                token: invite.token,
                name: "Laptop".into(),
            },
        )
        .await
        .unwrap();
        assert!(matches!(
            network::read::<Reply>(&mut recv).await.unwrap(),
            Reply::Waiting
        ));
        assert!(host
            .state
            .lock()
            .unwrap()
            .sources
            .iter()
            .all(Option::is_none));
        host.take_request(1).unwrap().reply.send(false).unwrap();
        assert!(matches!(
            network::read::<Reply>(&mut recv).await.unwrap(),
            Reply::Rejected(_)
        ));
        assert!(host
            .state
            .lock()
            .unwrap()
            .sources
            .iter()
            .all(Option::is_none));

        let (_client, conn) = network::connect_from(&invite, Ipv4Addr::LOCALHOST)
            .await
            .unwrap();
        let (mut send, mut recv) = conn.open_bi().await.unwrap();
        network::write(
            &mut send,
            &Request {
                ethernet_hint: false,
                routing: None,
                camera: None,
                token: invite.token,
                name: "Laptop".into(),
            },
        )
        .await
        .unwrap();
        assert!(matches!(
            network::read::<Reply>(&mut recv).await.unwrap(),
            Reply::Waiting
        ));
        assert!(host
            .state
            .lock()
            .unwrap()
            .sources
            .iter()
            .all(Option::is_none));
        host.take_request(2).unwrap().reply.send(true).unwrap();
        assert!(matches!(
            network::read::<Reply>(&mut recv).await.unwrap(),
            Reply::Accepted
        ));
        assert!(host
            .state
            .lock()
            .unwrap()
            .sources
            .iter()
            .flatten()
            .any(|source| source.id == 2));
        assert!(host.remove(2));
        assert!(tokio::time::timeout(Duration::from_secs(2), conn.closed())
            .await
            .is_ok());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn routed_listener_allows_handshake_from_a_peer_outside_its_lan_policy() {
        use std::net::{Ipv4Addr, SocketAddrV4};

        for routed in [false, true] {
            let (endpoint, invite) =
                network::make_host(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).unwrap();
            let stop = CancellationToken::new();
            let address = endpoint.local_addr().unwrap();
            // Loopback is excluded by the production LAN policy. It provides
            // a reachable peer for both admission modes without a second NIC.
            let server = tokio::spawn(accept_senders(
                App::default(),
                Arc::new(Host::new(true)),
                stop.clone(),
                endpoint,
                address,
                Admission {
                    token: invite.token,
                    routed,
                    available: Arc::new(Semaphore::new(HANDSHAKES)),
                },
            ));
            let joined = network::connect_from(&invite, Ipv4Addr::LOCALHOST).await;
            stop.cancel();
            server.await.unwrap();
            assert_eq!(joined.is_ok(), routed);
        }
    }

    #[test]
    fn cancelled_session_does_not_publish_stale_status() {
        let app = App::default();
        let (current, stop) = app.start(Role::Sender, "connecting").unwrap();
        app.stop();
        assert!(stop.is_cancelled());
        app.update(current, Some("streaming"), Some("Unexpected update".into()));
        let state = app.0.state.lock().unwrap();
        let active = state.active.as_ref().unwrap();
        assert_eq!(active.phase, "stopping");
        assert!(active.message.is_none());
    }
}
