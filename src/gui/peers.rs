//! The peers list: your saved peers, then everyone else on the network, one row per computer
//! with its state in words. A tick means connected; ticking someone new saves them.
//!
//! A list box raises a focus event for every row that is selected or rewritten while selected,
//! even when the focus is elsewhere, and a screen reader then reads the row again or loses
//! track of the focus. So:
//! * without the focus, the list is rebuilt but nothing is selected; the selected row is
//!   remembered in `State::selected` and selected when the focus arrives;
//! * with the focus, no row moves or goes away: rows change in place, new ones are added at
//!   the end. The row you're on is only rewritten when its state really changed: the screen
//!   reader then reads it once more, which takes the place of a spoken message.

use std::ffi::CString;
use std::net::Ipv4Addr;
use std::time::{Duration, Instant};

use uuid::Uuid;
use wxdragon::prelude::*;

use super::{Deferred, ID_CONNECT, ID_REMOVE_PEER, ID_RENAME, Shared, State, Ui, changed, message, set_text, text};
use crate::engine::{Health, Snapshot};
use crate::peers::{self, Computer};
use crate::profile::{Profile, SavedPeer};
use crate::protocol::{ResolveError, resolve_peer};
use crate::speech;

const PLACEHOLDER: &str = "No peers yet. Computers on your network appear here, or add one by address or name.";
/// How long to wait for the name of a computer that asks to connect before calling it by its
/// address: its request can arrive a moment before its first announcement.
const NAME_WAIT: Duration = Duration::from_secs(4);
const MAX_REMOVED: usize = 50;
/// A state that is over in a moment, not worth reading out on the row you're on.
const CONNECTING: &str = "connecting";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowKey {
    Saved(Uuid),
    /// On the network, not saved.
    Found(Ipv4Addr),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub key: RowKey,
    /// What it's called, without its state.
    pub name: String,
    pub text: String,
    pub ticked: bool,
    pub addresses: Vec<Ipv4Addr>,
}

// ================================================================== what the list says

fn saved_state(peer: &SavedPeer, computer: Option<&Computer>, snapshot: &Snapshot) -> String {
    if !peer.active {
        let wants = computer.is_some_and(|c| c.wants.is_some());
        return if wants { "paused, wants to connect" } else { "paused" }.to_string();
    }
    let Some(now) = snapshot.peers.iter().find(|p| p.id == peer.id) else {
        return if peer.addresses().is_empty() { "not found" } else { CONNECTING }.to_string();
    };
    match now.health {
        _ if now.password_mismatch => "password differs from yours".to_string(),
        // It answers pings even so, but neither sends us anything nor plays what we send.
        Health::Healthy | Health::Stale if now.ticked_us == Some(false) => "answers, but hasn't ticked you".to_string(),
        Health::Healthy | Health::Stale => match now.addresses.iter().find(|a| a.in_use) {
            Some(address) => format!("connected, {}", address.link.label()),
            None => "connected".to_string(),
        },
        Health::Connecting => CONNECTING.to_string(),
        Health::Unreachable => "not answering".to_string(),
    }
}

/// The rows in their proper order: saved peers as saved, then the rest of the network by name.
pub fn rows(profile: &Profile, computers: &[Computer], snapshot: &Snapshot) -> Vec<Row> {
    let assigned = peers::assign(&profile.peers, computers);
    let mut out: Vec<Row> = Vec::new();
    for (peer, computer) in profile.peers.iter().zip(&assigned) {
        out.push(Row {
            key: RowKey::Saved(peer.id),
            name: peer.label(),
            text: saved_state(peer, computer.map(|c| &computers[c]), snapshot),
            ticked: peer.active,
            addresses: peer.addresses(),
        });
    }
    let mut found: Vec<Row> = Vec::new();
    for (index, computer) in computers.iter().enumerate() {
        if assigned.contains(&Some(index)) || computer.addresses.iter().all(|a| profile.peers.iter().any(|p| p.has_address(*a))) {
            continue;
        }
        found.push(Row {
            key: RowKey::Found(computer.addresses[0]),
            name: computer.label(),
            text: if computer.wants.is_some() { "wants to connect" } else { "on the network" }.to_string(),
            ticked: false,
            addresses: computer.addresses.clone(),
        });
    }
    found.sort_by_key(|row| (row.name.to_lowercase(), row.addresses.first().copied()));
    out.extend(found);
    // Two computers can have the same name: tell those apart by address.
    let names: Vec<String> = out.iter().map(|row| row.name.to_lowercase()).collect();
    for row in &mut out {
        let shared = names.iter().filter(|name| **name == row.name.to_lowercase()).count() > 1;
        row.text = match row.addresses.first().filter(|_| shared) {
            Some(address) => format!("{} ({address}), {}", row.name, row.text),
            None => format!("{}, {}", row.name, row.text),
        };
    }
    out
}

/// The rows to show while the list has the focus: those already there keep their places, and
/// new ones follow. `None` when a saved peer is gone, which takes a proper rebuild.
fn in_place(shown: &[Row], fresh: &[Row]) -> Option<Vec<Row>> {
    let mut used = vec![false; fresh.len()];
    let mut out = Vec::new();
    for row in shown {
        let same = fresh.iter().position(|f| f.key == row.key).or_else(|| match row.key {
            RowKey::Found(address) => fresh.iter().position(|f| f.addresses.contains(&address)),
            RowKey::Saved(_) => None,
        });
        match same.filter(|index| !used[*index]) {
            Some(index) => {
                used[index] = true;
                out.push(fresh[index].clone());
            }
            None if matches!(row.key, RowKey::Saved(_)) => return None,
            None => out.push(Row { text: format!("{}, no longer on the network", row.name), ticked: false, ..row.clone() }),
        }
    }
    out.extend(fresh.iter().zip(&used).filter(|(_, used)| !**used).map(|(row, _)| row.clone()));
    Some(out)
}

/// Where the selection belongs in `rows`: the same peer, even if it was saved in the meantime.
fn index_of(rows: &[Row], key: Option<RowKey>) -> Option<usize> {
    let key = key?;
    rows.iter().position(|row| row.key == key).or_else(|| match key {
        RowKey::Found(address) => rows.iter().position(|row| row.addresses.contains(&address)),
        RowKey::Saved(_) => None,
    })
}

// ================================================================== the control

/// Changes a row's text and keeps its tick. wxDragon offers this for `ListBox` only.
fn set_row_text(list: CheckListBox, index: usize, text: &str) {
    let pointer = list.handle_ptr();
    let Ok(text) = CString::new(text) else { return };
    if !pointer.is_null() {
        // Safe: a wxCheckListBox is a wxListBox (its only base class), and the pointer is live.
        unsafe { wxdragon::ffi::wxd_ListBox_SetString(pointer.cast(), index as u32, text.as_ptr()) };
    }
}

/// Clears and fills the list. An empty check list must never take the focus (wx asserts), so it
/// gets a placeholder row. The selection is only set when the list has the focus.
fn rebuild(ui: Ui, st: &mut State, fresh: Vec<Row>) {
    let before = index_of(&st.rows, st.selected);
    ui.peers.clear();
    if fresh.is_empty() {
        ui.peers.append(PLACEHOLDER);
    }
    for (index, row) in fresh.iter().enumerate() {
        ui.peers.append(&row.text);
        if row.ticked {
            ui.peers.check(index as u32, true);
        }
    }
    let index = index_of(&fresh, st.selected).or_else(|| before.map(|i| i.min(fresh.len().saturating_sub(1))));
    st.selected = index.and_then(|i| fresh.get(i)).map(|row| row.key);
    st.rows = fresh;
    if ui.peers.has_focus() {
        ui.peers.set_selection(index.unwrap_or(0) as u32, true);
        st.selected = st.rows.get(index.unwrap_or(0)).map(|row| row.key);
    }
}

/// Whether the focus is on this peer's row, so a change of its state is read from there.
pub fn is_on(ui: Ui, st: &State, id: Uuid) -> bool {
    st.selected == Some(RowKey::Saved(id)) && ui.peers.has_focus()
}

/// Brings the list up to date. `now` rebuilds it in its proper order, for when you changed it.
pub fn show(ui: Ui, state: &Shared, now: bool) {
    {
        let mut guard = state.borrow_mut();
        let st = &mut *guard;
        let fresh = rows(&st.profile, &st.computers, &st.snapshot);
        let kept = if ui.peers.has_focus() && !now && !st.rows.is_empty() { in_place(&st.rows, &fresh) } else { None };
        match kept {
            Some(mut new) => {
                let selected = ui.peers.get_selection().map(|i| i as usize);
                for (index, row) in new.iter_mut().enumerate() {
                    let Some(shown) = st.rows.get(index) else {
                        ui.peers.append(&row.text);
                        if row.ticked {
                            ui.peers.check(index as u32, true);
                        }
                        continue;
                    };
                    if row.text != shown.text {
                        if selected == Some(index) && row.text.ends_with(CONNECTING) {
                            row.text = shown.text.clone();
                        } else {
                            set_row_text(ui.peers, index, &row.text);
                        }
                    }
                    if row.ticked != shown.ticked {
                        ui.peers.check(index as u32, row.ticked);
                    }
                }
                st.selected = selected.and_then(|i| new.get(i)).map(|row| row.key);
                st.rows = new;
            }
            None if now || fresh != st.rows || ui.peers.get_count() == 0 => rebuild(ui, st, fresh),
            None => {}
        }
    }
    show_remove(ui, state);
}

/// "Remove peer" is there for saved peers only.
fn show_remove(ui: Ui, state: &Shared) {
    let saved = matches!(state.borrow().selected, Some(RowKey::Saved(_)));
    if ui.remove.is_enabled() != saved {
        if !saved && ui.remove.has_focus() {
            ui.peers.set_focus();
        }
        ui.remove.enable(saved);
    }
}

pub fn show_details(ui: Ui, state: &Shared) {
    let mut guard = state.borrow_mut();
    let st = &mut *guard;
    let (details, key) = details(st);
    set_text(ui.details, &details, &key, &mut st.details_key);
}

fn details(st: &State) -> (String, String) {
    let same = |text: String| (text.clone(), text);
    match st.selected {
        Some(RowKey::Saved(id)) => {
            let Some(index) = st.profile.peers.iter().position(|p| p.id == id) else {
                return same("That peer has been removed.".to_string());
            };
            let peer = &st.profile.peers[index];
            if let Some(now) = st.snapshot.peers.iter().find(|p| p.id == id).filter(|_| peer.active) {
                return text::peer_details(peer, now, &st.profile, &st.snapshot);
            }
            let computer = peers::assign(&st.profile.peers, &st.computers)[index].map(|c| &st.computers[c]);
            same(text::idle_peer_details(peer, computer))
        }
        Some(RowKey::Found(address)) => match st.computers.iter().find(|c| c.has_address(address)) {
            Some(computer) => same(text::found_details(computer)),
            None => same("That computer is no longer on the network. If you tick it, it connects when it's back.".to_string()),
        },
        None => same("Select a peer in the list to see its details here.".to_string()),
    }
}

// ================================================================== keeping up with the network

/// Takes in a fresh snapshot: works out which computer is which, remembers what the saved peers'
/// names and addresses are now, accepts or announces those asking to connect, and updates the
/// list. Runs while the window is hidden too, so automatic accepting works from the tray.
pub fn sync(ui: Ui, state: &Shared, snapshot: Snapshot) {
    let mut accepted = Vec::new();
    let mut requests = Vec::new();
    let merged = {
        let mut guard = state.borrow_mut();
        let st = &mut *guard;
        st.computers = peers::computers(&snapshot.discovered, &snapshot.incoming);
        st.snapshot = snapshot;
        let learned = peers::learn(&mut st.profile.peers, &st.computers);
        // What was learned isn't a change of yours: it goes into the saved profile by itself,
        // without your unsaved changes, and doesn't count as one.
        if peers::learn(&mut st.saved.peers, &st.computers).changed && !st.profile_name.is_empty() {
            let _ = st.store.save(&st.profile_name, &st.saved);
        }
        if learned.changed {
            st.apply();
        }

        let assigned = peers::assign(&st.profile.peers, &st.computers);
        let removed = peers::assign(&st.profile.removed_peers, &st.computers);
        let now = Instant::now();
        st.unnamed_requests.retain(|_, since| now - *since < Duration::from_secs(60));
        for (index, computer) in st.computers.iter().enumerate() {
            let Some(from) = computer.wants else { continue };
            if assigned.contains(&Some(index)) || st.profile.peers.iter().any(|p| p.has_address(from)) {
                continue; // in your list already, ticked or deliberately not
            }
            if removed.contains(&Some(index)) {
                continue; // you removed it: it can be ticked, but doesn't come back by itself
            }
            if computer.name.is_empty()
                && now - *st.unnamed_requests.entry(computer.ids[0]).or_insert(now) < NAME_WAIT
            {
                continue;
            }
            if st.profile.auto_accept {
                st.profile.peers.push(saved_from(computer));
                accepted.push(computer.label());
            } else if !computer.addresses.iter().any(|a| st.announced_requests.contains(a)) {
                requests.push(computer.label());
            }
            st.announced_requests.extend(&computer.addresses);
        }
        learned.merged
    };
    if !accepted.is_empty() {
        changed(ui, state);
    }
    show(ui, state, false);
    for (kept, gone) in merged {
        speech::say(&if kept == gone {
            format!("{kept} was in your peers twice and is one entry now")
        } else {
            format!("{kept} and {gone} are the same computer and are one entry now")
        });
    }
    for name in accepted {
        speech::say(&format!("{name} connected to you and was accepted"));
    }
    for name in requests {
        speech::say(&format!("{name} wants to connect. Tick it in the peers list to accept."));
    }
}

fn saved_from(computer: &Computer) -> SavedPeer {
    let mut peer = SavedPeer::new(computer.wants.unwrap_or(computer.addresses[0]), true);
    peer.announced = computer.name.clone();
    for address in &computer.addresses {
        peer.add_address(*address);
    }
    peer
}

/// Lets a peer you removed be accepted again, because you've added it yourself.
fn forget_removal(profile: &mut Profile, peer: &SavedPeer) {
    let addresses = peer.addresses();
    profile.removed_peers.retain(|removed| {
        let same_name = !removed.announced.is_empty() && removed.announced.to_lowercase() == peer.announced.to_lowercase();
        !same_name && !addresses.iter().any(|a| removed.has_address(*a))
    });
}

// ================================================================== what you do

fn selected_saved(st: &State) -> Option<usize> {
    match st.selected? {
        RowKey::Saved(id) => st.profile.peers.iter().position(|p| p.id == id),
        RowKey::Found(_) => None,
    }
}

pub fn rename(ui: Ui, state: &Shared) {
    let (id, of, current) = {
        let st = state.borrow();
        let Some(index) = selected_saved(&st) else { return };
        let peer = &st.profile.peers[index];
        let of = if peer.announced.is_empty() { &peer.address } else { &peer.announced };
        (peer.id, of.clone(), peer.label())
    };
    let dialog = TextEntryDialog::builder(
        &ui.frame,
        &format!("Name for {of}. Leave it empty to use the name the computer announces:"),
        "Rename peer",
    )
    .with_default_value(&current)
    .build();
    if dialog.show_modal() != ID_OK {
        ui.peers.set_focus();
        return;
    }
    let name: String = dialog.get_value().unwrap_or_default().trim().chars().take(80).collect();
    let shown = {
        let mut st = state.borrow_mut();
        let Some(peer) = st.profile.peers.iter_mut().find(|p| p.id == id) else { return };
        // Leaving the announced name as it is isn't giving it one.
        peer.name = if name == peer.announced { String::new() } else { name };
        peer.label()
    };
    changed(ui, state);
    show(ui, state, true);
    ui.peers.set_focus();
    // The focus stays on the row, so the screen reader wouldn't notice the new name.
    speech::say(&format!("Renamed to {shown}"));
}

/// Saves the computer in the selected row and connects to it. It stays where it is in the list.
pub fn connect(ui: Ui, state: &Shared) {
    {
        let mut guard = state.borrow_mut();
        let st = &mut *guard;
        let Some(RowKey::Found(address)) = st.selected else { return };
        let Some(row) = st.rows.iter_mut().find(|row| row.key == RowKey::Found(address)) else { return };
        let peer = match st.computers.iter().find(|c| c.has_address(address)) {
            Some(computer) => saved_from(computer),
            None => {
                let mut peer = SavedPeer::new(address, true);
                if row.name != address.to_string() {
                    peer.announced = row.name.clone();
                }
                peer
            }
        };
        row.key = RowKey::Saved(peer.id);
        st.selected = Some(row.key);
        forget_removal(&mut st.profile, &peer);
        st.profile.peers.push(peer);
    }
    changed(ui, state);
    show_details(ui, state);
}

pub fn remove(ui: Ui, state: &Shared) {
    let removed = {
        let mut guard = state.borrow_mut();
        let st = &mut *guard;
        let Some(index) = selected_saved(st) else { return };
        let peer = st.profile.peers.remove(index);
        let row = st.rows.iter().position(|r| r.key == RowKey::Saved(peer.id)).unwrap_or(0);
        // On to the next row, or the one before when it was the last.
        st.selected = st.rows.get(row + 1).or_else(|| st.rows.get(row.checked_sub(1)?)).map(|r| r.key);
        let label = peer.label();
        forget_removal(&mut st.profile, &peer);
        st.profile.removed_peers.push(peer);
        if st.profile.removed_peers.len() > MAX_REMOVED {
            st.profile.removed_peers.remove(0);
        }
        label
    };
    changed(ui, state);
    show(ui, state, true);
    ui.peers.set_focus();
    show_details(ui, state);
    speech::say(&format!("{removed} removed"));
}

fn add(ui: Ui, state: &Shared) {
    const TITLE: &str = "Add peer";
    let dialog = TextEntryDialog::builder(
        &ui.frame,
        "IP address or host name of the peer (for example 100.110.55.121, myserver.example.com\nor a Tailscale MagicDNS name):",
        TITLE,
    )
    .build();
    if dialog.show_modal() != ID_OK {
        return;
    }
    let typed = dialog.get_value().unwrap_or_default().trim().to_string();
    if typed.is_empty() {
        return;
    }
    let resolved = {
        let _busy = BusyCursor::new(None);
        resolve_peer(&typed, Duration::from_secs(5))
    };
    let address = match resolved {
        Ok(address) => address,
        Err(error) => {
            let why = match error {
                ResolveError::NotFound => format!(
                    "Couldn't find \"{typed}\". Check the spelling, or type its IP address, such as 192.168.1.20."
                ),
                ResolveError::NoIpv4 => format!(
                    "\"{typed}\" has only IPv6 addresses, and RemSound needs an IPv4 address. Type its IPv4 address instead."
                ),
            };
            message(&ui.frame, &why, TITLE, MessageDialogStyle::OK | MessageDialogStyle::IconWarning);
            return;
        }
    };
    // A name is looked up now, once; the peer keeps the address and is named after the name.
    let name = if typed.parse::<Ipv4Addr>().is_ok() { String::new() } else { typed };
    {
        let mut guard = state.borrow_mut();
        let st = &mut *guard;
        let peers = &mut st.profile.peers;
        let index = peers.iter().position(|p| p.has_address(address)).unwrap_or_else(|| {
            peers.push(SavedPeer::new(address, true));
            peers.len() - 1
        });
        let peer = &mut peers[index];
        peer.active = true;
        if peer.name.is_empty() {
            peer.name = name;
        }
        let peer = peer.clone();
        st.selected = Some(RowKey::Saved(peer.id));
        forget_removal(&mut st.profile, &peer);
    }
    changed(ui, state);
    show(ui, state, true);
    ui.peers.set_focus();
    show_details(ui, state);
}

pub fn bind(ui: Ui, state: &Shared, defer: impl Fn(Deferred, i32) + Clone + 'static) {
    {
        let state = state.clone();
        ui.peers.on_set_focus(move |event| {
            event.skip(true);
            let index = {
                let mut st = state.borrow_mut();
                let index = index_of(&st.rows, st.selected).unwrap_or(0);
                st.selected = st.rows.get(index).map(|row| row.key);
                index as u32
            };
            if ui.peers.get_selection() != Some(index) {
                ui.peers.set_selection(index, true);
            }
            show_remove(ui, &state);
            show_details(ui, &state);
        });
    }
    {
        let state = state.clone();
        ui.peers.on_selected(move |event| {
            let Some(index) = event.get_selection() else { return };
            {
                let mut st = state.borrow_mut();
                st.selected = st.rows.get(index as usize).map(|row| row.key);
            }
            show_remove(ui, &state);
            show_details(ui, &state);
        });
    }
    {
        let state = state.clone();
        let defer = defer.clone();
        // The list itself is never changed from inside its own toggle event.
        ui.peers.on_toggled(move |event| {
            let Some(index) = event.get_selection() else { return };
            let ticked = ui.peers.is_checked(index);
            let key = {
                let mut st = state.borrow_mut();
                let key = st.rows.get_mut(index as usize).map(|row| {
                    row.ticked = ticked;
                    row.key
                });
                st.selected = key;
                key
            };
            match key {
                // The placeholder row: nothing to tick.
                None => defer(Deferred::Uncheck, 1),
                Some(RowKey::Found(_)) => connect(ui, &state),
                Some(RowKey::Saved(id)) => {
                    if let Some(peer) = state.borrow_mut().profile.peers.iter_mut().find(|p| p.id == id) {
                        peer.active = ticked;
                    }
                    changed(ui, &state);
                    show_details(ui, &state);
                }
            }
            show_remove(ui, &state);
        });
    }
    {
        let state = state.clone();
        ui.remove.on_click(move |_| remove(ui, &state));
    }
    {
        let state = state.clone();
        ui.add.on_click(move |_| add(ui, &state));
    }
    {
        let defer = defer.clone();
        ui.peers.on_key_down(move |event| {
            if let WindowEventData::Keyboard(key) = &event {
                let action = match key.get_key_code() {
                    Some(super::WXK_F2) => Some(Deferred::Rename),
                    Some(super::WXK_DELETE) => Some(Deferred::Remove),
                    _ => None,
                };
                if let Some(action) = action {
                    key.event.skip(false);
                    defer(action, 1);
                    return;
                }
            }
            event.skip(true);
        });
    }
    {
        // The list's context-menu event (right-click, the Menu key, Shift+F10) bubbles up to the
        // panel; the menu's commands reach the frame's menu handler.
        let state = state.clone();
        ui.connectivity.on_context_menu(move |event| {
            if event.get_id() != ui.peers.get_id() {
                event.skip(true);
                return;
            }
            let selected = state.borrow().selected;
            let mut menu = match selected {
                Some(RowKey::Saved(_)) => Menu::builder()
                    .append_item(ID_RENAME, "&Rename\u{2026}\tF2", "Give this peer a name")
                    .append_item(ID_REMOVE_PEER, "Re&move\tDelete", "Remove this peer")
                    .build(),
                Some(RowKey::Found(_)) => {
                    Menu::builder().append_item(ID_CONNECT, "&Connect\tSpace", "Save this peer and connect to it").build()
                }
                None => return,
            };
            ui.peers.popup_menu(&mut menu, None);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{AddressSnapshot, PeerSnapshot};
    use crate::routes::Link;

    fn ip(last: u8) -> Ipv4Addr {
        Ipv4Addr::new(192, 168, 1, last)
    }

    fn computer(name: &str, addresses: &[Ipv4Addr], wants: bool) -> Computer {
        Computer {
            ids: vec![Uuid::new_v4()],
            name: name.into(),
            addresses: addresses.to_vec(),
            offers: Some((true, true)),
            wants: wants.then(|| addresses[0]),
        }
    }

    fn texts(rows: &[Row]) -> Vec<&str> {
        rows.iter().map(|r| r.text.as_str()).collect()
    }

    #[test]
    fn rows_say_who_and_how() {
        let mut hermes = SavedPeer::new(ip(1), true);
        hermes.announced = "hermes".into();
        let paused = SavedPeer { name: "Office".into(), ..SavedPeer::new(ip(2), false) };
        let mut lost = SavedPeer { announced: "attic".into(), ..SavedPeer::new(ip(9), true) };
        lost.remove_address(ip(9));
        let snapshot = Snapshot {
            peers: vec![PeerSnapshot {
                id: hermes.id,
                name: "hermes".into(),
                addresses: vec![AddressSnapshot { address: ip(1), link: Link::Local, answers: true, calls: true, in_use: true }],
                connected_for: None,
                rtt_ms: Some(1),
                health: Health::Healthy,
                their_format: None,
                receiving_their_audio: false,
                their_audio_is_silent: false,
                password_mismatch: false,
                ticked_us: Some(true),
                can_send: None,
                can_receive: None,
            }],
            ..Default::default()
        };
        let profile = Profile { peers: vec![hermes, paused, lost], ..Default::default() };
        let computers = [
            computer("hermes", &[ip(1)], true),
            computer("studio", &[ip(3)], true),
            computer("iPhone", &[ip(5)], false),
            computer("iPhone", &[ip(4)], false),
        ];
        let rows = rows(&profile, &computers, &snapshot);
        assert_eq!(
            texts(&rows),
            [
                "hermes, connected, local network",
                "Office, paused",
                "attic, not found",
                "iPhone (192.168.1.4), on the network",
                "iPhone (192.168.1.5), on the network",
                "studio, wants to connect",
            ]
        );
        assert_eq!(rows.iter().map(|r| r.ticked).collect::<Vec<_>>(), [true, false, true, false, false, false]);
    }

    #[test]
    fn under_the_focus_rows_keep_their_places() {
        let snapshot = Snapshot::default();
        let mut profile = Profile::default();
        let two = [computer("beta", &[ip(2)], false), computer("gamma", &[ip(3)], false)];
        let shown = rows(&profile, &two, &snapshot);
        // gamma is ticked, beta leaves, alpha arrives.
        profile.peers.push(SavedPeer { announced: "gamma".into(), ..SavedPeer::new(ip(3), true) });
        let now = [computer("alpha", &[ip(1)], false), computer("gamma", &[ip(3)], false)];
        let kept = in_place(&shown, &rows(&profile, &now, &snapshot)).unwrap();
        assert_eq!(
            texts(&kept),
            ["beta, no longer on the network", "gamma, connecting", "alpha, on the network"]
        );
        assert_eq!(kept[1].key, RowKey::Saved(profile.peers[0].id));
        assert_eq!(index_of(&kept, Some(RowKey::Found(ip(3)))), Some(1));
        // A saved peer that is gone can't stay in place.
        assert_eq!(in_place(&kept, &rows(&Profile::default(), &now, &snapshot)), None);
    }

    #[test]
    fn adding_a_peer_again_forgets_that_it_was_removed() {
        let gone = SavedPeer { announced: "hermes".into(), ..SavedPeer::new(ip(1), true) };
        let other = SavedPeer { announced: "studio".into(), ..SavedPeer::new(ip(2), true) };
        let mut profile = Profile { removed_peers: vec![gone, other.clone()], ..Default::default() };
        forget_removal(&mut profile, &SavedPeer { announced: "Hermes".into(), ..SavedPeer::new(ip(7), true) });
        assert_eq!(profile.removed_peers, [other]);
        forget_removal(&mut profile, &SavedPeer::new(ip(2), true));
        assert!(profile.removed_peers.is_empty());
    }
}
