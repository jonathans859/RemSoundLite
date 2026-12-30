//! Profiles: every setting of the window, the password included, saved as one JSON file per
//! profile in `%APPDATA%\RemSoundLite\profiles`. The lock-screen service reads its own copy
//! from `%ProgramData%\RemSoundLite\service-profile.json`.

use std::fs;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::audio::jitter::Artefact;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Codec {
    #[default]
    OpusLive,
    OpusBroadcast,
    Pcm24,
}

impl Codec {
    pub const ALL: [Codec; 3] = [Codec::OpusLive, Codec::OpusBroadcast, Codec::Pcm24];

    pub fn label(self) -> &'static str {
        match self {
            Codec::OpusLive => "Opus, live latency \u{2014} for jamming and monitoring",
            Codec::OpusBroadcast => "Opus, broadcast quality \u{2014} loss tolerant",
            Codec::Pcm24 => "PCM 48K 24 bit \u{2014} uncompressed",
        }
    }

    pub fn short_name(self) -> &'static str {
        match self {
            Codec::OpusLive | Codec::OpusBroadcast => "Opus",
            Codec::Pcm24 => "PCM 24 bit",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum PacketSize {
    #[default]
    Standard,
    Small,
}

impl PacketSize {
    pub const ALL: [PacketSize; 2] = [PacketSize::Standard, PacketSize::Small];

    pub fn label(self) -> &'static str {
        match self {
            PacketSize::Standard => "Standard (5 ms PCM, 10/20 ms Opus)",
            PacketSize::Small => "Small (2.5 ms PCM, 5/10 ms Opus, LAN only)",
        }
    }
}

/// Samples per channel at 48 kHz in one packet for a codec and packet size. A standard PCM
/// frame is 233 samples (just under 5 ms), the largest whose ciphertext still fits one packet.
pub fn frame_samples(codec: Codec, size: PacketSize) -> i32 {
    match (codec, size) {
        (Codec::OpusLive, PacketSize::Standard) => 480,
        (Codec::OpusLive, PacketSize::Small) => 240,
        (Codec::OpusBroadcast, PacketSize::Standard) => 960,
        (Codec::OpusBroadcast, PacketSize::Small) => 480,
        (Codec::Pcm24, PacketSize::Standard) => 233,
        (Codec::Pcm24, PacketSize::Small) => 120,
    }
}

pub const ARTEFACTS: [(Artefact, &str); 2] = [
    (Artefact::NoiseBurst, "Noise burst (default) \u{2014} broadband shhh, blends into music"),
    (Artefact::Click, "Click \u{2014} no concealment, raw zero-fill click"),
];

/// One computer, with every address it has been seen at (see `peers`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedPeer {
    /// Ours alone, to tell peers apart while names and addresses change. Profiles from before
    /// peers had several addresses don't have one.
    #[serde(default = "Uuid::new_v4")]
    pub id: Uuid,
    /// The name you gave it; empty to use the one it announces.
    pub name: String,
    /// The name it last announced.
    #[serde(default)]
    pub announced: String,
    /// The address it was added with. Empty when another computer has that address now and no
    /// other is known. Kept apart from the rest so older versions can still read the profile.
    pub address: String,
    /// Its other addresses, learned while it was on the network.
    #[serde(default)]
    pub other_addresses: Vec<String>,
    /// Ticked: we send to it, ping it and accept its audio.
    pub active: bool,
}

impl SavedPeer {
    pub fn new(address: Ipv4Addr, active: bool) -> Self {
        Self {
            id: Uuid::new_v4(),
            name: String::new(),
            announced: String::new(),
            address: address.to_string(),
            other_addresses: Vec::new(),
            active,
        }
    }

    /// Every address, the one it was added with first.
    pub fn addresses(&self) -> Vec<Ipv4Addr> {
        let mut out: Vec<Ipv4Addr> = Vec::new();
        for address in std::iter::once(&self.address).chain(&self.other_addresses) {
            if let Ok(address) = address.trim().parse()
                && !out.contains(&address)
            {
                out.push(address);
            }
        }
        out
    }

    pub fn has_address(&self, address: Ipv4Addr) -> bool {
        self.addresses().contains(&address)
    }

    fn set_addresses(&mut self, addresses: &[Ipv4Addr]) {
        self.address = addresses.first().map(Ipv4Addr::to_string).unwrap_or_default();
        self.other_addresses = addresses.iter().skip(1).map(Ipv4Addr::to_string).collect();
    }

    pub fn add_address(&mut self, address: Ipv4Addr) {
        let mut addresses = self.addresses();
        if !addresses.contains(&address) {
            addresses.push(address);
            self.set_addresses(&addresses);
        }
    }

    pub fn remove_address(&mut self, address: Ipv4Addr) {
        let mut addresses = self.addresses();
        if addresses.contains(&address) {
            addresses.retain(|a| *a != address);
            self.set_addresses(&addresses);
        }
    }

    /// What it's called: the name you gave it, else the name it announces, else its address.
    pub fn label(&self) -> String {
        [&self.name, &self.announced, &self.address]
            .into_iter()
            .map(|text| text.trim())
            .find(|text| !text.is_empty())
            .unwrap_or("Unknown peer")
            .to_string()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedDevice {
    pub id: String,
    pub name: String,
}

/// Device ids that follow whatever Windows uses as its default at the time.
pub const DEFAULT_INPUT_ID: &str = "default:input";
pub const DEFAULT_OUTPUT_ID: &str = "default:output";
/// Not a device: what every other program plays, on any output device. Leaves out the audio
/// received from peers, which a captured output device would send straight back to them.
pub const OTHER_PROGRAMS_ID: &str = "programs:others";

impl SavedDevice {
    pub fn default_input() -> Self {
        Self { id: DEFAULT_INPUT_ID.into(), name: "Default input".into() }
    }

    pub fn default_output() -> Self {
        Self { id: DEFAULT_OUTPUT_ID.into(), name: "Default output".into() }
    }

    pub fn other_programs() -> Self {
        Self { id: OTHER_PROGRAMS_ID.into(), name: "All programs except RemSoundLite".into() }
    }

    /// An output (render) device, sent as what it plays. WASAPI endpoint ids carry the data flow
    /// at the start: `{0.0.0.00000000}.{guid}` renders, `{0.0.1.00000000}.{guid}` captures.
    pub fn is_output(&self) -> bool {
        self.id == DEFAULT_OUTPUT_ID || self.id == OTHER_PROGRAMS_ID || self.id.starts_with("{0.0.0.")
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Profile {
    pub password: String,
    pub peers: Vec<SavedPeer>,
    /// Peers you removed: never accepted automatically, until you add them again.
    pub removed_peers: Vec<SavedPeer>,
    pub send_enabled: bool,
    pub receive_enabled: bool,
    /// Ticked sources: input devices, and output devices captured in loopback.
    pub sources: Vec<SavedDevice>,
    /// Ticked outputs received audio plays on.
    pub outputs: Vec<SavedDevice>,
    /// Volume of received audio, 0-100 percent.
    pub volume: u8,
    /// Peers that tick you (and prove they hold the password) are added and ticked at once,
    /// rather than waiting in the peers list for you to tick them.
    pub auto_accept: bool,
    pub codec: Codec,
    pub packet_size: PacketSize,
    pub jitter_ms: u32,
    pub auto_tune: bool,
    pub smoothness: u8,
    pub artefact: Artefact,
}

impl Default for Profile {
    fn default() -> Self {
        Self {
            password: String::new(),
            peers: Vec::new(),
            removed_peers: Vec::new(),
            send_enabled: true,
            receive_enabled: true,
            sources: Vec::new(),
            outputs: vec![SavedDevice::default_output()],
            volume: 100,
            auto_accept: false,
            codec: Codec::OpusLive,
            packet_size: PacketSize::Standard,
            jitter_ms: 80,
            auto_tune: false,
            smoothness: 3,
            artefact: Artefact::NoiseBurst,
        }
    }
}

impl Profile {
    pub fn load(path: &Path) -> Result<Self, String> {
        let text = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let raw: serde_json::Value =
            serde_json::from_str(&text).map_err(|e| format!("{} is not a valid profile: {e}", path.display()))?;
        // Profiles from before the volume setting took "no output ticked" to mean the default output.
        let from_before_defaults = raw.get("volume").is_none();
        let mut profile: Profile =
            serde_json::from_value(raw).map_err(|e| format!("{} is not a valid profile: {e}", path.display()))?;
        if from_before_defaults && profile.outputs.is_empty() {
            profile.outputs.push(SavedDevice::default_output());
        }
        profile.jitter_ms = profile.jitter_ms.clamp(MIN_JITTER_MS, MAX_JITTER_MS);
        profile.smoothness = profile.smoothness.clamp(1, 10);
        profile.volume = profile.volume.min(100);
        Ok(profile)
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        let text = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        // Write beside the file and rename, so a crash never leaves half a profile.
        let temporary = path.with_extension("json.tmp");
        fs::write(&temporary, text).map_err(|e| format!("{}: {e}", temporary.display()))?;
        fs::rename(&temporary, path).map_err(|e| format!("{}: {e}", path.display()))
    }
}

pub const MIN_JITTER_MS: u32 = 10;
pub const MAX_JITTER_MS: u32 = 500;
pub const DEFAULT_PROFILE: &str = "Default";

/// `%APPDATA%\RemSoundLite`, or `REMSOUNDLITE_CONFIG_DIR` when set: a separate set of profiles
/// for testing, or a portable copy that keeps its settings beside it.
fn app_data_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("REMSOUNDLITE_CONFIG_DIR").filter(|d| !d.is_empty()) {
        return PathBuf::from(dir);
    }
    let base = std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
    base.join("RemSoundLite")
}

pub fn service_profile_path() -> PathBuf {
    let base = std::env::var_os("ProgramData")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"));
    base.join("RemSoundLite").join("service-profile.json")
}

/// Which releases "Check for updates" offers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum UpdateChannel {
    /// Versioned releases (tags such as v0.2.0).
    #[default]
    Stable,
    /// The rolling `latest` pre-release CI builds from every push to main.
    Development,
}

impl UpdateChannel {
    pub const ALL: [UpdateChannel; 2] = [UpdateChannel::Stable, UpdateChannel::Development];

    pub fn label(self) -> &'static str {
        match self {
            UpdateChannel::Stable => "Stable releases",
            UpdateChannel::Development => "Development builds \u{2014} every change as soon as it's made, may be unstable",
        }
    }
}

/// When the profile's changes are written to its file without the user choosing Save.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum AutoSave {
    /// Ask before exiting or switching profiles. When there's no one to ask (Windows shutting
    /// down, an update restarting the app), the changes are kept aside and offered at next launch.
    #[default]
    Ask,
    /// Save without asking when exiting or switching profiles, Windows shutting down included.
    OnExit,
    /// Save within a moment of every change.
    EveryChange,
}

impl AutoSave {
    pub const ALL: [AutoSave; 3] = [AutoSave::Ask, AutoSave::OnExit, AutoSave::EveryChange];

    pub fn label(self) -> &'static str {
        match self {
            AutoSave::Ask => "Ask whether to save when exiting or switching profiles",
            AutoSave::OnExit => "Save automatically when exiting or switching profiles",
            AutoSave::EveryChange => "Save automatically after every change",
        }
    }
}

/// Changes that couldn't be saved or asked about when the app ended: offered at the next launch.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Draft {
    pub profile_name: String,
    pub profile: Profile,
}

/// App-wide settings, in `settings.json` beside the profiles: they belong to this computer's
/// window, not to any one profile.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub last_profile: String,
    /// The profile to open at launch; empty for the last one used.
    pub startup_profile: String,
    /// Start with only the notification-area icon, the window hidden.
    pub start_in_tray: bool,
    /// Closing the window (Alt+F4, the close button) exits rather than hiding to the tray.
    pub exit_on_close: bool,
    pub update_channel: UpdateChannel,
    /// Look for a newer version after startup, and offer to install it when there is one.
    pub check_updates_at_startup: bool,
    /// When changes to the profile are saved without choosing Save.
    pub auto_save: AutoSave,
    /// System-wide shortcuts: action id to chord, such as `"toggle_send": "Ctrl+Alt+S"`.
    pub shortcuts: crate::shortcuts::Shortcuts,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            last_profile: String::new(),
            startup_profile: String::new(),
            start_in_tray: false,
            exit_on_close: false,
            update_channel: UpdateChannel::default(),
            check_updates_at_startup: true,
            auto_save: AutoSave::default(),
            shortcuts: Default::default(),
        }
    }
}

/// The user's profiles, one file each, named after the profile.
pub struct ProfileStore {
    dir: PathBuf,
}

impl ProfileStore {
    pub fn new() -> Self {
        Self { dir: app_data_dir().join("profiles") }
    }

    pub fn path_of(&self, name: &str) -> PathBuf {
        self.dir.join(format!("{name}.json"))
    }

    pub fn names(&self) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(&self.dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| {
                let path = entry.path();
                if path.extension()? != "json" {
                    return None;
                }
                Some(path.file_stem()?.to_string_lossy().into_owned())
            })
            .collect();
        names.sort_by_key(|n| n.to_lowercase());
        names
    }

    pub fn load(&self, name: &str) -> Result<Profile, String> {
        Profile::load(&self.path_of(name))
    }

    pub fn save(&self, name: &str, profile: &Profile) -> Result<(), String> {
        profile.save(&self.path_of(name))
    }

    pub fn delete(&self, name: &str) -> Result<(), String> {
        fs::remove_file(self.path_of(name)).map_err(|e| e.to_string())
    }

    fn draft_path(&self) -> PathBuf {
        app_data_dir().join("unsaved-changes.json")
    }

    /// Keeps changes aside for the next launch to offer, outside the profiles folder so it's
    /// never listed as a profile.
    pub fn save_draft(&self, draft: &Draft) -> Result<(), String> {
        let path = self.draft_path();
        let text = serde_json::to_string_pretty(draft).map_err(|e| e.to_string())?;
        fs::create_dir_all(app_data_dir()).map_err(|e| format!("{}: {e}", app_data_dir().display()))?;
        fs::write(&path, text).map_err(|e| format!("{}: {e}", path.display()))
    }

    /// The changes kept aside, if any, removing them: they're offered once.
    pub fn take_draft(&self) -> Option<Draft> {
        let path = self.draft_path();
        let text = fs::read_to_string(&path).ok();
        let _ = fs::remove_file(&path);
        text.and_then(|text| serde_json::from_str(&text).ok())
    }

    pub fn clear_draft(&self) {
        let _ = fs::remove_file(self.draft_path());
    }

    fn settings_path(&self) -> PathBuf {
        app_data_dir().join("settings.json")
    }

    pub fn settings(&self) -> Settings {
        fs::read_to_string(self.settings_path())
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    pub fn save_settings(&self, settings: &Settings) -> Result<(), String> {
        let path = self.settings_path();
        let text = serde_json::to_string_pretty(settings).map_err(|e| e.to_string())?;
        fs::create_dir_all(app_data_dir()).map_err(|e| format!("{}: {e}", app_data_dir().display()))?;
        fs::write(&path, text).map_err(|e| format!("{}: {e}", path.display()))
    }

    pub fn last_used(&self) -> Option<String> {
        let last = self.settings().last_profile;
        (!last.is_empty()).then_some(last)
    }

    /// The profile to open at launch: the one chosen in Settings if it still exists, else the
    /// last one used, else the first there is, else the default name (created on first save).
    pub fn startup_profile(&self) -> String {
        let chosen = self.settings().startup_profile;
        [(!chosen.is_empty()).then_some(chosen), self.last_used()]
            .into_iter()
            .flatten()
            .find(|name| self.path_of(name).exists())
            .or_else(|| self.names().into_iter().next())
            .unwrap_or_else(|| DEFAULT_PROFILE.to_string())
    }

    pub fn set_last_used(&self, name: &str) {
        let settings = Settings { last_profile: name.to_string(), ..self.settings() };
        let _ = self.save_settings(&settings);
    }
}

/// A profile name must work as a file name.
pub fn valid_profile_name(name: &str) -> bool {
    let name = name.trim();
    !name.is_empty()
        && name.len() <= 80
        && !name.chars().any(|c| matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') || c.is_control())
        && !name.ends_with('.')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_round_trips_and_fills_missing_fields() {
        let dir = std::env::temp_dir().join(format!("remsoundlite-test-{}", std::process::id()));
        let path = dir.join("p.json");
        let mut profile = Profile { password: "secret".into(), jitter_ms: 120, ..Default::default() };
        let mut peer = SavedPeer::new("100.110.55.121".parse().unwrap(), true);
        peer.add_address("192.168.1.20".parse().unwrap());
        profile.peers.push(peer);
        profile.save(&path).unwrap();
        assert_eq!(Profile::load(&path).unwrap(), profile);
        std::fs::write(&path, r#"{"password":"x","jitter_ms":5}"#).unwrap();
        let partial = Profile::load(&path).unwrap();
        assert_eq!(partial.password, "x");
        assert_eq!(partial.jitter_ms, MIN_JITTER_MS);
        assert_eq!(partial.smoothness, 3);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn peers_from_before_they_had_several_addresses_load() {
        let old = r#"{"name":"","address":"192.168.1.20","active":true}"#;
        let peer: SavedPeer = serde_json::from_str(old).unwrap();
        assert!(peer.active && !peer.id.is_nil());
        assert_eq!(peer.label(), "192.168.1.20");
        assert_eq!(peer.addresses(), [Ipv4Addr::new(192, 168, 1, 20)]);
    }

    #[test]
    fn devices_are_told_apart_by_their_id() {
        let device = |id: &str| SavedDevice { id: id.into(), name: String::new() };
        assert!(SavedDevice::default_output().is_output());
        assert!(SavedDevice::other_programs().is_output());
        assert!(!SavedDevice::default_input().is_output());
        assert!(device("{0.0.0.00000000}.{2b2c5a5e-7d0e-4c55-9a2b-6c1d8e3f4a10}").is_output());
        assert!(!device("{0.0.1.00000000}.{8f1e2d3c-4b5a-4968-8776-5a4b3c2d1e0f}").is_output());
    }

    #[test]
    fn names_that_cannot_be_files_are_refused() {
        assert!(valid_profile_name("Studio"));
        assert!(!valid_profile_name(" "));
        assert!(!valid_profile_name("a/b"));
        assert!(!valid_profile_name("end."));
    }

    #[test]
    fn the_startup_update_check_is_on_unless_turned_off() {
        assert!(Settings::default().check_updates_at_startup);
        // A settings file written before the option existed keeps the check.
        let old: Settings = serde_json::from_str(r#"{"start_in_tray":true}"#).unwrap();
        assert!(old.check_updates_at_startup && old.start_in_tray);
        let off: Settings = serde_json::from_str(r#"{"check_updates_at_startup":false}"#).unwrap();
        assert!(!off.check_updates_at_startup);
    }

    #[test]
    fn saving_asks_unless_set_otherwise() {
        let old: Settings = serde_json::from_str(r#"{"start_in_tray":true}"#).unwrap();
        assert_eq!(old.auto_save, AutoSave::Ask);
        let every: Settings = serde_json::from_str(r#"{"auto_save":"EveryChange"}"#).unwrap();
        assert_eq!(every.auto_save, AutoSave::EveryChange);
    }
}
