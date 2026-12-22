use super::*;
use std::net::{Ipv4Addr, SocketAddrV4};

async fn until(check: impl Fn() -> bool) {
    tokio::time::timeout(Duration::from_secs(3), async {
        while !check() {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("paired route transition");
}

fn route(host: &Host, kind: Media, direction: Direction) -> Option<u64> {
    host.router
        .book
        .lock()
        .unwrap()
        .routes
        .iter()
        .find_map(|(&id, r)| (r.kind == kind && r.direction == direction).then_some(id))
}

#[tokio::test]
async fn simultaneous_speakers_and_microphones_are_isolated_in_both_directions() {
    let a = Arc::new(Host::new(true));
    let b = Arc::new(Host::new(false));
    let (tx, mut captures) = mpsc::unbounded_channel();
    for host in [&a, &b] {
        // Inspect the mixer slots without opening any physical audio devices.
        *host.speaker_worker.lock().await = true;
        *host.router.mic_worker.lock().await = Some(audio::Feed::SpeakUp);
        *host.router.test_capture.lock().unwrap() = Some(tx.clone());
    }

    let stop_pair = CancellationToken::new();
    let (listener, invite) = network::make_host(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).unwrap();
    let server = {
        let host = a.clone();
        let cancel = stop_pair.clone();
        let token = invite.token;
        tokio::spawn(async move {
            let attempt = listener.accept().await.unwrap();
            receive_sender(host, cancel, attempt, token, 1).await;
        })
    };
    let (_endpoint, conn) = network::connect_from(&invite, Ipv4Addr::LOCALHOST)
        .await
        .unwrap();
    let (mut send, mut recv) = conn.open_bi().await.unwrap();
    network::write(
        &mut send,
        &Request {
            ethernet_hint: true,
            token: invite.token,
            routing: Some(1),
            camera: None,
            name: "Guest".into(),
        },
    )
    .await
    .unwrap();
    assert!(matches!(
        network::read::<Reply>(&mut recv).await.unwrap(),
        Reply::Waiting
    ));
    a.take_request(1).unwrap().reply.send(true).unwrap();
    let Reply::PairedEthernet(name) = network::read(&mut recv).await.unwrap() else {
        panic!("pairing failed")
    };
    b.direct.store(true, Relaxed);
    let client = tokio::spawn(serve(
        b.clone(),
        1,
        name,
        conn,
        send,
        recv,
        stop_pair.clone(),
        false,
        None,
    ));
    until(|| {
        [&a, &b]
            .iter()
            .all(|h| h.router.book.lock().unwrap().peers.contains_key(&1))
    })
    .await;

    // Declining a request for our microphone must never open capture.
    request(a.clone(), 1, Media::Microphone, Direction::Receive, None).unwrap();
    until(|| route(&b, Media::Microphone, Direction::Send).is_some()).await;
    decide(
        b.clone(),
        route(&b, Media::Microphone, Direction::Send).unwrap(),
        false,
        None,
    )
    .unwrap();
    until(|| a.router.book.lock().unwrap().routes.is_empty()).await;
    assert!(captures.try_recv().is_err());

    let mut streams = Vec::new();
    for kind in [Media::Speaker, Media::Microphone] {
        for (sender, receiver) in [(&a, &b), (&b, &a)] {
            request(sender.clone(), 1, kind, Direction::Send, None).unwrap();
            until(|| route(receiver, kind, Direction::Receive).is_some()).await;
            let id = route(receiver, kind, Direction::Receive).unwrap();
            assert!(captures.try_recv().is_err());
            decide(receiver.clone(), id, true, None).unwrap();
            let (wire, queue) = tokio::time::timeout(Duration::from_secs(3), captures.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(find_wire(receiver, 1, wire), Some(id));
            let pipe = receiver.router.book.lock().unwrap().routes[&id]
                .pipe
                .clone();
            let slots = match kind {
                Media::Speaker => &receiver.slots,
                Media::Microphone => &receiver.router.mic_slots,
                Media::Camera => unreachable!("video does not use audio mixer slots"),
            };
            until(|| {
                slots
                    .iter()
                    .any(|slot| slot.load().as_ref().is_some_and(|p| Arc::ptr_eq(p, &pipe)))
            })
            .await;
            assert_eq!(pipe.buffer_ms.load(Relaxed), 5);
            streams.push((queue, pipe));
        }
    }

    // Send one at a time first. A packet on the wrong wire must not wake another input.
    for (i, (queue, pipe)) in streams.iter().enumerate() {
        queue.push(Packet::decode(&[0; WIRE_BYTES]).unwrap());
        until(|| pipe.flowing()).await;
        assert!(streams[i + 1..].iter().all(|(_, p)| !p.flowing()));
    }
    for (_, pipe) in &streams {
        assert_eq!(pipe.test_sequence(), Some(0));
    }
    for (queue, _) in &streams {
        let mut data = [0; WIRE_BYTES];
        data[3] = 1;
        queue.push(Packet::decode(&data).unwrap());
    }
    for (_, pipe) in &streams {
        until(|| pipe.test_sequence() == Some(1)).await;
    }

    // Optional paced soak. Drain at each nominal 5 ms packet boundary
    // to exercise both transport directions without an audio device.
    if let Ok(seconds) = std::env::var("SPEAKUP_SOAK_SECONDS") {
        let packets = seconds.parse::<u32>().unwrap().clamp(1, 3600) * 200;
        for (_, pipe) in &streams {
            while pipe.test_sequence().is_some() {}
        }
        let mut tick = tokio::time::interval(Duration::from_millis(5));
        let mut counts = [0; 4];
        let mut sent = Vec::new();
        let mut delays = Vec::new();
        for seq in 0..packets + 10 {
            tick.tick().await;
            for (index, (_, pipe)) in streams.iter().enumerate() {
                while let Some(id) = pipe.test_sequence() {
                    let start: std::time::Instant = sent[id as usize];
                    delays.push(start.elapsed().as_micros());
                    counts[index] += 1;
                }
            }
            if seq < packets {
                let mut data = [0; WIRE_BYTES];
                data[..4].copy_from_slice(&seq.to_be_bytes());
                sent.push(std::time::Instant::now());
                for (queue, _) in &streams {
                    queue.push(Packet::decode(&data).unwrap());
                }
            }
        }
        delays.sort_unstable();
        println!(
            "Received {counts:?} of {packets} each. Queue to 5 ms drain p95 {} µs",
            delays[delays.len() * 95 / 100]
        );
        assert_eq!(counts, [packets; 4]);
    }

    let mic = route(&a, Media::Microphone, Direction::Receive).unwrap();
    a.router.set(mic, 37, true).unwrap();
    assert!(streams[3].1.muted.load(Relaxed));
    assert_eq!(streams[3].1.volume.load(Relaxed), 37);
    assert!(streams[..3].iter().all(|(_, p)| !p.muted.load(Relaxed)));
    stop(&a, mic, None);
    until(|| route(&b, Media::Microphone, Direction::Send).is_none()).await;
    assert!(a.router.mic_slots.iter().all(|s| s.load().is_none()));
    assert!(b.router.mic_slots.iter().any(|s| s.load().is_some()));
    for host in [&a, &b] {
        assert_eq!(host.router.book.lock().unwrap().routes.len(), 3);
        assert!(host.slots.iter().any(|s| s.load().is_some()));
    }
    stop_pair.cancel();
    server.await.unwrap();
    client.await.unwrap().unwrap();
    for host in [&a, &b] {
        assert!(host.router.book.lock().unwrap().routes.is_empty());
        assert!(host
            .slots
            .iter()
            .chain(host.router.mic_slots.iter())
            .all(|s| s.load().is_none()));
    }
}
