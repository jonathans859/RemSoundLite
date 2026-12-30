//! Which computer is which.
//!
//! A computer on a local network and a VPN has several addresses, gets new ones over time, and
//! RemSound gives itself a new id at every start. So a saved peer is one computer with every
//! address it has been seen at, and it's recognised again
//!
//! 1. by a known address, as long as the name it announces still fits (an address can be handed
//!    to another computer), or
//! 2. by the name it announces, when exactly one computer and one saved peer have that name.
//!
//! None of this lets anyone in: audio and requests to connect still need the password.

use std::net::Ipv4Addr;

use uuid::Uuid;

use crate::engine::IncomingPeer;
use crate::profile::SavedPeer;
use crate::protocol::discovery::DiscoveredPeer;
use crate::routes;

/// The most addresses kept per peer. The oldest learned one makes room for a new one.
const MAX_ADDRESSES: usize = 8;

/// A computer that is on the network right now: announcing itself, asking to connect, or both.
#[derive(Clone, Debug, PartialEq)]
pub struct Computer {
    /// Its id this time round. More than one for a moment, just after it restarted.
    pub ids: Vec<Uuid>,
    /// The name it announces; empty while it has only asked to connect.
    pub name: String,
    /// Never empty; the first is the one heard first.
    pub addresses: Vec<Ipv4Addr>,
    /// From discovery: (sends audio, receives audio). `None` when it only asked to connect.
    pub offers: Option<(bool, bool)>,
    /// The address it asked to connect from: it has ticked us and proved it holds the password.
    pub wants: Option<Ipv4Addr>,
}

impl Computer {
    pub fn has_address(&self, address: Ipv4Addr) -> bool {
        self.addresses.contains(&address)
    }

    /// What to call it when you haven't: its name, or its address until it says one.
    pub fn label(&self) -> String {
        if self.name.is_empty() { self.addresses[0].to_string() } else { self.name.clone() }
    }
}

fn same_name(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

fn add_missing(list: &mut Vec<Ipv4Addr>, more: &[Ipv4Addr]) {
    for address in more {
        if !list.contains(address) {
            list.push(*address);
        }
    }
}

/// Everyone on the network, one entry per computer however many addresses it has.
pub fn computers(discovered: &[DiscoveredPeer], incoming: &[IncomingPeer]) -> Vec<Computer> {
    let mut out: Vec<Computer> = Vec::new();
    for peer in discovered {
        // The same name at the same address is the same computer with a new id: it restarted,
        // and its old id hasn't expired yet.
        let known = out
            .iter_mut()
            .find(|c| same_name(&c.name, &peer.name) && peer.addresses.iter().any(|a| c.has_address(*a)));
        match known {
            Some(computer) => {
                computer.ids.push(peer.instance_id);
                add_missing(&mut computer.addresses, &peer.addresses);
            }
            None => out.push(Computer {
                ids: vec![peer.instance_id],
                name: peer.name.clone(),
                addresses: peer.addresses.clone(),
                offers: Some((peer.can_send, peer.can_receive)),
                wants: None,
            }),
        }
    }
    for request in incoming {
        let index = out
            .iter()
            .position(|c| c.ids.contains(&request.instance_id))
            .or_else(|| out.iter().position(|c| c.has_address(request.address)));
        match index {
            Some(index) => {
                out[index].wants = Some(request.address);
                add_missing(&mut out[index].addresses, &[request.address]);
            }
            None => out.push(Computer {
                ids: vec![request.instance_id],
                name: String::new(),
                addresses: vec![request.address],
                offers: None,
                wants: Some(request.address),
            }),
        }
    }
    out
}

/// For each saved peer, the computer it is, if that is on the network. Several saved peers can
/// turn out to be the same computer; two computers are never the same saved peer.
pub fn assign(saved: &[SavedPeer], computers: &[Computer]) -> Vec<Option<usize>> {
    let mut assigned: Vec<Option<usize>> = saved
        .iter()
        .map(|peer| {
            let known = peer.addresses();
            let mut best: Option<((bool, usize), usize)> = None;
            for (index, computer) in computers.iter().enumerate() {
                let shared: Vec<Ipv4Addr> = known.iter().copied().filter(|a| computer.has_address(*a)).collect();
                // Another name at a known address is another computer that was given the address,
                // except at a Tailscale address, which stays with its computer.
                let name_fits = peer.announced.is_empty()
                    || computer.name.is_empty()
                    || same_name(&peer.announced, &computer.name)
                    || shared.iter().any(|a| routes::is_tailscale(*a));
                if shared.is_empty() || !name_fits {
                    continue;
                }
                let first = known.first().is_some_and(|a| computer.has_address(*a));
                let score = (first, shared.len());
                if best.is_none_or(|(other, _)| score > other) {
                    best = Some((score, index));
                }
            }
            best.map(|(_, index)| index)
        })
        .collect();
    for index in 0..saved.len() {
        let name = &saved[index].announced;
        if assigned[index].is_some() || name.is_empty() {
            continue;
        }
        if saved.iter().filter(|p| same_name(&p.announced, name)).count() != 1 {
            continue;
        }
        let mut named = computers.iter().enumerate().filter(|(_, c)| same_name(&c.name, name));
        if let (Some((computer, _)), None) = (named.next(), named.next())
            && !assigned.contains(&Some(computer))
        {
            assigned[index] = Some(computer);
        }
    }
    assigned
}

#[derive(Debug, Default, PartialEq)]
pub struct Learned {
    /// Something in the saved peers changed.
    pub changed: bool,
    /// Peers that turned out to be one computer and are one entry now: (kept, gone) as shown.
    pub merged: Vec<(String, String)>,
}

/// Brings the saved peers up to date with who is on the network: remembers names and new
/// addresses, takes away addresses that belong to another computer now, and makes one peer of
/// several that are the same computer.
pub fn learn(saved: &mut Vec<SavedPeer>, computers: &[Computer]) -> Learned {
    let before = saved.clone();
    let mut assigned = assign(saved, computers);
    let mut merged = Vec::new();

    let mut index = 0;
    while index < saved.len() {
        let first = assigned[index].and_then(|c| assigned[..index].iter().position(|a| *a == Some(c)));
        let Some(first) = first else {
            index += 1;
            continue;
        };
        let gone = saved.remove(index);
        assigned.remove(index);
        merged.push((saved[first].label(), gone.label()));
        let kept = &mut saved[first];
        if kept.name.trim().is_empty() {
            kept.name = gone.name.clone();
        }
        kept.active |= gone.active;
        for address in gone.addresses() {
            kept.add_address(address);
        }
    }

    for (index, computer) in computers.iter().enumerate() {
        for (peer, is) in saved.iter_mut().zip(&assigned) {
            if *is == Some(index) {
                if !computer.name.is_empty() {
                    peer.announced = computer.name.clone();
                }
                for address in &computer.addresses {
                    peer.add_address(*address);
                }
            } else {
                // Two programs can announce from one computer: only take the address away if
                // this peer isn't at it as well.
                let there = is.map(|c| &computers[c]);
                for address in &computer.addresses {
                    if !there.is_some_and(|c| c.has_address(*address)) {
                        peer.remove_address(*address);
                    }
                }
            }
        }
    }
    for (peer, is) in saved.iter_mut().zip(&assigned) {
        let live = |address: Ipv4Addr| is.is_some_and(|c| computers[c].has_address(address));
        while peer.addresses().len() > MAX_ADDRESSES {
            let addresses = peer.addresses();
            let oldest = addresses[1..].iter().copied().find(|a| !live(*a)).unwrap_or(addresses[1]);
            peer.remove_address(oldest);
        }
    }
    Learned { changed: *saved != before, merged }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LAN: Ipv4Addr = Ipv4Addr::new(192, 168, 1, 20);
    const LAN2: Ipv4Addr = Ipv4Addr::new(192, 168, 1, 77);
    const VPN: Ipv4Addr = Ipv4Addr::new(100, 64, 0, 20);

    fn heard(id: Uuid, name: &str, addresses: &[Ipv4Addr]) -> DiscoveredPeer {
        DiscoveredPeer {
            instance_id: id,
            name: name.into(),
            addresses: addresses.to_vec(),
            can_send: true,
            can_receive: true,
        }
    }

    fn on_network(name: &str, addresses: &[Ipv4Addr]) -> Computer {
        computers(&[heard(Uuid::new_v4(), name, addresses)], &[]).remove(0)
    }

    fn peer(announced: &str, addresses: &[Ipv4Addr]) -> SavedPeer {
        let mut peer = SavedPeer::new(addresses[0], true);
        peer.announced = announced.into();
        for address in addresses {
            peer.add_address(*address);
        }
        peer
    }

    #[test]
    fn a_restarted_computer_is_one_computer_while_its_old_id_lingers() {
        let new = Uuid::new_v4();
        let list = computers(&[heard(Uuid::new_v4(), "hermes", &[LAN, VPN]), heard(new, "hermes", &[VPN])], &[]);
        assert_eq!(list.len(), 1);
        assert!(list[0].ids.contains(&new));
        assert_eq!(list[0].addresses, [LAN, VPN]);
    }

    #[test]
    fn two_computers_with_one_name_stay_two() {
        let list = computers(&[heard(Uuid::new_v4(), "iPhone", &[LAN]), heard(Uuid::new_v4(), "iPhone", &[LAN2])], &[]);
        assert_eq!(list.len(), 2);
    }

    #[test]
    fn a_request_belongs_to_the_computer_with_its_id_whatever_address_it_came_from() {
        let id = Uuid::new_v4();
        let list = computers(&[heard(id, "hermes", &[LAN])], &[IncomingPeer { address: VPN, instance_id: id }]);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].wants, Some(VPN));
        assert_eq!(list[0].addresses, [LAN, VPN]);
        let unknown = computers(&[], &[IncomingPeer { address: VPN, instance_id: id }]);
        assert_eq!(unknown[0].label(), "100.64.0.20");
    }

    #[test]
    fn a_peer_learns_its_name_and_its_other_address() {
        let mut saved = vec![SavedPeer::new(LAN, true)];
        assert!(learn(&mut saved, &[on_network("hermes", &[LAN, VPN])]).changed);
        assert_eq!(saved[0].announced, "hermes");
        assert_eq!(saved[0].addresses(), [LAN, VPN]);
        assert!(!learn(&mut saved, &[on_network("hermes", &[VPN, LAN])]).changed, "nothing new, nothing to save");
    }

    #[test]
    fn two_entries_for_one_computer_become_one() {
        let mut lan = SavedPeer::new(LAN, false);
        let mut vpn = SavedPeer::new(VPN, true);
        lan.name = String::new();
        vpn.name = "Living room".into();
        let id = lan.id;
        let mut saved = vec![lan, vpn];
        let learned = learn(&mut saved, &[on_network("hermes", &[VPN, LAN])]);
        assert_eq!(learned.merged, [(LAN.to_string(), "Living room".to_string())]);
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].id, id);
        assert_eq!(saved[0].name, "Living room");
        assert!(saved[0].active, "ticked if either was");
        assert_eq!(saved[0].addresses(), [LAN, VPN]);
    }

    #[test]
    fn a_new_address_is_found_by_name_only_when_the_name_is_unique() {
        let saved = vec![peer("hermes", &[LAN])];
        assert_eq!(assign(&saved, &[on_network("Hermes", &[LAN2])]), [Some(0)]);
        let two = [on_network("hermes", &[LAN2]), on_network("hermes", &[VPN])];
        assert_eq!(assign(&saved, &two), [None]);
        let twins = vec![peer("hermes", &[LAN]), peer("hermes", &[VPN])];
        assert_eq!(assign(&twins, &[on_network("hermes", &[LAN2])]), [None, None]);
    }

    #[test]
    fn an_address_handed_to_another_computer_goes_with_it() {
        // studio now has the address hermes used to have.
        let mut saved = vec![peer("hermes", &[LAN, VPN]), peer("studio", &[LAN2])];
        learn(&mut saved, &[on_network("studio", &[LAN])]);
        assert_eq!(saved[0].addresses(), [VPN]);
        assert_eq!(saved[1].addresses(), [LAN2, LAN]);
        // The same for a computer that isn't saved, even if it was the only address.
        let mut saved = vec![peer("hermes", &[LAN])];
        learn(&mut saved, &[on_network("studio", &[LAN])]);
        assert!(saved[0].addresses().is_empty());
        assert_eq!(saved[0].label(), "hermes");
        // hermes turns up elsewhere and is itself again.
        learn(&mut saved, &[on_network("studio", &[LAN]), on_network("hermes", &[LAN2])]);
        assert_eq!(saved[0].addresses(), [LAN2]);
    }

    #[test]
    fn a_renamed_computer_is_still_known_by_its_tailscale_address() {
        let mut saved = vec![peer("hermes", &[VPN])];
        learn(&mut saved, &[on_network("apollo", &[VPN, LAN])]);
        assert_eq!(saved[0].announced, "apollo");
        assert_eq!(saved[0].addresses(), [VPN, LAN]);
    }

    #[test]
    fn a_namesake_doesnt_share_a_peer_with_the_right_computer() {
        let mut saved = vec![peer("iPhone", &[VPN, LAN])];
        let list = [on_network("iPhone", &[LAN]), on_network("iPhone", &[VPN])];
        assert_eq!(assign(&saved, &list), [Some(1)], "the first address decides");
        learn(&mut saved, &list);
        assert_eq!(saved[0].addresses(), [VPN]);
    }

    #[test]
    fn old_addresses_make_room_and_the_first_one_stays() {
        let mut saved = vec![peer("hermes", &[VPN])];
        for last in 1..=30 {
            learn(&mut saved, &[on_network("hermes", &[Ipv4Addr::new(192, 168, 1, last)])]);
        }
        let addresses = saved[0].addresses();
        assert_eq!(addresses.len(), MAX_ADDRESSES);
        assert_eq!(addresses[0], VPN);
        assert_eq!(*addresses.last().unwrap(), Ipv4Addr::new(192, 168, 1, 30));
    }
}
