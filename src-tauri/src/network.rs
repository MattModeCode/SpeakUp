use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket},
    sync::Arc,
    time::Duration,
};

use quinn::{Connection, Endpoint, RecvStream, SendStream, TransportConfig};
use rustls::{
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    pki_types::{CertificateDer, PrivatePkcs8KeyDer, ServerName, UnixTime},
    DigitallySignedStruct, SignatureScheme,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const PORT: u16 = 53772;
const HOST_NAME: &str = "speakup.local";
const CONTROL_LIMIT: usize = 512;

#[derive(Clone, Serialize)]
pub struct Interface {
    pub address: String,
    pub name: String,
}

fn local_interfaces() -> Vec<(String, Ipv4Addr, u8)> {
    if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|entry| match entry.addr {
            if_addrs::IfAddr::V4(address)
                if !address.ip.is_loopback() && !address.ip.is_unspecified() =>
            {
                // On Windows, prefixlen comes from the unicast address. The
                // dependency's netmask can come from the /32 host prefix.
                Some((entry.name, address.ip, address.prefixlen))
            }
            _ => None,
        })
        .collect()
}

pub fn interfaces() -> Vec<Interface> {
    let mut result: Vec<_> = local_interfaces()
        .into_iter()
        .map(|(name, address, _)| Interface {
            name,
            address: address.to_string(),
        })
        .collect();
    result.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.address.cmp(&b.address)));
    result.dedup_by(|a, b| a.address == b.address);
    result
}

fn lan_peer(local: Ipv4Addr, prefix: u8, peer: Ipv4Addr) -> bool {
    if peer == local
        || peer.is_unspecified()
        || peer.is_loopback()
        || peer.is_multicast()
        || peer.is_broadcast()
        || peer.octets()[0] == 0
    {
        return false;
    }

    if !(1..=31).contains(&prefix) {
        return false;
    }
    let mask = u32::MAX << (32 - prefix);
    let network = u32::from(local) & mask;
    let peer = u32::from(peer);
    // A /31 point-to-point link has no subnet broadcast address.
    (peer & mask) == network && (prefix == 31 || (peer != network && peer != (network | !mask)))
}

pub fn is_local_peer(interface: Ipv4Addr, peer: SocketAddr) -> bool {
    let SocketAddr::V4(peer) = peer else {
        return false;
    };
    local_interfaces()
        .into_iter()
        .any(|(_, address, prefix)| address == interface && lan_peer(address, prefix, *peer.ip()))
}

fn source_address(destination: SocketAddrV4) -> Option<Ipv4Addr> {
    let candidates: Vec<_> = local_interfaces()
        .into_iter()
        .filter(|(_, address, prefix)| lan_peer(*address, *prefix, *destination.ip()))
        .collect();
    if let [(_, address, _)] = candidates.as_slice() {
        return Some(*address);
    }
    if candidates.is_empty() {
        return None;
    }

    let preferred = route_source(destination);
    candidates
        .into_iter()
        .max_by_key(|(_, address, prefix)| (Some(*address) == preferred, *prefix))
        .map(|(_, address, _)| address)
}

fn route_source(destination: SocketAddrV4) -> Option<Ipv4Addr> {
    // Connecting a UDP socket selects a route without sending a datagram.
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    socket.connect(destination).ok()?;
    match socket.local_addr().ok()? {
        SocketAddr::V4(source) => Some(*source.ip()),
        SocketAddr::V6(_) => None,
    }
}

#[derive(Clone)]
pub struct Invite {
    address: SocketAddrV4,
    fingerprint: [u8; 32],
    pub token: [u8; 32],
}

impl Invite {
    pub fn encode(&self) -> String {
        format!(
            "speakup:v1:{}:{}:{}",
            self.address,
            hex(&self.fingerprint),
            hex(&self.token)
        )
    }

    pub fn parse(input: &str) -> Result<Self, String> {
        let fields: Vec<_> = input.trim().split(':').collect();
        let invalid = || "Paste the full invite copied from the speaker laptop.".to_owned();
        match fields.as_slice() {
            ["speakup", "v1", ip, port, pin, token] if *port == "53772" => {
                let address: Ipv4Addr = ip.parse().map_err(|_| invalid())?;
                if address.is_unspecified()
                    || address.is_loopback()
                    || address.is_multicast()
                    || address.is_broadcast()
                    || address.octets()[0] == 0
                {
                    return Err(invalid());
                }
                Ok(Self {
                    address: SocketAddrV4::new(address, PORT),
                    fingerprint: decode_hex(pin).ok_or_else(invalid)?,
                    token: decode_hex(token).ok_or_else(invalid)?,
                })
            }
            _ => Err(invalid()),
        }
    }
}

fn hex(bytes: &[u8]) -> String {
    const HEX: &[u8] = b"0123456789abcdef";
    let mut output = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        output.push(HEX[(byte >> 4) as usize] as char);
        output.push(HEX[(byte & 15) as usize] as char);
    }
    output
}

fn decode_hex(input: &str) -> Option<[u8; 32]> {
    if input.len() != 64 || !input.as_bytes().iter().all(u8::is_ascii_hexdigit) {
        return None;
    }
    let mut decoded = [0; 32];
    for (byte, pair) in decoded.iter_mut().zip(input.as_bytes().chunks_exact(2)) {
        *byte = (char::from(pair[0]).to_digit(16)? * 16 + char::from(pair[1]).to_digit(16)?) as u8;
    }
    Some(decoded)
}

fn transport() -> Arc<TransportConfig> {
    let mut config = TransportConfig::default();
    config
        .keep_alive_interval(Some(Duration::from_secs(1)))
        .max_idle_timeout(Some(
            Duration::from_secs(5).try_into().expect("valid timeout"),
        ))
        .max_concurrent_bidi_streams(1u8.into())
        .max_concurrent_uni_streams(0u8.into())
        .datagram_receive_buffer_size(Some(16_384))
        .datagram_send_buffer_size(8_192)
        .allow_spin(false);
    Arc::new(config)
}

pub fn host(address: Ipv4Addr) -> Result<(Endpoint, Invite), String> {
    if !local_interfaces().iter().any(|(_, ip, _)| *ip == address) {
        return Err("The selected network interface is no longer available.".into());
    }
    make_host(SocketAddrV4::new(address, PORT))
}

pub(crate) fn make_host(address: SocketAddrV4) -> Result<(Endpoint, Invite), String> {
    let certificate =
        rcgen::generate_simple_self_signed(vec![HOST_NAME.into()]).map_err(|e| e.to_string())?;
    let pin = Sha256::digest(certificate.cert.der().as_ref()).into();
    let key = PrivatePkcs8KeyDer::from(certificate.signing_key.serialize_der());
    let mut config =
        quinn::ServerConfig::with_single_cert(vec![certificate.cert.der().clone()], key.into())
            .map_err(|e| e.to_string())?;
    config.transport_config(transport());
    let mut token = [0; 32];
    getrandom::fill(&mut token).map_err(|e| e.to_string())?;
    let endpoint = Endpoint::server(config, address.into()).map_err(|e| {
        format!("Could not listen on {address}. Check the selected network and firewall. {e}")
    })?;
    let SocketAddr::V4(address) = endpoint.local_addr().map_err(|e| e.to_string())? else {
        return Err("The selected network requires an IPv4 address.".into());
    };
    Ok((
        endpoint,
        Invite {
            address,
            fingerprint: pin,
            token,
        },
    ))
}

#[derive(Debug)]
struct PinnedCertificate([u8; 32]);

impl ServerCertVerifier for PinnedCertificate {
    fn verify_server_cert(
        &self,
        certificate: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let actual: [u8; 32] = Sha256::digest(certificate.as_ref()).into();
        if actual == self.0 {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::InvalidCertificate(
                rustls::CertificateError::ApplicationVerificationFailure,
            ))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            certificate,
            signature,
            &rustls::crypto::ring::default_provider().signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            certificate,
            signature,
            &rustls::crypto::ring::default_provider().signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        rustls::crypto::ring::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

pub async fn connect(invite: &Invite) -> Result<(Endpoint, Connection), String> {
    let source = source_address(invite.address).ok_or_else(|| {
        format!(
            "No usable local route to {}. On the host, select the address for the Wi-Fi or Ethernet connection you share, then copy a fresh invite.",
            invite.address.ip()
        )
    })?;
    connect_from(invite, source).await
}

pub(crate) async fn connect_from(
    invite: &Invite,
    source: Ipv4Addr,
) -> Result<(Endpoint, Connection), String> {
    let tls = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_protocol_versions(&[&rustls::version::TLS13])
    .map_err(|e| e.to_string())?
    .dangerous()
    .with_custom_certificate_verifier(Arc::new(PinnedCertificate(invite.fingerprint)))
    .with_no_client_auth();
    let crypto =
        quinn::crypto::rustls::QuicClientConfig::try_from(tls).map_err(|e| e.to_string())?;
    let mut config = quinn::ClientConfig::new(Arc::new(crypto));
    config.transport_config(transport());
    let bind = SocketAddr::new(IpAddr::V4(source), 0);
    let mut endpoint = Endpoint::client(bind).map_err(|e| e.to_string())?;
    endpoint.set_default_client_config(config);
    let connection = endpoint
        .connect(invite.address.into(), HOST_NAME)
        .map_err(|e| e.to_string())?;
    let connection = tokio::time::timeout(Duration::from_secs(5), connection)
        .await
        .map_err(|_| {
            "Could not reach the speaker laptop. Check the connection and firewall.".to_owned()
        })?
        .map_err(|e| {
            format!("Could not verify or reach the speaker laptop. Copy a fresh invite. {e}")
        })?;
    Ok((endpoint, connection))
}

#[derive(Deserialize, Serialize)]
pub struct Request {
    pub token: [u8; 32],
    pub name: String,
}

#[derive(Deserialize, Serialize)]
pub enum Reply {
    Waiting,
    Accepted,
    Rejected(String),
}

pub async fn write<T: Serialize>(stream: &mut SendStream, value: &T) -> Result<(), String> {
    let bytes = serde_json::to_vec(value).map_err(|e| e.to_string())?;
    if bytes.len() > CONTROL_LIMIT {
        return Err("Pairing message is too large.".into());
    }
    stream
        .write_all(&(bytes.len() as u16).to_be_bytes())
        .await
        .map_err(|e| e.to_string())?;
    stream.write_all(&bytes).await.map_err(|e| e.to_string())
}

pub async fn read<T: serde::de::DeserializeOwned>(stream: &mut RecvStream) -> Result<T, String> {
    let mut len = [0; 2];
    stream
        .read_exact(&mut len)
        .await
        .map_err(|e| e.to_string())?;
    let len = usize::from(u16::from_be_bytes(len));
    if len == 0 || len > CONTROL_LIMIT {
        return Err("Invalid pairing message size.".into());
    }
    let mut buffer = [0; CONTROL_LIMIT];
    stream
        .read_exact(&mut buffer[..len])
        .await
        .map_err(|e| e.to_string())?;
    serde_json::from_slice(&buffer[..len]).map_err(|e| e.to_string())
}

pub fn valid_name(name: &str) -> bool {
    !name.trim().is_empty() && name.chars().count() <= 48 && !name.chars().any(char::is_control)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_lan_addresses_and_rejects_off_link_public_peers() {
        let ip = |octets: [u8; 4]| Ipv4Addr::from(octets);
        assert!(lan_peer(ip([172, 18, 51, 54]), 21, ip([172, 18, 54, 2])));
        assert!(lan_peer(ip([192, 168, 1, 20]), 24, ip([192, 168, 1, 50])));
        assert!(!lan_peer(ip([192, 168, 1, 20]), 32, ip([192, 168, 1, 50])));
        assert!(!lan_peer(ip([192, 168, 1, 20]), 24, ip([192, 168, 2, 20])));
        assert!(lan_peer(ip([169, 254, 1, 20]), 16, ip([169, 254, 2, 20])));
        assert!(lan_peer(ip([203, 0, 113, 0]), 31, ip([203, 0, 113, 1])));
        assert!(!lan_peer(ip([192, 168, 1, 20]), 24, ip([192, 168, 1, 255])));
        assert!(!lan_peer(ip([192, 168, 1, 20]), 24, ip([192, 168, 1, 0])));
        assert!(!lan_peer(ip([192, 168, 1, 20]), 24, ip([203, 0, 113, 20])));
        assert!(!lan_peer(ip([169, 254, 1, 20]), 32, ip([169, 254, 2, 20])));
    }

    #[test]
    fn invite_rejects_wrong_shape_and_non_local_destination_types() {
        let pin = hex(&[7; 32]);
        let token = hex(&[8; 32]);
        let encoded = format!("speakup:v1:169.254.12.4:53772:{pin}:{token}");
        assert_eq!(Invite::parse(&encoded).unwrap().encode(), encoded);
        assert!(Invite::parse(&encoded.replace("169.254.12.4", "127.0.0.1")).is_err());
        assert!(Invite::parse(&encoded.replace("53772", "80")).is_err());
        assert!(Invite::parse(&encoded.replace(&pin, "é")).is_err());
    }

    #[tokio::test]
    async fn encrypted_control_and_audio_require_the_correct_certificate() {
        let (server, invite) = make_host(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).unwrap();
        let accept = server.clone();
        let expected = invite.token;
        let server_task = tokio::spawn(async move {
            loop {
                let attempt = accept.accept().await.unwrap();
                let Ok(connection) = attempt.await else {
                    continue;
                };
                let (mut send, mut recv) = connection.accept_bi().await.unwrap();
                let request: Request = read(&mut recv).await.unwrap();
                assert_eq!(request.token, expected);
                write(&mut send, &Reply::Accepted).await.unwrap();
                assert_eq!(connection.read_datagram().await.unwrap().as_ref(), b"test");
                write(&mut send, &Reply::Waiting).await.unwrap();
                connection.closed().await;
                break;
            }
        });
        let mut wrong = invite.clone();
        wrong.fingerprint[0] ^= 1;
        assert!(connect_from(&wrong, Ipv4Addr::LOCALHOST).await.is_err());
        let (_client, connection) = connect_from(&invite, Ipv4Addr::LOCALHOST).await.unwrap();
        let (mut send, mut recv) = connection.open_bi().await.unwrap();
        write(
            &mut send,
            &Request {
                token: invite.token,
                name: "Test".into(),
            },
        )
        .await
        .unwrap();
        assert!(matches!(
            read::<Reply>(&mut recv).await.unwrap(),
            Reply::Accepted
        ));
        connection
            .send_datagram(bytes::Bytes::from_static(b"test"))
            .unwrap();
        assert!(matches!(
            read::<Reply>(&mut recv).await.unwrap(),
            Reply::Waiting
        ));
        connection.close(0u8.into(), b"done");
        server_task.await.unwrap();
    }
}
