//! Taking a captured source's samples out of its queue at the pace of the system clock.
//!
//! The device delivers on its own clock and in bursts (10 ms at a time), the sender reads on
//! the system clock every couple of milliseconds. What stays in the queue even at its emptiest
//! moment is pure delay: nothing ever uses it. A device clock that runs slightly fast makes it
//! grow by a few milliseconds a minute, and so does every hiccup. The reader watches that low
//! point and, when it has been too high for a while, takes the surplus out with a short
//! crossfade, which isn't heard as a click.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

const CHANNELS: usize = 2;
/// Interleaved samples per millisecond at 48 kHz.
const MS: usize = 48 * CHANNELS;

/// A source starts playing once this much is waiting: one device period.
const PRIME: usize = 10 * MS;
/// A low point above this is surplus...
const SURPLUS_ABOVE: usize = 10 * MS;
/// ...and is brought down to this, which still covers a late device period or two.
const KEEP: usize = 5 * MS;
/// How long the low point is watched before it is believed.
const WINDOW: Duration = Duration::from_secs(2);
/// However it got there, more than this is dropped at once.
const HARD_LIMIT: usize = 60 * MS;
const HARD_KEEP: usize = 20 * MS;
const FADE_FRAMES: usize = 240; // 5 ms

#[derive(Default)]
pub struct SourceReader {
    primed: bool,
    /// The least that was waiting after any read since `since`.
    low: Option<usize>,
    since: Option<Instant>,
}

impl SourceReader {
    /// Adds the next `mix.len()` samples of `queue` to `mix`.
    pub fn read_into(&mut self, queue: &mut VecDeque<f32>, mix: &mut [f32], now: Instant) {
        if !self.primed {
            if queue.len() < PRIME {
                return;
            }
            self.primed = true;
            self.restart(now);
        }
        let take = queue.len().min(mix.len());
        for (slot, sample) in mix.iter_mut().zip(queue.drain(..take)) {
            *slot += sample;
        }
        if take < mix.len() {
            self.primed = false;
            return;
        }
        if queue.len() > HARD_LIMIT {
            skip(queue, queue.len() - HARD_KEEP);
            self.restart(now);
            return;
        }
        let low = self.low.map_or(queue.len(), |low| low.min(queue.len()));
        self.low = Some(low);
        if self.since.is_some_and(|since| now - since >= WINDOW) {
            if low > SURPLUS_ABOVE {
                skip(queue, low - KEEP);
            }
            self.restart(now);
        }
    }

    fn restart(&mut self, now: Instant) {
        self.low = None;
        self.since = Some(now);
    }
}

/// Removes `samples` from the front of the queue, fading from what would have played next into
/// what plays instead.
fn skip(queue: &mut VecDeque<f32>, samples: usize) {
    let samples = samples / CHANNELS * CHANNELS;
    let fade = FADE_FRAMES.min(queue.len().saturating_sub(samples) / CHANNELS).min(samples / CHANNELS);
    let old: Vec<f32> = queue.iter().take(fade * CHANNELS).copied().collect();
    queue.drain(..samples);
    for (index, old) in old.into_iter().enumerate() {
        let gain = (index / CHANNELS + 1) as f32 / (fade + 1) as f32;
        queue[index] = old * (1.0 - gain) + queue[index] * gain;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs a source for `seconds`: 10 ms arrives every `period_us`, the reader takes 2 ms every
    /// 2 ms. Returns what was read and the queue's length after every read.
    fn run(reader: &mut SourceReader, queue: &mut VecDeque<f32>, seconds: u64, period_us: u64) -> (Vec<f32>, Vec<usize>) {
        let start = Instant::now();
        let (mut out, mut levels) = (Vec::new(), Vec::new());
        let mut next_arrival = 0;
        for tick in 0..seconds * 500 {
            let at = tick * 2000;
            while next_arrival <= at {
                queue.extend(std::iter::repeat_n(0.5, 10 * MS));
                next_arrival += period_us;
            }
            let mut mix = vec![0.0; 2 * MS];
            reader.read_into(queue, &mut mix, start + Duration::from_micros(at));
            out.extend(mix);
            levels.push(queue.len());
        }
        (out, levels)
    }

    #[test]
    fn a_standing_surplus_is_taken_out_without_a_gap_or_a_jump() {
        let mut queue: VecDeque<f32> = std::iter::repeat_n(0.5, 40 * MS).collect();
        let (out, levels) = run(&mut SourceReader::default(), &mut queue, 6, 10_000);
        assert!(*levels[..900].iter().min().unwrap() >= 38 * MS, "nothing is taken before the window is over");
        assert!(*levels[1100..].iter().max().unwrap() <= 15 * MS, "then only one period and the reserve are left");
        assert!(out.iter().all(|s| (s - 0.5).abs() < 1e-5), "a steady signal stays steady");
    }

    #[test]
    fn a_fast_device_clock_never_builds_up_delay() {
        // 0.1 % fast, ten times worse than real hardware: 60 ms a minute without the trim.
        let mut queue = VecDeque::new();
        let (out, levels) = run(&mut SourceReader::default(), &mut queue, 120, 9_990);
        assert!(*levels.iter().max().unwrap() <= 23 * MS, "{} ms", levels.iter().max().unwrap() / MS);
        assert!(out.iter().all(|s| (s - 0.5).abs() < 1e-5));
    }

    #[test]
    fn a_source_that_runs_dry_waits_for_a_full_period_again() {
        let mut reader = SourceReader::default();
        let mut queue: VecDeque<f32> = std::iter::repeat_n(0.5, 10 * MS).collect();
        let now = Instant::now();
        let mut mix = vec![0.0; 12 * MS];
        reader.read_into(&mut queue, &mut mix, now);
        assert_eq!(mix.iter().filter(|s| **s != 0.0).count(), 10 * MS);
        queue.extend(std::iter::repeat_n(0.5, 5 * MS));
        let mut mix = vec![0.0; 2 * MS];
        reader.read_into(&mut queue, &mut mix, now);
        assert!(mix.iter().all(|s| *s == 0.0));
        assert_eq!(queue.len(), 5 * MS);
    }

    #[test]
    fn a_burst_is_cut_at_once() {
        let mut queue: VecDeque<f32> = std::iter::repeat_n(0.5, 150 * MS).collect();
        let mut mix = vec![0.0; 2 * MS];
        SourceReader::default().read_into(&mut queue, &mut mix, Instant::now());
        assert_eq!(queue.len(), HARD_KEEP);
    }

    #[test]
    fn the_seam_is_a_fade() {
        let mut queue: VecDeque<f32> = std::iter::repeat_n(0.0, 20 * MS).chain(std::iter::repeat_n(1.0, 20 * MS)).collect();
        skip(&mut queue, 20 * MS);
        assert_eq!(queue.len(), 20 * MS);
        let left: Vec<f32> = queue.iter().step_by(CHANNELS).copied().collect();
        assert!(left.windows(2).all(|w| (w[1] - w[0]).abs() < 0.01), "no step anywhere");
        assert!(left[0] < 0.01 && left[FADE_FRAMES] == 1.0);
    }
}
