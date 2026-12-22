use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV6, UdpSocket},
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
const MAX_INVITE_ADDRESSES: usize = 8;

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Interface {
    pub id: String,
    pub address: String,
    pub addresses: Vec<String>,
    pub name: String,
    pub is_virtual: bool,
}

#[derive(Clone)]
struct LocalAddress {
    id: String,
    name: String,
    socket: SocketAddr,
    prefix: u8,
}

fn local_interfaces() -> Vec<LocalAddress> {
    let entries = if_addrs::get_if_addrs().unwrap_or_default();
    let loopback_names: Vec<_> = entries
        .iter()
        .filter(|entry| entry.is_loopback())
        .map(|entry| entry.name.clone())
        .collect();
    entries
        .into_iter()
        .filter_map(|entry| {
            if loopback_names.contains(&entry.name) || !entry.is_oper_up() {
                return None;
            }
            let (socket, prefix) = match entry.addr {
                // The Windows netmask can come from a host route. Use the unicast prefix.
                if_addrs::IfAddr::V4(address) => {
                    (SocketAddr::new(address.ip.into(), PORT), address.prefixlen)
                }
                if_addrs::IfAddr::V6(address) => {
                    let ip = normalize_v6(address.ip);
                    let scope = if ip.is_unicast_link_local() {
                        entry.index?
                    } else {
                        0
                    };
                    (
                        SocketAddrV6::new(ip, PORT, 0, scope).into(),
                        address.prefixlen,
                    )
                }
            };
            #[cfg(windows)]
            let id = entry.adapter_name;
            #[cfg(not(windows))]
            let id = entry.name.clone();
            usable_ip(socket.ip()).then_some(LocalAddress {
                id,
                name: entry.name,
                socket,
                prefix,
            })
        })
        .collect()
}

// Darwin can embed the interface index in the second word of a link-local address.
fn normalize_v6(ip: Ipv6Addr) -> Ipv6Addr {
    let mut words = ip.segments();
    if ip.is_unicast_link_local() {
        words[1] = 0;
    }
    Ipv6Addr::from(words)
}

fn translation_address(ip: Ipv4Addr) -> bool {
    ip.octets()[..3] == [192, 0, 0]
}

fn usable_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            !ip.is_loopback()
                && !ip.is_multicast()
                && !ip.is_broadcast()
                && ip.octets()[0] != 0
                && !translation_address(ip)
        }
        IpAddr::V6(ip) => {
            ip.is_unicast_link_local()
                || ip.segments()[0] & 0xe000 == 0x2000
                || ip.segments()[0] & 0xfe00 == 0xfc00
        }
    }
}

fn link_local(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => ip.is_link_local(),
        IpAddr::V6(ip) => ip.is_unicast_link_local(),
    }
}

fn scope(address: SocketAddr) -> u32 {
    match address {
        SocketAddr::V4(_) => 0,
        SocketAddr::V6(address) => address.scope_id(),
    }
}

/// Adapters that usually lead to a virtual machine, VPN or peer radio. They are
/// still offered, because macOS Internet Sharing and Hyper-V external switches
/// use these names for real networks.
fn is_virtual(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    // bridge0 is Thunderbolt Bridge; macOS numbers generated bridges from 100.
    let generated_bridge = name
        .strip_prefix("bridge")
        .and_then(|number| number.parse::<u32>().ok())
        .is_some_and(|number| number >= 100);
    generated_bridge
        || ["utun", "ppp", "ipsec", "vmnet", "awdl", "llw", "anpi"]
        .iter()
        .any(|prefix| name.starts_with(prefix))
        // Windows reports friendly names, so a VPN with a generic one is missed.
        || [
            "vmware",
            "virtualbox",
            "default switch",
            "vethernet (nat)",
            "docker",
            "wsl",
            "tailscale",
            "zerotier",
            "vpn",
            "tap-windows",
            "nordlynx",
        ]
        .iter()
        .any(|part| name.contains(part))
}

#[derive(Clone)]
struct Network {
    id: String,
    name: String,
    addresses: Vec<LocalAddress>,
}

impl Network {
    fn display_address(&self) -> String {
        let address = self.addresses[0].socket;
        if scope(address) == 0 {
            address.ip().to_string()
        } else {
            format!("{}%{}", address.ip(), scope(address))
        }
    }
}

fn host_choices(mut entries: Vec<LocalAddress>, routes: &[SocketAddr]) -> Vec<Network> {
    let preferred =
        |entry: &LocalAddress| routes.iter().any(|route| route.ip() == entry.socket.ip());
    // Keep an OS-preferred address and link-local fallbacks ahead of aliases.
    entries.sort_by_key(|entry| {
        let ip = entry.socket.ip();
        let priority = if preferred(entry) {
            0
        } else if link_local(ip) {
            1
        } else {
            2
        };
        (priority, entry.socket)
    });
    let mut networks: Vec<Network> = Vec::new();
    for entry in entries
        .into_iter()
        .filter(|entry| usable_ip(entry.socket.ip()))
    {
        if let Some(network) = networks.iter_mut().find(|network| network.id == entry.id) {
            if network.addresses.len() < MAX_INVITE_ADDRESSES
                && !network
                    .addresses
                    .iter()
                    .any(|old| same_network_address(old, &entry))
            {
                network.addresses.push(entry);
            }
        } else {
            networks.push(Network {
                id: entry.id.clone(),
                name: entry.name.clone(),
                addresses: vec![entry],
            });
        }
    }
    networks.sort_by_key(|network| {
        (
            is_virtual(&network.name),
            !network.addresses.iter().any(preferred),
            network
                .addresses
                .iter()
                .all(|entry| link_local(entry.socket.ip())),
            network.name.clone(),
        )
    });
    networks
}

fn same_network_address(a: &LocalAddress, b: &LocalAddress) -> bool {
    if a.socket == b.socket {
        return true;
    }
    // Keep IPv4 aliases selectable in the invite and collapse IPv6 privacy
    // addresses sharing a prefix. Distinct IPv6 prefixes stay reachable.
    a.socket.is_ipv6()
        && b.socket.is_ipv6()
        && a.prefix == b.prefix
        && lan_peer(a.socket, a.prefix, b.socket)
}

fn networks() -> Vec<Network> {
    // Documentation addresses select default routes without sending packets.
    let routes: Vec<_> = [IpAddr::from([192, 0, 2, 1]), "2001:db8::1".parse().unwrap()]
        .into_iter()
        .filter_map(|ip| route_source(SocketAddr::new(ip, PORT)))
        .collect();
    host_choices(local_interfaces(), &routes)
}

pub fn interfaces() -> Vec<Interface> {
    networks()
        .into_iter()
        .map(|network| Interface {
            address: network.display_address(),
            id: network.id,
            addresses: network
                .addresses
                .iter()
                .map(|entry| entry.socket.ip().to_string())
                .collect(),
            is_virtual: is_virtual(&network.name),
            name: network.name,
        })
        .collect()
}

fn lan_peer(local: SocketAddr, prefix: u8, peer: SocketAddr) -> bool {
    if local.ip() == peer.ip() || !usable_ip(peer.ip()) {
        return false;
    }
    match (local.ip(), peer.ip()) {
        (IpAddr::V4(local), IpAddr::V4(peer)) if (1..=31).contains(&prefix) => {
            let mask = u32::MAX << (32 - prefix);
            let network = u32::from(local) & mask;
            let peer = u32::from(peer);
            (peer & mask) == network
                && (prefix == 31 || (peer != network && peer != (network | !mask)))
        }
        (IpAddr::V6(local_ip), IpAddr::V6(peer_ip))
            if local_ip.is_unicast_link_local() && peer_ip.is_unicast_link_local() =>
        {
            scope(local) != 0 && scope(local) == scope(peer)
        }
        (IpAddr::V6(local), IpAddr::V6(peer))
            if (1..=127).contains(&prefix)
                && !local.is_unicast_link_local()
                && !peer.is_unicast_link_local() =>
        {
            let shift = 128 - prefix;
            u128::from(local) >> shift == u128::from(peer) >> shift
        }
        _ => false,
    }
}

pub fn is_local_peer(interface: SocketAddr, peer: SocketAddr) -> bool {
    let peer = match peer {
        SocketAddr::V6(peer) => {
            SocketAddrV6::new(normalize_v6(*peer.ip()), peer.port(), 0, peer.scope_id()).into()
        }
        _ => peer,
    };
    local_interfaces().into_iter().any(|entry| {
        entry.socket.ip() == interface.ip()
            && scope(entry.socket) == scope(interface)
            && lan_peer(entry.socket, entry.prefix, peer)
    })
}

fn route_source(destination: SocketAddr) -> Option<SocketAddr> {
    let any = match destination {
        SocketAddr::V4(_) => IpAddr::from(Ipv4Addr::UNSPECIFIED),
        SocketAddr::V6(_) => IpAddr::from(Ipv6Addr::UNSPECIFIED),
    };
    let socket = UdpSocket::bind((any, 0)).ok()?;
    socket.connect(destination).ok()?;
    socket.local_addr().ok()
}

fn same_link_paths(
    entries: &[LocalAddress],
    destination: SocketAddr,
) -> Vec<(SocketAddr, SocketAddr)> {
    entries
        .iter()
        .filter_map(|entry| {
            let destination = match destination {
                SocketAddr::V6(peer) if peer.ip().is_unicast_link_local() => {
                    SocketAddrV6::new(*peer.ip(), peer.port(), 0, scope(entry.socket)).into()
                }
                _ => destination,
            };
            lan_peer(entry.socket, entry.prefix, destination).then_some((entry.socket, destination))
        })
        .collect()
}

#[derive(Clone)]
pub struct Invite {
    addresses: Vec<SocketAddr>,
    routed: bool,
    fingerprint: [u8; 32],
    pub token: [u8; 32],
}

impl Invite {
    pub fn encode(&self) -> String {
        let pin = hex(&self.fingerprint);
        let token = hex(&self.token);
        if let [SocketAddr::V4(address)] = self.addresses.as_slice() {
            if !self.routed {
                return format!("speakup:v1:{address}:{pin}:{token}");
            }
        }
        // Scope indices are meaningful only on the machine that assigned them.
        let addresses = self
            .addresses
            .iter()
            .map(|address| address.ip().to_string())
            .collect::<Vec<_>>()
            .join(",");
        let mode = if self.routed { "routed" } else { "local" };
        format!("speakup:v2/{mode}/{addresses}/{pin}/{token}")
    }

    pub fn parse(input: &str) -> Result<Self, String> {
        let input = input.trim();
        let invalid = || "Paste the full invite copied from the speaker laptop.".to_owned();
        let v1: Vec<_> = input.split(':').collect();
        let v2: Vec<_> = input.split('/').collect();
        let (ips, routed, pin, token) = match (v1.as_slice(), v2.as_slice()) {
            (["speakup", "v1", ip, "53772", pin, token], _) => (
                vec![IpAddr::V4(ip.parse().map_err(|_| invalid())?)],
                false,
                *pin,
                *token,
            ),
            (_, ["speakup:v2", mode @ ("local" | "routed"), addresses, pin, token]) => {
                let ips = addresses
                    .split(',')
                    .take(MAX_INVITE_ADDRESSES + 1)
                    .map(str::parse)
                    .collect::<Result<Vec<IpAddr>, _>>()
                    .map_err(|_| invalid())?;
                if ips.is_empty()
                    || ips.len() > MAX_INVITE_ADDRESSES
                    || ips.iter().enumerate().any(|(i, ip)| ips[..i].contains(ip))
                {
                    return Err(invalid());
                }
                (ips, *mode == "routed", *pin, *token)
            }
            _ => return Err(invalid()),
        };
        for ip in &ips {
            if let IpAddr::V4(address) = ip {
                if translation_address(*address) {
                    return Err(format!("{address} is an IPv4 translation address. Update SpeakUp! on the speaker laptop and copy a fresh invite."));
                }
            }
            if !usable_ip(*ip) {
                return Err(format!("The invite contains an unusable address ({ip}). Copy a fresh invite from the speaker laptop."));
            }
        }
        Ok(Self {
            addresses: ips
                .into_iter()
                .map(|ip| SocketAddr::new(ip, PORT))
                .collect(),
            routed,
            fingerprint: decode_hex(pin).ok_or_else(invalid)?,
            token: decode_hex(token).ok_or_else(invalid)?,
        })
    }
}

pub(crate) fn hex(bytes: &[u8]) -> String {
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
        .max_concurrent_uni_streams(2u8.into())
        .stream_receive_window((512u32 * 1024 + 8).into())
        .datagram_receive_buffer_size(Some(16_384))
        .datagram_send_buffer_size(8_192)
        .allow_spin(false);
    Arc::new(config)
}

pub fn host(selector: &str, routed: bool) -> Result<(Vec<Endpoint>, Invite), String> {
    let network = networks()
        .into_iter()
        .find(|network| network.id == selector)
        .ok_or(
            "The selected network interface is no longer available. Refresh the network list.",
        )?;
    let addresses = network.addresses.into_iter().map(|entry| entry.socket);
    make_hosts(addresses, routed)
}

#[cfg(test)]
pub(crate) fn make_host(address: std::net::SocketAddrV4) -> Result<(Endpoint, Invite), String> {
    let (mut endpoints, invite) = make_hosts([address.into()], false)?;
    Ok((endpoints.remove(0), invite))
}

fn make_hosts(
    addresses: impl IntoIterator<Item = SocketAddr>,
    routed: bool,
) -> Result<(Vec<Endpoint>, Invite), String> {
    let certificate =
        rcgen::generate_simple_self_signed(vec![HOST_NAME.into()]).map_err(|e| e.to_string())?;
    let pin = Sha256::digest(certificate.cert.der().as_ref()).into();
    let key = PrivatePkcs8KeyDer::from(certificate.signing_key.serialize_der());
    let mut config =
        quinn::ServerConfig::with_single_cert(vec![certificate.cert.der().clone()], key.into())
            .map_err(|e| e.to_string())?;
    config.transport_config(transport());
    config.migration(false);
    let mut token = [0; 32];
    getrandom::fill(&mut token).map_err(|e| e.to_string())?;
    let mut failures = Vec::new();
    let mut endpoints = Vec::new();
    let mut bound = Vec::new();
    for address in addresses {
        match Endpoint::server(config.clone(), address)
            .and_then(|endpoint| endpoint.local_addr().map(|local| (endpoint, local)))
        {
            Ok((endpoint, local)) => {
                endpoints.push(endpoint);
                bound.push(local);
            }
            Err(error) => failures.push(format!("{address}: {error}")),
        }
    }
    if endpoints.is_empty() {
        return Err(format!(
            "Could not listen on the selected network. Check the interface and firewall. {}",
            failures.join("; ")
        ));
    }
    Ok((
        endpoints,
        Invite {
            addresses: bound,
            routed,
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

const DIRECT_HEAD_START: Duration = Duration::from_millis(150);

#[derive(Debug, PartialEq, Eq)]
struct Path {
    source: SocketAddr,
    destination: SocketAddr,
    delay: Duration,
}

fn connection_paths(
    invite: &Invite,
    entries: &[LocalAddress],
    route: impl Fn(SocketAddr) -> Option<SocketAddr>,
) -> Vec<Path> {
    let mut paths = Vec::new();
    let mut add = |mut source: SocketAddr, destination, delay| {
        // The route probe uses an ephemeral port, interface entries use PORT.
        // Both describe the same path when the IP and scope match.
        source.set_port(0);
        if !paths
            .iter()
            .any(|p: &Path| p.source == source && p.destination == destination)
        {
            paths.push(Path {
                source,
                destination,
                delay,
            });
        }
    };
    let mut delay = Duration::ZERO;
    for &address in &invite.addresses {
        for (source, destination) in same_link_paths(entries, address) {
            add(source, destination, Duration::ZERO);
            delay = DIRECT_HEAD_START;
        }
    }
    if invite.routed {
        for &address in &invite.addresses {
            if !link_local(address.ip()) {
                if let Some(source) = route(address) {
                    add(source, address, delay);
                }
            }
        }
    }
    paths
}

pub async fn connect(invite: &Invite) -> Result<(Endpoint, Connection), String> {
    let mut attempts = tokio::task::JoinSet::new();
    for path in connection_paths(invite, &local_interfaces(), route_source) {
        let pin = invite.fingerprint;
        attempts.spawn(async move {
            if !path.delay.is_zero() {
                tokio::time::sleep(path.delay).await;
            }
            connect_path(pin, path.source, path.destination).await
        });
    }
    if attempts.is_empty() {
        let addresses = invite
            .addresses
            .iter()
            .map(|address| address.ip().to_string())
            .collect::<Vec<_>>()
            .join(", ");
        return Err(if invite.routed {
            format!(
                "No usable route to {addresses}. Check the shared network and copy a fresh invite."
            )
        } else {
            format!("No same-link route to {addresses}. Join the speaker laptop’s network. If the network routes between subnets, ask the host to enable Allow routed connections and copy a fresh invite.")
        });
    }
    let mut failures = Vec::new();
    let mut timed_out = None;
    while let Some(result) = attempts.join_next().await {
        match result {
            Ok(Ok(connection)) => return Ok(connection),
            Ok(Err(error)) if error.starts_with("No reply from ") => {
                timed_out.get_or_insert(error);
            }
            Ok(Err(error)) => {
                if !failures.contains(&error) {
                    failures.push(error);
                }
            }
            Err(error) => failures.push(error.to_string()),
        }
    }
    failures.extend(timed_out);
    Err(failures.join(" "))
}

#[cfg(test)]
pub(crate) async fn connect_from(
    invite: &Invite,
    source: Ipv4Addr,
) -> Result<(Endpoint, Connection), String> {
    connect_path(
        invite.fingerprint,
        SocketAddr::new(source.into(), 0),
        invite.addresses[0],
    )
    .await
}

async fn connect_path(
    fingerprint: [u8; 32],
    mut source: SocketAddr,
    destination: SocketAddr,
) -> Result<(Endpoint, Connection), String> {
    let tls = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_protocol_versions(&[&rustls::version::TLS13])
    .map_err(|e| e.to_string())?
    .dangerous()
    .with_custom_certificate_verifier(Arc::new(PinnedCertificate(fingerprint)))
    .with_no_client_auth();
    let crypto =
        quinn::crypto::rustls::QuicClientConfig::try_from(tls).map_err(|e| e.to_string())?;
    let mut config = quinn::ClientConfig::new(Arc::new(crypto));
    config.transport_config(transport());
    source.set_port(0);
    let runtime = quinn::default_runtime().ok_or("No async runtime available for pairing.")?;
    // Quinn's client helper requests a dual-stack socket. Windows rejects
    // binding one to a specific IPv6 address, so bind directly by family.
    let mut endpoint = UdpSocket::bind(source)
        .and_then(|socket| Endpoint::new(quinn::EndpointConfig::default(), None, socket, runtime))
        .map_err(|e| {
            format!("Could not use the local address {source} to reach {destination}. {e}")
        })?;
    endpoint.set_default_client_config(config);
    let connection = endpoint
        .connect(destination, HOST_NAME)
        .map_err(|e| format!("Could not connect to {destination}. {e}"))?;
    let no_reply = || {
        format!(
        "No reply from {destination} over UDP. Allow SpeakUp! through the firewall and check macOS Local Network permission. Wi-Fi client isolation can also block this connection."
    )
    };
    let connection = match tokio::time::timeout(Duration::from_secs(5), connection).await {
        Err(_) | Ok(Err(quinn::ConnectionError::TimedOut)) => return Err(no_reply()),
        Ok(Err(quinn::ConnectionError::ConnectionClosed(close)))
            if close.error_code == quinn::TransportErrorCode::CONNECTION_REFUSED =>
        {
            return Err(format!("The speaker laptop refused the connection at {destination}. Check its routed connections setting and try again."));
        }
        Ok(Err(error)) => return Err(format!("Could not establish a secure connection to {destination}. Copy a fresh invite. {error}")),
        Ok(Ok(connection)) => connection,
    };
    Ok((endpoint, connection))
}

#[derive(Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
pub enum CameraMode {
    Desktop,
    Mobile,
}

#[derive(Deserialize, Serialize)]
pub struct Request {
    // Only send the Ethernet-specific reply to peers that understand it.
    #[serde(default)]
    pub ethernet_hint: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub camera: Option<CameraMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routing: Option<u8>,
    pub token: [u8; 32],
    pub name: String,
}

#[derive(Deserialize, Serialize)]
pub enum Reply {
    PairedEthernet(String),
    Paired(String),
    CameraPaired(String, bool),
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
    use std::net::SocketAddrV4;

    fn v4(ip: [u8; 4]) -> SocketAddr {
        SocketAddr::new(IpAddr::from(ip), PORT)
    }

    fn entry(name: &str, socket: SocketAddr, prefix: u8) -> LocalAddress {
        LocalAddress {
            id: name.into(),
            name: name.into(),
            socket,
            prefix,
        }
    }

    #[test]
    fn direct_paths_win_even_when_an_off_link_address_comes_first() {
        let source = v4([10, 0, 0, 2]);
        let direct = v4([10, 0, 0, 3]);
        let routed = v4([10, 1, 0, 4]);
        let invite = Invite {
            addresses: vec![routed, direct],
            routed: true,
            fingerprint: [7; 32],
            token: [8; 32],
        };
        let entries = [entry("Wi-Fi", source, 24), entry("Wi-Fi", source, 24)];
        let probe = |_| Some(SocketAddr::new(source.ip(), 49500));
        let paths = connection_paths(&invite, &entries, probe);
        assert_eq!(paths.len(), 2);
        assert_eq!(paths[0].destination, direct);
        assert_eq!(paths[0].delay, Duration::ZERO);
        assert_eq!(paths[1].destination, routed);
        assert_eq!(paths[1].delay, DIRECT_HEAD_START);

        let paths = connection_paths(&invite, &[], probe);
        assert_eq!(paths.len(), 2);
        assert!(paths.iter().all(|p| p.delay.is_zero()));
        assert!(connection_paths(&invite, &[], |_| None).is_empty());
    }

    #[test]
    fn only_explicitly_routed_non_link_local_addresses_can_use_fallback() {
        let mut invite = Invite {
            addresses: vec![v4([10, 2, 0, 1])],
            routed: false,
            fingerprint: [7; 32],
            token: [8; 32],
        };
        let no_probe = |_| panic!("restricted invite triggered a route probe");
        assert!(connection_paths(&invite, &[], no_probe).is_empty());
        invite.routed = true;
        invite.addresses = vec![v4([169, 254, 0, 1]), "[fe80::1]:53772".parse().unwrap()];
        assert!(connection_paths(&invite, &[], no_probe).is_empty());
    }

    #[test]
    fn accepts_lan_addresses_and_rejects_off_link_public_peers() {
        let ip = v4;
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
    fn ipv6_only_wifi_outranks_vm_bridges_and_drops_translation_addresses() {
        let wifi = "[fe80::a%11]:53772".parse().unwrap();
        let entries = vec![
            entry("bridge100", v4([172, 16, 155, 1]), 24),
            entry("en0", v4([192, 0, 0, 2]), 32),
            entry("en0", wifi, 64),
        ];
        let choices = host_choices(entries, &[]);
        assert_eq!(choices[0].name, "en0");
        assert_eq!(choices[0].display_address(), "fe80::a%11");
        assert_eq!(choices[0].addresses.len(), 1);
        assert_eq!(choices[1].name, "bridge100");
    }

    #[test]
    fn link_local_invites_use_the_senders_scope() {
        let host = "[fe80::b%11]:53772".parse().unwrap();
        let sender = "[fe80::a%25]:53772".parse().unwrap();
        let invite = Invite {
            addresses: vec![host],
            routed: false,
            fingerprint: [7; 32],
            token: [8; 32],
        };
        let encoded = invite.encode();
        assert!(!encoded.contains('%'));
        let parsed = Invite::parse(&encoded).unwrap();
        let remote = "[fe80::b%25]:53772".parse().unwrap();
        assert_eq!(
            same_link_paths(&[entry("Wi-Fi", sender, 64)], parsed.addresses[0]),
            vec![(sender, remote)]
        );
        assert!(!lan_peer(sender, 64, host));
        assert_eq!(
            normalize_v6("fe80:b::b".parse().unwrap()),
            "fe80::b".parse::<Ipv6Addr>().unwrap()
        );
    }

    #[test]
    fn dual_stack_invite_round_trips_with_routed_consent() {
        let addresses = vec![v4([10, 0, 0, 1]), "[fd00::a]:53772".parse().unwrap()];
        let invite = Invite {
            addresses: addresses.clone(),
            routed: true,
            fingerprint: [7; 32],
            token: [8; 32],
        };
        let parsed = Invite::parse(&invite.encode()).unwrap();
        assert_eq!(parsed.addresses, addresses);
        assert!(parsed.routed);
        assert_eq!(parsed.fingerprint, invite.fingerprint);
        assert_eq!(parsed.token, invite.token);
    }

    #[test]
    fn physical_networks_are_listed_before_virtual_adapters() {
        let entry = |name: &str, ip: [u8; 4], prefix| entry(name, v4(ip), prefix);
        let names = |entries, route: [u8; 4]| {
            host_choices(entries, &[v4(route)])
                .into_iter()
                .map(|choice| choice.name)
                .collect::<Vec<_>>()
        };
        let windows = vec![
            entry("Ethernet", [169, 254, 7, 7], 16),
            entry("VMware Network Adapter VMnet8", [192, 168, 80, 1], 24),
            entry("vEthernet (WSL)", [172, 29, 0, 1], 20),
            entry("Wi-Fi", [192, 168, 1, 20], 24),
        ];
        assert_eq!(
            names(windows, [192, 168, 1, 20])[..2],
            ["Wi-Fi", "Ethernet"]
        );
        // A VPN can own the default route without being the shared network.
        let vpn = vec![
            entry("utun4", [10, 8, 0, 2], 24),
            entry("bridge0", [169, 254, 3, 3], 16),
            entry("en0", [192, 168, 1, 20], 24),
        ];
        assert_eq!(names(vpn, [10, 8, 0, 2]), ["en0", "bridge0", "utun4"]);
        // A Hyper-V external switch is the real network when it is all there is.
        let hyper_v = vec![
            entry("vEthernet (Default Switch)", [172, 20, 0, 1], 20),
            entry("vEthernet (External)", [192, 168, 1, 30], 24),
        ];
        assert_eq!(names(hyper_v, [192, 168, 1, 30])[0], "vEthernet (External)");
        for name in [
            "ppp0",
            "ipsec0",
            "vEthernet (Default Switch)",
            "OpenVPN TAP-Windows6",
            "NordLynx",
        ] {
            assert!(is_virtual(name), "{name}");
        }
        for name in [
            "en0",
            "bridge0",
            "Wi-Fi",
            "Ethernet 2",
            "vEthernet (External)",
        ] {
            assert!(!is_virtual(name), "{name}");
        }
    }

    #[test]
    fn invite_rejects_wrong_shape_and_non_local_destination_types() {
        let pin = hex(&[7; 32]);
        let token = hex(&[8; 32]);
        let encoded = format!("speakup:v1:169.254.12.4:53772:{pin}:{token}");
        assert_eq!(Invite::parse(&encoded).unwrap().encode(), encoded);
        assert!(Invite::parse(&encoded.replace("169.254.12.4", "127.0.0.1")).is_err());
        let clat = Invite::parse(&encoded.replace("169.254.12.4", "192.0.0.2"))
            .err()
            .unwrap();
        assert!(clat.contains("IPv4 translation address"));
        assert!(clat.contains("Update SpeakUp!"));
        assert!(Invite::parse(&encoded.replace("53772", "80")).is_err());
        assert!(Invite::parse(&encoded.replace(&pin, "é")).is_err());
    }

    #[tokio::test]
    async fn occupied_listener_does_not_disable_available_addresses() {
        let occupied = UdpSocket::bind("127.0.0.1:0").unwrap();
        let (endpoints, invite) = make_hosts(
            [occupied.local_addr().unwrap(), "[::1]:0".parse().unwrap()],
            false,
        )
        .unwrap();
        assert_eq!(endpoints.len(), 1);
        assert_eq!(invite.addresses.len(), 1);
        assert!(invite.addresses[0].is_ipv6());
    }

    #[tokio::test]
    async fn dual_stack_listeners_share_the_session_certificate() {
        let (endpoints, invite) = make_hosts(
            ["127.0.0.1:0".parse().unwrap(), "[::1]:0".parse().unwrap()],
            false,
        )
        .unwrap();
        for (endpoint, destination) in endpoints.into_iter().zip(invite.addresses) {
            let server = tokio::spawn(async move {
                let connection = endpoint.accept().await.unwrap().await.unwrap();
                (endpoint, connection)
            });
            let (_endpoint, client) = connect_path(invite.fingerprint, destination, destination)
                .await
                .unwrap();
            let (_endpoint, host) = server.await.unwrap();
            assert_eq!(client.remote_address(), destination);
            assert_eq!(host.remote_address().ip(), destination.ip());
        }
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
                ethernet_hint: false,
                routing: None,
                camera: None,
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
