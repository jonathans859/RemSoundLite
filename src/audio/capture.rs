//! Capturing one sound source into a queue: an input device (microphone, line in), an output
//! device in loopback (what you hear on it), or what every program but this one plays. Always
//! 48 kHz stereo float: shared mode with automatic conversion lets Windows resample and remix
//! for us.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use wasapi::{AudioClient, DeviceEnumerator, Direction, SampleType, StreamMode, WaveFormat};

use super::devices::default_device;
use super::problem::describe;

/// Samples (interleaved stereo) waiting to be mixed into the outgoing stream.
pub struct SourceQueue {
    pub samples: Mutex<VecDeque<f32>>,
    pub error: Mutex<Option<String>>,
    /// The name of the device it captures, or tried to; `None` for other programs.
    pub device: Mutex<Option<String>>,
    pub running: AtomicBool,
    /// The id of the device it captures, which for a default one is whichever that was.
    pub device_id: Mutex<Option<String>>,
    /// Set to open the device again: the default one is another one now.
    pub reopen: AtomicBool,
    /// Milliseconds of delay the device adds on its way in (its period).
    pub latency_ms: Mutex<f32>,
}

pub struct Capture {
    pub queue: Arc<SourceQueue>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Capture {
    /// An output device's id captures what it plays (loopback); an input device's id
    /// captures the input itself. `profile::OTHER_PROGRAMS_ID` captures all other programs.
    pub fn start(device_id: String) -> Self {
        let queue = Arc::new(SourceQueue {
            samples: Mutex::new(VecDeque::new()),
            error: Mutex::new(None),
            device: Mutex::new(None),
            running: AtomicBool::new(false),
            device_id: Mutex::new(None),
            reopen: AtomicBool::new(false),
            latency_ms: Mutex::new(10.0),
        });
        let stop = Arc::new(AtomicBool::new(false));
        let (q, s) = (queue.clone(), stop.clone());
        let thread = thread::Builder::new()
            .name("capture".into())
            .spawn(move || {
                let _ = wasapi::initialize_mta();
                let _priority = super::priority::AudioPriority::for_this_thread();
                while !s.load(Ordering::Relaxed) {
                    if let Err(e) = run(&device_id, &q, &s) {
                        q.running.store(false, Ordering::Relaxed);
                        *q.error.lock().unwrap() = Some(e);
                        // Device unplugged or busy: try again shortly.
                        for _ in 0..10 {
                            if s.load(Ordering::Relaxed) {
                                break;
                            }
                            thread::sleep(Duration::from_millis(100));
                        }
                    }
                }
                q.running.store(false, Ordering::Relaxed);
            })
            .expect("spawning the capture thread");
        Self { queue, stop, thread: Some(thread) }
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn open(device_id: &str, queue: &SourceQueue) -> Result<AudioClient, String> {
    if device_id == crate::profile::OTHER_PROGRAMS_ID {
        // Windows' process loopback; `false` means everything except this process and its children.
        return AudioClient::new_application_loopback_client(std::process::id(), false)
            .map_err(|e| format!("this needs Windows 10 version 2004 or later: {}", describe("opening it", &e)));
    }
    let enumerator = DeviceEnumerator::new().map_err(|e| describe("looking for it", &e))?;
    let device = match device_id {
        crate::profile::DEFAULT_INPUT_ID => default_device(&enumerator, &Direction::Capture),
        crate::profile::DEFAULT_OUTPUT_ID => default_device(&enumerator, &Direction::Render),
        id => enumerator.get_device(id),
    }
    .map_err(|e| describe("looking for it", &e))?;
    *queue.device.lock().unwrap() = device.get_friendlyname().ok();
    *queue.device_id.lock().unwrap() = device.get_id().ok();
    device.get_iaudioclient().map_err(|e| describe("opening it", &e))
}

fn run(device_id: &str, queue: &SourceQueue, stop: &AtomicBool) -> Result<(), String> {
    queue.reopen.store(false, Ordering::Relaxed);
    let mut client = open(device_id, queue)?;
    let format = WaveFormat::new(32, 32, &SampleType::Float, 48_000, 2, None);
    if let Ok((default_period, _)) = client.get_device_period() {
        *queue.latency_ms.lock().unwrap() = default_period as f32 / 10_000.0;
    }
    let mode = StreamMode::EventsShared { autoconvert: true, buffer_duration_hns: 1_000_000 };
    // Initializing a render device in the capture direction is what selects loopback.
    client
        .initialize_client(&format, &Direction::Capture, &mode)
        .map_err(|e| describe("setting it up", &e))?;
    let event = client.set_get_eventhandle().map_err(|e| describe("setting it up", &e))?;
    let capture = client.get_audiocaptureclient().map_err(|e| describe("setting it up", &e))?;
    client.start_stream().map_err(|e| describe("starting it", &e))?;
    *queue.error.lock().unwrap() = None;
    queue.running.store(true, Ordering::Relaxed);

    let mut bytes = vec![0u8; 48_000 * 8];
    let result = loop {
        if stop.load(Ordering::Relaxed) || queue.reopen.load(Ordering::Relaxed) {
            break Ok(());
        }
        // Loopback signals nothing while nothing plays, so a timeout is just "no data".
        if event.wait_for_event(100).is_err() {
            continue;
        }
        loop {
            match capture.get_next_packet_size() {
                Ok(Some(0)) | Ok(None) => break,
                Ok(Some(frames)) => {
                    let needed = frames as usize * 8;
                    if bytes.len() < needed {
                        bytes.resize(needed, 0);
                    }
                }
                Err(e) => return Err(describe("capturing", &e)),
            }
            let (frames, info) = match capture.read_from_device(&mut bytes) {
                Ok(read) => read,
                Err(e) => return Err(describe("capturing", &e)),
            };
            let count = frames as usize * 2;
            let mut samples = queue.samples.lock().unwrap();
            if info.flags.silent {
                samples.extend(std::iter::repeat_n(0.0, count));
            } else {
                samples.extend(
                    bytes[..count * 4].as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)),
                );
            }
            // Never let an unread source grow without bound (sending off, or clock drift).
            let cap = 48_000 * 2 / 5; // 200 ms
            if samples.len() > cap {
                let excess = samples.len() - cap;
                samples.drain(..excess);
            }
        }
    };
    let _ = client.stop_stream();
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::jitter::{Artefact, BufferParams};
    use crate::audio::render::Output;
    use crate::profile::{DEFAULT_OUTPUT_ID, OTHER_PROGRAMS_ID};
    use std::process::Command;

    /// Interleaved stereo sine at 48 kHz, starting at frame `from`.
    fn sine(hz: f64, from: usize, frames: usize) -> Vec<f32> {
        let sample = |n: usize| (0.01 * (std::f64::consts::TAU * hz * n as f64 / 48_000.0).sin()) as f32;
        (from..from + frames).flat_map(|n| [sample(n); 2]).collect()
    }

    /// Amplitude of one frequency in the left channel.
    fn level(samples: &[f32], hz: f64) -> f64 {
        let frames = samples.len() / 2;
        let (mut re, mut im) = (0.0, 0.0);
        for (n, frame) in samples.as_chunks::<2>().0.iter().enumerate() {
            let phase = std::f64::consts::TAU * hz * n as f64 / 48_000.0;
            let window = 1.0 - (std::f64::consts::TAU * n as f64 / frames as f64).cos();
            re += frame[0] as f64 * window * phase.cos();
            im += frame[0] as f64 * window * phase.sin();
        }
        2.0 * (re * re + im * im).sqrt() / frames as f64
    }

    /// Plays two faint high tones on the default output, one from here and one from another
    /// program: `cargo test -- --ignored other_programs --nocapture`.
    #[test]
    #[ignore = "needs a real output device"]
    fn other_programs_leaves_out_what_we_play() {
        const OURS: f64 = 15_000.0;
        const THEIRS: f64 = 16_000.0;
        let path = std::env::temp_dir().join(format!("remsoundlite-tone-{}.wav", std::process::id()));
        let tone = sine(THEIRS, 0, 48_000 * 6);
        let mut wav = Vec::new();
        wav.extend(b"RIFF");
        wav.extend((36 + tone.len() as u32 * 2).to_le_bytes());
        wav.extend(b"WAVEfmt \x10\0\0\0\x01\0\x02\0");
        wav.extend(48_000u32.to_le_bytes());
        wav.extend(192_000u32.to_le_bytes());
        wav.extend(b"\x04\0\x10\0data");
        wav.extend((tone.len() as u32 * 2).to_le_bytes());
        wav.extend(tone.iter().flat_map(|s| ((s * 32_767.0) as i16).to_le_bytes()));
        std::fs::write(&path, wav).unwrap();

        let params = BufferParams { target_ms: 80, smoothness: 3, artefact: Artefact::Click };
        let output = Output::start(None, params);
        let device = Capture::start(DEFAULT_OUTPUT_ID.into());
        let others = Capture::start(OTHER_PROGRAMS_ID.into());
        // Started through WMI: a child of ours would be left out along with us.
        let play = format!("(New-Object Media.SoundPlayer '{}').PlaySync()", path.display());
        let create = format!(
            "Invoke-CimMethod Win32_Process Create -Arguments @{{ CommandLine = \"powershell -NoProfile -WindowStyle Hidden -Command {play}\" }}"
        );
        let started = Command::new("powershell").args(["-NoProfile", "-Command", &create]).output().unwrap();
        assert!(started.status.success(), "{}", String::from_utf8_lossy(&started.stderr));
        let start = std::time::Instant::now();
        let (mut written, mut heard) = (0, [Vec::new(), Vec::new()]);
        while start.elapsed() < Duration::from_secs(5) {
            let due = (start.elapsed().as_secs_f64() * 48_000.0) as usize;
            output.mix.lock().unwrap().write((uuid::Uuid::nil(), 1), &sine(OURS, written, due - written));
            written = due;
            for (capture, heard) in [&device, &others].into_iter().zip(&mut heard) {
                heard.extend(capture.queue.samples.lock().unwrap().drain(..));
            }
            thread::sleep(Duration::from_millis(10));
        }
        // The player ends by itself a second or two later, with its six seconds of tone.
        thread::sleep(Duration::from_secs(3));
        let _ = std::fs::remove_file(&path);
        assert_eq!(*others.queue.error.lock().unwrap(), None);

        // The last second and a half, once the other program has surely started.
        let [device, others] = heard.map(|h| h[h.len().saturating_sub(48_000 * 3)..].to_vec());
        let db = |samples: &[f32], hz| 20.0 * level(samples, hz).max(1e-9).log10();
        println!("default output: ours {:.1} dB, theirs {:.1} dB", db(&device, OURS), db(&device, THEIRS));
        println!("other programs: ours {:.1} dB, theirs {:.1} dB", db(&others, OURS), db(&others, THEIRS));
        assert!(db(&device, OURS) > -50.0 && db(&device, THEIRS) > -50.0);
        assert!(db(&others, THEIRS) > -50.0, "the other program should be heard");
        assert!(db(&others, OURS) < -75.0, "our own sound should be left out");
    }
}
