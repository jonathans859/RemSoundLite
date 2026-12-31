//! Which of a peer's addresses to use. Every address of a ticked peer is pinged once a second;
//! audio goes to one of them: the local network if the peer answers there, else whatever does.
//! It stays there until that stops answering, or until something better has worked for a while.
//!
//! An answer alone doesn't make an address good: a computer answers pings from anyone, but plays
//! only what comes from an address it has for us. An older version, or RemSound itself, may have
//! just our VPN address, and drops what we send to it over the local network. What shows that it
//! knows us there is that it pings us from there: it only pings the addresses of its own peers.

use std::collections::HashSet;
use std::net::Ipv4Addr;
use std::time::{Duration, Instant};

/// An address counts as working for this long after its last answer to a ping.
const WORKING: Duration = Duration::from_secs(3);
/// The peer counts as calling us from an address for this long after its last ping from there.
const CALLING: Duration = Duration::from_secs(6);
/// A better address has to answer this long without a break before audio moves to it, so a
/// weak Wi-Fi connection doesn't make it jump back and forth.
const SETTLED: Duration = Duration::from_secs(15);

/// How an address is reached, best first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Link {
    Local,
    Vpn,
    Elsewhere,
}

impl Link {
    pub fn label(self) -> &'static str {
        match self {
            Link::Local => "local network",
            Link::Vpn => "VPN",
            Link::Elsewhere => "another network",
        }
    }
}

/// Tailscale gives every computer an address of its own in 100.64.0.0/10 and never hands it on.
pub fn is_tailscale(address: Ipv4Addr) -> bool {
    let [a, b, ..] = address.octets();
    a == 100 && (64..128).contains(&b)
}

/// One of this computer's own network connections.
#[derive(Clone, Debug)]
pub struct Network {
    pub ip: Ipv4Addr,
    pub mask: Ipv4Addr,
    pub vpn: bool,
}

fn is_vpn_adapter(name: &str) -> bool {
    const NAMES: [&str; 11] = [
        "tailscale", "zerotier", "wireguard", "wintun", "hamachi", "openvpn", "nordlynx", "radmin", "netbird", "vpn", "tap-",
    ];
    let name = name.to_lowercase();
    NAMES.iter().any(|n| name.contains(n))
}

pub fn networks() -> Vec<Network> {
    if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|interface| match interface.addr {
            if_addrs::IfAddr::V4(v4) => Some(Network {
                ip: v4.ip,
                mask: v4.netmask,
                vpn: is_tailscale(v4.ip) || is_vpn_adapter(&interface.name),
            }),
            if_addrs::IfAddr::V6(_) => None,
        })
        .collect()
}

pub fn link(address: Ipv4Addr, networks: &[Network]) -> Link {
    if is_tailscale(address) {
        return Link::Vpn;
    }
    if address.is_loopback() {
        return Link::Local;
    }
    let same = |n: &&Network| u32::from(n.ip) & u32::from(n.mask) == u32::from(address) & u32::from(n.mask);
    // An address on both is on the local network.
    match networks.iter().filter(|n| !n.mask.is_unspecified()).filter(same).map(|n| n.vpn).min() {
        Some(false) => Link::Local,
        Some(true) => Link::Vpn,
        None => Link::Elsewhere,
    }
}

/// One address of a ticked peer, and how it has been answering.
#[derive(Clone, Debug)]
pub struct Route {
    pub address: Ipv4Addr,
    pub link: Link,
    /// Since when it has been answering without a break.
    pub working_since: Option<Instant>,
    pub last_pong: Option<Instant>,
    /// When the peer last pinged us from here.
    pub last_call: Option<Instant>,
    pub rtt_ms: Option<u32>,
}

impl Route {
    pub fn new(address: Ipv4Addr, link: Link) -> Self {
        Self { address, link, working_since: None, last_pong: None, last_call: None, rtt_ms: None }
    }

    pub fn answered(&mut self, now: Instant, rtt: u32) {
        if !self.works(now) {
            self.working_since = Some(now);
        }
        self.last_pong = Some(now);
        self.rtt_ms = Some(match self.rtt_ms {
            Some(old) => (old * 7 + rtt * 3) / 10,
            None => rtt,
        });
    }

    /// The peer pinged us from this address.
    pub fn called(&mut self, now: Instant) {
        self.last_call = Some(now);
    }

    fn calls(&self, now: Instant) -> bool {
        self.last_call.is_some_and(|t| now.saturating_duration_since(t) < CALLING)
    }

    pub fn works(&self, now: Instant) -> bool {
        self.last_pong.is_some_and(|t| now.saturating_duration_since(t) < WORKING)
    }
}

/// The address to use now. `announcing` are the addresses discovery hears, for peers that
/// answer nowhere (yet).
pub fn choose(routes: &[Route], current: Option<Ipv4Addr>, announcing: &HashSet<Ipv4Addr>, now: Instant) -> Option<Ipv4Addr> {
    let current = current.and_then(|address| routes.iter().find(|r| r.address == address));
    // Where it calls from, if it does so anywhere: elsewhere it may not know us (yet).
    let any_calls = routes.iter().any(|r| r.works(now) && r.calls(now));
    let good = |r: &Route| r.works(now) && (r.calls(now) || !any_calls);
    let best = routes.iter().filter(|r| good(r)).min_by_key(|r| (r.link, r.rtt_ms));
    match (current, best) {
        (Some(current), Some(_)) if good(current) => {
            let settled = |r: &&Route| {
                r.link < current.link
                    && good(r)
                    && r.working_since.is_some_and(|t| now.saturating_duration_since(t) >= SETTLED)
            };
            let better = routes.iter().filter(settled).min_by_key(|r| (r.link, r.rtt_ms));
            Some(better.unwrap_or(current).address)
        }
        (_, Some(best)) => Some(best.address),
        // Nothing answers: stay, unless the peer can only be heard somewhere else.
        (Some(current), None) if announcing.contains(&current.address) => Some(current.address),
        (current, None) => routes
            .iter()
            .filter(|r| announcing.contains(&r.address))
            .min_by_key(|r| r.link)
            .or(current)
            .or_else(|| routes.iter().min_by_key(|r| r.link))
            .map(|r| r.address),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LAN: Ipv4Addr = Ipv4Addr::new(192, 168, 1, 20);
    const VPN: Ipv4Addr = Ipv4Addr::new(100, 64, 0, 20);

    fn nets() -> Vec<Network> {
        let net = |ip: [u8; 4], mask: [u8; 4], vpn| Network { ip: ip.into(), mask: mask.into(), vpn };
        vec![
            net([192, 168, 1, 5], [255, 255, 255, 0], false),
            net([100, 64, 0, 5], [255, 255, 255, 255], true),
            net([10, 147, 17, 5], [255, 255, 255, 0], true),
        ]
    }

    #[test]
    fn links_are_told_apart() {
        assert_eq!(link(LAN, &nets()), Link::Local);
        assert_eq!(link(VPN, &nets()), Link::Vpn);
        assert_eq!(link(Ipv4Addr::new(10, 147, 17, 9), &nets()), Link::Vpn);
        assert_eq!(link(Ipv4Addr::new(203, 0, 113, 4), &nets()), Link::Elsewhere);
        assert_eq!(link(Ipv4Addr::new(192, 168, 2, 20), &nets()), Link::Elsewhere);
        assert!(is_vpn_adapter("ZeroTier One [abc]") && !is_vpn_adapter("Ethernet 2"));
    }

    fn answer_every_second(route: &mut Route, from: Instant, seconds: std::ops::Range<u64>) {
        for second in seconds {
            route.answered(from + Duration::from_secs(second), 5);
        }
    }

    #[test]
    fn audio_takes_what_answers_and_moves_to_the_local_network_once_it_has_settled() {
        let start = Instant::now();
        let at = |seconds: u64| start + Duration::from_secs(seconds);
        let none = HashSet::new();
        let mut routes = [Route::new(LAN, Link::Local), Route::new(VPN, Link::Vpn)];
        assert_eq!(choose(&routes, None, &none, start), Some(LAN), "nothing known yet: try the local network");
        answer_every_second(&mut routes[1], start, 0..60);
        assert_eq!(choose(&routes, Some(LAN), &none, at(1)), Some(VPN), "only the VPN answers");
        answer_every_second(&mut routes[0], start, 40..50);
        assert_eq!(choose(&routes, Some(VPN), &none, at(49)), Some(VPN), "the local network is too new");
        answer_every_second(&mut routes[0], start, 50..60);
        assert_eq!(choose(&routes, Some(VPN), &none, at(59)), Some(LAN));
    }

    #[test]
    fn audio_goes_where_the_peer_knows_us() {
        let start = Instant::now();
        let at = |seconds: u64| start + Duration::from_secs(seconds);
        let none = HashSet::new();
        let mut routes = [Route::new(LAN, Link::Local), Route::new(VPN, Link::Vpn)];
        // It answers at both, but only has our VPN address.
        for route in &mut routes {
            answer_every_second(route, start, 0..60);
        }
        assert_eq!(choose(&routes, Some(LAN), &none, at(59)), Some(LAN), "it hasn't ticked us at all: as good as any");
        routes[1].called(at(58));
        assert_eq!(choose(&routes, Some(LAN), &none, at(59)), Some(VPN));
        assert_eq!(choose(&routes, Some(VPN), &none, at(59)), Some(VPN), "never back while it doesn't call from there");
        // Then it learns the other one.
        routes[0].called(at(59));
        assert_eq!(choose(&routes, Some(VPN), &none, at(59)), Some(LAN));
    }

    #[test]
    fn audio_leaves_an_address_that_stopped_answering() {
        let start = Instant::now();
        let mut routes = [Route::new(LAN, Link::Local), Route::new(VPN, Link::Vpn)];
        answer_every_second(&mut routes[0], start, 0..10);
        answer_every_second(&mut routes[1], start, 0..20);
        let now = start + Duration::from_secs(11);
        assert_eq!(choose(&routes, Some(LAN), &HashSet::new(), now), Some(LAN), "two missed answers are nothing");
        let now = start + Duration::from_secs(13);
        assert_eq!(choose(&routes, Some(LAN), &HashSet::new(), now), Some(VPN));
        // A break starts the settling time again.
        answer_every_second(&mut routes[0], start, 18..20);
        assert_eq!(routes[0].working_since, Some(start + Duration::from_secs(18)));
    }

    #[test]
    fn a_peer_that_answers_nowhere_is_tried_where_it_announces_itself() {
        let routes = [Route::new(LAN, Link::Local), Route::new(VPN, Link::Vpn)];
        let now = Instant::now();
        assert_eq!(choose(&routes, Some(LAN), &HashSet::from([VPN]), now), Some(VPN));
        assert_eq!(choose(&routes, Some(LAN), &HashSet::new(), now), Some(LAN));
        assert_eq!(choose(&[], Some(LAN), &HashSet::new(), now), None);
    }
}
