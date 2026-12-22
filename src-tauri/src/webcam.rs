//! An opt-in OBS Browser Source. The URL is private to one incoming route.
use crate::{camera::Video, network};
use std::{io, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    task::JoinSet,
};

pub async fn open(video: Arc<Video>) -> io::Result<String> {
    video.output.get_or_try_init(|| async {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let addr = listener.local_addr()?.to_string();
        let mut token = [0; 32];
        getrandom::fill(&mut token).map_err(|e| io::Error::other(e.to_string()))?;
        let path = format!("/{}/", network::hex(&token));
        let url = format!("http://{addr}{path}");
        let video = video.clone();
        tokio::spawn(async move {
            let mut clients = JoinSet::new();
            loop {
                tokio::select! {
                    biased;
                    _ = video.cancelled() => break,
                    Some(_) = clients.join_next(), if !clients.is_empty() => {},
                    result = listener.accept(), if clients.len() < 8 => {
                        let Ok((socket, _)) = result else { break };
                        let (addr, path, video) = (addr.clone(), path.clone(), video.clone());
                        clients.spawn(async move {
                            let _ = tokio::time::timeout(Duration::from_secs(2), serve(socket, &addr, &path, &video)).await;
                        });
                    }
                }
            }
        });
        Ok(url)
    }).await.cloned()
}

async fn serve(mut socket: TcpStream, addr: &str, path: &str, video: &Video) -> io::Result<()> {
    let mut buffer = [0; 8192];
    let mut used = 0;
    while !buffer[..used].windows(4).any(|w| w == b"\r\n\r\n") {
        let n = socket.read(&mut buffer[used..]).await?;
        if n == 0 {
            return Ok(());
        }
        used += n;
    }
    let request = std::str::from_utf8(&buffer[..used]).unwrap_or_default();
    let mut lines = request.lines();
    let first = lines.next().unwrap_or_default();
    let local = lines
        .take_while(|s| !s.is_empty())
        .any(|s| s.eq_ignore_ascii_case(&format!("Host: {addr}")));
    let frame;
    let (status, kind, body): (_, _, &[u8]) = if local && first == format!("GET {path} HTTP/1.1") {
        ("200 OK", "text/html", include_bytes!("webcam.html"))
    } else if local && first == format!("GET {path}frame HTTP/1.1") {
        frame = video.current();
        ("200 OK", "image/jpeg", frame.as_deref().unwrap_or_default())
    } else {
        ("404 Not Found", "text/plain", b"")
    };
    let head = format!("HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nX-Content-Type-Options: nosniff\r\nCross-Origin-Resource-Policy: same-origin\r\nContent-Security-Policy: default-src 'none'; connect-src 'self'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; frame-ancestors 'none'\r\n\r\n", body.len());
    socket.write_all(head.as_bytes()).await?;
    socket.write_all(body).await
}
