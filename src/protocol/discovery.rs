//! RemSound's LAN/VPN peer discovery: every copy announces itself as a small JSON object on
//! UDP port 47821 every 1.5 s, by broadcast on each local subnet and by unicast to the
//! addresses it knows (broadcast doesn't cross a VPN such as Tailscale). Peers that go
//! quiet for 8 s are dropped. A computer on several networks is heard from all of its
//! addresses in turn: it's one peer, and each address expires by itself.
//!
//! The JSON uses .NET's default property names: `InstanceId`, `Name`, `AudioPort`,
//! `CanSend`, `CanReceive`.

use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub const DISCOVERY_PORT: u16 = 47821;
const ANNOUNCE_INTERVAL: Duration = Duration::from_millis(1500);
const PEER_EXPIRY: Duration = Duration::from_secs(8);
const HEARD_FROM_EXPIRY: Duration = Duration::from_secs(30);
const MAX_HEARD_FROM: usize = 64;
/// Addresses kept for one peer, and peers in all: anyone can send announcements.
const MAX_ADDRESSES: usize = 16;
const MAX_PEERS: usize = 256;

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Message {
    instance_id: Uuid,
    name: String,
    audio_port: i32,
    can_send: bool,
    can_receive: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DiscoveredPeer {
    pub instance_id: Uuid,
    pub name: String,
    /// Every address it announces from, never empty, in the order they were first heard.
    pub addresses: Vec<Ipv4Addr>,
    pub can_send: bool,
    pub can_receive: bool,
}

/// What this copy says about itself. Updated live as sending and receiving are toggled.
#[derive(Clone, Debug)]
pub struct Announcement {
    pub name: String,
    pub can_send: bool,
    pub can_receive: bool,
    /// Announced to directly as well as by broadcast: the peers the user has added.
    pub unicast: Vec<Ipv4Addr>,
}

/// A peer as last announced, and when each of its addresses was last heard, first heard first.
struct Record {
    peer: DiscoveredPeer,
    seen: Vec<(Ipv4Addr, Instant)>,
}

/// Files an announcement that came from `from`.
fn note(peers: &mut HashMap<Uuid, Record>, peer: DiscoveredPeer, from: Ipv4Addr, now: Instant) {
    expire(peers, now);
    if peers.len() >= MAX_PEERS && !peers.contains_key(&peer.instance_id) {
        return;
    }
    let record =
        peers.entry(peer.instance_id).or_insert_with(|| Record { peer: peer.clone(), seen: Vec::new() });
    match record.seen.iter().position(|(address, _)| *address == from) {
        Some(index) => record.seen[index].1 = now,
        None if record.seen.len() < MAX_ADDRESSES => record.seen.push((from, now)),
        None => return,
    }
    let addresses = record.seen.iter().map(|(address, _)| *address).collect();
    record.peer = DiscoveredPeer { addresses, ..peer };
}

/// Drops addresses, and with the last one the peer, that have gone quiet.
fn expire(peers: &mut HashMap<Uuid, Record>, now: Instant) {
    peers.retain(|_, record| {
        record.seen.retain(|(_, seen)| now.saturating_duration_since(*seen) <= PEER_EXPIRY);
        record.peer.addresses = record.seen.iter().map(|(address, _)| *address).collect();
        !record.seen.is_empty()
    });
}

struct Shared {
    instance_id: Uuid,
    announcement: Mutex<Announcement>,
    peers: Mutex<HashMap<Uuid, Record>>,
    heard_from: Mutex<HashMap<Ipv4Addr, Instant>>,
    stop: AtomicBool,
    error: Mutex<Option<String>>,
}

pub struct Discovery {
    shared: Arc<Shared>,
    threads: Vec<JoinHandle<()>>,
}

fn parse(payload: &[u8], from: Ipv4Addr, own_id: Uuid) -> Option<DiscoveredPeer> {
    let message: Message = serde_json::from_slice(payload).ok()?;
    if message.instance_id == own_id || message.instance_id.is_nil() {
        return None;
    }
    u16::try_from(message.audio_port).ok().filter(|p| *p > 0)?;
    // Control characters have no place in a list row, and a NUL can't even be shown.
    let name: String = message.name.chars().filter(|c| !c.is_control()).collect();
    let mut name = name.trim().to_string();
    if name.is_empty() {
        name = from.to_string();
    }
    name = name.chars().take(128).collect();
    Some(DiscoveredPeer {
        instance_id: message.instance_id,
        name,
        addresses: vec![from],
        can_send: message.can_send,
        can_receive: message.can_receive,
    })
}

fn broadcast_addresses() -> Vec<Ipv4Addr> {
    let mut out = vec![Ipv4Addr::BROADCAST];
    if let Ok(interfaces) = if_addrs::get_if_addrs() {
        for interface in interfaces {
            if interface.is_loopback() {
                continue;
            }
            if let if_addrs::IfAddr::V4(v4) = interface.addr {
                let broadcast = v4.broadcast.unwrap_or_else(|| {
                    Ipv4Addr::from(u32::from(v4.ip) | !u32::from(v4.netmask))
                });
                if !out.contains(&broadcast) {
                    out.push(broadcast);
                }
            }
        }
    }
    out
}

fn bind_listener() -> Result<UdpSocket, String> {
    use socket2::{Domain, Protocol, Socket, Type};
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP)).map_err(|e| e.to_string())?;
    let _ = socket.set_reuse_address(true);
    let _ = socket.set_broadcast(true);
    let address = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, DISCOVERY_PORT));
    socket
        .bind(&address.into())
        .map_err(|e| format!("discovery port {DISCOVERY_PORT}: {e}"))?;
    let socket: UdpSocket = socket.into();
    socket.set_read_timeout(Some(Duration::from_millis(250))).map_err(|e| e.to_string())?;
    Ok(socket)
}

impl Discovery {
    pub fn start(instance_id: Uuid, announcement: Announcement) -> Self {
        let shared = Arc::new(Shared {
            instance_id,
            announcement: Mutex::new(announcement),
            peers: Mutex::new(HashMap::new()),
            heard_from: Mutex::new(HashMap::new()),
            stop: AtomicBool::new(false),
            error: Mutex::new(None),
        });
        let mut threads = Vec::new();

        let listen = shared.clone();
        threads.push(thread::spawn(move || {
            let socket = loop {
                if listen.stop.load(Ordering::Relaxed) {
                    return;
                }
                match bind_listener() {
                    Ok(socket) => {
                        *listen.error.lock().unwrap() = None;
                        break socket;
                    }
                    Err(e) => {
                        *listen.error.lock().unwrap() = Some(e);
                        thread::sleep(Duration::from_secs(2));
                    }
                }
            };
            let mut buf = [0u8; 2048];
            while !listen.stop.load(Ordering::Relaxed) {
                let Ok((n, SocketAddr::V4(from))) = socket.recv_from(&mut buf) else { continue };
                let Some(peer) = parse(&buf[..n], *from.ip(), listen.instance_id) else { continue };
                let now = Instant::now();
                {
                    let mut heard = listen.heard_from.lock().unwrap();
                    heard.insert(*from.ip(), now);
                    if heard.len() > MAX_HEARD_FROM
                        && let Some(oldest) = heard.iter().min_by_key(|(_, t)| **t).map(|(a, _)| *a) {
                            heard.remove(&oldest);
                        }
                }
                note(&mut listen.peers.lock().unwrap(), peer, *from.ip(), now);
            }
        }));

        let announce = shared.clone();
        threads.push(thread::spawn(move || {
            let Ok(socket) = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0)) else { return };
            let _ = socket.set_broadcast(true);
            let mut broadcasts = broadcast_addresses();
            let mut last_refresh = Instant::now();
            let mut last_sent: Option<Instant> = None;
            while !announce.stop.load(Ordering::Relaxed) {
                let now = Instant::now();
                if last_sent.is_none_or(|t| now - t >= ANNOUNCE_INTERVAL) {
                    last_sent = Some(now);
                    if now - last_refresh > Duration::from_secs(30) {
                        broadcasts = broadcast_addresses();
                        last_refresh = now;
                    }
                    let current = announce.announcement.lock().unwrap().clone();
                    let message = Message {
                        instance_id: announce.instance_id,
                        name: current.name.clone(),
                        audio_port: crate::protocol::packet::AUDIO_PORT as i32,
                        can_send: current.can_send,
                        can_receive: current.can_receive,
                    };
                    let bytes = serde_json::to_vec(&message).unwrap_or_default();
                    let mut targets = broadcasts.clone();
                    targets.extend(current.unicast.iter().copied());
                    {
                        let mut heard = announce.heard_from.lock().unwrap();
                        heard.retain(|_, t| now - *t <= HEARD_FROM_EXPIRY);
                        targets.extend(heard.keys().copied());
                    }
                    targets.sort();
                    targets.dedup();
                    for target in targets {
                        let _ = socket.send_to(&bytes, SocketAddrV4::new(target, DISCOVERY_PORT));
                    }
                    expire(&mut announce.peers.lock().unwrap(), now);
                }
                thread::sleep(Duration::from_millis(100));
            }
        }));

        Self { shared, threads }
    }

    pub fn set_announcement(&self, announcement: Announcement) {
        *self.shared.announcement.lock().unwrap() = announcement;
    }

    /// Everyone heard within the last 8 seconds, sorted by name.
    pub fn peers(&self) -> Vec<DiscoveredPeer> {
        let mut records = self.shared.peers.lock().unwrap();
        expire(&mut records, Instant::now());
        let mut peers: Vec<DiscoveredPeer> = records.values().map(|record| record.peer.clone()).collect();
        peers.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()).then(a.instance_id.cmp(&b.instance_id)));
        peers
    }

    pub fn error(&self) -> Option<String> {
        self.shared.error.lock().unwrap().clone()
    }
}

impl Drop for Discovery {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_remsound_announcements() {
        let own = Uuid::new_v4();
        let json = br#"{"InstanceId":"0f8fad5b-d9cb-469f-a165-70867728950e","Name":" hermes ","AudioPort":47830,"CanSend":true,"CanReceive":false}"#;
        let peer = parse(json, Ipv4Addr::new(10, 0, 0, 2), own).unwrap();
        assert_eq!(peer.name, "hermes");
        assert_eq!(peer.addresses, [Ipv4Addr::new(10, 0, 0, 2)]);
        assert!(peer.can_send && !peer.can_receive);
        let bad_port = br#"{"InstanceId":"0f8fad5b-d9cb-469f-a165-70867728950e","Name":"x","AudioPort":99999,"CanSend":true,"CanReceive":true}"#;
        assert!(parse(bad_port, Ipv4Addr::LOCALHOST, own).is_none());
        let message = Message { instance_id: own, name: "me".into(), audio_port: 47830, can_send: true, can_receive: true };
        let text = serde_json::to_string(&message).unwrap();
        assert!(text.contains("\"InstanceId\"") && text.contains("\"CanReceive\":true"));
        assert!(parse(text.as_bytes(), Ipv4Addr::LOCALHOST, own).is_none());
    }

    #[test]
    fn a_peer_on_two_networks_is_one_peer_whose_addresses_expire_one_by_one() {
        let (lan, vpn) = (Ipv4Addr::new(192, 168, 1, 20), Ipv4Addr::new(100, 64, 0, 20));
        let start = Instant::now();
        let peer = |from| DiscoveredPeer {
            instance_id: Uuid::from_u128(7),
            name: "hermes".into(),
            addresses: vec![from],
            can_send: true,
            can_receive: true,
        };
        let mut peers = HashMap::new();
        note(&mut peers, peer(lan), lan, start);
        note(&mut peers, peer(vpn), vpn, start + Duration::from_secs(1));
        note(&mut peers, peer(lan), lan, start + Duration::from_secs(2));
        assert_eq!(peers.len(), 1);
        assert_eq!(peers[&Uuid::from_u128(7)].peer.addresses, [lan, vpn], "in a steady order");
        expire(&mut peers, start + Duration::from_millis(9500));
        assert_eq!(peers[&Uuid::from_u128(7)].peer.addresses, [lan]);
        expire(&mut peers, start + Duration::from_secs(11));
        assert!(peers.is_empty());
    }
}
