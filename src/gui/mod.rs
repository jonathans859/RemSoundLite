//! The window: two tabs (Connectivity, Audio), a File menu for profiles, the lock-screen
//! service and app settings, and a tray icon it hides to.
//!
//! Accessibility notes (see the rust-windows-accessible-gui skill):
//! * Only stock Win32 controls. Every label is created just before its control, so MSAA
//!   names the control after it, and every label carries an Alt mnemonic.
//! * Read-only fields are multi-line, so Tab reaches them.
//! * Those fields are rewritten under a focused screen reader only when something other than
//!   the ever-changing numbers changed.
//! * Check lists are never modified from inside their own toggle handler, are never labelled
//!   with `set_accessibility_label` (that drops their checked state) and get a placeholder
//!   row while empty (focusing an empty one asserts in wx).
//! * What the focus doesn't say (a rename, a peer connecting or dropping, a tray toggle, a
//!   global shortcut) is spoken through the screen reader (`speech`).
//! * The peers list has rules of its own, so it never moves under a reader: see `peers`.

mod capture;
mod peers;
mod settings;
mod text;
mod tray;

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::net::Ipv4Addr;
use std::rc::Rc;
use std::sync::mpsc;
use std::time::Instant;

use wxdragon::prelude::*;

use crate::audio::devices::{self, DeviceList};
use crate::engine::{Engine, EngineConfig, Snapshot};
use crate::profile::{self, ARTEFACTS, AutoSave, Codec, Draft, PacketSize, Profile, ProfileStore, SavedDevice};
use crate::sysinfo::CpuMeter;
use crate::updates::CheckTrigger;
use crate::engine::Health;
use crate::service::Firewall;
use crate::shortcuts::{self, Action, KeyChord};
use crate::{presence, service, speech};
use uuid::Uuid;
use wx_utils::global_hotkeys::GlobalHotkeys;

const ID_SAVE: i32 = ID_HIGHEST + 1;
const ID_SAVE_AS: i32 = ID_HIGHEST + 2;
const ID_SWITCH: i32 = ID_HIGHEST + 3;
const ID_DELETE: i32 = ID_HIGHEST + 4;
const ID_SERVICE_INSTALL: i32 = ID_HIGHEST + 5;
const ID_SERVICE_REMOVE: i32 = ID_HIGHEST + 6;
const ID_HIDE: i32 = ID_HIGHEST + 7;
const ID_QUIT: i32 = ID_HIGHEST + 8;
const ID_FIREWALL: i32 = ID_HIGHEST + 9;
const ID_RENAME: i32 = ID_HIGHEST + 10;
const ID_REMOVE_PEER: i32 = ID_HIGHEST + 11;
const ID_CONNECT: i32 = ID_HIGHEST + 12;
const ID_UPDATES: i32 = ID_HIGHEST + 13;
const ID_SETTINGS: i32 = ID_HIGHEST + 14;
const ID_QUIT_DISCARD: i32 = ID_HIGHEST + 15;

#[derive(Clone, Copy)]
struct Ui {
    frame: Frame,
    connectivity: Panel,
    peers: CheckListBox,
    add: Button,
    remove: Button,
    details: TextCtrl,
    auto_accept: CheckBox,
    password: TextCtrl,
    status: TextCtrl,
    send: CheckBox,
    input_sources: CheckListBox,
    output_sources: CheckListBox,
    receive: CheckBox,
    outputs: CheckListBox,
    codec: Choice,
    packet: ListBox,
    volume: Slider,
    jitter: SpinCtrl,
    auto_tune: CheckBox,
    latency: TextCtrl,
    smoothness: ListBox,
    artefact: ListBox,
}

enum Deferred {
    Rename,
    Connect,
    Remove,
    /// Someone ticked the peers list's placeholder row: take the tick back off.
    Uncheck,
}

struct State {
    store: ProfileStore,
    profile_name: String,
    profile: Profile,
    saved: Profile,
    engine: Option<Engine>,
    devices: DeviceList,
    /// Who is on the network, as of `snapshot`.
    computers: Vec<crate::peers::Computer>,
    /// The peers list as it's shown; empty while it has its placeholder row.
    rows: Vec<peers::Row>,
    /// The row the peers list is on, or will be when it gets the focus.
    selected: Option<peers::RowKey>,
    /// Addresses whose request to connect has been announced already.
    announced_requests: HashSet<Ipv4Addr>,
    /// Requests from computers whose name isn't known yet, and since when.
    unnamed_requests: HashMap<Uuid, Instant>,
    input_source_rows: Vec<SavedDevice>,
    output_source_rows: Vec<SavedDevice>,
    output_rows: Vec<SavedDevice>,
    snapshot: Snapshot,
    last_bytes: (u64, u64, Instant),
    rates: (f64, f64),
    cpu: CpuMeter,
    details_key: String,
    status_key: String,
    latency_key: String,
    tooltip: String,
    elevated: Option<(mpsc::Receiver<Result<(), String>>, &'static str)>,
    firewall: Firewall,
    firewall_check: Option<mpsc::Receiver<Firewall>>,
    /// Whether each peer was last seen connected, for announcing changes.
    links: HashMap<Uuid, bool>,
    ticks: u64,
    quitting: bool,
    /// Set from ship-shape's thread when a downloaded update is ready: quit on the next tick.
    update_exit: std::sync::Arc<std::sync::atomic::AtomicBool>,
    update_notice: Option<mpsc::Receiver<String>>,
    /// "Version 1.2.0 of RemSoundLite is available." from the startup check.
    update_available: Option<String>,
    /// The startup check found an update; offer it as soon as no dialog or menu is open.
    update_prompt: bool,
    /// App-wide settings (start hidden, exit on close).
    settings: profile::Settings,
    /// The registered global shortcuts; dropping it releases them.
    hotkeys: Option<GlobalHotkeys>,
    /// Saving after a change failed and was reported; not reported again until one works.
    auto_save_failed: bool,
}

type Shared = Rc<RefCell<State>>;

impl State {
    fn dirty(&self) -> bool {
        self.profile != self.saved
    }

    fn apply(&self) {
        if let Some(engine) = &self.engine {
            engine.apply(EngineConfig::from_profile(&self.profile, false));
        }
    }
}

fn message(parent: &dyn WxWidget, text: &str, caption: &str, style: MessageDialogStyle) -> i32 {
    MessageDialog::builder(parent, text, caption).with_style(style).build().show_modal()
}

/// `&` is a mnemonic in labels and menu items: double it in anything that came from outside.
fn escape_mnemonic(text: &str) -> String {
    text.replace('&', "&&").replace('\t', " ")
}

pub fn run() {
    let Some(hold) = presence::acquire() else {
        already_running();
        return;
    };
    let _ = wxdragon::main(move |_| {
        // The hold lives as long as the GUI: leak it with the rest of the app's lifetime state.
        Box::leak(Box::new(hold));
        build();
    });
}

fn already_running() {
    use windows::Win32::UI::WindowsAndMessaging::{MB_ICONINFORMATION, MB_OK, MessageBoxW};
    use windows::core::w;
    unsafe {
        MessageBoxW(
            None,
            w!("RemSoundLite is already running. Look for it in the notification area (Windows+B)."),
            w!("RemSoundLite"),
            MB_OK | MB_ICONINFORMATION,
        );
    }
}

// ================================================================== building

fn label<W: WxWidget>(parent: &W, text: &str) -> StaticText {
    StaticText::builder(parent).with_label(text).build()
}

fn build() {
    let frame = Frame::builder()
        .with_title("RemSoundLite")
        .with_size(Size::new(760, 900))
        .build();
    frame.set_menu_bar(
        MenuBar::builder()
            .append(
                Menu::builder()
                    .append_item(ID_SAVE, "&Save profile\tCtrl+S", "Save the settings into the current profile")
                    .append_item(ID_SAVE_AS, "Save profile &as\u{2026}\tCtrl+Shift+S", "Save the settings as a new profile")
                    .append_item(ID_SWITCH, "Switch &profile\u{2026}\tCtrl+P", "Load another profile")
                    .append_item(ID_DELETE, "&Delete profile\u{2026}", "Delete the current profile")
                    .append_separator()
                    .append_item(
                        ID_SERVICE_INSTALL,
                        "Send on the &lock screen with this profile\u{2026}",
                        "Install or update the service that sends from startup",
                    )
                    .append_item(ID_SERVICE_REMOVE, "&Remove the lock-screen service\u{2026}", "Uninstall the service")
                    .append_item(
                        ID_FIREWALL,
                        "Allow through Windows &Firewall\u{2026}",
                        "Let peers on the network reach RemSoundLite",
                    )
                    .append_separator()
                    .append_item(ID_SETTINGS, "Se&ttings\u{2026}\tCtrl+,", "Options for how RemSoundLite starts, closes and updates")
                    .append_item(ID_UPDATES, "Check for &updates\u{2026}", "Look for a newer RemSoundLite")
                    .append_separator()
                    .append_item(ID_HIDE, "&Hide to the notification area\tCtrl+H", "Hide this window")
                    .append_item(ID_QUIT, "E&xit", "Stop streaming and close RemSoundLite")
                    .append_item(
                        ID_QUIT_DISCARD,
                        "Exit &without saving changes",
                        "Close RemSoundLite and leave the profile as it was last saved",
                    )
                    .build(),
                "&File",
            )
            .build(),
    );

    let notebook = Notebook::builder(&frame).build();
    let connectivity = Panel::builder(&notebook).build();
    // Scrolls, so nothing on it is ever cut off at the bottom of a small window.
    let audio = ScrolledWindow::builder(&notebook).build();
    audio.set_scroll_rate(0, 10);

    // ---- Connectivity
    let sizer = BoxSizer::builder(Orientation::Vertical).build();
    let peers_label = label(&connectivity, "P&eers:");
    let peers = CheckListBox::builder(&connectivity).with_size(Size::new(-1, 160)).build();
    peers.set_name("Peers");
    let add = Button::builder(&connectivity).with_label("&Add peer by address or name\u{2026}").build();
    let remove = Button::builder(&connectivity).with_label("Re&move peer").build();
    let details_label = label(&connectivity, "Peer &details:");
    let details = TextCtrl::builder(&connectivity)
        .with_style(TextCtrlStyle::MultiLine | TextCtrlStyle::ReadOnly | TextCtrlStyle::DontWrap)
        .with_size(Size::new(-1, 130))
        .build();
    details.set_name("Peer details");
    let auto_accept = CheckBox::builder(&connectivity)
        .with_label("Automatically a&ccept peers that connect to me")
        .build();
    let password_label = label(&connectivity, "Pass&word:");
    let password = TextCtrl::builder(&connectivity).with_style(TextCtrlStyle::Password).build();
    password.set_name("Password");
    let status_label = label(&connectivity, "Connection s&tatus:");
    let status = TextCtrl::builder(&connectivity)
        .with_style(TextCtrlStyle::MultiLine | TextCtrlStyle::ReadOnly | TextCtrlStyle::DontWrap)
        .with_size(Size::new(-1, 150))
        .build();
    status.set_name("Connection status");
    let edge = SizerFlag::Left | SizerFlag::Right | SizerFlag::Top;
    sizer.add(&peers_label, 0, edge, 8);
    sizer.add(&peers, 0, edge | SizerFlag::Expand, 8);
    sizer.add(&add, 0, edge, 8);
    sizer.add(&remove, 0, edge, 8);
    sizer.add(&details_label, 0, edge, 8);
    sizer.add(&details, 0, edge | SizerFlag::Expand, 8);
    sizer.add(&auto_accept, 0, edge, 8);
    sizer.add(&password_label, 0, edge, 8);
    sizer.add(&password, 0, edge | SizerFlag::Expand, 8);
    sizer.add(&status_label, 0, edge, 8);
    sizer.add(&status, 1, SizerFlag::All | SizerFlag::Expand, 8);
    connectivity.set_sizer(sizer, true);

    // ---- Audio
    let sizer = BoxSizer::builder(Orientation::Vertical).build();
    let send = CheckBox::builder(&audio).with_label("&Send my audio").build();
    let input_sources_label = label(&audio, "&Input devices to send:");
    let input_sources = CheckListBox::builder(&audio).with_size(Size::new(-1, 80)).build();
    input_sources.set_name("Input devices to send");
    let output_sources_label = label(&audio, "&Output devices to send:");
    let output_sources = CheckListBox::builder(&audio).with_size(Size::new(-1, 80)).build();
    output_sources.set_name("Output devices to send");
    let receive = CheckBox::builder(&audio).with_label("&Receive audio").build();
    let volume_label = label(&audio, "Volume of received audio, in percent (Alt+&V)");
    let volume = Slider::builder(&audio).with_min_value(0).with_max_value(100).with_value(100).build();
    volume.set_name("Volume of received audio, in percent");
    let outputs_label = label(&audio, "Play received audio o&n:");
    let outputs = CheckListBox::builder(&audio).with_size(Size::new(-1, 80)).build();
    outputs.set_name("Play received audio on");

    let send_box = StaticBox::builder(&audio).with_label("Audio send parameters").build();
    let send_sizer = StaticBoxSizerBuilder::new_with_box(&send_box, Orientation::Vertical).build();
    let codec_label = label(&send_box, "Audio codec (Alt+&C)");
    let codec = Choice::builder(&send_box)
        .with_choices(Codec::ALL.iter().map(|c| c.label().to_string()).collect())
        .build();
    codec.set_name("Audio codec");
    let packet_label = label(&send_box, "Packet size (Alt+&P)");
    let packet = ListBox::builder(&send_box)
        .with_choices(PacketSize::ALL.iter().map(|p| p.label().to_string()).collect())
        .with_size(Size::new(-1, 44))
        .build();
    packet.set_name("Packet size");
    send_sizer.add(&codec_label, 0, edge, 6);
    send_sizer.add(&codec, 0, edge | SizerFlag::Expand, 6);
    send_sizer.add(&packet_label, 0, edge, 6);
    send_sizer.add(&packet, 0, SizerFlag::All | SizerFlag::Expand, 6);

    let receive_box = StaticBox::builder(&audio).with_label("Audio receive parameters").build();
    let receive_sizer = StaticBoxSizerBuilder::new_with_box(&receive_box, Orientation::Vertical).build();
    let jitter_label = label(&receive_box, "Audio jitter buffer in milliseconds (Alt+&L)");
    let jitter = SpinCtrl::builder(&receive_box)
        .with_range(profile::MIN_JITTER_MS as i32, profile::MAX_JITTER_MS as i32)
        .build();
    jitter.set_name("Audio jitter buffer in milliseconds");
    let auto_tune = CheckBox::builder(&receive_box).with_label("Continuous auto-t&une jitter buffer").build();
    let latency_label = label(&receive_box, "Total latency (Alt+&M)");
    let latency = TextCtrl::builder(&receive_box)
        .with_style(TextCtrlStyle::MultiLine | TextCtrlStyle::ReadOnly | TextCtrlStyle::WordWrap)
        .with_size(Size::new(-1, 44))
        .build();
    latency.set_name("Total latency");
    let smoothness_label = label(&receive_box, "Buffer smoothness (Alt+&B)");
    let smoothness_items: Vec<String> = (1..=10u8).rev().map(smoothness_label_text).collect();
    let smoothness = ListBox::builder(&receive_box).with_choices(smoothness_items).with_size(Size::new(-1, 90)).build();
    smoothness.set_name("Buffer smoothness");
    let artefact_label = label(&receive_box, "Artefact sound type (Alt+&A) \u{2014} controls how audio gaps sound");
    let artefact = ListBox::builder(&receive_box)
        .with_choices(ARTEFACTS.iter().map(|(_, l)| l.to_string()).collect())
        .with_size(Size::new(-1, 44))
        .build();
    artefact.set_name("Artefact sound type");
    receive_sizer.add(&jitter_label, 0, edge, 6);
    receive_sizer.add(&jitter, 0, edge, 6);
    receive_sizer.add(&auto_tune, 0, edge, 6);
    receive_sizer.add(&latency_label, 0, edge, 6);
    receive_sizer.add(&latency, 0, edge | SizerFlag::Expand, 6);
    receive_sizer.add(&smoothness_label, 0, edge, 6);
    receive_sizer.add(&smoothness, 0, edge | SizerFlag::Expand, 6);
    receive_sizer.add(&artefact_label, 0, edge, 6);
    receive_sizer.add(&artefact, 0, SizerFlag::All | SizerFlag::Expand, 6);

    sizer.add(&send, 0, edge, 8);
    sizer.add(&input_sources_label, 0, edge, 8);
    sizer.add(&input_sources, 0, edge | SizerFlag::Expand, 8);
    sizer.add(&output_sources_label, 0, edge, 8);
    sizer.add(&output_sources, 0, edge | SizerFlag::Expand, 8);
    sizer.add(&receive, 0, edge, 8);
    sizer.add(&volume_label, 0, edge, 8);
    sizer.add(&volume, 0, edge | SizerFlag::Expand, 8);
    sizer.add(&outputs_label, 0, edge, 8);
    sizer.add(&outputs, 0, edge | SizerFlag::Expand, 8);
    sizer.add_sizer(&send_sizer, 0, edge | SizerFlag::Expand, 8);
    sizer.add_sizer(&receive_sizer, 0, SizerFlag::All | SizerFlag::Expand, 8);
    audio.set_sizer(sizer, true);

    notebook.add_page(&connectivity, "Connectivity", true, None);
    notebook.add_page(&audio, "Audio", false, None);
    let frame_sizer = BoxSizer::builder(Orientation::Vertical).build();
    frame_sizer.add(&notebook, 1, SizerFlag::Expand, 0);
    frame.set_sizer(frame_sizer, true);

    let ui = Ui {
        frame,
        connectivity,
        peers,
        add,
        remove,
        details,
        auto_accept,
        password,
        status,
        send,
        input_sources,
        output_sources,
        receive,
        outputs,
        codec,
        packet,
        volume,
        jitter,
        auto_tune,
        latency,
        smoothness,
        artefact,
    };

    // ---- State
    let store = ProfileStore::new();
    offer_draft(&frame, &store);
    let profile_name = store.startup_profile();
    let profile = match store.load(&profile_name) {
        Ok(profile) => profile,
        Err(_) => {
            let fresh = Profile::default();
            let _ = store.save(&profile_name, &fresh);
            fresh
        }
    };
    store.set_last_used(&profile_name);
    let settings = store.settings();
    let engine = Engine::start(EngineConfig::from_profile(&profile, false));
    let state: Shared = Rc::new(RefCell::new(State {
        store,
        profile_name,
        saved: profile.clone(),
        profile,
        engine: Some(engine),
        devices: devices::list(),
        computers: Vec::new(),
        rows: Vec::new(),
        selected: None,
        announced_requests: HashSet::new(),
        unnamed_requests: HashMap::new(),
        input_source_rows: Vec::new(),
        output_source_rows: Vec::new(),
        output_rows: Vec::new(),
        snapshot: Snapshot::default(),
        last_bytes: (0, 0, Instant::now()),
        rates: (0.0, 0.0),
        cpu: CpuMeter::new(),
        details_key: String::new(),
        status_key: String::new(),
        latency_key: String::new(),
        tooltip: String::new(),
        elevated: None,
        firewall: Firewall::Unknown,
        firewall_check: Some(check_firewall()),
        links: HashMap::new(),
        ticks: 0,
        quitting: false,
        update_exit: Default::default(),
        update_notice: settings
            .check_updates_at_startup
            .then(|| crate::updates::check_in_background(settings.update_channel)),
        update_available: None,
        update_prompt: false,
        settings,
        hotkeys: None,
        auto_save_failed: false,
    }));

    load_controls(ui, &state);

    // Deferred work, run from a one-shot timer outside any control's own event.
    let deferred: Rc<RefCell<Vec<Deferred>>> = Rc::new(RefCell::new(Vec::new()));
    let defer_timer: &'static Timer<Frame> = Box::leak(Box::new(Timer::new(&frame)));
    {
        let (state, deferred) = (state.clone(), deferred.clone());
        defer_timer.on_tick(move |_| {
            let actions: Vec<Deferred> = deferred.borrow_mut().drain(..).collect();
            for action in actions {
                match action {
                    Deferred::Rename => peers::rename(ui, &state),
                    Deferred::Connect => {
                        peers::connect(ui, &state);
                        peers::show(ui, &state, false);
                    }
                    Deferred::Remove => peers::remove(ui, &state),
                    Deferred::Uncheck => ui.peers.check(0, false),
                }
            }
        });
    }
    let defer = {
        let deferred = deferred.clone();
        move |action: Deferred, delay_ms: i32| {
            deferred.borrow_mut().push(action);
            defer_timer.start(delay_ms, true);
        }
    };

    peers::bind(ui, &state, defer.clone());
    bind_connectivity(ui, &state);
    bind_audio(ui, &state);

    let main_timer: &'static Timer<Frame> = Box::leak(Box::new(Timer::new(&frame)));
    let tray = tray::create(ui, &state, main_timer);

    // ---- Menu
    {
        let state = state.clone();
        let defer = defer.clone();
        frame.on_menu(move |event: Event| match event.get_id() {
            // From the peers list's context menu: run once the menu has closed.
            ID_RENAME => defer(Deferred::Rename, 1),
            ID_REMOVE_PEER => defer(Deferred::Remove, 1),
            ID_CONNECT => defer(Deferred::Connect, 1),
            ID_FIREWALL => allow_firewall(ui, &state),
            ID_UPDATES => {
                let (exit, channel) = {
                    let st = state.borrow();
                    (st.update_exit.clone(), st.settings.update_channel)
                };
                crate::updates::check_now(&ui.frame, exit, channel, CheckTrigger::Manual);
            }
            ID_SAVE => {
                if save_profile(ui, &state) {
                    // Nothing on screen changes but the title, which the screen reader doesn't read.
                    let name = state.borrow().profile_name.clone();
                    speech::say(&format!("{name} profile saved"));
                }
            }
            ID_SAVE_AS => save_profile_as(ui, &state),
            ID_SWITCH => choose_profile(ui, &state),
            ID_DELETE => delete_profile(ui, &state),
            ID_SERVICE_INSTALL => install_service(ui, &state),
            ID_SERVICE_REMOVE => remove_service(ui, &state),
            ID_SETTINGS => edit_settings(ui, &state),
            ID_HIDE => frame.show(false),
            ID_QUIT => quit(ui, &state, tray, main_timer),
            ID_QUIT_DISCARD => {
                {
                    let mut st = state.borrow_mut();
                    st.saved = st.profile.clone();
                }
                quit(ui, &state, tray, main_timer);
            }
            _ => event.skip(true),
        });
    }

    // ---- Closing hides to the tray (or quits, if the settings say so); File, Exit really quits.
    {
        let state = state.clone();
        frame.on_close(move |event| {
            let WindowEventData::General(event) = event else { return };
            let (quitting, exit_on_close) = {
                let st = state.borrow();
                (st.quitting, st.settings.exit_on_close)
            };
            if !event.can_veto() || quitting {
                return;
            }
            if SESSION_ENDING.get() {
                // Windows is shutting down or logging off: there's no one to ask, and vetoing
                // would hold up the shutdown. Handled without a veto, the window stays (should
                // the shutdown be cancelled) and Windows goes ahead.
                keep_unsaved(&state);
                event.skip(false);
                return;
            }
            event.veto();
            event.skip(false);
            if exit_on_close {
                quit(ui, &state, tray, main_timer);
            } else {
                frame.show(false);
            }
        });
    }

    watch_session_end();

    {
        let state = state.clone();
        main_timer.on_tick(move |_| tick(ui, &state));
    }
    main_timer.start(500, false);

    // ---- Global shortcuts
    {
        let state = state.clone();
        HOTKEY_HANDLER.with(|h| *h.borrow_mut() = Some(Rc::new(move |action| run_action(ui, &state, action))));
    }
    let failed = register_hotkeys(&state);

    refresh(ui, &state);
    frame.centre();
    let updated = ship_shape::relaunched_after_update();
    // Starting hidden leaves only the tray icon; after an update the window comes back regardless.
    if updated || !state.borrow().settings.start_in_tray {
        frame.show(true);
        ui.peers.set_focus();
    }
    if updated {
        ship_shape::ui::bring_to_front_after_update(&frame);
        speech::say(&format!("RemSoundLite updated to {}", crate::updates::build_name()));
    }
    if !failed.is_empty() {
        speech::say(&unregistered_text(&failed));
    }
}

/// Reads the firewall rules on a thread; the result is picked up by the timer.
fn check_firewall() -> mpsc::Receiver<Firewall> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(service::firewall_state());
    });
    rx
}

fn smoothness_label_text(value: u8) -> String {
    match value {
        10 => "10 \u{2014} smoothest, no clicks, longest delay".to_string(),
        3 => "3 \u{2014} default, brief clicks".to_string(),
        1 => "1 \u{2014} tightest delay, frequent clicks".to_string(),
        other => other.to_string(),
    }
}

// ================================================================== loading controls

fn load_controls(ui: Ui, state: &Shared) {
    {
        let st = state.borrow();
        let p = &st.profile;
        ui.password.change_value(&p.password);
        ui.send.set_value(p.send_enabled);
        ui.receive.set_value(p.receive_enabled);
        ui.codec.set_selection(text::codec_index(p.codec));
        ui.packet.set_selection(PacketSize::ALL.iter().position(|s| *s == p.packet_size).unwrap_or(0) as u32, true);
        ui.volume.set_value(p.volume as i32);
        ui.auto_accept.set_value(p.auto_accept);
        ui.jitter.set_value(p.jitter_ms as i32);
        ui.auto_tune.set_value(p.auto_tune);
        ui.smoothness.set_selection((10 - p.smoothness.clamp(1, 10)) as u32, true);
        ui.artefact.set_selection(ARTEFACTS.iter().position(|(a, _)| *a == p.artefact).unwrap_or(0) as u32, true);
    }
    state.borrow_mut().selected = None;
    peers::show(ui, state, true);
    peers::show_details(ui, state);
    rebuild_devices(ui, state);
    update_title(ui, &state.borrow());
}

fn update_title(ui: Ui, st: &State) {
    let title = format!(
        "RemSoundLite \u{2014} {} profile{}",
        st.profile_name,
        if st.dirty() { " (unsaved changes)" } else { "" }
    );
    if ui.frame.get_title() != title {
        ui.frame.set_title(&title);
    }
}

fn rebuild_devices(ui: Ui, state: &Shared) {
    let mut st = state.borrow_mut();
    let mut input_rows: Vec<(SavedDevice, String)> =
        vec![(SavedDevice::default_input(), "Default input".to_string())];
    input_rows.extend(
        st.devices.inputs.iter().map(|d| (SavedDevice { id: d.id.clone(), name: d.name.clone() }, d.name.clone())),
    );
    let mut loopback_rows: Vec<(SavedDevice, String)> = vec![
        (SavedDevice::default_output(), "Default output".to_string()),
        (
            SavedDevice::other_programs(),
            "All programs except RemSoundLite, on any output (peers don't hear themselves)".to_string(),
        ),
    ];
    loopback_rows.extend(st.devices.outputs.iter().map(|d| {
        (SavedDevice { id: d.id.clone(), name: d.name.clone() }, d.name.clone())
    }));
    // Ticked devices that aren't plugged in stay listed, under the kind their id says.
    for saved in &st.profile.sources {
        let rows = if saved.is_output() { &mut loopback_rows } else { &mut input_rows };
        if !rows.iter().any(|(d, _)| d.id == saved.id) {
            rows.push((saved.clone(), format!("{} (not connected)", saved.name)));
        }
    }
    let mut output_rows: Vec<(SavedDevice, String)> = vec![(SavedDevice::default_output(), "Default output".to_string())];
    output_rows.extend(
        st.devices.outputs.iter().map(|d| (SavedDevice { id: d.id.clone(), name: d.name.clone() }, d.name.clone())),
    );
    for saved in &st.profile.outputs {
        if !output_rows.iter().any(|(d, _)| d.id == saved.id) {
            output_rows.push((saved.clone(), format!("{} (not connected)", saved.name)));
        }
    }
    let fill = |list: CheckListBox, rows: &[(SavedDevice, String)], ticked: &[SavedDevice]| {
        let selected = list.get_selection();
        list.clear();
        for (index, (device, label)) in rows.iter().enumerate() {
            list.append(label);
            list.check(index as u32, ticked.iter().any(|t| t.id == device.id));
        }
        list.set_selection(selected.filter(|i| (*i as usize) < rows.len()).unwrap_or(0), true);
    };
    fill(ui.input_sources, &input_rows, &st.profile.sources);
    fill(ui.output_sources, &loopback_rows, &st.profile.sources);
    fill(ui.outputs, &output_rows, &st.profile.outputs);
    st.input_source_rows = input_rows.into_iter().map(|(d, _)| d).collect();
    st.output_source_rows = loopback_rows.into_iter().map(|(d, _)| d).collect();
    st.output_rows = output_rows.into_iter().map(|(d, _)| d).collect();
}

// ================================================================== events

fn changed(ui: Ui, state: &Shared) {
    let st = state.borrow();
    st.apply();
    update_title(ui, &st);
}

/// Turns sending on or off from outside the window (tray, shortcut), and says so: the check box
/// changing isn't something the focus would report.
fn set_sending(ui: Ui, state: &Shared, value: bool) {
    state.borrow_mut().profile.send_enabled = value;
    ui.send.set_value(value);
    changed(ui, state);
    tray::update_tooltip(state);
    speech::say(if value { "Sending on" } else { "Sending off" });
}

fn set_receiving(ui: Ui, state: &Shared, value: bool) {
    state.borrow_mut().profile.receive_enabled = value;
    ui.receive.set_value(value);
    changed(ui, state);
    tray::update_tooltip(state);
    speech::say(if value { "Receiving on" } else { "Receiving off" });
}

/// Loads a profile from outside the window, and says so.
fn load_profile_and_say(ui: Ui, state: &Shared, name: &str) {
    if state.borrow().profile_name == name {
        speech::say(&format!("{name} profile already loaded"));
        return;
    }
    switch_profile(ui, state, name);
    tray::update_tooltip(state);
    if state.borrow().profile_name == name {
        speech::say(&format!("{name} profile loaded"));
    }
}

fn bind_connectivity(ui: Ui, state: &Shared) {
    {
        let state = state.clone();
        let password_timer: &'static Timer<Frame> = Box::leak(Box::new(Timer::new(&ui.frame)));
        {
            let state = state.clone();
            password_timer.on_tick(move |_| {
                let st = state.borrow();
                st.apply();
                update_title(ui, &st);
            });
        }
        let accept_state = state.clone();
        ui.auto_accept.on_toggled(move |event| {
            accept_state.borrow_mut().profile.auto_accept = event.is_checked();
            changed(ui, &accept_state);
        });
        ui.password.on_text_changed(move |_| {
            state.borrow_mut().profile.password = ui.password.get_value();
            update_title(ui, &state.borrow());
            // Deriving the key is slow on purpose; wait until typing pauses.
            password_timer.start(700, true);
        });
    }
}

fn device_rows_ticked(list: CheckListBox, rows: &[SavedDevice]) -> Vec<SavedDevice> {
    rows.iter().enumerate().filter(|(i, _)| list.is_checked(*i as u32)).map(|(_, d)| d.clone()).collect()
}

fn bind_audio(ui: Ui, state: &Shared) {
    {
        let state = state.clone();
        ui.send.on_toggled(move |event| {
            state.borrow_mut().profile.send_enabled = event.is_checked();
            changed(ui, &state);
        });
    }
    {
        let state = state.clone();
        ui.receive.on_toggled(move |event| {
            state.borrow_mut().profile.receive_enabled = event.is_checked();
            changed(ui, &state);
        });
    }
    // Both send lists feed the profile's one list of sources: inputs first, then loopback.
    for list in [ui.input_sources, ui.output_sources] {
        let state = state.clone();
        list.on_toggled(move |_| {
            let mut st = state.borrow_mut();
            let mut sources = device_rows_ticked(ui.input_sources, &st.input_source_rows);
            sources.extend(device_rows_ticked(ui.output_sources, &st.output_source_rows));
            st.profile.sources = sources;
            drop(st);
            changed(ui, &state);
        });
    }
    {
        let state = state.clone();
        ui.outputs.on_toggled(move |_| {
            let mut st = state.borrow_mut();
            st.profile.outputs = device_rows_ticked(ui.outputs, &st.output_rows);
            drop(st);
            changed(ui, &state);
        });
    }
    {
        let state = state.clone();
        ui.codec.on_selection_changed(move |event| {
            let Some(index) = event.get_selection() else { return };
            state.borrow_mut().profile.codec = Codec::ALL[(index as usize).min(Codec::ALL.len() - 1)];
            changed(ui, &state);
        });
    }
    {
        let state = state.clone();
        ui.packet.on_selection_changed(move |event| {
            let Some(index) = event.get_selection() else { return };
            state.borrow_mut().profile.packet_size = PacketSize::ALL[(index as usize).min(1)];
            changed(ui, &state);
        });
    }
    {
        let state = state.clone();
        ui.jitter.on_value_changed(move |event| {
            let value = (event.get_value() as u32).clamp(profile::MIN_JITTER_MS, profile::MAX_JITTER_MS);
            state.borrow_mut().profile.jitter_ms = value;
            changed(ui, &state);
            refresh(ui, &state);
        });
    }
    {
        let state = state.clone();
        ui.volume.on_slider(move |event| {
            state.borrow_mut().profile.volume = event.get_value().clamp(0, 100) as u8;
            changed(ui, &state);
        });
    }
    {
        let state = state.clone();
        ui.auto_tune.on_toggled(move |event| {
            state.borrow_mut().profile.auto_tune = event.is_checked();
            changed(ui, &state);
        });
    }
    {
        let state = state.clone();
        ui.smoothness.on_selection_changed(move |event| {
            let Some(index) = event.get_selection() else { return };
            state.borrow_mut().profile.smoothness = (10 - index.clamp(0, 9)) as u8;
            changed(ui, &state);
        });
    }
    {
        let state = state.clone();
        ui.artefact.on_selection_changed(move |event| {
            let Some(index) = event.get_selection() else { return };
            state.borrow_mut().profile.artefact = ARTEFACTS[(index as usize).min(ARTEFACTS.len() - 1)].0;
            changed(ui, &state);
        });
    }
}

// ================================================================== refreshing

fn set_text(ctrl: TextCtrl, text: &str, key: &str, last_key: &mut String) {
    if ctrl.get_value() == text {
        *last_key = key.to_string();
        return;
    }
    if ctrl.has_focus() && *last_key == key {
        return;
    }
    let point = ctrl.get_insertion_point();
    ctrl.change_value(text);
    ctrl.set_insertion_point(point.min(ctrl.get_last_position()));
    *last_key = key.to_string();
}

fn tick(ui: Ui, state: &Shared) {
    let finished = {
        let mut st = state.borrow_mut();
        st.ticks += 1;
        match st.elevated.as_ref().map(|(rx, what)| (rx.try_recv(), *what)) {
            Some((Ok(result), what)) => {
                st.elevated = None;
                Some((result, what))
            }
            _ => None,
        }
    };
    let firewall = state.borrow().firewall_check.as_ref().and_then(|rx| rx.try_recv().ok());
    if let Some(firewall) = firewall {
        let mut st = state.borrow_mut();
        st.firewall = firewall;
        st.firewall_check = None;
    }
    if let Some((result, what)) = finished {
        // Whatever ran elevated may have changed the firewall rules.
        state.borrow_mut().firewall_check = Some(check_firewall());
        match result {
            Ok(()) => message(&ui.frame, what, "Lock-screen service", MessageDialogStyle::OK | MessageDialogStyle::IconInformation),
            Err(e) => message(&ui.frame, &e, "Lock-screen service", MessageDialogStyle::OK | MessageDialogStyle::IconError),
        };
    }
    if state.borrow().update_exit.load(std::sync::atomic::Ordering::Relaxed) {
        // A downloaded update is ready and waits for us to quit; no questions asked.
        keep_unsaved(state);
        state.borrow_mut().saved = state.borrow().profile.clone();
        ui.frame.close(true);
        if let Some(app) = get_app_instance() {
            app.exit_main_loop();
        }
        return;
    }
    if state.borrow().settings.auto_save == AutoSave::EveryChange && state.borrow().dirty() {
        auto_save(ui, state);
    }
    let notice = state.borrow().update_notice.as_ref().and_then(|rx| rx.try_recv().ok());
    if let Some(notice) = notice {
        let mut st = state.borrow_mut();
        st.update_notice = None;
        st.update_available = Some(notice.clone());
        st.update_prompt = st.settings.check_updates_at_startup;
        if !st.update_prompt {
            speech::say(&format!("{notice} Use File, Check for updates to install it."));
        }
    }
    // Timer ticks also run inside dialogs and menus: wait until neither is open, so the offer
    // doesn't land on top of (or behind) something the user is in the middle of.
    let prompt = state.borrow().update_prompt && ui.frame.is_enabled() && !in_menu();
    if prompt {
        let (exit, channel) = {
            let mut st = state.borrow_mut();
            st.update_prompt = false;
            (st.update_exit.clone(), st.settings.update_channel)
        };
        // The offer needs a visible parent, or it may open behind other windows where a
        // screen reader never finds it; so a window hidden in the tray comes back first.
        show_window(ui);
        crate::updates::check_now(&ui.frame, exit, channel, CheckTrigger::Automatic);
    }
    let ticks = state.borrow().ticks;
    if ticks.is_multiple_of(10) {
        let fresh = devices::list();
        let differs = state.borrow().devices != fresh;
        if differs {
            state.borrow_mut().devices = fresh;
            rebuild_devices(ui, state);
        }
    }
    if ticks.is_multiple_of(2) && ui.frame.is_shown() {
        refresh(ui, state);
    } else if ticks.is_multiple_of(2) {
        // Hidden: keep the snapshot (and the tray's status) current, without touching controls.
        let snapshot = state.borrow().engine.as_ref().map(Engine::snapshot);
        if let Some(snapshot) = snapshot {
            peers::sync(ui, state, snapshot);
        }
        announce_links(ui, state);
        tray::update_tooltip(state);
    }
}

fn refresh(ui: Ui, state: &Shared) {
    let Some(snapshot) = state.borrow().engine.as_ref().map(Engine::snapshot) else { return };
    {
        let mut st = state.borrow_mut();
        let now = Instant::now();
        let (rx, tx, at) = st.last_bytes;
        let seconds = (now - at).as_secs_f64();
        if seconds >= 0.5 {
            st.rates = (
                snapshot.bytes_received.saturating_sub(rx) as f64 / seconds,
                snapshot.bytes_sent.saturating_sub(tx) as f64 / seconds,
            );
            st.last_bytes = (snapshot.bytes_received, snapshot.bytes_sent, now);
            st.cpu.update();
        }
    }

    peers::sync(ui, state, snapshot);
    peers::show_details(ui, state);

    {
    let mut guard = state.borrow_mut();
    let st = &mut *guard;
    let rates = text::Rates { received_per_second: st.rates.0, sent_per_second: st.rates.1 };
    let (status, status_key) =
        text::connection_status(
        &st.profile,
        &st.snapshot,
        &rates,
        st.cpu.percent,
        crate::sysinfo::memory_bytes(),
        st.firewall,
        st.update_available.as_deref(),
    );
    set_text(ui.status, &status, &status_key, &mut st.status_key);
    let (latency, latency_key) = text::total_latency(&st.profile, &st.snapshot);
    set_text(ui.latency, &latency, &latency_key, &mut st.latency_key);
    update_title(ui, st);
    }
    announce_links(ui, state);
    tray::update_tooltip(state);
}

/// Says when a ticked peer connects or stops answering: it happens while you're elsewhere,
/// and nothing on screen would tell you.
fn announce_links(ui: Ui, state: &Shared) {
    let mut lines = Vec::new();
    {
        let mut guard = state.borrow_mut();
        let st = &mut *guard;
        let mut seen = HashMap::new();
        for peer in &st.snapshot.peers {
            let connected = matches!(peer.health, Health::Healthy | Health::Stale);
            let key = peer.id;
            if st.links.get(&key).is_some_and(|was| *was != connected) && !peers::is_on(ui, st, key) {
                lines.push(if connected {
                    format!("{} connected", peer.name)
                } else {
                    format!("{} is not answering", peer.name)
                });
            }
            seen.insert(key, connected);
        }
        st.links = seen;
    }
    for line in lines {
        speech::say(&line);
    }
}

// ================================================================== profiles

/// Asks whether to keep unsaved changes. `false` means the user cancelled.
fn settle_unsaved(ui: Ui, state: &Shared, doing: &str) -> bool {
    let (dirty, name) = {
        let st = state.borrow();
        (st.dirty(), st.profile_name.clone())
    };
    if !dirty {
        return true;
    }
    if state.borrow().settings.auto_save != AutoSave::Ask {
        return save_profile(ui, state);
    }
    let answer = message(
        &ui.frame,
        &format!("Save the changes to the {name} profile before {doing}?"),
        "Unsaved changes",
        MessageDialogStyle::YesNo | MessageDialogStyle::Cancel | MessageDialogStyle::IconQuestion,
    );
    match answer {
        ID_YES => save_profile(ui, state),
        ID_NO => true,
        _ => false,
    }
}

/// Saves after a change without a word, unless it fails: then says so once, until a save works.
fn auto_save(ui: Ui, state: &Shared) {
    let result = {
        let st = state.borrow();
        st.store.save(&st.profile_name, &st.profile)
    };
    let mut st = state.borrow_mut();
    match result {
        Ok(()) => {
            st.saved = st.profile.clone();
            st.auto_save_failed = false;
            update_title(ui, &st);
        }
        Err(e) if !st.auto_save_failed => {
            st.auto_save_failed = true;
            drop(st);
            message(
                &ui.frame,
                &format!("The changes could not be saved automatically: {e}"),
                "Save profile",
                MessageDialogStyle::OK | MessageDialogStyle::IconError,
            );
        }
        Err(_) => {}
    }
}

/// The app is ending with no one to ask (Windows shutting down, an update restarting it): saves
/// the changes when the settings say to, else keeps them aside for the next launch to offer.
fn keep_unsaved(state: &Shared) {
    let st = state.borrow();
    if !st.dirty() || st.profile_name.is_empty() {
        return;
    }
    let saved = match st.settings.auto_save {
        AutoSave::OnExit | AutoSave::EveryChange => st.store.save(&st.profile_name, &st.profile),
        AutoSave::Ask => Err(String::new()),
    };
    if saved.is_err() {
        let draft = Draft { profile_name: st.profile_name.clone(), profile: st.profile.clone() };
        let _ = st.store.save_draft(&draft);
    }
}

/// Offers the changes kept aside when the app last ended without being able to ask.
fn offer_draft(frame: &Frame, store: &ProfileStore) {
    let Some(draft) = store.take_draft() else { return };
    let current = store.load(&draft.profile_name).ok();
    if current.as_ref() == Some(&draft.profile) {
        return;
    }
    let name = &draft.profile_name;
    let answer = message(
        frame,
        &format!(
            "RemSoundLite was closed by Windows shutting down or by an update before the changes to \
             the {name} profile were saved. Save those changes into the {name} profile now?"
        ),
        "Unsaved changes",
        MessageDialogStyle::YesNo | MessageDialogStyle::IconQuestion,
    );
    if answer == ID_YES
        && let Err(e) = store.save(name, &draft.profile)
    {
        message(frame, &format!("The profile could not be saved: {e}"), "Save profile", MessageDialogStyle::OK | MessageDialogStyle::IconError);
    }
}

fn save_profile(ui: Ui, state: &Shared) -> bool {
    let result = {
        let st = state.borrow();
        st.store.save(&st.profile_name, &st.profile)
    };
    match result {
        Ok(()) => {
            let mut st = state.borrow_mut();
            st.saved = st.profile.clone();
            update_title(ui, &st);
            true
        }
        Err(e) => {
            message(&ui.frame, &format!("The profile could not be saved: {e}"), "Save profile", MessageDialogStyle::OK | MessageDialogStyle::IconError);
            false
        }
    }
}

fn save_profile_as(ui: Ui, state: &Shared) {
    let dialog = TextEntryDialog::builder(&ui.frame, "Name of the new profile:", "Save profile as").build();
    if dialog.show_modal() != ID_OK {
        return;
    }
    let name = dialog.get_value().unwrap_or_default().trim().to_string();
    if !profile::valid_profile_name(&name) {
        message(
            &ui.frame,
            "That name can't be used. Avoid these characters: < > : \" / \\ | ? *",
            "Save profile as",
            MessageDialogStyle::OK | MessageDialogStyle::IconWarning,
        );
        return;
    }
    let exists = state.borrow().store.path_of(&name).exists();
    if exists
        && message(
            &ui.frame,
            &format!("A profile called {name} already exists. Replace it?"),
            "Save profile as",
            MessageDialogStyle::YesNo | MessageDialogStyle::IconQuestion,
        ) != ID_YES
    {
        return;
    }
    let previous = std::mem::replace(&mut state.borrow_mut().profile_name, name.clone());
    if save_profile(ui, state) {
        state.borrow().store.set_last_used(&name);
        register_hotkeys(state);
        speech::say(&format!("Saved as {name}"));
    } else {
        state.borrow_mut().profile_name = previous;
    }
    update_title(ui, &state.borrow());
}

fn switch_profile(ui: Ui, state: &Shared, name: &str) {
    if state.borrow().profile_name == name || !settle_unsaved(ui, state, "switching profiles") {
        return;
    }
    let loaded = state.borrow().store.load(name);
    match loaded {
        Ok(profile) => {
            {
                let mut st = state.borrow_mut();
                st.profile_name = name.to_string();
                st.saved = profile.clone();
                st.profile = profile;
                st.store.set_last_used(name);
                st.apply();
            }
            load_controls(ui, state);
            refresh(ui, state);
        }
        Err(e) => {
            message(&ui.frame, &e, "Switch profile", MessageDialogStyle::OK | MessageDialogStyle::IconError);
        }
    }
}

fn choose_profile(ui: Ui, state: &Shared) {
    let (names, current) = {
        let st = state.borrow();
        (st.store.names(), st.profile_name.clone())
    };
    let choices: Vec<&str> = names.iter().map(String::as_str).collect();
    let dialog = SingleChoiceDialog::builder(&ui.frame, "Profile to load:", "Switch profile", &choices).build();
    if let Some(index) = names.iter().position(|n| *n == current) {
        dialog.set_selection(index as i32);
    }
    if dialog.show_modal() != ID_OK {
        return;
    }
    if let Some(name) = names.get(dialog.get_selection().max(0) as usize) {
        switch_profile(ui, state, name);
    }
}

fn delete_profile(ui: Ui, state: &Shared) {
    let name = state.borrow().profile_name.clone();
    if message(
        &ui.frame,
        &format!("Delete the {name} profile? This can't be undone."),
        "Delete profile",
        MessageDialogStyle::YesNo | MessageDialogStyle::NoDefault | MessageDialogStyle::IconWarning,
    ) != ID_YES
    {
        return;
    }
    let deleted = state.borrow().store.delete(&name);
    if let Err(e) = deleted {
        message(&ui.frame, &format!("The profile could not be deleted: {e}"), "Delete profile", MessageDialogStyle::OK | MessageDialogStyle::IconError);
        return;
    }
    let next = state.borrow().store.names().into_iter().next();
    let next = next.unwrap_or_else(|| {
        let _ = state.borrow().store.save(profile::DEFAULT_PROFILE, &Profile::default());
        profile::DEFAULT_PROFILE.to_string()
    });
    // The deleted profile's unsaved changes go with it.
    {
        let mut st = state.borrow_mut();
        st.saved = st.profile.clone();
        st.profile_name.clear();
    }
    switch_profile(ui, state, &next);
    register_hotkeys(state);
}

// ================================================================== service

fn install_service(ui: Ui, state: &Shared) {
    if state.borrow().elevated.is_some() {
        return;
    }
    if !settle_unsaved(ui, state, "handing it to the lock-screen service") {
        return;
    }
    let (name, path) = {
        let st = state.borrow();
        (st.profile_name.clone(), st.store.path_of(&st.profile_name))
    };
    let update = service::is_installed();
    let text = format!(
        "{} the lock-screen service with the {name} profile?\n\n\
         It starts with Windows and sends this profile's audio to its ticked peers from the sign-in \
         screen onwards. It never plays anything, and it steps aside whenever this window is open.\n\n\
         Windows will ask for administrator permission.",
        if update { "Update" } else { "Install" }
    );
    if message(&ui.frame, &text, "Lock-screen service", MessageDialogStyle::YesNo | MessageDialogStyle::IconQuestion) != ID_YES {
        return;
    }
    let (tx, rx) = mpsc::channel();
    let arguments = format!("--install-service \"{}\"", path.display());
    std::thread::spawn(move || {
        let _ = tx.send(service::run_elevated(&arguments));
    });
    state.borrow_mut().elevated = Some((
        rx,
        "The lock-screen service is installed and running. It will send whenever this window is closed.",
    ));
}

fn remove_service(ui: Ui, state: &Shared) {
    if state.borrow().elevated.is_some() {
        return;
    }
    if !service::is_installed() {
        message(&ui.frame, "The lock-screen service isn't installed.", "Lock-screen service", MessageDialogStyle::OK | MessageDialogStyle::IconInformation);
        return;
    }
    if message(
        &ui.frame,
        "Remove the lock-screen service? Windows will ask for administrator permission.",
        "Lock-screen service",
        MessageDialogStyle::YesNo | MessageDialogStyle::IconQuestion,
    ) != ID_YES
    {
        return;
    }
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(service::run_elevated("--uninstall-service"));
    });
    state.borrow_mut().elevated = Some((rx, "The lock-screen service has been removed."));
}

fn allow_firewall(ui: Ui, state: &Shared) {
    if state.borrow().elevated.is_some() {
        return;
    }
    let text = "Let other computers reach RemSoundLite through Windows Firewall?\n\n\
                This removes any rule blocking it (Windows makes one when its own \"allow access\" question \
                is dismissed) and adds one allowing it on all networks. Windows will ask for administrator permission.";
    if message(&ui.frame, text, "Windows Firewall", MessageDialogStyle::YesNo | MessageDialogStyle::IconQuestion) != ID_YES {
        return;
    }
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(service::run_elevated("--allow-firewall"));
    });
    state.borrow_mut().elevated = Some((rx, "Windows Firewall now lets peers reach RemSoundLite."));
}

// ================================================================== settings

fn edit_settings(ui: Ui, state: &Shared) {
    // Read afresh, so the last-used profile written since startup is kept.
    let (current, profiles) = {
        let st = state.borrow();
        (st.store.settings(), st.store.names())
    };
    // Release the shortcuts while the dialog is open: the shortcut field has to receive keys
    // that are already bound, and none should fire behind the dialog.
    let hotkeys = state.borrow_mut().hotkeys.take();
    drop(hotkeys);
    let was_at_login = crate::autostart::is_enabled();
    let edited = settings::show(&ui.frame, &current, &profiles, was_at_login);
    let Some(settings::Edited { settings: edited, start_at_login }) = edited else {
        register_hotkeys(state);
        return;
    };
    if start_at_login != was_at_login
        && let Err(e) = crate::autostart::set_enabled(start_at_login)
    {
        let what = if start_at_login { "set to start" } else { "stopped from starting" };
        message(
            &ui.frame,
            &format!("RemSoundLite could not be {what} after logging in: {e}"),
            "Settings",
            MessageDialogStyle::OK | MessageDialogStyle::IconError,
        );
    }
    let saved = state.borrow().store.save_settings(&edited);
    match saved {
        Ok(()) => {
            let mut st = state.borrow_mut();
            // An "update available" from the other channel no longer holds: look again.
            if edited.update_channel != st.settings.update_channel {
                st.update_available = None;
                st.update_notice = Some(crate::updates::check_in_background(edited.update_channel));
            }
            st.settings = edited;
        }
        Err(e) => {
            message(
                &ui.frame,
                &format!("The settings could not be saved: {e}"),
                "Settings",
                MessageDialogStyle::OK | MessageDialogStyle::IconError,
            );
        }
    }
    let failed = register_hotkeys(state);
    if !failed.is_empty() {
        message(&ui.frame, &unregistered_text(&failed), "Keyboard shortcuts", MessageDialogStyle::OK | MessageDialogStyle::IconWarning);
    }
}

// ================================================================== global shortcuts

type ActionHandler = Rc<dyn Fn(Action)>;

thread_local! {
    /// What a pressed shortcut runs, on the GUI thread. An `Rc`, so it's called outside the
    /// borrow: an action can open a dialog, whose loop can deliver the next shortcut.
    static HOTKEY_HANDLER: RefCell<Option<ActionHandler>> = RefCell::new(None);
    /// An action is running (perhaps waiting on its "save changes?" question): ignore others.
    static RUNNING_ACTION: Cell<bool> = const { Cell::new(false) };
}

/// Registers the shortcuts in the settings, releasing the old ones first. Returns those that
/// couldn't be registered, nearly always because Windows or another program holds them.
fn register_hotkeys(state: &Shared) -> Vec<KeyChord> {
    let old = state.borrow_mut().hotkeys.take();
    drop(old);
    let bindings = {
        let st = state.borrow();
        shortcuts::bindings(&st.settings.shortcuts, &st.store.names())
    };
    if bindings.is_empty() {
        return Vec::new();
    }
    let (hotkeys, failed) = GlobalHotkeys::register(bindings, |action: Action| {
        // On the hotkey thread: hand the action to the GUI thread.
        wx_utils::post_to_ui(move || hotkey_pressed(action));
    });
    state.borrow_mut().hotkeys = hotkeys;
    failed
}

fn hotkey_pressed(action: Action) {
    if RUNNING_ACTION.get() {
        return;
    }
    let Some(handler) = HOTKEY_HANDLER.with(|h| h.borrow().clone()) else { return };
    RUNNING_ACTION.set(true);
    handler(action);
    RUNNING_ACTION.set(false);
}

fn run_action(ui: Ui, state: &Shared, action: Action) {
    if state.borrow().quitting {
        return;
    }
    match action {
        Action::ShowWindow => show_window(ui),
        Action::ToggleSend => {
            let value = !state.borrow().profile.send_enabled;
            set_sending(ui, state, value);
        }
        Action::SendOn => set_sending(ui, state, true),
        Action::SendOff => set_sending(ui, state, false),
        Action::ToggleReceive => {
            let value = !state.borrow().profile.receive_enabled;
            set_receiving(ui, state, value);
        }
        Action::ReceiveOn => set_receiving(ui, state, true),
        Action::ReceiveOff => set_receiving(ui, state, false),
        Action::Profile(name) => load_profile_and_say(ui, state, &name),
    }
}

fn unregistered_text(failed: &[KeyChord]) -> String {
    let (verb, pronoun) = if failed.len() == 1 { ("is", "it") } else { ("are", "them") };
    format!(
        "{} {verb} in use by Windows or another program, so RemSoundLite can't use {pronoun}. \
         Pick other shortcuts in Settings, Keyboard shortcuts.",
        shortcuts::describe(failed)
    )
}

// ================================================================== window and quitting

thread_local! {
    /// Windows has asked whether the session may end (shutdown, restart, logoff) and hasn't
    /// called it off. wxWidgets answers by closing the window, which can't tell why on its own.
    static SESSION_ENDING: Cell<bool> = const { Cell::new(false) };
}

/// Watches the GUI thread's messages for the session ending. A thread hook sees every top-level
/// window's copy (wxWidgets reacts to the tray icon's hidden window's as well as the frame's)
/// before any of them is handled.
fn watch_session_end() {
    use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows::Win32::UI::WindowsAndMessaging::{
        CWPSTRUCT, CallNextHookEx, HC_ACTION, SetWindowsHookExW, WH_CALLWNDPROC, WM_ENDSESSION, WM_QUERYENDSESSION,
    };

    unsafe extern "system" fn hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        if code == HC_ACTION as i32 {
            // SAFETY: for HC_ACTION, lParam points to the CWPSTRUCT of the message being sent.
            let message = unsafe { &*(lparam.0 as *const CWPSTRUCT) };
            match message.message {
                WM_QUERYENDSESSION => SESSION_ENDING.set(true),
                // wParam FALSE: another program refused, and the session goes on.
                WM_ENDSESSION if message.wParam.0 == 0 => SESSION_ENDING.set(false),
                _ => {}
            }
        }
        // SAFETY: passes the hook chain on unchanged.
        unsafe { CallNextHookEx(None, code, wparam, lparam) }
    }

    // SAFETY: a thread hook on this (the GUI) thread, with a procedure in this module; it stays
    // for the life of the process.
    let _ = unsafe { SetWindowsHookExW(WH_CALLWNDPROC, Some(hook), None, GetCurrentThreadId()) };
}

/// Whether a menu (the tray menu, a context menu, the menu bar) has the keyboard.
fn in_menu() -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{GUI_INMENUMODE, GUITHREADINFO, GetGUIThreadInfo};
    let mut info = GUITHREADINFO { cbSize: size_of::<GUITHREADINFO>() as u32, ..Default::default() };
    // SAFETY: `info` is a properly sized GUITHREADINFO; thread 0 is the foreground thread.
    unsafe { GetGUIThreadInfo(0, &raw mut info) }.is_ok() && (info.flags & GUI_INMENUMODE).0 != 0
}

fn show_window(ui: Ui) {
    ui.frame.iconize(false);
    ui.frame.show(true);
    ui.frame.raise();
}

fn quit(ui: Ui, state: &Shared, tray: &'static TaskBarIcon, timer: &'static Timer<Frame>) {
    if !settle_unsaved(ui, state, "exiting") {
        return;
    }
    state.borrow_mut().quitting = true;
    // Changes kept aside for a shutdown that was then cancelled have been settled now.
    state.borrow().store.clear_draft();
    timer.stop();
    let hotkeys = state.borrow_mut().hotkeys.take();
    drop(hotkeys);
    let engine = state.borrow_mut().engine.take();
    drop(engine);
    tray.remove_icon();
    ui.frame.destroy();
    if let Some(app) = get_app_instance() {
        app.exit_main_loop();
    }
}
