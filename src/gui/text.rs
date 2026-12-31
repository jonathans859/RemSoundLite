//! The words the window shows: peer details, connection status and total latency.
//! Kept free of wx so it can be tested.
//!
//! Each builder returns the text and a "stable key": the part that doesn't tick over every
//! second. A focused read-only field is only rewritten when its stable key changes, so a
//! screen reader isn't disturbed by a ping or a byte counter moving.

use std::fmt::Write;
use std::net::Ipv4Addr;
use std::time::Duration;

use crate::engine::{DeviceProblem, Health, PeerSnapshot, Snapshot};
use crate::peers::Computer;
use crate::profile::{Codec, Profile, SavedDevice, SavedPeer};
use crate::service::Firewall;
use crate::protocol::packet::{AudioFormat, CODEC_OPUS, CODEC_PCM};

pub fn plural(count: usize, one: &str, many: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}

/// "13 minutes 49 seconds", "2 hours 5 minutes", "8 seconds".
pub fn duration_long(duration: Duration) -> String {
    let total = duration.as_secs();
    let (hours, minutes, seconds) = (total / 3600, total / 60 % 60, total % 60);
    match (hours, minutes) {
        (0, 0) => plural(seconds as usize, "second", "seconds"),
        (0, _) => format!("{} {}", plural(minutes as usize, "minute", "minutes"), plural(seconds as usize, "second", "seconds")),
        _ => format!("{} {}", plural(hours as usize, "hour", "hours"), plural(minutes as usize, "minute", "minutes")),
    }
}

/// "12 minutes", "less than a minute", "3 hours 2 minutes": for things measured in minutes.
pub fn duration_short(duration: Duration) -> String {
    let minutes = duration.as_secs() / 60;
    match minutes {
        0 => "less than a minute".to_string(),
        m if m < 60 => plural(m as usize, "minute", "minutes"),
        m => format!("{} {}", plural((m / 60) as usize, "hour", "hours"), plural((m % 60) as usize, "minute", "minutes")),
    }
}

pub fn kilobytes(bytes_per_second: f64) -> String {
    format!("{:.1} kB/s", bytes_per_second / 1000.0)
}

pub fn megabytes(bytes: u64) -> String {
    format!("{:.1} MB", bytes as f64 / 1_000_000.0)
}

fn health_word(health: Health) -> &'static str {
    match health {
        Health::Connecting => "connecting",
        Health::Healthy => "healthy",
        Health::Stale => "unsteady",
        Health::Unreachable => "not answering",
    }
}

fn format_description(format: &AudioFormat) -> String {
    let codec = if format.codec == CODEC_OPUS { "Opus" } else { "PCM 24 bit" };
    let ms = format.frame_samples as f32 * 1000.0 / format.sample_rate.max(1) as f32;
    format!("{codec} at {} Hz, {ms:.1} ms packets", format.sample_rate)
}

/// Why nothing of ours goes to anyone, if that's so: a sentence that says what to do.
fn not_sending(profile: &Profile, snapshot: &Snapshot) -> Option<&'static str> {
    if !profile.send_enabled {
        Some("Send my audio is off here.")
    } else if profile.password.is_empty() {
        Some("No password is set here.")
    } else if profile.sources.is_empty() {
        Some("No source is ticked on the Audio tab here.")
    } else if snapshot.sources_running == 0 && !snapshot.source_errors.is_empty() {
        Some("The source ticked here isn't working, see Problems in the status.")
    } else if !snapshot.sending {
        Some("It's still starting.")
    } else {
        None
    }
}

/// Why nothing that arrives can be heard here, if that's so.
fn not_playing(profile: &Profile, snapshot: &Snapshot) -> Option<&'static str> {
    if !profile.receive_enabled {
        Some("Receive audio is off here.")
    } else if profile.outputs.is_empty() {
        Some("No output is ticked on the Audio tab here.")
    } else if snapshot.outputs_running == 0 && !snapshot.output_errors.is_empty() {
        Some("The sound output here isn't working, see Problems in the status.")
    } else if profile.volume == 0 {
        Some("The volume is 0 here.")
    } else {
        None
    }
}

fn is_connected(peer: &PeerSnapshot) -> bool {
    matches!(peer.health, Health::Healthy | Health::Stale)
}

const NOT_ANSWERING: &str = "It doesn't answer. Check that it's on, that RemSound is running there, and that its firewall lets it through.";
const NOT_TICKED: &str = "It doesn't seem to have ticked this computer. Tick it in the peers list there.";
const PASSWORDS_DIFFER: &str = "The passwords differ. Set the same one on both computers.";

/// Whether you get to hear a peer that is connected, and if not, every reason why.
/// The answer, then a remark that comes and goes with the sound and so isn't part of a key.
fn receiving(profile: &Profile, snapshot: &Snapshot, peer: &PeerSnapshot) -> (String, &'static str) {
    if peer.password_mismatch {
        return (format!("no. {PASSWORDS_DIFFER}"), "");
    }
    let mut reasons: Vec<&str> = not_playing(profile, snapshot).into_iter().collect();
    // With Receive audio off, what arrives isn't looked at, so nothing is known about it.
    if !peer.receiving_their_audio && profile.receive_enabled {
        let unknown_codec = peer.their_format.as_ref().is_some_and(|f| f.codec != CODEC_OPUS && f.codec != CODEC_PCM);
        reasons.push(match (peer.ticked_us, peer.can_send) {
            (Some(false), Some(false)) => {
                "It doesn't seem to have ticked this computer, and its Send my audio is off. Turn both on there."
            }
            (Some(false), _) => NOT_TICKED,
            (_, Some(false)) => "Its Send my audio is off. Turn it on there.",
            _ if unknown_codec => "It sends in a format RemSoundLite can't play. Choose another codec there.",
            (None, _) => "Nothing has arrived from it yet.",
            (Some(true), _) => {
                "It sends nothing. Check there that Send my audio is on and that a source is ticked and working."
            }
        });
    }
    if !reasons.is_empty() {
        return (format!("no. {}", reasons.join(" ")), "");
    }
    let format = peer.their_format.as_ref().map(|f| format!(", {}", format_description(f))).unwrap_or_default();
    let silent = if peer.their_audio_is_silent { " It's silent: nothing is playing there at the moment." } else { "" };
    (format!("yes{format}."), silent)
}

/// Whether our audio goes to a connected peer and is played there, as far as it can be known.
fn sending(profile: &Profile, snapshot: &Snapshot, peer: &PeerSnapshot) -> (String, &'static str) {
    if peer.password_mismatch {
        return (format!("no. {PASSWORDS_DIFFER}"), "");
    }
    let mut reasons: Vec<&str> = not_sending(profile, snapshot).into_iter().collect();
    if peer.ticked_us == Some(false) {
        reasons.push(NOT_TICKED);
    }
    if peer.can_receive == Some(false) {
        reasons.push("Its Receive audio is off. Turn it on there.");
    }
    if !reasons.is_empty() {
        return (format!("no. {}", reasons.join(" ")), "");
    }
    let what = format!("yes, {}, {}.", plural(snapshot.sources_running, "source", "sources"), profile.codec.short_name());
    let silent = if snapshot.sending_silence { " It's silent: nothing is playing on what you send." } else { "" };
    (what, silent)
}

/// `Sound output "Default output" (Speakers) isn't working: ...`
fn device_problem(what: &str, ticked: &[SavedDevice], problem: &DeviceProblem) -> String {
    let name = ticked.iter().find(|d| d.id == problem.id).map(|d| d.name.as_str()).filter(|n| !n.is_empty());
    let name = match (name, problem.device.as_deref()) {
        (Some(name), Some(device)) if name != device => format!("{name}, {device},"),
        (Some(name), _) | (None, Some(name)) => name.to_string(),
        (None, None) => "you ticked".to_string(),
    };
    format!(
        "The {what} {name} isn't working: {}. It's tried again every second. If that doesn't help, tick another {what} on the Audio tab.",
        problem.error
    )
}

/// Far-end capture, our output device and one packet of the incoming stream.
pub fn hardware_ms(snapshot: &Snapshot) -> f32 {
    let output = if snapshot.output_latency_ms > 0.0 { snapshot.output_latency_ms } else { 20.0 };
    let incoming = snapshot.peers.iter().filter_map(|p| p.their_format.as_ref());
    let capture = incoming.clone().map(|f| f.capture_latency_ms).filter(|ms| *ms > 0.0).fold(0.0, f32::max);
    let packet = incoming
        .map(|f| f.frame_samples as f32 * 1000.0 / f.sample_rate.max(1) as f32)
        .fold(0.0, f32::max);
    output + if capture > 0.0 { capture } else { 10.0 } + if packet > 0.0 { packet } else { 10.0 }
}

fn peer_total_ms(peer: &PeerSnapshot, snapshot: &Snapshot) -> Option<f32> {
    let rtt = peer.rtt_ms? as f32;
    Some(rtt / 2.0 + snapshot.jitter_ms as f32 + hardware_ms(snapshot))
}

/// The name you gave a peer, if any, and the one the computer announces, if it's known.
fn names(saved: &SavedPeer) -> String {
    let (given, announced) = (saved.name.trim(), saved.announced.trim());
    let mut text = String::new();
    if !given.is_empty() {
        let _ = writeln!(text, "Name: {given}");
    }
    if !announced.is_empty() {
        let _ = writeln!(text, "Machine name: {announced}");
    }
    text
}

/// "Address: x" or "Addresses: x, y".
fn address_list(addresses: &[Ipv4Addr]) -> String {
    let list: Vec<String> = addresses.iter().map(Ipv4Addr::to_string).collect();
    match list.len() {
        0 => "Address: unknown".to_string(),
        1 => format!("Address: {}", list[0]),
        _ => format!("Addresses: {}", list.join(", ")),
    }
}

/// A line for each address of a ticked peer: the one in use, and what the others do.
fn address_lines(peer: &PeerSnapshot) -> String {
    let mut text = String::new();
    for address in &peer.addresses {
        let what = match (address.in_use, address.answers) {
            (true, true) => "Address in use",
            (true, false) => "Trying address",
            (false, true) => "Also answers at",
            (false, false) => "Not answering at",
        };
        let line = if address.calls && !address.answers && !address.in_use {
            format!("Some of its messages come through another computer or router: {}\n", address.address)
        } else {
            format!("{what}: {}, {}\n", address.address, address.link.label())
        };
        // The one in use first.
        if address.in_use { text.insert_str(0, &line) } else { text.push_str(&line) }
    }
    text
}

pub fn peer_details(saved: &SavedPeer, peer: &PeerSnapshot, profile: &Profile, snapshot: &Snapshot) -> (String, String) {
    let mut text = names(saved);
    text.push_str(&address_lines(peer));
    match peer.connected_for {
        Some(d) => {
            let _ = writeln!(text, "Connected for: {}", duration_short(d));
        }
        None => {
            let _ = writeln!(text, "Connected for: not connected");
        }
    }
    match (peer.health, peer.rtt_ms) {
        (Health::Healthy | Health::Stale, Some(rtt)) => {
            let _ = writeln!(text, "Link: {}, ping {rtt} ms", health_word(peer.health));
        }
        (health, _) => {
            let _ = writeln!(text, "Link: {}", health_word(health));
        }
    }
    let (mut to, mut from) = (String::new(), String::new());
    if is_connected(peer) {
        let (answer, silent) = receiving(profile, snapshot, peer);
        let _ = write!(text, "Receiving its audio: {answer}{silent}");
        from = answer;
        let (answer, silent) = sending(profile, snapshot, peer);
        let _ = write!(text, "\nSending it your audio: {answer}{silent}");
        to = answer;
    } else {
        text.push_str(NOT_ANSWERING);
    }
    let in_use = peer.addresses.iter().find(|a| a.in_use).map(|a| a.address);
    let key = format!(
        "{}|{in_use:?}{}|{}|{to}|{from}|{}",
        names(saved),
        peer.addresses.len(),
        health_word(peer.health),
        peer.connected_for.map(|d| d.as_secs() / 60).unwrap_or(u64::MAX)
    );
    (text, key)
}

/// A saved peer that isn't connected and isn't trying to: unticked, or without an address.
pub fn idle_peer_details(saved: &SavedPeer, computer: Option<&Computer>) -> String {
    let addresses = saved.addresses();
    let state = if saved.active && addresses.is_empty() {
        "Not found: another computer has its last address now. It connects when it's on the network again."
    } else if saved.active {
        "Connecting."
    } else if computer.is_some_and(|c| c.wants.is_some()) {
        "Paused. It wants to connect: tick it to accept."
    } else {
        "Paused: tick it to connect."
    };
    format!("{}{}\n{state}", names(saved), address_list(&addresses))
}

/// A computer on the network that isn't one of your peers.
pub fn found_details(computer: &Computer) -> String {
    let offers = match computer.offers {
        Some((true, true)) => "On the network, sending and receiving audio.",
        Some((true, false)) => "On the network, sending audio only.",
        Some((false, true)) => "On the network, receiving audio only.",
        Some((false, false)) => "On the network, neither sending nor receiving audio.",
        None => "Not announcing itself on the network.",
    };
    let request = if computer.wants.is_some() {
        "It has connected to you with your password and is waiting to be accepted. Tick it to accept."
    } else {
        "Not one of your peers yet. Tick it to connect."
    };
    let name = if computer.name.is_empty() { "unknown" } else { &computer.name };
    format!("Machine name: {name}\n{}\n{offers}\n{request}", address_list(&computer.addresses))
}

pub struct Rates {
    pub received_per_second: f64,
    pub sent_per_second: f64,
}

pub fn connection_status(
    profile: &Profile,
    snapshot: &Snapshot,
    rates: &Rates,
    cpu_percent: f64,
    memory_bytes: u64,
    firewall: Firewall,
    update: Option<&str>,
) -> (String, String) {
    let mut text = String::new();
    let mut key = String::new();
    let connected: Vec<&PeerSnapshot> =
        snapshot.peers.iter().filter(|p| matches!(p.health, Health::Healthy | Health::Stale)).collect();
    if snapshot.peers.is_empty() {
        text.push_str("No peers ticked. Tick one in the peers list, or add one by address or name.\n");
    } else if connected.is_empty() {
        let _ = writeln!(
            text,
            "Not connected. {} ticked, none answering yet.",
            plural(snapshot.peers.len(), "peer", "peers")
        );
    } else {
        let _ = writeln!(text, "Connected to {}.", plural(connected.len(), "peer", "peers"));
    }
    for peer in &snapshot.peers {
        let name = &peer.name;
        let _ = write!(key, "{name}:{}:{};", health_word(peer.health), peer.password_mismatch);
        if !is_connected(peer) {
            let _ = writeln!(text, "{name}: {}", health_word(peer.health));
            if peer.health == Health::Unreachable {
                let _ = writeln!(text, "{NOT_ANSWERING}");
            }
            continue;
        }
        let _ = write!(text, "{name}: ping {} ms", peer.rtt_ms.unwrap_or(0));
        // Of what you hear: without any audio there is no delay to speak of.
        if let Some(total) = peer_total_ms(peer, snapshot).filter(|_| peer.receiving_their_audio) {
            let _ = write!(text, ", total latency about {total:.0} ms");
        }
        let (from, from_silent) = receiving(profile, snapshot, peer);
        let (to, to_silent) = sending(profile, snapshot, peer);
        let _ = writeln!(text, "\nReceiving from {name}: {from}{from_silent}");
        let _ = writeln!(text, "Sending to {name}: {to}{to_silent}");
        let _ = write!(key, "{from}:{to};");
    }

    let mut problems = Vec::new();
    // Worth knowing, but not why something fails.
    let mut notes = Vec::new();
    if profile.password.is_empty() {
        problems.push("Set a password on this tab: audio is always encrypted, so nothing is sent or played without one.".to_string());
    } else if !snapshot.keys_ready {
        notes.push("Preparing the password\u{2026}".to_string());
    }
    match firewall {
        Firewall::Blocked => problems.push(
            "Windows Firewall blocks RemSoundLite, so other computers can't reach it and no peers are discovered. \
             Use File, Allow through Windows Firewall."
                .to_string(),
        ),
        Firewall::NoRule => notes.push(
            "Windows Firewall has no rule for RemSoundLite yet. If peers can't reach it, use File, Allow through \
             Windows Firewall."
                .to_string(),
        ),
        Firewall::Allowed | Firewall::Unknown => {}
    }
    if let Some(update) = update {
        notes.push(format!("{update} Use File, Check for updates to install it."));
    }
    if profile.receive_enabled && profile.outputs.is_empty() {
        problems.push("Receive audio is on, but no output is ticked on the Audio tab.".to_string());
    }
    if let Some(e) = &snapshot.port_error {
        problems.push(format!("Not listening: {e}. Is RemSound or another copy running?"));
    }
    if let Some(e) = &snapshot.discovery_error {
        problems.push(format!("Peer discovery is off: {e}."));
    }
    for problem in &snapshot.output_errors {
        problems.push(device_problem("output", &profile.outputs, problem));
    }
    for problem in &snapshot.source_errors {
        problems.push(device_problem("source", &profile.sources, problem));
    }
    // Before the numbers: what's wrong is what you came for.
    if !problems.is_empty() {
        text.push_str("Problems:\n");
    }
    for line in problems.iter().chain(&notes) {
        let _ = writeln!(text, "{line}");
        key.push_str(line);
    }

    let _ = writeln!(text, "Uptime: {}.", duration_long(snapshot.uptime));
    let _ = writeln!(
        text,
        "Network traffic: receiving {}, sending {}.",
        kilobytes(rates.received_per_second),
        kilobytes(rates.sent_per_second)
    );
    let _ = writeln!(
        text,
        "Total received {}; sent {}.",
        megabytes(snapshot.bytes_received),
        megabytes(snapshot.bytes_sent)
    );
    let _ = write!(text, "CPU usage {:.0}% and memory {}.", cpu_percent, megabytes(memory_bytes));
    let _ = write!(key, "|{}", connected.len());
    (text, key)
}

pub fn total_latency(profile: &Profile, snapshot: &Snapshot) -> (String, String) {
    let hardware = hardware_ms(snapshot).round();
    let jitter = snapshot.jitter_ms;
    let buffer = if profile.auto_tune && jitter != profile.jitter_ms {
        format!("Jitter buffer {jitter} ms (auto-tuned from {} ms).", profile.jitter_ms)
    } else {
        format!("Jitter buffer {jitter} ms.")
    };
    let text = format!(
        "{buffer} Sound card and hardware add {hardware:.0} ms. Total latency approximately {:.0} ms one way.",
        jitter as f32 + hardware
    );
    (text.clone(), text)
}

pub fn codec_index(codec: Codec) -> u32 {
    Codec::ALL.iter().position(|c| *c == codec).unwrap_or(0) as u32
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::AddressSnapshot;
    use crate::routes::Link;

    #[test]
    fn durations_read_naturally() {
        assert_eq!(duration_long(Duration::from_secs(13 * 60 + 49)), "13 minutes 49 seconds");
        assert_eq!(duration_long(Duration::from_secs(1)), "1 second");
        assert_eq!(duration_long(Duration::from_secs(3600 * 2 + 60)), "2 hours 1 minute");
        assert_eq!(duration_short(Duration::from_secs(12 * 60 + 5)), "12 minutes");
        assert_eq!(duration_short(Duration::from_secs(30)), "less than a minute");
    }

    #[test]
    fn units() {
        assert_eq!(kilobytes(25_400.0), "25.4 kB/s");
        assert_eq!(megabytes(20_800_000), "20.8 MB");
    }

    #[test]
    fn details_name_every_address_and_the_one_in_use_first() {
        let mut saved = SavedPeer::new(Ipv4Addr::new(100, 64, 0, 20), true);
        saved.add_address(Ipv4Addr::new(192, 168, 1, 20));
        saved.announced = "hermes".into();
        assert_eq!(
            idle_peer_details(&saved, None),
            "Machine name: hermes\nAddresses: 100.64.0.20, 192.168.1.20\nConnecting."
        );
        let address = |address, link, in_use| AddressSnapshot { address, link, answers: true, calls: true, in_use };
        let peer = PeerSnapshot {
            id: saved.id,
            name: saved.label(),
            addresses: vec![
                address(Ipv4Addr::new(100, 64, 0, 20), Link::Vpn, false),
                address(Ipv4Addr::new(192, 168, 1, 20), Link::Local, true),
            ],
            connected_for: None,
            rtt_ms: Some(3),
            health: Health::Healthy,
            their_format: None,
            receiving_their_audio: false,
            their_audio_is_silent: false,
            password_mismatch: false,
            ticked_us: Some(true),
            can_send: Some(true),
            can_receive: Some(true),
        };
        let (text, _) = peer_details(&saved, &peer, &Profile::default(), &Snapshot::default());
        let lines: Vec<&str> = text.lines().take(3).collect();
        assert_eq!(
            lines,
            [
                "Machine name: hermes",
                "Address in use: 192.168.1.20, local network",
                "Also answers at: 100.64.0.20, VPN",
            ]
        );
    }

    fn connected_peer() -> PeerSnapshot {
        PeerSnapshot {
            id: uuid::Uuid::nil(),
            name: "STUDIO".into(),
            addresses: Vec::new(),
            connected_for: Some(Duration::from_secs(43)),
            rtt_ms: Some(3),
            health: Health::Healthy,
            their_format: None,
            receiving_their_audio: false,
            their_audio_is_silent: false,
            password_mismatch: false,
            ticked_us: Some(true),
            can_send: Some(true),
            can_receive: Some(true),
        }
    }

    fn status(profile: &Profile, snapshot: &Snapshot) -> (String, String) {
        let rates = Rates { received_per_second: 100.0, sent_per_second: 100.0 };
        connection_status(profile, snapshot, &rates, 0.0, 35_700_000, Firewall::Allowed, None)
    }

    #[test]
    fn status_gives_every_reason_for_silence_before_the_numbers() {
        let profile = Profile {
            password: "pw".into(),
            send_enabled: false,
            receive_enabled: true,
            outputs: vec![SavedDevice { id: "x".into(), name: "Headphones (USB)".into() }],
            ..Default::default()
        };
        let snapshot = Snapshot {
            keys_ready: true,
            peers: vec![PeerSnapshot { ticked_us: Some(false), can_send: None, can_receive: None, ..connected_peer() }],
            output_errors: vec![DeviceProblem {
                id: "x".into(),
                device: Some("Headphones (USB)".into()),
                error: "it isn't connected (0x88890004 while opening it)".into(),
            }],
            ..Default::default()
        };
        let (text, _) = status(&profile, &snapshot);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(
            lines[..7],
            [
                "Connected to 1 peer.",
                "STUDIO: ping 3 ms",
                "Receiving from STUDIO: no. The sound output here isn't working, see Problems in the status. It doesn't seem to have ticked this computer. Tick it in the peers list there.",
                "Sending to STUDIO: no. Send my audio is off here. It doesn't seem to have ticked this computer. Tick it in the peers list there.",
                "Problems:",
                "The output Headphones (USB) isn't working: it isn't connected (0x88890004 while opening it). It's tried again every second. If that doesn't help, tick another output on the Audio tab.",
                "Uptime: 0 seconds.",
            ]
        );
    }

    #[test]
    fn status_of_a_working_link_mentions_silence_without_disturbing_a_reader() {
        let profile = Profile {
            password: "pw".into(),
            send_enabled: true,
            receive_enabled: true,
            sources: vec![SavedDevice { id: "s".into(), name: "Mic".into() }],
            outputs: vec![SavedDevice::default_output()],
            ..Default::default()
        };
        let playing = PeerSnapshot { receiving_their_audio: true, ..connected_peer() };
        let mut snapshot = Snapshot {
            keys_ready: true,
            sources_running: 1,
            outputs_running: 1,
            sending: true,
            peers: vec![playing],
            ..Default::default()
        };
        let (text, key) = status(&profile, &snapshot);
        assert!(text.contains("total latency about"), "{text}");
        assert!(text.contains("Receiving from STUDIO: yes.\nSending to STUDIO: yes, 1 source"), "{text}");
        assert!(!text.contains("Problems") && !text.contains("silent"), "{text}");

        snapshot.peers[0].their_audio_is_silent = true;
        snapshot.sending_silence = true;
        let (text, quiet_key) = status(&profile, &snapshot);
        assert_eq!(text.matches("It's silent").count(), 2, "{text}");
        assert_eq!(key, quiet_key);
    }

    #[test]
    fn status_mentions_a_missing_password() {
        let profile = Profile::default();
        let snapshot = Snapshot::default();
        let rates = Rates { received_per_second: 0.0, sent_per_second: 0.0 };
        let (text, _) = connection_status(&profile, &snapshot, &rates, 1.0, 144_400_000, Firewall::Blocked, None);
        assert!(text.contains("Set a password"));
        assert!(text.contains("CPU usage 1% and memory 144.4 MB."));
        assert!(text.contains("Allow through Windows Firewall"));
    }
}
