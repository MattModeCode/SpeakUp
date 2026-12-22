use super::*;
use network::CameraMode;
use std::net::{Ipv4Addr, SocketAddrV4};

// A 2 × 2 black baseline JPEG. No camera or OS permission required.
const JPEG: &[u8] = &[
    0xff, 0xd8, 0xff, 0xe0, 0x00, 0x10, 0x4a, 0x46, 0x49, 0x46, 0x00, 0x01, 0x02, 0x00, 0x00, 0x01,
    0x00, 0x01, 0x00, 0x00, 0xff, 0xfe, 0x00, 0x0f, 0x4c, 0x61, 0x76, 0x63, 0x36, 0x33, 0x2e, 0x31,
    0x2e, 0x31, 0x30, 0x32, 0x00, 0xff, 0xdb, 0x00, 0x43, 0x00, 0x08, 0x04, 0x04, 0x04, 0x04, 0x04,
    0x05, 0x05, 0x05, 0x05, 0x05, 0x05, 0x06, 0x06, 0x06, 0x06, 0x06, 0x06, 0x06, 0x06, 0x06, 0x06,
    0x06, 0x06, 0x06, 0x07, 0x07, 0x07, 0x08, 0x08, 0x08, 0x07, 0x07, 0x07, 0x06, 0x06, 0x07, 0x07,
    0x08, 0x08, 0x08, 0x08, 0x09, 0x09, 0x09, 0x08, 0x08, 0x08, 0x08, 0x09, 0x09, 0x0a, 0x0a, 0x0a,
    0x0c, 0x0c, 0x0b, 0x0b, 0x0e, 0x0e, 0x0e, 0x11, 0x11, 0x14, 0xff, 0xc4, 0x00, 0x4b, 0x00, 0x01,
    0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x08, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x10, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x11, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xff, 0xc0, 0x00, 0x11, 0x08, 0x00, 0x02, 0x00, 0x02,
    0x03, 0x01, 0x22, 0x00, 0x02, 0x11, 0x00, 0x03, 0x11, 0x00, 0xff, 0xda, 0x00, 0x0c, 0x03, 0x01,
    0x00, 0x02, 0x11, 0x03, 0x11, 0x00, 0x3f, 0x00, 0x9f, 0xc0, 0x07, 0xff, 0xd9,
];

async fn eventually(check: impl Fn() -> bool) {
    tokio::time::timeout(Duration::from_secs(3), async {
        while !check() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("camera state transition");
}

struct Pair {
    host: Arc<Host>,
    _endpoint: Endpoint,
    conn: Connection,
    send: quinn::SendStream,
    recv: quinn::RecvStream,
}

impl Pair {
    async fn new(camera: Option<CameraMode>) -> Self {
        let (listener, invite) =
            network::make_host(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).unwrap();
        let host = Arc::new(Host::new(true));
        let worker = host.clone();
        let token = invite.token;
        tokio::spawn(async move {
            let attempt = listener.accept().await.unwrap();
            receive_sender(worker, CancellationToken::new(), attempt, token, 1).await;
        });
        let (_endpoint, conn) = network::connect_from(&invite, Ipv4Addr::LOCALHOST)
            .await
            .unwrap();
        let (mut send, mut recv) = conn.open_bi().await.unwrap();
        let supports_camera = camera.is_some();
        network::write(
            &mut send,
            &Request {
                token,
                routing: Some(1),
                ethernet_hint: false,
                camera,
                name: "Guest".into(),
            },
        )
        .await
        .unwrap();
        assert!(matches!(
            network::read::<Reply>(&mut recv).await.unwrap(),
            Reply::Waiting
        ));
        host.take_request(1).unwrap().reply.send(true).unwrap();
        match network::read::<Reply>(&mut recv).await.unwrap() {
            Reply::CameraPaired(_, true) => assert!(supports_camera),
            Reply::Paired(_) => assert!(!supports_camera),
            _ => panic!("unexpected pairing reply"),
        }
        eventually(|| host.router.book.lock().unwrap().peers.contains_key(&1)).await;
        Self {
            host,
            _endpoint,
            conn,
            send,
            recv,
        }
    }

    async fn offer(&mut self, wire: u64, direction: Direction) -> u64 {
        network::write(
            &mut self.send,
            &Control::Offer {
                wire,
                kind: Media::Camera,
                direction,
            },
        )
        .await
        .unwrap();
        eventually(|| find_wire(&self.host, 1, wire).is_some()).await;
        find_wire(&self.host, 1, wire).unwrap()
    }

    async fn control(&mut self) -> Control {
        tokio::time::timeout(Duration::from_secs(3), network::read(&mut self.recv))
            .await
            .unwrap()
            .unwrap()
    }

    async fn frame(&self, wire: u64) {
        let mut stream = self.conn.open_uni().await.unwrap();
        stream.write_all(&wire.to_be_bytes()).await.unwrap();
        stream.write_all(JPEG).await.unwrap();
        stream.finish().unwrap();
    }
}

#[tokio::test]
async fn camera_consent_is_directional_and_revocation_clears_video() {
    let mut pair = Pair::new(Some(CameraMode::Desktop)).await;
    assert!(request(pair.host.clone(), 1, Media::Camera, Direction::Send, None).is_err());
    let send = pair.offer(2, Direction::Receive).await;
    // A peer cannot grant itself access. The second offer is a barrier on the control stream.
    network::write(&mut pair.send, &Control::Accept(2))
        .await
        .unwrap();
    let receive = pair.offer(4, Direction::Send).await;
    assert!(pair.host.router.book.lock().unwrap().routes[&send].status == Status::Approval);
    assert!(decide(pair.host.clone(), send, true, None).is_err());
    assert!(pair.host.router.book.lock().unwrap().routes[&send].status == Status::Approval);
    decide(pair.host.clone(), receive, true, None).unwrap();
    assert!(matches!(pair.control().await, Control::Accept(4)));
    let video = pair.host.router.book.lock().unwrap().routes[&receive]
        .video
        .clone()
        .unwrap();
    assert!(video.current().is_none());
    decide(pair.host.clone(), send, false, None).unwrap();
    assert!(matches!(pair.control().await, Control::End { wire: 2, .. }));
    pair.frame(4).await;
    eventually(|| video.current().as_deref() == Some(JPEG)).await;
    eventually(|| video.current().is_none()).await;
    pair.frame(4).await;
    eventually(|| video.current().is_some()).await;
    stop(&pair.host, receive, None);
    assert!(video.current().is_none());
    assert!(matches!(pair.control().await, Control::End { wire: 4, .. }));
    assert!(pair.host.router.book.lock().unwrap().routes.is_empty());
}

#[tokio::test]
async fn mobile_can_supply_requested_video_and_end_it() {
    let mut pair = Pair::new(Some(CameraMode::Mobile)).await;
    request(
        pair.host.clone(),
        1,
        Media::Camera,
        Direction::Receive,
        None,
    )
    .unwrap();
    let Control::Offer {
        wire,
        kind: Media::Camera,
        direction: Direction::Receive,
    } = pair.control().await
    else {
        panic!("expected camera request")
    };
    let route = find_wire(&pair.host, 1, wire).unwrap();
    network::write(&mut pair.send, &Control::Accept(wire))
        .await
        .unwrap();
    eventually(|| {
        pair.host.router.book.lock().unwrap().routes[&route]
            .video
            .is_some()
    })
    .await;
    let video = pair.host.router.book.lock().unwrap().routes[&route]
        .video
        .clone()
        .unwrap();
    pair.frame(wire).await;
    eventually(|| video.current().is_some()).await;
    network::write(&mut pair.send, &Control::End { wire, reason: None })
        .await
        .unwrap();
    eventually(|| find_wire(&pair.host, 1, wire).is_none()).await;
    assert!(video.current().is_none());
}

#[tokio::test]
async fn legacy_pair_keeps_audio_after_camera_request() {
    let mut pair = Pair::new(None).await;
    assert!(request(
        pair.host.clone(),
        1,
        Media::Camera,
        Direction::Receive,
        None
    )
    .is_err());
    request(
        pair.host.clone(),
        1,
        Media::Speaker,
        Direction::Receive,
        None,
    )
    .unwrap();
    assert!(matches!(
        pair.control().await,
        Control::Offer {
            kind: Media::Speaker,
            ..
        }
    ));
}

#[test]
fn invalid_camera_frames_never_reach_preview() {
    use bytes::Bytes;

    let video = crate::camera::Video::new(CancellationToken::new());
    let mut oversized = JPEG.to_vec();
    oversized.resize(crate::camera::MAX_FRAME + 1, 0);
    oversized.extend_from_slice(&[0xff, 0xd9]);
    let mut huge_dimensions = JPEG.to_vec();
    let sof = JPEG.windows(2).position(|w| w == [0xff, 0xc0]).unwrap();
    huge_dimensions[sof + 5..sof + 7].copy_from_slice(&u16::MAX.to_be_bytes());
    for data in [
        JPEG[..JPEG.len() - 1].to_vec(),
        vec![0xff, 0xd8, 0xff, 0xe0, 0xff, 0xff, 0xff, 0xd9],
        oversized,
        huge_dimensions,
    ] {
        video.publish(Bytes::from(data));
        assert!(video.current().is_none());
    }
    video.publish(Bytes::from_static(JPEG));
    assert_eq!(video.current().as_deref(), Some(JPEG));
}

async fn get(addr: &str, host: &str, path: &str) -> Vec<u8> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut socket = tokio::net::TcpStream::connect(addr).await.unwrap();
    socket
        .write_all(format!("GET /{path} HTTP/1.1\r\nHost: {host}\r\n\r\n").as_bytes())
        .await
        .unwrap();
    let mut response = Vec::new();
    tokio::time::timeout(Duration::from_secs(3), socket.read_to_end(&mut response))
        .await
        .unwrap()
        .unwrap();
    response
}

#[tokio::test]
async fn obs_source_only_serves_approved_video_until_disconnect() {
    let mut pair = Pair::new(Some(CameraMode::Desktop)).await;
    let route = pair.offer(2, Direction::Send).await;
    decide(pair.host.clone(), route, true, None).unwrap();
    assert!(matches!(pair.control().await, Control::Accept(2)));
    let video = pair.host.router.book.lock().unwrap().routes[&route]
        .video
        .clone()
        .unwrap();
    let url = crate::webcam::open(video.clone()).await.unwrap();
    assert!(url.starts_with("http://127.0.0.1:"));
    let (addr, path) = url
        .strip_prefix("http://")
        .unwrap()
        .split_once('/')
        .unwrap();
    assert!(get(addr, addr, path).await.starts_with(b"HTTP/1.1 200"));
    let frame = format!("{path}frame");
    let source = crate::camera::Video::new(CancellationToken::new());
    source.publish(bytes::Bytes::from_static(JPEG));
    tokio::select! {
        result = source.transmit(&pair.conn, 2) => panic!("unexpected transmitter exit: {result:?}"),
        _ = eventually(|| video.current().is_some()) => {}
    }
    let response = get(addr, addr, &frame).await;
    assert!(response.starts_with(b"HTTP/1.1 200"));
    assert!(response.ends_with(JPEG));
    for (host, requested) in [(addr, "wrong/frame"), ("example.com", frame.as_str())] {
        let denied = get(addr, host, requested).await;
        assert!(denied.starts_with(b"HTTP/1.1 404"));
        assert!(!denied.ends_with(JPEG));
    }
    pair.conn.close(0u8.into(), b"disconnect");
    tokio::time::timeout(Duration::from_secs(3), video.cancelled())
        .await
        .unwrap();
    assert!(video.current().is_none());
    tokio::time::timeout(Duration::from_secs(3), async {
        while tokio::net::TcpStream::connect(addr).await.is_ok() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("OBS listener closed");
}
