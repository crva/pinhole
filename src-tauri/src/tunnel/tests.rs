use std::{
    net::{Ipv4Addr, Ipv6Addr},
    time::Duration,
};

use iroh::{RelayMap, RelayMode, SecretKey, test_utils::run_relay_server, tls::CaTlsConfig};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::*;

fn sample_ticket() -> Ticket {
    let id = SecretKey::from_bytes(&[7u8; 32]).public();
    let relay = "https://relay.example.org./".parse().unwrap();
    Ticket {
        addr: EndpointAddr::new(id)
            .with_relay_url(relay)
            .with_ip_addr("192.168.1.20:4242".parse().unwrap()),
        proto: Proto::Udp,
        port: 25565,
        token: [9u8; TOKEN_LEN],
    }
}

// --- Share code ------------------------------------------------------------

#[test]
fn ticket_roundtrip() {
    let ticket = sample_ticket();
    let code = ticket.encode();
    assert!(code.starts_with(TICKET_PREFIX));
    assert!(code.len() <= MAX_TICKET_LEN);
    assert_eq!(Ticket::decode(&code).unwrap(), ticket);
    // Pasted codes often come with surrounding whitespace.
    assert_eq!(Ticket::decode(&format!("  {code}\n")).unwrap(), ticket);
}

#[test]
fn ticket_rejects_garbage() {
    let code = sample_ticket().encode();
    let body = code.strip_prefix(TICKET_PREFIX).unwrap();
    for bad in [
        String::new(),
        body.to_string(),                                         // no prefix
        format!("ph2_{body}"),                                    // other version
        format!("{TICKET_PREFIX}{body}!"),                        // not base64url
        code[..code.len() - 10].to_string(),                      // truncated
        format!("{TICKET_PREFIX}{}", "A".repeat(MAX_TICKET_LEN)), // oversized
    ] {
        assert!(Ticket::decode(&bad).is_err(), "accepted {bad:?}");
    }
}

#[test]
fn ticket_rejects_port_zero() {
    let ticket = Ticket {
        port: 0,
        ..sample_ticket()
    };
    assert!(Ticket::decode(&ticket.encode()).is_err());
}

#[test]
fn ticket_addr_hides_ips() {
    let addr = sample_ticket().addr;
    let public = ticket_addr(addr.clone());
    assert_eq!(public.id, addr.id);
    assert_eq!(public.ip_addrs().count(), 0);
    assert_eq!(public.relay_urls().count(), 1);
}

// --- UDP framing -------------------------------------------------------------

/// Frames `payload`, then feeds the datagrams (in `order`) to a fresh reassembler.
fn roundtrip(payload: &[u8], max: usize, order: impl Fn(&mut Vec<Bytes>)) -> Option<(u32, Bytes)> {
    let mut datagrams = frame(0xDEAD_BEEF, 7, payload, max).unwrap();
    assert!(datagrams.iter().all(|d| d.len() <= max));
    order(&mut datagrams);
    let mut reassembler = Reassembler::default();
    let now = Instant::now();
    let mut out = None;
    for d in datagrams {
        assert!(out.is_none(), "packet complete before its last fragment");
        out = reassembler.push(unframe(d).unwrap(), now);
    }
    out
}

#[test]
fn frame_roundtrip() {
    let big: Vec<u8> = (0..5000u32).map(|i| i as u8).collect();
    for payload in [&b""[..], b"x", &[0xAB; 1192], &[0xCD; 1193], &big, &[0xEF; 65507]] {
        for order in [|_: &mut Vec<Bytes>| {}, |d: &mut Vec<Bytes>| d.reverse()] {
            let (id, out) = roundtrip(payload, 1200, order).unwrap();
            assert_eq!(id, 0xDEAD_BEEF);
            assert_eq!(&out[..], payload);
        }
    }
}

#[test]
fn frame_splits_only_when_needed() {
    assert_eq!(frame(1, 1, &[0; 1192], 1200).unwrap().len(), 1);
    assert_eq!(frame(1, 1, &[0; 1193], 1200).unwrap().len(), 2);
    // Too many fragments, or no room for any payload.
    assert!(frame(1, 1, &[0; 65507], 100).is_none());
    assert!(frame(1, 1, b"x", FRAME_HEADER_LEN).is_none());
}

#[test]
fn unframe_rejects_bad_datagrams() {
    let bad: [&[u8]; 5] = [
        b"",
        b"\x00\x00\x00\x01\x00\x01\x00",
        b"\x00\x00\x00\x01\x00\x01\x00\x00", // 0 fragments
        b"\x00\x00\x00\x01\x00\x01\x02\x02", // index past the end
        b"\x00\x00\x00\x01\x00\x01\x00\xff", // too many fragments
    ];
    for datagram in bad {
        assert!(unframe(Bytes::copy_from_slice(datagram)).is_none());
    }
}

#[test]
fn reassembler_drops_incomplete_packets() {
    let t0 = Instant::now();
    let mut reassembler = Reassembler::default();
    let first_half = |seq| unframe(frame(1, seq, &[0; 3000], 1200).unwrap().remove(0)).unwrap();

    // A packet that lost a fragment expires...
    assert!(reassembler.push(first_half(1), t0).is_none());
    assert!(reassembler.push(first_half(2), t0 + REASSEMBLY_TIMEOUT).is_none());
    assert!(!reassembler.pending.contains_key(&(1, 1)));

    // ...and the oldest gives way when too many are waiting.
    for seq in 3..3 + MAX_REASSEMBLING as u16 {
        let at = t0 + REASSEMBLY_TIMEOUT + Duration::from_millis(seq.into());
        reassembler.push(first_half(seq), at);
    }
    assert_eq!(reassembler.pending.len(), MAX_REASSEMBLING);
    assert!(!reassembler.pending.contains_key(&(1, 2)));

    // A duplicate fragment doesn't complete a packet.
    let mut fresh = Reassembler::default();
    assert!(fresh.push(first_half(9), t0).is_none());
    assert!(fresh.push(first_half(9), t0).is_none());
}

#[test]
fn flow_table_maps_expires_and_caps() {
    let t0 = Instant::now();
    let mut table = FlowTable::default();
    let a: SocketAddr = "127.0.0.1:1000".parse().unwrap();
    let b: SocketAddr = "127.0.0.1:1001".parse().unwrap();

    let id_a = table.id_for(a, t0).unwrap();
    let id_b = table.id_for(b, t0).unwrap();
    assert_ne!(id_a, id_b);
    assert_eq!(table.id_for(a, t0), Some(id_a));
    assert_eq!(table.addr_of(id_b, t0), Some(b));
    assert_eq!(table.addr_of(12345, t0), None);

    // `a` stays active, `b` goes idle.
    let later = t0 + UDP_FLOW_IDLE - Duration::from_secs(1);
    table.id_for(a, later);
    table.expire(t0 + UDP_FLOW_IDLE);
    assert_eq!(table.addr_of(id_a, later), Some(a));
    assert_eq!(table.addr_of(id_b, later), None);

    // Fill up: new clients are refused until old ones expire.
    for port in 2000..2000 + MAX_UDP_FLOWS as u16 {
        table.id_for(SocketAddr::from((Ipv4Addr::LOCALHOST, port)), later);
    }
    assert_eq!(table.ids.len(), MAX_UDP_FLOWS);
    assert_eq!(table.id_for(b, later), None);
    assert!(table.id_for(b, later + UDP_FLOW_IDLE).is_some());
}

#[test]
fn relay_urls() {
    assert!(parse_relay("https://relay.example.com").is_ok());
    assert!(parse_relay("  http://192.168.1.10:3340/ ").is_ok());
    for bad in [
        "",
        "relay.example.com",
        "ftp://relay.example.com",
        "https://",
        "not a url",
        // Nothing beyond scheme, host and port may leave with the URL.
        "https://relay.example.com/some/path",
        "https://relay.example.com/?q=1",
        "https://relay.example.com/#frag",
        "https://user:pass@relay.example.com",
    ] {
        assert!(parse_relay(bad).is_err(), "{bad:?} should be rejected");
    }
}

// --- Share/join over loopback --------------------------------------------------

/// A relay-less endpoint on 127.0.0.1: the only path is direct, no network needed.
async fn local_endpoint(alpn: bool) -> Endpoint {
    let mut builder = configure(Endpoint::builder(presets::Minimal))
        .relay_mode(RelayMode::Disabled)
        .clear_ip_transports()
        .bind_addr("127.0.0.1:0")
        .unwrap();
    if alpn {
        builder = builder.alpns(vec![ALPN.to_vec()]);
    }
    builder.bind().await.unwrap()
}

async fn local_share(proto: Proto, port: u16) -> Tunnel {
    local_share_max(proto, port, MAX_PEERS).await
}

async fn local_share_max(proto: Proto, port: u16, max_peers: usize) -> Tunnel {
    let endpoint = local_endpoint(true).await;
    let addr = EndpointAddr::from_parts(
        endpoint.id(),
        endpoint.bound_sockets().into_iter().map(TransportAddr::Ip),
    );
    start_share(endpoint, addr, proto, port, max_peers)
}

async fn local_join(ticket: Ticket) -> Tunnel {
    let local = Local::bind(ticket.proto, 0).await.unwrap();
    start_join(local_endpoint(false).await, ticket, local).unwrap()
}

fn ticket_of(tunnel: &Tunnel) -> Ticket {
    Ticket::decode(tunnel.ticket.as_deref().unwrap()).unwrap()
}

async fn wait_for(tunnel: &Tunnel, what: &str, done: impl Fn(&TunnelInfo) -> bool) -> TunnelInfo {
    for _ in 0..100 {
        let info = tunnel.info(1);
        if done(&info) {
            return info;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let info = tunnel.info(1);
    panic!("timed out waiting for {what}: {:?} {:?}", info.phase, info.problem);
}

#[tokio::test]
async fn tcp_share_join() {
    // The shared service: an echo server.
    let server = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let service_port = server.local_addr().unwrap().port();
    let (closed_tx, mut closed_rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = server.accept().await {
            let closed_tx = closed_tx.clone();
            tokio::spawn(async move {
                let (mut r, mut w) = s.split();
                let _ = tokio::io::copy(&mut r, &mut w).await;
                let _ = closed_tx.send(());
            });
        }
    });

    let host = local_share(Proto::Tcp, service_port).await;
    let guest = local_join(ticket_of(&host)).await;
    wait_for(&guest, "the joiner to connect", |i| i.peers == 1 && i.path == "direct").await;

    // Two concurrent client connections, each gets its own echo.
    for msg in [&b"hello through the tunnel"[..], b"second connection"] {
        let mut client = TcpStream::connect((Ipv4Addr::LOCALHOST, guest.port)).await.unwrap();
        client.write_all(msg).await.unwrap();
        let mut buf = vec![0u8; msg.len()];
        tokio::time::timeout(Duration::from_secs(5), client.read_exact(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(buf, msg);
    }
    wait_for(&host, "the host to see the peer", |i| i.peers == 1).await;
    for _ in 0..2 {
        tokio::time::timeout(Duration::from_secs(5), closed_rx.recv())
            .await
            .unwrap();
    }

    // An idle connection: stopping must still close its service side (no leaked task).
    let mut idle = TcpStream::connect((Ipv4Addr::LOCALHOST, guest.port)).await.unwrap();
    idle.write_all(b"x").await.unwrap();
    let mut x = [0u8; 1];
    tokio::time::timeout(Duration::from_secs(5), idle.read_exact(&mut x))
        .await
        .unwrap()
        .unwrap();

    let port = guest.port;
    guest.stop().await;
    host.stop().await;
    tokio::time::timeout(Duration::from_secs(5), closed_rx.recv())
        .await
        .expect("service connection left open");
    // Stopping releases the local port.
    TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await.unwrap();
}

#[tokio::test]
async fn udp_share_join() {
    let server = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let service_port = server.local_addr().unwrap().port();
    tokio::spawn(async move {
        let mut buf = vec![0u8; UDP_BUF_LEN];
        while let Ok((n, from)) = server.recv_from(&mut buf).await {
            let _ = server.send_to(&buf[..n], from).await;
        }
    });

    let host = local_share(Proto::Udp, service_port).await;
    let guest = local_join(ticket_of(&host)).await;
    wait_for(&guest, "the joiner to connect", |i| i.peers == 1).await;

    // Local clients: replies must go back to the right one, and packets bigger than a
    // datagram must arrive whole.
    let big: Vec<u8> = (0..6000u32).map(|i| i as u8).collect();
    for msg in [&b"ping from client 1"[..], b"ping from client 2", &big] {
        let client = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        client.connect((Ipv4Addr::LOCALHOST, guest.port)).await.unwrap();
        let mut buf = vec![0u8; UDP_BUF_LEN];
        let mut echoed = None;
        // UDP: retry until the tunnel delivers.
        for _ in 0..20 {
            client.send(msg).await.unwrap();
            if let Ok(Ok(n)) = tokio::time::timeout(Duration::from_millis(250), client.recv(&mut buf)).await {
                echoed = Some(buf[..n].to_vec());
                break;
            }
        }
        assert_eq!(echoed.as_deref(), Some(msg));
    }

    guest.stop().await;
    host.stop().await;
}

#[tokio::test]
async fn full_share_refuses_a_second_joiner() {
    let server = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let host = local_share_max(Proto::Tcp, server.local_addr().unwrap().port(), 1).await;
    let first = local_join(ticket_of(&host)).await;
    wait_for(&first, "the first joiner to connect", |i| i.peers == 1).await;

    let second = local_join(ticket_of(&host)).await;
    let info = wait_for(&second, "the second joiner to be refused", |i| i.phase == Phase::Failed).await;
    assert_eq!(info.problem.map(|p| p.kind), Some(ErrorKind::Full));
    let host_info = wait_for(&host, "the host to count the refusal", |i| i.refused == 1).await;
    assert_eq!(host_info.peers, 1);
    assert_eq!(host_info.max_peers, Some(1));
    // The first joiner is unaffected.
    assert_eq!(first.info(1).peers, 1);

    second.stop().await;
    first.stop().await;
    host.stop().await;
}

#[tokio::test]
async fn wrong_token_is_refused() {
    let host = local_share(Proto::Tcp, 9).await;
    let mut ticket = ticket_of(&host);
    ticket.token[0] ^= 1;
    let guest = local_join(ticket).await;

    let info = wait_for(&guest, "the joiner to give up", |i| i.phase == Phase::Failed).await;
    assert_eq!(info.problem.map(|p| p.kind), Some(ErrorKind::WrongCode));
    assert_eq!(host.info(1).peers, 0);
    assert_eq!(host.info(1).problem.map(|p| p.kind), Some(ErrorKind::WrongCode));

    guest.stop().await;
    host.stop().await;
}

#[test]
fn setup_sources() {
    let ip = |addr: &str| Source::of(&IncomingAddr::Ip(addr.parse().unwrap()));
    // An address is one source whatever the port; IPv4 written as IPv6 is the same address.
    assert_eq!(ip("203.0.113.5:1000"), ip("203.0.113.5:2000"));
    assert_eq!(ip("[::ffff:203.0.113.5]:1000"), ip("203.0.113.5:1000"));
    assert_ne!(ip("203.0.113.5:1000"), ip("203.0.113.6:1000"));
    // IPv6: one /64 is one source.
    assert_eq!(ip("[2001:db8:1:2::1]:1"), ip("[2001:db8:1:2:ffff::9]:2"));
    assert_ne!(ip("[2001:db8:1:2::1]:1"), ip("[2001:db8:1:3::1]:1"));
    // Through a relay: one source per joiner, not per relay.
    let url: RelayUrl = "https://relay.example.org./".parse().unwrap();
    let relayed = |seed: u8| {
        Source::of(&IncomingAddr::Relay {
            url: url.clone(),
            endpoint_id: SecretKey::from_bytes(&[seed; 32]).public(),
        })
    };
    assert_eq!(relayed(1), relayed(1));
    assert_ne!(relayed(1), relayed(2));
}

/// Opens a connection like someone who found the host's address, then sends nothing,
/// keeping a setup slot until the token timeout.
async fn hold_setup_slot(endpoint: &Endpoint, addr: EndpointAddr) -> Result<Connection, Problem> {
    endpoint.connect(addr, ALPN).await.map_err(connect_problem)
}

// macOS only has 127.0.0.1 on loopback.
#[cfg(not(target_os = "macos"))]
#[tokio::test]
async fn one_address_cant_take_every_setup_slot() {
    let server = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let host = local_share(Proto::Tcp, server.local_addr().unwrap().port()).await;
    let addr = ticket_of(&host).addr;

    let other_address = || async {
        configure(Endpoint::builder(presets::Minimal))
            .relay_mode(RelayMode::Disabled)
            .clear_ip_transports()
            .bind_addr("127.0.0.2:0")
            .unwrap()
            .bind()
            .await
            .unwrap()
    };
    let mut held = Vec::new();
    for i in 0..MAX_PENDING {
        let endpoint = other_address().await;
        let attempt = hold_setup_slot(&endpoint, addr.clone()).await;
        if i == 0 {
            assert!(attempt.is_ok(), "the first connection gets a slot: {attempt:?}");
        } else {
            assert_eq!(
                attempt.as_ref().unwrap_err().kind,
                ErrorKind::Busy,
                "connection {i} from the same address"
            );
        }
        held.push((endpoint, attempt));
    }

    // A joiner from another address still gets in.
    let guest = local_join(ticket_of(&host)).await;
    wait_for(&guest, "the joiner to connect", |i| i.phase == Phase::Connected).await;

    // A joiner from the busy address is told so, and gets in once the slot is free.
    let local = Local::bind(Proto::Tcp, 0).await.unwrap();
    let second = start_join(other_address().await, ticket_of(&host), local).unwrap();
    wait_for(&second, "the joiner to hear the host is busy", |i| {
        i.phase == Phase::Connecting && i.problem.as_ref().map(|p| p.kind) == Some(ErrorKind::Busy)
    })
    .await;
    for (_, conn) in held.iter().filter_map(|(e, c)| Some((e, c.as_ref().ok()?))) {
        conn.close(0u32.into(), b"done");
    }
    wait_for(&second, "the joiner to retry and connect", |i| {
        i.phase == Phase::Connected
    })
    .await;

    second.stop().await;
    guest.stop().await;
    host.stop().await;
}

/// An endpoint on 127.0.0.1 that reaches others through `relay` first, like a real joiner.
async fn relay_endpoint(relay: &RelayMap, alpn: bool) -> Endpoint {
    let mut builder = configure(Endpoint::builder(presets::Minimal))
        .relay_mode(RelayMode::Custom(relay.clone()))
        .ca_tls_config(CaTlsConfig::insecure_skip_verify())
        .clear_ip_transports()
        .bind_addr("127.0.0.1:0")
        .unwrap();
    if alpn {
        builder = builder.alpns(vec![ALPN.to_vec()]);
    }
    builder.bind().await.unwrap()
}

#[tokio::test]
async fn joiners_on_the_same_relay_dont_block_each_other() {
    let (relay, url, _relay) = run_relay_server().await.unwrap();
    let server = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let endpoint = relay_endpoint(&relay, true).await;
    tokio::time::timeout(Duration::from_secs(10), endpoint.online())
        .await
        .unwrap();
    // Like a real code: the relay only.
    let addr = EndpointAddr::from_parts(endpoint.id(), [TransportAddr::Relay(url)]);
    let host = start_share(
        endpoint,
        addr.clone(),
        Proto::Tcp,
        server.local_addr().unwrap().port(),
        MAX_PEERS,
    );

    // Several connections in setup through the same relay, from the same IP.
    let mut held = Vec::new();
    for _ in 0..3 {
        let endpoint = relay_endpoint(&relay, false).await;
        let conn = hold_setup_slot(&endpoint, addr.clone())
            .await
            .expect("each gets its own slot");
        held.push((endpoint, conn));
    }

    let local = Local::bind(Proto::Tcp, 0).await.unwrap();
    let guest = start_join(relay_endpoint(&relay, false).await, ticket_of(&host), local).unwrap();
    wait_for(&guest, "the joiner to connect", |i| i.phase == Phase::Connected).await;

    guest.stop().await;
    host.stop().await;
}

#[tokio::test]
async fn connections_without_the_code_lose_their_slot_fast() {
    let (relay, url, _relay) = run_relay_server().await.unwrap();
    let server = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let endpoint = relay_endpoint(&relay, true).await;
    tokio::time::timeout(Duration::from_secs(10), endpoint.online())
        .await
        .unwrap();
    let addr = EndpointAddr::from_parts(endpoint.id(), [TransportAddr::Relay(url)]);
    let host = start_share(
        endpoint,
        addr.clone(),
        Proto::Tcp,
        server.local_addr().unwrap().port(),
        MAX_PEERS,
    );

    // Every setup slot taken through the relay, with throwaway keys and no proof.
    let mut held = Vec::new();
    for _ in 0..MAX_PENDING {
        let endpoint = relay_endpoint(&relay, false).await;
        let conn = hold_setup_slot(&endpoint, addr.clone()).await.unwrap();
        held.push((endpoint, conn));
    }

    let local = Local::bind(Proto::Tcp, 0).await.unwrap();
    let guest = start_join(relay_endpoint(&relay, false).await, ticket_of(&host), local).unwrap();
    wait_for(&guest, "the joiner to hear the host is busy", |i| {
        i.problem.as_ref().map(|p| p.kind) == Some(ErrorKind::Busy)
    })
    .await;
    // The host drops them within seconds (it took up to 20 before the proof)...
    tokio::time::timeout(Duration::from_secs(8), async {
        for (_, conn) in &held {
            conn.closed().await;
        }
    })
    .await
    .expect("connections without the code are dropped");
    // ...and the joiner, retrying, gets in.
    wait_for(&guest, "the joiner to connect", |i| i.phase == Phase::Connected).await;

    guest.stop().await;
    host.stop().await;
}

/// Sends `proof` as the first stream, like a joiner. Returns the stream the answer comes on.
async fn send_proof(conn: &Connection, proof: &[u8]) -> RecvStream {
    let (mut send, recv) = conn.open_bi().await.unwrap();
    send.write_all(proof).await.unwrap();
    send.finish().unwrap();
    recv
}

#[tokio::test]
async fn proof_only_works_on_its_own_connection() {
    let host = local_share(Proto::Tcp, 9).await;
    let ticket = ticket_of(&host);

    // A client of our own making is let in with the right proof.
    let first = local_endpoint(false).await;
    let conn = hold_setup_slot(&first, ticket.addr.clone()).await.unwrap();
    let copied = join_proof(&conn, &ticket.token).unwrap();
    let mut answer = send_proof(&conn, &copied).await;
    let mut ack = [0u8; 1];
    answer.read_exact(&mut ack).await.unwrap();
    assert_eq!(ack[0], ACK_OK);

    // The same proof on another connection, or a made-up one, is refused at once.
    for proof in [copied, [0u8; PROOF_LEN]] {
        let other = local_endpoint(false).await;
        let conn = hold_setup_slot(&other, ticket.addr.clone()).await.unwrap();
        send_proof(&conn, &proof).await;
        tokio::time::timeout(Duration::from_secs(1), conn.closed())
            .await
            .expect("refused before the proof deadline");
        assert_eq!(closed(&conn).kind, ErrorKind::WrongCode);
    }

    host.stop().await;
}

#[tokio::test]
async fn joiner_reconnects_after_a_drop() {
    let server = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let host = local_share_max(Proto::Tcp, server.local_addr().unwrap().port(), 1).await;
    let guest = local_join(ticket_of(&host)).await;
    wait_for(&guest, "the joiner to connect", |i| i.phase == Phase::Connected).await;

    // The host drops the connection: the joiner comes back and takes its own place again,
    // even though the share only has one.
    for conn in lock(&host.shared.conns).iter() {
        conn.close(0u32.into(), b"test drop");
    }
    wait_for(&guest, "the joiner to notice the drop", |i| {
        i.phase == Phase::Reconnecting
    })
    .await;
    wait_for(&guest, "the joiner to reconnect", |i| {
        i.phase == Phase::Connected && i.peers == 1
    })
    .await;
    let host_info = wait_for(&host, "the host to see the joiner again", |i| i.peers == 1).await;
    assert_eq!(host_info.refused, 0);

    guest.stop().await;
    host.stop().await;
}

#[tokio::test]
async fn local_port_in_use_is_reported() {
    let taken = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let port = taken.local_addr().unwrap().port();
    let err = Local::bind(Proto::Tcp, port).await.err().unwrap();
    assert_eq!(err, Problem::with(ErrorKind::PortInUse, port));
}

#[tokio::test]
async fn tcp_service_on_ipv6_loopback_only() {
    // Machines without IPv6 loopback can't run this one.
    let Ok(server) = TcpListener::bind((Ipv6Addr::LOCALHOST, 0)).await else {
        return;
    };
    let service = Service {
        port: server.local_addr().unwrap().port(),
        v6: AtomicBool::new(false),
    };
    if TcpStream::connect((Ipv4Addr::LOCALHOST, service.port)).await.is_ok() {
        return; // Something else listens on the same port number over IPv4.
    }
    service.connect_tcp().await.unwrap();
    assert!(
        service.v6.load(Ordering::Relaxed),
        "IPv6 should be tried first from now on"
    );
}
