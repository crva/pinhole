//! P2P port forwarding over iroh (QUIC + hole punching).
//!
//! The host exposes a local TCP or UDP port, or both on the same port number; the joiner
//! gets the same port on its own localhost. TCP connections map to QUIC bidirectional streams, UDP packets map to
//! QUIC datagrams prefixed with a flow id (one flow per local UDP client) and split
//! into fragments when bigger than a datagram.
//!
//! Direct-only policy: the relay is only used for rendezvous (QUIC handshake and
//! hole punching coordination) and for the joiner's proof of the code, which reveals
//! nothing about it (see `join_proof`). No other application byte is exchanged until a
//! direct path is selected, and a connection is closed as soon as iroh selects a relay
//! path. The access token itself never leaves either computer.

use std::{
    collections::{HashMap, HashSet},
    future::Future,
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use bytes::Bytes;
use iroh::{
    Endpoint, EndpointAddr, EndpointId, RelayMode, RelayUrl, SecretKey, TransportAddr,
    endpoint::{
        Builder, ConnectError, ConnectingError, Connection, ConnectionError, IncomingAddr, PortmapperConfig,
        QuicTransportConfig, RecvStream, SendStream, TransportErrorCode, VarInt, default_relay_mode, presets,
    },
};
use n0_future::StreamExt;
use serde::{Deserialize, Serialize};
use socket2::{Domain, Socket, Type};
use subtle::ConstantTimeEq;
use tokio::{
    io::AsyncWriteExt,
    net::{TcpListener, TcpStream, UdpSocket},
    sync::{Semaphore, mpsc},
};
use tokio_util::sync::CancellationToken;

/// v2: UDP packets bigger than a datagram are split into fragments.
/// v3: the joiner proves it has the code as soon as it connects (see `join_proof`).
const ALPN: &[u8] = b"pinhole/tunnel/3";
const TICKET_PREFIX: &str = "ph1_";
/// A real code is ~150 characters; anything much longer is not one.
const MAX_TICKET_LEN: usize = 2048;
const TOKEN_LEN: usize = 16;
const PROOF_LEN: usize = 32;
/// TLS exporter label for the connection secret the proof is bound to.
const PROOF_LABEL: &[u8] = b"pinhole join proof";
/// BLAKE3 key derivation context: turns the token into the proof's key.
const PROOF_CONTEXT: &str = "pinhole 2026-12-14 join proof";
/// How long the host gets to come online with a relay before sharing fails.
const ONLINE_TIMEOUT: Duration = Duration::from_secs(10);
/// How long the joiner waits for the host to answer through the relay.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// How long hole punching gets before we give up.
const DIRECT_TIMEOUT: Duration = Duration::from_secs(20);
/// From a connection's first packet: time to finish the QUIC handshake and send the
/// proof of the code. A sender without the code holds a setup slot this long at most.
const PROOF_TIMEOUT: Duration = Duration::from_secs(5);
/// The host's answer (place or share full), once the direct path is up.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// The joiner's first byte on a new TCP stream.
const STREAM_HELLO_TIMEOUT: Duration = Duration::from_secs(10);
/// After a drop, how long the joiner keeps trying to get back in before giving up.
const RECONNECT_FOR: Duration = Duration::from_secs(300);
/// Pause before the first reconnection attempt, doubled after each failed one.
const RECONNECT_DELAY: Duration = Duration::from_secs(2);
const RECONNECT_DELAY_MAX: Duration = Duration::from_secs(30);
/// Pause after a failed local `accept` (e.g. out of file descriptors) instead of spinning.
const ACCEPT_ERROR_PAUSE: Duration = Duration::from_millis(100);
/// Highest joiner limit a share can be given (the user picks 1 by default).
/// Mirrored by `MAX_LIMIT` in src/components/ShareForm.tsx.
pub const MAX_PEERS: usize = 16;
/// Connections still in hole punching / token check, per share, at most one per source
/// (see `Source`).
const MAX_PENDING: usize = 8;
/// Concurrent TCP connections per peer (enforced by QUIC on the host, by a semaphore on the joiner).
const MAX_TCP_STREAMS: u32 = 128;
/// Concurrent UDP flows (local clients) per peer.
const MAX_UDP_FLOWS: usize = 64;
/// A UDP flow with no packet in either direction for this long is forgotten.
const UDP_FLOW_IDLE: Duration = Duration::from_secs(120);
/// Packets waiting to be written to a host-side UDP flow socket.
const UDP_FLOW_QUEUE: usize = 64;
/// Largest UDP payload; smaller buffers would truncate (or fail, on Windows).
const UDP_BUF_LEN: usize = 65536;
/// Datagram header: flow id (u32), packet number (u16), fragment index, fragment count.
const FRAME_HEADER_LEN: usize = 8;
/// Fragments per UDP packet: 64 × ~1150 bytes covers the largest UDP payload.
const MAX_FRAGMENTS: usize = 64;
/// Fragmented packets being put back together at once, per connection side.
const MAX_REASSEMBLING: usize = 64;
/// A packet still missing fragments after this long is dropped (one was lost).
const REASSEMBLY_TIMEOUT: Duration = Duration::from_secs(2);

const CLOSE_SETUP_FAILED: u32 = 1;
const CLOSE_RELAY_PATH: u32 = 2;
const CLOSE_BUSY: u32 = 3;
const CLOSE_REPLACED: u32 = 4;
const CLOSE_WRONG_CODE: u32 = 5;
/// The host removed this joiner: don't reconnect on your own.
const CLOSE_KICKED: u32 = 6;
/// The host banned this joiner's key: refused until the share stops.
const CLOSE_BANNED: u32 = 7;

/// Token check answers: accepted, or valid code but no place left.
const ACK_OK: u8 = 1;
const ACK_FULL: u8 = 0;

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Proto {
    Tcp,
    Udp,
    /// TCP and UDP on the same port number, over one connection: TCP uses streams and
    /// UDP datagrams, so the two never mix. Must stay last: share codes store the
    /// variant's index, and older codes must decode the same.
    Both,
}

#[derive(Serialize, Clone, Copy, Debug)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Share,
    Join,
}

/// Where a tunnel stands (the UI translates it).
#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    /// Host: no joiner connected.
    Waiting,
    /// Joiner: first connection attempt.
    Connecting,
    Connected,
    /// Joiner: the connection dropped, trying again for up to `RECONNECT_FOR`.
    Reconnecting,
    /// Joiner: gave up for good; the tunnel stays listed until stopped.
    Failed,
}

/// What went wrong, as a kind the UI translates.
#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ErrorKind {
    // Refused before the tunnel starts (returned by `share` / `join`).
    InvalidPort,
    InvalidLimit,
    InvalidCode,
    InvalidRelay,
    /// This share is already joined from here, and still connected or trying to.
    AlreadyJoined,
    PortInUse,
    PortDenied,
    /// The code leads to addresses other than n0's relays or the joiner's own (`detail`:
    /// one per line). Joining goes on once the user confirms them.
    UnknownRelay,
    RelayUnreachable,
    Network,
    // A connection attempt that failed (joiner: why it gave up or retries; host: the last attempt).
    NoDirect,
    Unreachable,
    WrongCode,
    Full,
    /// The host refused to start the connection: its setup slots were taken. Retried.
    Busy,
    Timeout,
    Closed,
    RelayPath,
    /// Joiner: the host removed us; joining again works.
    Kicked,
    /// Joiner: the host banned us from this share.
    Banned,
}

impl ErrorKind {
    /// The host said no: trying again can't help.
    fn is_final(self) -> bool {
        matches!(
            self,
            ErrorKind::WrongCode | ErrorKind::Full | ErrorKind::Kicked | ErrorKind::Banned
        )
    }
}

/// A user-facing error: its kind (the UI translates it), plus technical detail (English)
/// or the value at fault.
/// Never carries text chosen by the other side.
#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
pub struct Problem {
    pub kind: ErrorKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl Problem {
    fn new(kind: ErrorKind) -> Self {
        Self { kind, detail: None }
    }

    fn with(kind: ErrorKind, detail: impl ToString) -> Self {
        Self {
            kind,
            detail: Some(detail.to_string()),
        }
    }
}

/// What the share code contains: how to reach the host, and the secret it expects.
#[derive(Serialize, Deserialize, Debug, PartialEq)]
struct Ticket {
    addr: EndpointAddr,
    proto: Proto,
    port: u16,
    token: [u8; TOKEN_LEN],
}

impl Ticket {
    fn encode(&self) -> String {
        let bytes = postcard::to_stdvec(self).expect("a ticket always serializes");
        format!("{TICKET_PREFIX}{}", URL_SAFE_NO_PAD.encode(bytes))
    }

    fn decode(s: &str) -> Result<Self, Problem> {
        let invalid = || Problem::new(ErrorKind::InvalidCode);
        let s = s.trim();
        if s.len() > MAX_TICKET_LEN {
            return Err(invalid());
        }
        let body = s.strip_prefix(TICKET_PREFIX).ok_or_else(invalid)?;
        let bytes = URL_SAFE_NO_PAD.decode(body).map_err(|_| invalid())?;
        let ticket: Ticket = postcard::from_bytes(&bytes).map_err(|_| invalid())?;
        if ticket.port == 0 {
            return Err(invalid());
        }
        Ok(ticket)
    }
}

/// What a code would make the joiner contact, besides n0's relays and the `trusted`
/// ones: a relay the host chose in its settings, or anything put in a hand-made code,
/// such as a device on the joiner's network. A code made by Pinhole holds a relay URL
/// only; IP addresses are listed too, and can't be trusted for good.
fn unknown_addresses(addr: &EndpointAddr, trusted: &[RelayUrl]) -> Vec<String> {
    let n0: Vec<RelayUrl> = default_relay_mode().relay_map().urls();
    addr.addrs
        .iter()
        .filter_map(|a| match a {
            TransportAddr::Relay(url) if n0.contains(url) || trusted.contains(url) => None,
            TransportAddr::Relay(url) => Some(url.to_string()),
            TransportAddr::Ip(ip) => Some(ip.to_string()),
            // Pinhole's endpoints have no custom transport: nothing would be contacted.
            _ => None,
        })
        .collect()
}

/// The address put in the share code: the relay URL alone, so the code doesn't reveal
/// the host's LAN and public IPs to whoever sees it. Direct addresses are exchanged over
/// the (encrypted) connection during hole punching. `share` refuses to go on without a relay.
fn ticket_addr(addr: EndpointAddr) -> EndpointAddr {
    EndpointAddr::from_parts(addr.id, addr.addrs.into_iter().filter(TransportAddr::is_relay))
}

fn check_port(port: u16) -> Result<(), Problem> {
    if port == 0 {
        return Err(Problem::with(ErrorKind::InvalidPort, port));
    }
    Ok(())
}

/// What happened to a host's joiners, as it happens (see `PeerHook`).
#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PeerEventKind {
    /// A joiner took a place (not when one takes its own place back after a drop).
    Joined,
    /// A joiner's place was freed, other than by the host removing it.
    Left,
    /// A joiner had the right code but the share was full.
    Refused,
}

#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
pub struct PeerEvent {
    pub kind: PeerEventKind,
    /// The joiner's key, as in `ConnInfo::remote_id`.
    pub peer: String,
}

/// Host: called on each `PeerEvent`, from the tunnel's tasks. Must not block.
pub type PeerHook = Arc<dyn Fn(PeerEvent) + Send + Sync>;

#[derive(Serialize)]
pub struct TunnelInfo {
    pub id: u32,
    pub role: Role,
    pub proto: Proto,
    pub port: u16,
    pub ticket: Option<String>,
    pub phase: Phase,
    /// Joiner: why it gave up (failed) or the last failed attempt (reconnecting).
    /// Host: why the last connection attempt failed, if any.
    pub problem: Option<Problem>,
    pub peers: usize,
    /// Host: how many joiners may be connected at once.
    pub max_peers: Option<usize>,
    /// Host: joiners who had the right code but were turned away because the share
    /// was full. Unexpected ones mean the code reached someone else.
    pub refused: u32,
    /// "direct", "relay" or "none"
    pub path: &'static str,
    pub rtt_ms: Option<u64>,
    /// Our own home relay (used for rendezvous only).
    pub home_relay: Option<String>,
    /// Cumulative QUIC/UDP traffic of the tunnel, closed connections included.
    pub traffic: Traffic,
    pub uptime_secs: u64,
    pub connections: Vec<ConnInfo>,
}

/// Cumulative UDP-level counters (what actually goes over the network).
#[derive(Serialize, Default, Clone, Copy)]
pub struct Traffic {
    pub tx_bytes: u64,
    pub rx_bytes: u64,
    pub tx_packets: u64,
    pub rx_packets: u64,
}

impl Traffic {
    fn of(conn: &Connection) -> Self {
        let stats = conn.stats();
        Self {
            tx_bytes: stats.udp_tx.bytes,
            rx_bytes: stats.udp_rx.bytes,
            tx_packets: stats.udp_tx.datagrams,
            rx_packets: stats.udp_rx.datagrams,
        }
    }

    fn add(&mut self, other: Traffic) {
        self.tx_bytes += other.tx_bytes;
        self.rx_bytes += other.rx_bytes;
        self.tx_packets += other.tx_packets;
        self.rx_packets += other.rx_packets;
    }
}

/// One peer connected to this tunnel (a joiner for the host, the host for a joiner).
#[derive(Serialize)]
pub struct ConnInfo {
    /// The peer's full key: the UI shows its start, and passes it whole to `disconnect`.
    pub remote_id: String,
    /// "direct" or "relay"
    pub path: &'static str,
    pub rtt_ms: Option<u64>,
    /// Peer address on the direct path.
    pub direct_addr: Option<String>,
    /// Relay through which the peer was reached for rendezvous.
    pub relay: Option<String>,
    /// Bytes that went through the relay path (handshake + hole punching only).
    pub relay_bytes: u64,
    pub traffic: Traffic,
}

impl ConnInfo {
    fn of(conn: &Connection, traffic: Traffic) -> Self {
        let mut info = ConnInfo {
            remote_id: conn.remote_id().to_string(),
            path: "relay",
            rtt_ms: None,
            direct_addr: None,
            relay: None,
            relay_bytes: 0,
            traffic,
        };
        let paths = conn.paths();
        for p in paths.iter() {
            let stats = p.stats();
            match p.remote_addr() {
                TransportAddr::Relay(url) => {
                    info.relay = Some(url.to_string());
                    info.relay_bytes += stats.udp_tx.bytes + stats.udp_rx.bytes;
                }
                TransportAddr::Ip(addr) if p.is_selected() => info.direct_addr = Some(addr.to_string()),
                _ => {}
            }
            if p.is_selected() {
                info.path = if p.is_ip() { "direct" } else { "relay" };
                info.rtt_ms = Some(stats.rtt.as_millis() as u64);
            }
        }
        info
    }
}

/// Locks a mutex, ignoring poisoning: the state behind it stays usable even if a
/// task panicked while holding it.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

struct Shared {
    conns: Mutex<Vec<Connection>>,
    /// Joiner only: the host derives its phase from its peers.
    phase: Mutex<Phase>,
    /// See `TunnelInfo::problem`.
    problem: Mutex<Option<Problem>>,
    /// Traffic of connections that already closed.
    closed_traffic: Mutex<Traffic>,
    /// Host: valid-code joiners refused because the share was full.
    refused: Mutex<u32>,
    started: Instant,
}

impl Shared {
    fn new(phase: Phase) -> Self {
        Self {
            conns: Mutex::default(),
            phase: Mutex::new(phase),
            problem: Mutex::default(),
            closed_traffic: Mutex::default(),
            refused: Mutex::default(),
            started: Instant::now(),
        }
    }

    fn update(&self, phase: Phase, problem: Option<Problem>) {
        *lock(&self.phase) = phase;
        *lock(&self.problem) = problem;
    }

    fn add_conn(&self, conn: Connection) {
        lock(&self.conns).push(conn);
    }
}

pub struct Tunnel {
    role: Role,
    proto: Proto,
    port: u16,
    max_peers: Option<usize>,
    ticket: Option<String>,
    endpoint: Endpoint,
    shared: Arc<Shared>,
    cancel: CancellationToken,
    /// Host only.
    peers: Option<Arc<Peers>>,
    /// Joiner only.
    host: Option<EndpointId>,
}

impl Tunnel {
    /// Host: disconnects the joiner whose key is `peer` (as in `ConnInfo::remote_id`).
    /// `ban`: also refuse that key until the share stops. Nothing happens for a joiner's
    /// tunnel or a malformed key.
    pub fn disconnect(&self, peer: &str, ban: bool) {
        if let (Some(peers), Ok(id)) = (&self.peers, peer.parse::<EndpointId>()) {
            peers.disconnect(id, ban);
        }
    }

    /// Joiner: the host's key, while this tunnel is connected or trying to be.
    pub fn host(&self) -> Option<EndpointId> {
        self.host.filter(|_| *lock(&self.shared.phase) != Phase::Failed)
    }

    pub fn info(&self, id: u32) -> TunnelInfo {
        let mut conns = lock(&self.shared.conns);
        let mut closed_traffic = lock(&self.shared.closed_traffic);
        conns.retain(|c| {
            let open = c.close_reason().is_none();
            if !open {
                closed_traffic.add(Traffic::of(c));
            }
            open
        });

        let mut traffic = *closed_traffic;
        let connections: Vec<ConnInfo> = conns
            .iter()
            .map(|c| {
                let t = Traffic::of(c);
                traffic.add(t);
                ConnInfo::of(c, t)
            })
            .collect();

        let path = if connections.iter().any(|c| c.path == "direct") {
            "direct"
        } else if connections.is_empty() {
            "none"
        } else {
            "relay"
        };
        let rtt_ms = connections.iter().filter_map(|c| c.rtt_ms).min();

        let peers = conns.len();
        let phase = match self.role {
            Role::Share if peers > 0 => Phase::Connected,
            Role::Share => Phase::Waiting,
            Role::Join => *lock(&self.shared.phase),
        };

        TunnelInfo {
            id,
            role: self.role,
            proto: self.proto,
            port: self.port,
            ticket: self.ticket.clone(),
            phase,
            problem: lock(&self.shared.problem).clone(),
            peers,
            max_peers: self.max_peers,
            refused: *lock(&self.shared.refused),
            path,
            rtt_ms,
            home_relay: self.endpoint.addr().relay_urls().next().map(|u| u.to_string()),
            traffic,
            uptime_secs: self.shared.started.elapsed().as_secs(),
            connections,
        }
    }

    /// Stops every task of the tunnel (they all run under `cancel`), which closes the
    /// local sockets, then closes the QUIC connections.
    pub async fn stop(self) {
        self.cancel.cancel();
        self.endpoint.close().await;
    }
}

/// Spawns a task that is dropped as soon as the tunnel stops.
fn spawn_cancellable(cancel: &CancellationToken, fut: impl Future<Output = ()> + Send + 'static) {
    let cancel = cancel.clone();
    tokio::spawn(async move {
        tokio::select! {
            _ = cancel.cancelled() => {}
            _ = fut => {}
        }
    });
}

// ---------------------------------------------------------------------------
// Host side
// ---------------------------------------------------------------------------

/// Expose `localhost:port` to anyone holding the returned ticket.
/// `relay`: the relay used for the introduction, n0's public ones when `None`.
/// `max_peers`: how many joiners may be connected at once (1 to `MAX_PEERS`).
/// `on_peer`: told when joiners come, go or are refused.
pub async fn share(
    proto: Proto,
    port: u16,
    max_peers: usize,
    relay: Option<RelayUrl>,
    on_peer: PeerHook,
) -> Result<Tunnel, Problem> {
    check_port(port)?;
    if !(1..=MAX_PEERS).contains(&max_peers) {
        return Err(Problem::with(ErrorKind::InvalidLimit, format!("1 to {MAX_PEERS}")));
    }
    let mode = relay_mode(relay.clone());
    let endpoint = endpoint_builder(relay.clone())
        .alpns(vec![ALPN.to_vec()])
        .bind()
        .await
        .map_err(|e| Problem::with(ErrorKind::Network, e))?;
    // Wait for a relay/home address so the ticket is reachable from anywhere.
    let _ = tokio::time::timeout(ONLINE_TIMEOUT, endpoint.online()).await;
    // Without a relay the code would have to carry the host's IP addresses instead.
    if endpoint.addr().relay_urls().next().is_none() {
        endpoint.close().await;
        return Err(Problem {
            kind: ErrorKind::RelayUnreachable,
            detail: relay.map(|u| u.to_string()),
        });
    }
    let addr = ticket_addr(endpoint.addr());
    // The code can't change, so the host must stay on the relay it names: iroh would
    // otherwise move to another one it measures faster (e.g. after a network change),
    // and joiners, who have no other way to find the host, couldn't reach it any more.
    // The host still reaches joiners on their own relays: iroh dials any relay a peer uses.
    for url in relays_to_drop(&mode, &addr) {
        endpoint.remove_relay(&url).await;
    }
    Ok(start_share(endpoint, addr, proto, port, max_peers, on_peer))
}

/// The relays of `mode` that the code (`addr`) doesn't name.
fn relays_to_drop(mode: &RelayMode, addr: &EndpointAddr) -> Vec<RelayUrl> {
    let urls: Vec<RelayUrl> = mode.relay_map().urls();
    urls.into_iter()
        .filter(|url| !addr.relay_urls().any(|r| r == url))
        .collect()
}

fn start_share(
    endpoint: Endpoint,
    addr: EndpointAddr,
    proto: Proto,
    port: u16,
    max_peers: usize,
    on_peer: PeerHook,
) -> Tunnel {
    let token: [u8; TOKEN_LEN] = rand::random();
    let ticket = Ticket {
        addr,
        proto,
        port,
        token,
    }
    .encode();

    let shared = Arc::new(Shared::new(Phase::Waiting));
    let cancel = CancellationToken::new();
    let peers = Arc::new(Peers {
        max: max_peers,
        state: Mutex::default(),
        on_peer,
    });
    let service = Arc::new(Service {
        port,
        v6: AtomicBool::new(false),
    });
    let host = Host {
        shared: shared.clone(),
        cancel: cancel.clone(),
        proto,
        service,
        token,
        peers: peers.clone(),
    };
    spawn_cancellable(&cancel, accept_loop(endpoint.clone(), host));

    Tunnel {
        role: Role::Share,
        proto,
        port,
        max_peers: Some(max_peers),
        ticket: Some(ticket),
        endpoint,
        shared,
        cancel,
        peers: Some(peers),
        host: None,
    }
}

#[derive(Clone)]
struct Host {
    shared: Arc<Shared>,
    cancel: CancellationToken,
    proto: Proto,
    service: Arc<Service>,
    token: [u8; TOKEN_LEN],
    peers: Arc<Peers>,
}

/// The shared local service. TCP tries IPv4 loopback, then IPv6 for services bound to
/// `::1` only (`localhost` resolves there first on many systems), and remembers which
/// one answered. UDP can't tell, so it uses IPv4 loopback only.
struct Service {
    port: u16,
    v6: AtomicBool,
}

impl Service {
    async fn connect_tcp(&self) -> io::Result<TcpStream> {
        let v6 = self.v6.load(Ordering::Relaxed);
        let loopback = |v6: bool| -> IpAddr {
            if v6 {
                Ipv6Addr::LOCALHOST.into()
            } else {
                Ipv4Addr::LOCALHOST.into()
            }
        };
        if let Ok(tcp) = TcpStream::connect((loopback(v6), self.port)).await {
            return Ok(tcp);
        }
        let tcp = TcpStream::connect((loopback(!v6), self.port)).await?;
        self.v6.store(!v6, Ordering::Relaxed);
        Ok(tcp)
    }
}

/// Connected joiners, one place per identity: a joiner that reconnects (same key,
/// e.g. after a Wi-Fi drop) takes back its own place instead of needing a free one.
struct Peers {
    max: usize,
    state: Mutex<PeersState>,
    on_peer: PeerHook,
}

#[derive(Default)]
struct PeersState {
    conns: HashMap<EndpointId, Connection>,
    /// Refused until the share stops. Joining again keeps the same key (`joiner_key`).
    banned: HashSet<EndpointId>,
}

/// The answer to a joiner with the right code.
#[derive(Debug, PartialEq, Eq)]
enum Admission {
    Admitted,
    Full,
    Banned,
}

impl Peers {
    /// Takes a place for `conn`, unless the share is full or its key banned.
    fn admit(&self, conn: &Connection) -> Admission {
        let id = conn.remote_id();
        let (admission, event) = {
            let mut state = lock(&self.state);
            if state.banned.contains(&id) {
                return Admission::Banned;
            }
            if let Some(old) = state.conns.remove(&id) {
                // Its own place back (e.g. after a Wi-Fi drop): not news for the host.
                old.close(CLOSE_REPLACED.into(), b"reconnected");
                state.conns.insert(id, conn.clone());
                (Admission::Admitted, None)
            } else if state.conns.len() >= self.max {
                (Admission::Full, Some(PeerEventKind::Refused))
            } else {
                state.conns.insert(id, conn.clone());
                (Admission::Admitted, Some(PeerEventKind::Joined))
            }
        };
        if let Some(kind) = event {
            self.notify(kind, id);
        }
        admission
    }

    /// Frees `conn`'s place, unless a reconnection already took it over (or it had none).
    fn leave(&self, conn: &Connection) {
        let id = conn.remote_id();
        let freed = {
            let conns = &mut lock(&self.state).conns;
            let own = conns.get(&id).is_some_and(|c| c.stable_id() == conn.stable_id());
            own && conns.remove(&id).is_some()
        };
        if freed {
            self.notify(PeerEventKind::Left, id);
        }
    }

    /// Called without holding `state`, so the hook can't deadlock against `Peers`.
    fn notify(&self, kind: PeerEventKind, id: EndpointId) {
        (self.on_peer)(PeerEvent {
            kind,
            peer: id.to_string(),
        });
    }

    fn is_banned(&self, id: &EndpointId) -> bool {
        lock(&self.state).banned.contains(id)
    }

    fn disconnect(&self, id: EndpointId, ban: bool) {
        let mut state = lock(&self.state);
        if ban {
            state.banned.insert(id);
        }
        if let Some(conn) = state.conns.remove(&id) {
            if ban {
                conn.close(CLOSE_BANNED.into(), b"banned by the host");
            } else {
                conn.close(CLOSE_KICKED.into(), b"removed by the host");
            }
        }
    }
}

/// Where a connection in setup comes from: one source holds at most one setup slot, so
/// a single address can't take them all and lock joiners out.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Source {
    /// Direct: the sender's IP, whatever the port. IPv6 by /64, the block a single home
    /// or server usually gets.
    Ip(IpAddr),
    /// Through a relay: the sender's key, which the relay checked. Joiners always arrive
    /// this way first (the code holds no IP), and joiners on the same relay stay apart.
    /// Keys are free to make, and our ID shows in any direct handshake: what limits a
    /// flood through the relay is `PROOF_TIMEOUT`.
    Relayed(EndpointId),
    Other,
}

impl Source {
    fn of(addr: &IncomingAddr) -> Self {
        match addr {
            IncomingAddr::Ip(a) => Source::Ip(match a.ip().to_canonical() {
                IpAddr::V6(ip) => IpAddr::V6(Ipv6Addr::from_bits(ip.to_bits() & !u128::from(u64::MAX))),
                ip => ip,
            }),
            IncomingAddr::Relay { endpoint_id, .. } => Source::Relayed(*endpoint_id),
            _ => Source::Other,
        }
    }
}

/// The sources of the connections in setup.
#[derive(Default)]
struct Setups(Mutex<HashSet<Source>>);

/// A setup slot, given back when dropped.
struct SetupSlot {
    setups: Arc<Setups>,
    source: Source,
}

impl Setups {
    fn take(self: &Arc<Self>, source: Source) -> Option<SetupSlot> {
        let mut sources = lock(&self.0);
        (sources.len() < MAX_PENDING && sources.insert(source)).then(|| SetupSlot {
            setups: self.clone(),
            source,
        })
    }
}

impl Drop for SetupSlot {
    fn drop(&mut self) {
        lock(&self.setups.0).remove(&self.source);
    }
}

async fn accept_loop(endpoint: Endpoint, host: Host) {
    // Anyone who finds our IP and port can open a QUIC connection with our ALPN, code
    // or not: cap the connections in setup. Authenticated joiners are capped by `Peers`.
    let setups = Arc::new(Setups::default());
    while let Some(incoming) = endpoint.accept().await {
        let addr = incoming.remote_addr();
        // A direct sender first proves it receives at its address (a QUIC retry, one more
        // round trip): otherwise spoofed packets could take slots in other addresses' names.
        if matches!(addr, IncomingAddr::Ip(_)) && !incoming.remote_addr_validated() {
            if let Err(e) = incoming.retry() {
                e.into_incoming().refuse();
            }
            continue;
        }
        let Some(setup_slot) = setups.take(Source::of(&addr)) else {
            incoming.refuse();
            continue;
        };
        let host = host.clone();
        let cancel = host.cancel.clone();
        spawn_cancellable(&cancel, async move {
            // Until the code is proven, the slot is held for `PROOF_TIMEOUT` at most, QUIC
            // handshake included: someone without the code can't keep it for long.
            let deadline = tokio::time::Instant::now() + PROOF_TIMEOUT;
            let Ok(Ok(conn)) = tokio::time::timeout_at(deadline, incoming.into_future()).await else {
                return;
            };
            // A banned joiner coming back: no need to check its proof or punch holes for it.
            if host.peers.is_banned(&conn.remote_id()) {
                conn.close(CLOSE_BANNED.into(), b"banned by the host");
                return;
            }
            let setup = async {
                let answer = tokio::time::timeout_at(deadline, check_proof(&conn, &host.token))
                    .await
                    .unwrap_or(Err(Problem::new(ErrorKind::Timeout)))?;
                wait_direct(&conn).await?;
                spawn_cancellable(&host.cancel, direct_watchdog(conn.clone()));
                tokio::time::timeout(HANDSHAKE_TIMEOUT, admit(&conn, &host, answer))
                    .await
                    .unwrap_or(Err(Problem::new(ErrorKind::Timeout)))
            };
            match setup.await {
                Ok(Admission::Admitted) => {}
                Ok(Admission::Banned) => {
                    conn.close(CLOSE_BANNED.into(), b"banned by the host");
                    return;
                }
                Ok(Admission::Full) => {
                    *lock(&host.shared.refused) += 1;
                    // Let the joiner read the answer before closing.
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    conn.close(CLOSE_BUSY.into(), b"share full");
                    return;
                }
                Err(problem) => {
                    // The place may already be taken if only sending the answer failed.
                    host.peers.leave(&conn);
                    let code = if problem.kind == ErrorKind::WrongCode {
                        CLOSE_WRONG_CODE
                    } else {
                        CLOSE_SETUP_FAILED
                    };
                    *lock(&host.shared.problem) = Some(problem);
                    conn.close(code.into(), b"setup failed");
                    return;
                }
            }
            drop(setup_slot);
            host.shared.add_conn(conn.clone());
            let tcp = serve_tcp(conn.clone(), host.service.clone(), &host.cancel);
            let udp = serve_udp(conn.clone(), host.service.port, &host.cancel);
            match host.proto {
                Proto::Tcp => tcp.await,
                Proto::Udp => udp.await,
                // Each one ends when the connection closes.
                Proto::Both => {
                    tokio::join!(tcp, udp);
                }
            }
            host.peers.leave(&conn);
        });
    }
}

/// Reads the proof of the code the joiner sends first. Returns the stream to answer on.
async fn check_proof(conn: &Connection, token: &[u8; TOKEN_LEN]) -> Result<SendStream, Problem> {
    let (send, mut recv) = conn.accept_bi().await.map_err(|_| closed(conn))?;
    let mut proof = [0u8; PROOF_LEN];
    recv.read_exact(&mut proof).await.map_err(|_| closed(conn))?;
    if !bool::from(proof.ct_eq(&join_proof(conn, token)?)) {
        return Err(Problem::new(ErrorKind::WrongCode));
    }
    Ok(send)
}

/// Takes a joiner place and says so. Banned: no answer, the connection is closed with
/// `CLOSE_BANNED` instead.
async fn admit(conn: &Connection, host: &Host, mut send: SendStream) -> Result<Admission, Problem> {
    let admission = host.peers.admit(conn);
    if admission != Admission::Banned {
        send.write_all(&[if admission == Admission::Admitted {
            ACK_OK
        } else {
            ACK_FULL
        }])
        .await
        .map_err(|_| closed(conn))?;
        send.finish().map_err(|_| closed(conn))?;
    }
    Ok(admission)
}

/// Concurrent streams are capped by QUIC (`MAX_TCP_STREAMS`, see `endpoint_builder`).
async fn serve_tcp(conn: Connection, service: Arc<Service>, cancel: &CancellationToken) {
    while let Ok((send, mut recv)) = conn.accept_bi().await {
        let conn = conn.clone();
        let service = service.clone();
        spawn_cancellable(cancel, async move {
            // The joiner writes one byte so the stream becomes visible to us immediately,
            // even for protocols where the server speaks first.
            let mut hello = [0u8; 1];
            if !matches!(
                tokio::time::timeout(STREAM_HELLO_TIMEOUT, recv.read_exact(&mut hello)).await,
                Ok(Ok(()))
            ) {
                return;
            }
            if let Ok(tcp) = service.connect_tcp().await {
                pipe(&conn, tcp, send, recv).await;
            }
        });
    }
}

async fn serve_udp(conn: Connection, port: u16, cancel: &CancellationToken) {
    // Each flow is a task that owns its local socket; it ends (dropping its receiver)
    // after `UDP_FLOW_IDLE` without traffic.
    let mut flows: HashMap<u32, mpsc::Sender<Bytes>> = HashMap::new();
    let mut reassembler = Reassembler::default();
    while let Ok(datagram) = conn.read_datagram().await {
        let Some((id, payload)) = unframe(datagram).and_then(|f| reassembler.push(f, Instant::now())) else {
            continue;
        };
        if flows.get(&id).is_some_and(mpsc::Sender::is_closed) {
            flows.remove(&id);
        }
        if !flows.contains_key(&id) {
            if flows.len() >= MAX_UDP_FLOWS {
                flows.retain(|_, tx| !tx.is_closed());
                if flows.len() >= MAX_UDP_FLOWS {
                    continue;
                }
            }
            let Ok(sock) = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await else {
                continue;
            };
            // Also filters replies: only the shared service can answer on this socket.
            if sock.connect((Ipv4Addr::LOCALHOST, port)).await.is_err() {
                continue;
            }
            let (tx, rx) = mpsc::channel(UDP_FLOW_QUEUE);
            spawn_cancellable(cancel, udp_flow(conn.clone(), sock, id, rx));
            flows.insert(id, tx);
        }
        // Full queue: drop the packet, like a congested UDP link would.
        let _ = flows[&id].try_send(payload);
    }
}

async fn udp_flow(conn: Connection, sock: UdpSocket, id: u32, mut outbound: mpsc::Receiver<Bytes>) {
    let mut buf = vec![0u8; UDP_BUF_LEN];
    let mut seq = 0u16;
    let idle = tokio::time::sleep(UDP_FLOW_IDLE);
    tokio::pin!(idle);
    loop {
        tokio::select! {
            _ = conn.closed() => return,
            _ = &mut idle => return,
            p = outbound.recv() => {
                let Some(payload) = p else { return };
                let _ = sock.send(&payload).await;
            }
            r = sock.recv(&mut buf) => {
                // Windows reports ICMP "port unreachable" as a recv error; just keep going.
                let Ok(n) = r else { continue };
                send_packet(&conn, id, &mut seq, &buf[..n]);
            }
        }
        idle.as_mut().reset(tokio::time::Instant::now() + UDP_FLOW_IDLE);
    }
}

// ---------------------------------------------------------------------------
// Joiner side
// ---------------------------------------------------------------------------

/// The joiner's local port.
struct Local {
    socket: LocalSocket,
    /// Windows: the port held on every other address while the tunnel runs (see `reserve_port`).
    _reserved: Vec<Socket>,
}

enum LocalSocket {
    Tcp(TcpListener),
    Udp(UdpSocket),
    /// Same port number for both.
    Both(TcpListener, UdpSocket),
}

impl Local {
    /// Binds on loopback only: the tunnel is never reachable from the LAN.
    async fn bind(proto: Proto, port: u16) -> Result<Self, Problem> {
        let reserved = reserve(proto, port)?;
        let bind_addr = (Ipv4Addr::LOCALHOST, port);
        let socket = match proto {
            Proto::Tcp => TcpListener::bind(bind_addr)
                .await
                .map(LocalSocket::Tcp)
                .map_err(|e| bind_problem(e, port))?,
            Proto::Udp => UdpSocket::bind(bind_addr)
                .await
                .map(LocalSocket::Udp)
                .map_err(|e| bind_problem(e, port))?,
            Proto::Both => {
                let tcp = TcpListener::bind(bind_addr)
                    .await
                    .map_err(|e| bind_problem(e, format!("{port} (TCP)")))?;
                // The port TCP got, in case `port` was 0.
                let port = tcp
                    .local_addr()
                    .map_err(|e| Problem::with(ErrorKind::Network, e))?
                    .port();
                let udp = UdpSocket::bind((Ipv4Addr::LOCALHOST, port))
                    .await
                    .map_err(|e| bind_problem(e, format!("{port} (UDP)")))?;
                LocalSocket::Both(tcp, udp)
            }
        };
        Ok(Local {
            socket,
            _reserved: reserved,
        })
    }

    fn port(&self) -> io::Result<u16> {
        Ok(match &self.socket {
            LocalSocket::Tcp(l) | LocalSocket::Both(l, _) => l.local_addr()?.port(),
            LocalSocket::Udp(s) => s.local_addr()?.port(),
        })
    }
}

/// `port`: what the error shows, the port number and, when both are bound, the protocol.
fn bind_problem(e: io::Error, port: impl ToString) -> Problem {
    match e.kind() {
        io::ErrorKind::AddrInUse => Problem::with(ErrorKind::PortInUse, port),
        // Privileged ports on Linux, reserved ranges on Windows.
        io::ErrorKind::PermissionDenied => Problem::with(ErrorKind::PortDenied, port),
        _ => Problem::with(ErrorKind::Network, e),
    }
}

/// Where another program may use the port, each with the IPv6 mode to bind in.
/// Windows (and the BSD rules macOS follows) let a `127.0.0.1` bind succeed next to a
/// program listening on all addresses, and the loopback connections then go to the
/// `127.0.0.1` socket, whichever came first. A program on IPv6 only would still answer
/// `localhost:port` in place of the tunnel.
const OTHER_ADDRESSES: [(IpAddr, Option<bool>); 4] = [
    (IpAddr::V4(Ipv4Addr::UNSPECIFIED), None),
    // Dual-stack, the default of Node, Java and .NET servers.
    (IpAddr::V6(Ipv6Addr::UNSPECIFIED), Some(false)),
    (IpAddr::V6(Ipv6Addr::UNSPECIFIED), Some(true)),
    (IpAddr::V6(Ipv6Addr::LOCALHOST), None),
];

/// Binds `port` on each of `OTHER_ADDRESSES`, and fails if another program uses it on one.
/// A machine without IPv6 just skips those.
///
/// On Windows the sockets are returned, to be held as long as the tunnel runs: a
/// program started later on the port then fails with "address in use", as it would on
/// Linux, instead of losing its loopback connections to the tunnel. They are bound but
/// never listened on or read, so no firewall prompt comes up and no connection is
/// accepted. Elsewhere they are released at once: Linux already refuses those later
/// binds, and the held sockets would block our own `127.0.0.1` UDP bind there.
fn reserve_port(ty: Type, port: u16) -> io::Result<Vec<Socket>> {
    let mut held = Vec::new();
    for (ip, only_v6) in OTHER_ADDRESSES {
        let addr = SocketAddr::new(ip, port);
        let probe = Socket::new(Domain::for_address(addr), ty, None).and_then(|socket| {
            if let Some(only_v6) = only_v6 {
                socket.set_only_v6(only_v6)?;
            }
            // Like tokio's own TCP bind: TIME_WAIT connections left on the port by an
            // earlier tunnel don't count. (On Windows this option would steal the port.)
            #[cfg(unix)]
            if ty == Type::STREAM {
                socket.set_reuse_address(true)?;
            }
            socket.bind(&addr.into())?;
            Ok(socket)
        });
        match probe {
            Ok(socket) => held.push(socket),
            Err(e) if matches!(e.kind(), io::ErrorKind::AddrInUse | io::ErrorKind::PermissionDenied) => {
                return Err(e);
            }
            Err(_) => {}
        }
    }
    if cfg!(windows) { Ok(held) } else { Ok(Vec::new()) }
}

/// `reserve_port` for each protocol of `proto`. Port 0 picks a free port: nothing to reserve.
fn reserve(proto: Proto, port: u16) -> Result<Vec<Socket>, Problem> {
    if port == 0 {
        return Ok(Vec::new());
    }
    let types = match proto {
        Proto::Tcp => vec![(Type::STREAM, port.to_string())],
        Proto::Udp => vec![(Type::DGRAM, port.to_string())],
        Proto::Both => vec![
            (Type::STREAM, format!("{port} (TCP)")),
            (Type::DGRAM, format!("{port} (UDP)")),
        ],
    };
    let mut held = Vec::new();
    for (ty, shown) in types {
        held.extend(reserve_port(ty, port).map_err(|e| bind_problem(e, shown))?);
    }
    Ok(held)
}

/// Connect to a shared port and expose it on `127.0.0.1:local_port`
/// (defaults to the host's port number). The host's relay comes from the ticket;
/// `relay` is only this side's own home relay.
/// `trusted`: relays the user already accepted for good (own relay aside).
/// `confirmed`: the user accepted the addresses an `UnknownRelay` problem listed.
/// `identity`: this installation's secret, from which the joiner's key is derived (see
/// `joiner_key`). `joined`: the hosts other tunnels are joined to (`Tunnel::host`).
pub async fn join(
    ticket: &str,
    local_port: Option<u16>,
    relay: Option<RelayUrl>,
    trusted: &[RelayUrl],
    confirmed: bool,
    identity: &[u8; 32],
    joined: &[EndpointId],
) -> Result<Tunnel, Problem> {
    let ticket = Ticket::decode(ticket)?;
    // Both would use the same key, and each would take the other's place in turn.
    if joined.contains(&ticket.addr.id) {
        return Err(Problem::new(ErrorKind::AlreadyJoined));
    }
    let trusted: Vec<RelayUrl> = relay.iter().chain(trusted).cloned().collect();
    let unknown = unknown_addresses(&ticket.addr, &trusted);
    if !confirmed && !unknown.is_empty() {
        return Err(Problem::with(ErrorKind::UnknownRelay, unknown.join("\n")));
    }
    let port = local_port.unwrap_or(ticket.port);
    check_port(port)?;
    let local = Local::bind(ticket.proto, port).await?;
    let endpoint = endpoint_builder(relay)
        .secret_key(joiner_key(identity, ticket.addr.id))
        .bind()
        .await
        .map_err(|e| Problem::with(ErrorKind::Network, e))?;
    start_join(endpoint, ticket, local)
}

/// The joiner's key for one share: the same every time this installation joins it, so
/// a ban holds, but different for every host, so hosts can't tell they share a joiner.
fn joiner_key(identity: &[u8; 32], host: EndpointId) -> SecretKey {
    SecretKey::from_bytes(blake3::keyed_hash(identity, host.as_bytes()).as_bytes())
}

fn start_join(endpoint: Endpoint, ticket: Ticket, local: Local) -> Result<Tunnel, Problem> {
    let port = local.port().map_err(|e| Problem::with(ErrorKind::Network, e))?;
    let shared = Arc::new(Shared::new(Phase::Connecting));
    let cancel = CancellationToken::new();
    let proto = ticket.proto;
    let host = ticket.addr.id;
    spawn_cancellable(
        &cancel,
        client_loop(endpoint.clone(), shared.clone(), cancel.clone(), ticket, local),
    );

    Ok(Tunnel {
        role: Role::Join,
        proto,
        port,
        max_peers: None,
        ticket: None,
        endpoint,
        shared,
        cancel,
        peers: None,
        host: Some(host),
    })
}

/// Connects, forwards until the connection drops, then tries again. The first attempt
/// fails fast (wrong code, no P2P possible…); once connected, a drop is retried with
/// backoff for `RECONNECT_FOR`. Giving up releases the local port. Never falls back
/// to the relay.
async fn client_loop(endpoint: Endpoint, shared: Arc<Shared>, cancel: CancellationToken, ticket: Ticket, local: Local) {
    let started = Instant::now();
    let mut lost_since: Option<Instant> = None;
    let mut delay = RECONNECT_DELAY;
    loop {
        let problem = match connect(&endpoint, &ticket, &cancel).await {
            Ok(conn) => {
                shared.add_conn(conn.clone());
                shared.update(Phase::Connected, None);
                match &local.socket {
                    LocalSocket::Tcp(listener) => client_tcp(&conn, listener, &cancel).await,
                    LocalSocket::Udp(sock) => client_udp(&conn, sock).await,
                    // Each one ends when the connection closes.
                    LocalSocket::Both(listener, sock) => {
                        tokio::join!(client_tcp(&conn, listener, &cancel), client_udp(&conn, sock));
                    }
                }
                lost_since = Some(Instant::now());
                delay = RECONNECT_DELAY;
                let problem = closed(&conn);
                // The host removed or banned us: don't come back on our own.
                if problem.kind.is_final() {
                    shared.update(Phase::Failed, Some(problem));
                    endpoint.close().await;
                    return;
                }
                problem
            }
            Err(problem) => {
                // A busy host is retried from the first attempt: its setup slots free up within seconds.
                let since = lost_since.or((problem.kind == ErrorKind::Busy).then_some(started));
                let retry = !problem.kind.is_final() && since.is_some_and(|t| t.elapsed() < RECONNECT_FOR);
                if !retry {
                    shared.update(Phase::Failed, Some(problem));
                    endpoint.close().await;
                    return;
                }
                problem
            }
        };
        let phase = if lost_since.is_some() {
            Phase::Reconnecting
        } else {
            Phase::Connecting
        };
        shared.update(phase, Some(problem));
        tokio::time::sleep(delay).await;
        delay = (delay * 2).min(RECONNECT_DELAY_MAX);
    }
}

async fn connect(endpoint: &Endpoint, ticket: &Ticket, cancel: &CancellationToken) -> Result<Connection, Problem> {
    let conn = match tokio::time::timeout(CONNECT_TIMEOUT, endpoint.connect(ticket.addr.clone(), ALPN)).await {
        Err(_) => return Err(Problem::new(ErrorKind::Unreachable)),
        Ok(Err(e)) => return Err(connect_problem(e)),
        Ok(Ok(conn)) => conn,
    };
    let setup = async {
        // Prove the code first, through the relay: the host drops connections without it.
        let (mut send, mut recv) = conn.open_bi().await.map_err(|_| closed(&conn))?;
        send.write_all(&join_proof(&conn, &ticket.token)?)
            .await
            .map_err(|_| closed(&conn))?;
        send.finish().map_err(|_| closed(&conn))?;
        wait_direct(&conn).await?;
        // Watch from here on: nothing else may cross the relay.
        spawn_cancellable(cancel, direct_watchdog(conn.clone()));
        tokio::time::timeout(HANDSHAKE_TIMEOUT, read_answer(&conn, &mut recv))
            .await
            .unwrap_or(Err(Problem::new(ErrorKind::Timeout)))
    };
    if let Err(problem) = setup.await {
        conn.close(CLOSE_SETUP_FAILED.into(), b"setup failed");
        return Err(problem);
    }
    Ok(conn)
}

async fn read_answer(conn: &Connection, recv: &mut RecvStream) -> Result<(), Problem> {
    let mut ack = [0u8; 1];
    // A wrong code: the host closes the connection with `CLOSE_WRONG_CODE` instead of answering.
    recv.read_exact(&mut ack).await.map_err(|_| closed(conn))?;
    if ack[0] != ACK_OK {
        return Err(Problem::new(ErrorKind::Full));
    }
    Ok(())
}

async fn client_tcp(conn: &Connection, listener: &TcpListener, cancel: &CancellationToken) {
    // Local connections beyond the host's stream limit are dropped instead of piling up.
    let slots = Arc::new(Semaphore::new(MAX_TCP_STREAMS as usize));
    loop {
        tokio::select! {
            _ = conn.closed() => return,
            r = listener.accept() => {
                let Ok((tcp, _)) = r else {
                    tokio::time::sleep(ACCEPT_ERROR_PAUSE).await;
                    continue;
                };
                let Ok(slot) = slots.clone().try_acquire_owned() else { continue };
                let conn = conn.clone();
                spawn_cancellable(cancel, async move {
                    let _slot = slot;
                    let Ok((mut send, recv)) = conn.open_bi().await else { return };
                    if send.write_all(&[0]).await.is_err() {
                        return;
                    }
                    pipe(&conn, tcp, send, recv).await;
                });
            }
        }
    }
}

async fn client_udp(conn: &Connection, sock: &UdpSocket) {
    let mut flows = FlowTable::default();
    let mut sweep = tokio::time::interval(UDP_FLOW_IDLE / 4);
    let mut buf = vec![0u8; UDP_BUF_LEN];
    let mut seq = 0u16;
    let mut reassembler = Reassembler::default();
    loop {
        tokio::select! {
            _ = sweep.tick() => flows.expire(Instant::now()),
            r = sock.recv_from(&mut buf) => {
                let Ok((n, from)) = r else { continue };
                if let Some(id) = flows.id_for(from, Instant::now()) {
                    send_packet(conn, id, &mut seq, &buf[..n]);
                }
            }
            r = conn.read_datagram() => {
                let Ok(datagram) = r else { return };
                if let Some((id, payload)) = unframe(datagram).and_then(|f| reassembler.push(f, Instant::now()))
                    && let Some(addr) = flows.addr_of(id, Instant::now())
                {
                    let _ = sock.send_to(&payload, addr).await;
                }
            }
        }
    }
}

/// Joiner side: local UDP clients, each mapped to a flow id, forgotten after
/// `UDP_FLOW_IDLE` without traffic and capped at `MAX_UDP_FLOWS`.
#[derive(Default)]
struct FlowTable {
    ids: HashMap<SocketAddr, u32>,
    flows: HashMap<u32, (SocketAddr, Instant)>,
    next_id: u32,
}

impl FlowTable {
    /// The flow id of a local client, or `None` when the table is full.
    fn id_for(&mut self, addr: SocketAddr, now: Instant) -> Option<u32> {
        if let Some(&id) = self.ids.get(&addr) {
            self.flows.insert(id, (addr, now));
            return Some(id);
        }
        if self.ids.len() >= MAX_UDP_FLOWS {
            self.expire(now);
            if self.ids.len() >= MAX_UDP_FLOWS {
                return None;
            }
        }
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1);
        self.ids.insert(addr, id);
        self.flows.insert(id, (addr, now));
        Some(id)
    }

    fn addr_of(&mut self, id: u32, now: Instant) -> Option<SocketAddr> {
        let (addr, seen) = self.flows.get_mut(&id)?;
        *seen = now;
        Some(*addr)
    }

    fn expire(&mut self, now: Instant) {
        self.flows
            .retain(|_, (_, seen)| now.duration_since(*seen) < UDP_FLOW_IDLE);
        let flows = &self.flows;
        self.ids.retain(|_, id| flows.contains_key(id));
    }
}

// ---------------------------------------------------------------------------
// Direct-path enforcement
// ---------------------------------------------------------------------------

/// A self-hosted relay URL (an `iroh-relay` server), checked before any network use.
/// Just scheme, host and port: nothing else should leave the machine with it.
pub fn parse_relay(url: &str) -> Result<RelayUrl, Problem> {
    let url = url.trim();
    let invalid = || Problem::with(ErrorKind::InvalidRelay, url);
    let parsed: RelayUrl = url.parse().map_err(|_| invalid())?;
    let plain = matches!(parsed.scheme(), "https" | "http")
        && parsed.host_str().is_some_and(|h| !h.is_empty())
        && parsed.username().is_empty()
        && parsed.password().is_none()
        && parsed.path() == "/"
        && parsed.query().is_none()
        && parsed.fragment().is_none();
    if !plain {
        return Err(invalid());
    }
    Ok(parsed)
}

/// `relay`: the relay used for the introduction, n0's public ones when `None`.
fn relay_mode(relay: Option<RelayUrl>) -> RelayMode {
    match relay {
        Some(url) => RelayMode::custom([url]),
        None => default_relay_mode(),
    }
}

/// `relay`: as in `relay_mode`.
fn endpoint_builder(relay: Option<RelayUrl>) -> Builder {
    // `Minimal`, not `N0`: that one also publishes every endpoint to n0's DNS service
    // (dns.iroh.link) every 5 minutes, publicly, and looks keys up there. The share code
    // already carries the host's key and relay, so the joiner never needs a lookup.
    // No UPnP/NAT-PMP/PCP: the router is never asked to open a port, which would make
    // this computer reachable from the internet for as long as Pinhole runs. Hole
    // punching needs no help from the router.
    let builder = configure(Endpoint::builder(presets::Minimal))
        .relay_mode(relay_mode(relay))
        .portmapper_config(PortmapperConfig::Disabled);
    // Debug builds only: simulate a network where hole punching can't work.
    #[cfg(debug_assertions)]
    if std::env::var_os("PINHOLE_FORCE_RELAY").is_some() {
        return builder.clear_ip_transports();
    }
    builder
}

fn configure(builder: Builder) -> Builder {
    let transport = QuicTransportConfig::builder()
        .max_concurrent_bidi_streams(VarInt::from_u32(MAX_TCP_STREAMS))
        // Unused by the protocol.
        .max_concurrent_uni_streams(VarInt::from_u32(0))
        .build();
    builder.transport_config(transport)
}

/// Proof that the joiner has the code, bound to this connection: a hash keyed with the
/// token over a secret both ends derive from the connection's TLS session (RFC 5705).
/// It reveals nothing about the token, so it may cross the relay, and is worthless on
/// any other connection.
fn join_proof(conn: &Connection, token: &[u8; TOKEN_LEN]) -> Result<[u8; PROOF_LEN], Problem> {
    let mut binding = [0u8; 32];
    conn.export_keying_material(&mut binding, PROOF_LABEL, b"")
        .map_err(|e| Problem::with(ErrorKind::Closed, format!("{e:?}")))?;
    let key = blake3::derive_key(PROOF_CONTEXT, token);
    Ok(*blake3::keyed_hash(&key, &binding).as_bytes())
}

/// Resolves once a direct (IP) path carries the connection's data.
async fn wait_direct(conn: &Connection) -> Result<(), Problem> {
    let mut paths = conn.paths_stream();
    let direct = async {
        while let Some(list) = paths.next().await {
            if list.iter().any(|p| p.is_selected() && p.is_ip()) {
                return Ok(());
            }
        }
        Err(closed(conn))
    };
    tokio::time::timeout(DIRECT_TIMEOUT, direct)
        .await
        .unwrap_or(Err(Problem::new(ErrorKind::NoDirect)))
}

/// Closes the connection as soon as iroh switches data to a relay path. Packets queued
/// in the few milliseconds before this runs can still go through the relay (iroh has
/// no switch to forbid it); they are end-to-end encrypted.
async fn direct_watchdog(conn: Connection) {
    let mut paths = conn.paths_stream();
    while let Some(list) = paths.next().await {
        if list.iter().any(|p| p.is_selected() && p.is_relay()) {
            conn.close(CLOSE_RELAY_PATH.into(), b"direct path lost");
            return;
        }
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Why `conn` closed (or failed a stream operation), from its close code.
fn closed(conn: &Connection) -> Problem {
    let reason = conn.close_reason();
    let app_code = match &reason {
        Some(ConnectionError::ApplicationClosed(c)) => u32::try_from(c.error_code.into_inner()).ok(),
        _ => None,
    };
    let kind = match (app_code, &reason) {
        (Some(CLOSE_WRONG_CODE), _) => ErrorKind::WrongCode,
        (Some(CLOSE_BUSY), _) => ErrorKind::Full,
        (Some(CLOSE_RELAY_PATH), _) => ErrorKind::RelayPath,
        (Some(CLOSE_KICKED), _) => ErrorKind::Kicked,
        (Some(CLOSE_BANNED), _) => ErrorKind::Banned,
        (_, Some(ConnectionError::TimedOut)) => ErrorKind::Timeout,
        _ => ErrorKind::Closed,
    };
    Problem {
        kind,
        detail: reason.map(close_detail),
    }
}

/// A close reason without the peer's free-text part: whoever connects can put anything
/// there, and it would end up in the UI.
fn close_detail(reason: ConnectionError) -> String {
    match reason {
        ConnectionError::ApplicationClosed(c) => format!("closed by the other side, code {}", c.error_code),
        ConnectionError::ConnectionClosed(c) => format!("aborted by the other side, {}", c.error_code),
        ConnectionError::TransportError(e) => format!("protocol error, {}", e.code),
        other => other.to_string(),
    }
}

fn connect_problem(e: ConnectError) -> Problem {
    let reason = match e {
        ConnectError::Connection { source, .. }
        | ConnectError::Connecting {
            source: ConnectingError::ConnectionError { source, .. },
            ..
        } => source,
        other => return Problem::with(ErrorKind::Unreachable, other),
    };
    let kind = match &reason {
        ConnectionError::ConnectionClosed(c) if c.error_code == TransportErrorCode::CONNECTION_REFUSED => {
            ErrorKind::Busy
        }
        _ => ErrorKind::Unreachable,
    };
    Problem::with(kind, close_detail(reason))
}

/// Copies both ways until both directions finish or the connection closes (an idle
/// local socket would otherwise keep the task alive forever).
async fn pipe(conn: &Connection, tcp: TcpStream, mut send: SendStream, mut recv: RecvStream) {
    let _ = tcp.set_nodelay(true);
    let (mut tcp_read, mut tcp_write) = tcp.into_split();
    let up = async {
        let _ = tokio::io::copy(&mut tcp_read, &mut send).await;
        let _ = send.finish();
    };
    let down = async {
        let _ = tokio::io::copy(&mut recv, &mut tcp_write).await;
        let _ = tcp_write.shutdown().await;
    };
    tokio::select! {
        _ = conn.closed() => {}
        _ = async { tokio::join!(up, down) } => {}
    }
}

/// Sends a local UDP packet as one datagram, or several if it's bigger than what the
/// connection carries (the minimum MTU of all its paths, the relay's included).
/// Dropped if it can't be sent, like on a congested link.
fn send_packet(conn: &Connection, id: u32, seq: &mut u16, payload: &[u8]) {
    let Some(max) = conn.max_datagram_size() else { return };
    *seq = seq.wrapping_add(1);
    for datagram in frame(id, *seq, payload, max).into_iter().flatten() {
        let _ = conn.send_datagram(datagram);
    }
}

/// Splits a UDP packet into datagrams of at most `max` bytes, or `None` if that takes
/// more than `MAX_FRAGMENTS`.
fn frame(id: u32, seq: u16, payload: &[u8], max: usize) -> Option<Vec<Bytes>> {
    let chunk = max.checked_sub(FRAME_HEADER_LEN).filter(|&c| c > 0)?;
    let count = payload.len().div_ceil(chunk).max(1);
    if count > MAX_FRAGMENTS {
        return None;
    }
    let datagrams = (0..count).map(|index| {
        let part = &payload[index * chunk..payload.len().min((index + 1) * chunk)];
        let mut buf = Vec::with_capacity(FRAME_HEADER_LEN + part.len());
        buf.extend_from_slice(&id.to_be_bytes());
        buf.extend_from_slice(&seq.to_be_bytes());
        buf.extend_from_slice(&[index as u8, count as u8]);
        buf.extend_from_slice(part);
        buf.into()
    });
    Some(datagrams.collect())
}

/// One datagram's share of a UDP packet.
struct Fragment {
    id: u32,
    seq: u16,
    index: usize,
    count: usize,
    data: Bytes,
}

fn unframe(datagram: Bytes) -> Option<Fragment> {
    let header = datagram.first_chunk::<FRAME_HEADER_LEN>()?;
    let [a, b, c, d, s0, s1, index, count] = *header;
    let (index, count) = (usize::from(index), usize::from(count));
    if index >= count || count > MAX_FRAGMENTS {
        return None;
    }
    Some(Fragment {
        id: u32::from_be_bytes([a, b, c, d]),
        seq: u16::from_be_bytes([s0, s1]),
        index,
        count,
        data: datagram.slice(FRAME_HEADER_LEN..),
    })
}

/// Puts fragmented UDP packets back together. A packet missing a fragment is dropped
/// after `REASSEMBLY_TIMEOUT`, or sooner when `MAX_REASSEMBLING` newer ones are waiting.
#[derive(Default)]
struct Reassembler {
    pending: HashMap<(u32, u16), Partial>,
}

struct Partial {
    parts: Vec<Option<Bytes>>,
    missing: usize,
    started: Instant,
}

impl Reassembler {
    /// The flow id and the whole packet, once its last fragment arrives.
    fn push(&mut self, frag: Fragment, now: Instant) -> Option<(u32, Bytes)> {
        if frag.count == 1 {
            return Some((frag.id, frag.data));
        }
        let key = (frag.id, frag.seq);
        if !self.pending.contains_key(&key) {
            self.pending
                .retain(|_, p| now.duration_since(p.started) < REASSEMBLY_TIMEOUT);
            if self.pending.len() >= MAX_REASSEMBLING
                && let Some(oldest) = self.pending.iter().min_by_key(|(_, p)| p.started).map(|(k, _)| *k)
            {
                self.pending.remove(&oldest);
            }
        }
        let partial = self.pending.entry(key).or_insert_with(|| Partial {
            parts: vec![None; frag.count],
            missing: frag.count,
            started: now,
        });
        if partial.parts.len() != frag.count {
            return None;
        }
        let slot = &mut partial.parts[frag.index];
        if slot.is_none() {
            *slot = Some(frag.data);
            partial.missing -= 1;
        }
        if partial.missing > 0 {
            return None;
        }
        let parts = self.pending.remove(&key)?.parts;
        let mut packet = Vec::with_capacity(parts.iter().flatten().map(Bytes::len).sum());
        for part in parts.iter().flatten() {
            packet.extend_from_slice(part);
        }
        Some((frag.id, packet.into()))
    }
}

#[cfg(test)]
mod tests;
