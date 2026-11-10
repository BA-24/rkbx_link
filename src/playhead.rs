//! Predicts a deck's play position between Rekordbox's position updates.
//!
//! Rekordbox moves a deck's sample position once per audio buffer: in steps of
//! about 10.7 ms (sometimes 5.3 ms) on the machine this was written on. Beats
//! worked out straight from that position are late by up to one step, and by a
//! different amount each time. The playhead underneath moves steadily, though,
//! so this follows it with an alpha-beta filter (position and speed) and
//! extrapolates between updates.
//!
//! - Each position change nudges the estimate towards the reading (`GAIN`) and
//!   corrects the speed (`RATE_GAIN`), which averages out the buffer steps.
//! - A reading far from the prediction (`JUMP`) is a seek, loop, hot cue or
//!   track change: the estimate snaps to it.
//! - No change for `STOP_AFTER` means the deck stopped: nothing is predicted
//!   until it moves again.
//! - The predicted position never goes backwards, except right after a snap.
//!   A small backward correction across a beat would otherwise fire the same
//!   beat twice.

use std::time::{Duration, Instant};

/// Share of the prediction error taken on each position change.
const GAIN: f64 = 0.1;
/// Speed correction per position change; alpha^2 / (2 - alpha), critically damped.
const RATE_GAIN: f64 = GAIN * GAIN / (2.0 - GAIN);
/// Prediction errors larger than this (seconds of track time) snap instead.
const JUMP: f64 = 0.05;
/// A position that hasn't changed for this long means the deck stopped.
pub const STOP_AFTER: Duration = Duration::from_millis(40);
/// Speeds outside this range are not believed.
const RATE_RANGE: (f64, f64) = (0.25, 4.0);

#[derive(Default)]
pub struct Playhead {
    /// Wall time of the last position change and the filtered track time then.
    anchor: Option<(Instant, f64)>,
    /// Track seconds per wall second.
    rate: f64,
    last_raw: Option<f64>,
    last_change: Option<Instant>,
    last_output: Option<f64>,
    snapped: bool,
    pub stats: Stats,
}

/// Prediction errors seen at position changes, for logging.
#[derive(Default, Clone, Copy)]
pub struct Stats {
    pub count: u32,
    pub sum_sq: f64,
    pub max_abs: f64,
    /// Snaps: all of them, and those that were jumps while playing (the rest
    /// are starts after a stop).
    pub snaps: u32,
    pub jumps: u32,
    /// Largest jump seen, seconds of track time (negative = backwards).
    pub biggest_jump: f64,
}

impl Stats {
    pub fn rms_ms(&self) -> f64 {
        if self.count == 0 {
            return 0.0;
        }
        (self.sum_sq / self.count as f64).sqrt() * 1000.0
    }
}

impl Playhead {
    pub fn new() -> Self {
        Self { rate: 1.0, ..Default::default() }
    }

    /// Forget everything, e.g. when following another deck.
    pub fn reset(&mut self) {
        let stats = self.stats;
        *self = Self::new();
        self.stats = stats;
    }

    pub fn rate(&self) -> f64 {
        self.rate
    }

    /// Feed a position read at `now`, in seconds of track time. `rate_hint` is
    /// the expected speed (current BPM / grid BPM), used when (re)starting.
    pub fn observe(&mut self, now: Instant, track: f64, rate_hint: f64) {
        if self.last_raw == Some(track) {
            return;
        }
        let hint = if rate_hint.is_finite() {
            rate_hint.clamp(RATE_RANGE.0, RATE_RANGE.1)
        } else {
            1.0
        };

        let moving = self
            .last_change
            .is_some_and(|t| now.duration_since(t) <= STOP_AFTER);
        match self.anchor {
            Some((t0, p0)) if moving => {
                let dt = now.duration_since(t0).as_secs_f64();
                let predicted = p0 + self.rate * dt;
                let err = track - predicted;
                if err.abs() > JUMP {
                    self.stats.jumps += 1;
                    if err.abs() > self.stats.biggest_jump.abs() {
                        self.stats.biggest_jump = err;
                    }
                    self.snap(now, track, hint);
                } else {
                    self.stats.count += 1;
                    self.stats.sum_sq += err * err;
                    self.stats.max_abs = self.stats.max_abs.max(err.abs());
                    self.anchor = Some((now, predicted + GAIN * err));
                    if dt > 0.0 {
                        self.rate = (self.rate + RATE_GAIN * err / dt)
                            .clamp(RATE_RANGE.0, RATE_RANGE.1);
                    }
                }
            }
            _ => self.snap(now, track, hint),
        }
        self.last_raw = Some(track);
        self.last_change = Some(now);
    }

    fn snap(&mut self, now: Instant, track: f64, hint: f64) {
        self.anchor = Some((now, track));
        self.rate = hint;
        self.snapped = true;
        self.stats.snaps += 1;
    }

    /// Track time at `now`, or None if the deck is stopped or never moved.
    pub fn predict(&mut self, now: Instant) -> Option<f64> {
        let (t0, p0) = self.anchor?;
        let last_change = self.last_change?;
        if now.saturating_duration_since(last_change) > STOP_AFTER {
            return None;
        }
        let mut track = p0 + self.rate * now.saturating_duration_since(t0).as_secs_f64();
        if let Some(last) = self.last_output {
            if !self.snapped && track < last {
                track = last;
            }
        }
        self.snapped = false;
        self.last_output = Some(track);
        Some(track)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Simulates Rekordbox: the true playhead moves at `rate`; the readable
    /// position jumps to it once per buffer (`steps`, cycled), and rkbx_link
    /// reads it every `poll`.
    struct Sim {
        start: Instant,
        rate: f64,
        steps: Vec<f64>,
        poll: f64,
    }

    impl Sim {
        /// Returns (wall seconds, readable position) per poll for `secs` seconds.
        fn reads(&self, secs: f64, track0: f64) -> Vec<(f64, f64)> {
            let mut out = vec![];
            let (mut next_buf, mut i, mut readable) = (0.0, 0, track0);
            let mut t = 0.0;
            while t < secs {
                while next_buf <= t {
                    readable = track0 + self.rate * next_buf;
                    next_buf += self.steps[i % self.steps.len()];
                    i += 1;
                }
                out.push((t, readable));
                t += self.poll;
            }
            out
        }

        fn at(&self, secs: f64) -> Instant {
            self.start + Duration::from_secs_f64(secs)
        }
    }

    fn sim(rate: f64) -> Sim {
        // Mostly 10.67 ms buffers with some 5.33 ms ones, as measured.
        Sim { start: Instant::now(), rate, steps: vec![0.01067, 0.01067, 0.01067, 0.00533], poll: 0.004 }
    }

    /// Feeds the reads and returns the prediction error against the true
    /// playhead at 1 ms ticks after `settle` seconds, minus its mean (a constant
    /// offset is what delay_compensation is for).
    fn jitter(s: &Sim, ph: &mut Playhead, secs: f64, settle: f64) -> (f64, f64) {
        let reads = s.reads(secs, 100.0);
        let mut errs = vec![];
        let mut k = 0;
        let mut tick = 0.0;
        while tick < secs {
            while k < reads.len() && reads[k].0 <= tick {
                ph.observe(s.at(reads[k].0), reads[k].1, s.rate);
                k += 1;
            }
            if let Some(p) = ph.predict(s.at(tick)) {
                if tick > settle {
                    errs.push(p - (100.0 + s.rate * tick));
                }
            }
            tick += 0.001;
        }
        let mean = errs.iter().sum::<f64>() / errs.len() as f64;
        let max = errs.iter().map(|e| (e - mean).abs()).fold(0.0, f64::max);
        let sd = (errs.iter().map(|e| (e - mean).powi(2)).sum::<f64>() / errs.len() as f64).sqrt();
        (sd * 1000.0, max * 1000.0)
    }

    #[test]
    fn raw_position_is_jittery() {
        // Baseline: using the readable position directly.
        let s = sim(1.0);
        let reads = s.reads(10.0, 100.0);
        let errs: Vec<f64> = reads.iter().map(|(t, p)| p - (100.0 + t)).collect();
        let max = errs.iter().fold(0.0f64, |m, e| m.max(e.abs()));
        assert!(max > 0.010, "raw max error {max}");
    }

    #[test]
    fn smooths_buffer_steps() {
        let s = sim(1.0);
        let mut ph = Playhead::new();
        let (sd, max) = jitter(&s, &mut ph, 20.0, 3.0);
        println!("predicted vs true playhead: sd {sd:.3} ms, max {max:.3} ms");
        assert!(sd < 1.0, "sd {sd} ms");
        assert!(max < 3.0, "max {max} ms");
    }

    #[test]
    fn learns_pitched_speed() {
        // Pitch +6% with a wrong hint of 1.0: the speed has to be learned.
        let s = sim(1.06);
        let mut ph = Playhead::new();
        let reads = s.reads(10.0, 100.0);
        for (t, p) in &reads {
            ph.observe(s.at(*t), *p, 1.0);
        }
        // Rate wobbles a little with the buffer steps; 0.5% is 50 us over a 10 ms buffer.
        assert!((ph.rate() - 1.06).abs() < 0.005, "rate {}", ph.rate());
    }

    #[test]
    fn badly_wrong_hint_does_not_snap() {
        // Seen live: the first update came before the grid was loaded, so the
        // hint was 175/120 = 1.46 for a deck playing at 1.0. The estimate must
        // settle without hitting JUMP, since a snap lets the output go back and
        // fire a beat twice.
        for hint in [1.46, 0.6] {
            let s = sim(1.0);
            let mut ph = Playhead::new();
            let reads = s.reads(20.0, 100.0);
            let (mut k, mut tick, mut max_err) = (0, 0.0, 0.0f64);
            while tick < 20.0 {
                while k < reads.len() && reads[k].0 <= tick {
                    ph.observe(s.at(reads[k].0), reads[k].1, hint);
                    k += 1;
                }
                if let Some(p) = ph.predict(s.at(tick)) {
                    max_err = max_err.max((p - (100.0 + tick)).abs());
                }
                tick += 0.001;
            }
            println!("hint {hint}: max error {:.1} ms, snaps {}", max_err * 1000., ph.stats.snaps);
            assert_eq!(ph.stats.snaps, 1, "hint {hint}");
        }
    }

    #[test]
    fn never_goes_backwards_without_a_jump() {
        let s = sim(1.0);
        let mut ph = Playhead::new();
        let reads = s.reads(5.0, 100.0);
        let (mut k, mut tick, mut last) = (0, 0.0, f64::MIN);
        while tick < 5.0 {
            while k < reads.len() && reads[k].0 <= tick {
                ph.observe(s.at(reads[k].0), reads[k].1, 1.0);
                k += 1;
            }
            if let Some(p) = ph.predict(s.at(tick)) {
                assert!(p >= last, "went back from {last} to {p} at {tick}");
                last = p;
            }
            tick += 0.0005;
        }
    }

    #[test]
    fn snaps_on_jump_and_allows_going_back() {
        let s = sim(1.0);
        let mut ph = Playhead::new();
        ph.observe(s.at(0.0), 100.0, 1.0);
        ph.observe(s.at(0.0107), 100.0107, 1.0);
        assert!(ph.predict(s.at(0.012)).unwrap() > 100.01);
        // Loop back 2 s
        ph.observe(s.at(0.0214), 98.0, 1.0);
        let p = ph.predict(s.at(0.0215)).unwrap();
        assert!((p - 98.0).abs() < 0.001, "{p}");
    }

    #[test]
    fn stops_predicting_when_position_stops() {
        let s = sim(1.0);
        let mut ph = Playhead::new();
        ph.observe(s.at(0.0), 100.0, 1.0);
        ph.observe(s.at(0.0107), 100.0107, 1.0);
        assert!(ph.predict(s.at(0.03)).is_some());
        assert!(ph.predict(s.at(0.0107 + 0.041)).is_none());
        // Resumes on the next change, from the new position
        ph.observe(s.at(1.0), 100.02, 1.0);
        let p = ph.predict(s.at(1.0)).unwrap();
        assert!((p - 100.02).abs() < 1e-9, "{p}");
    }

    #[test]
    fn nothing_before_first_move() {
        let mut ph = Playhead::new();
        assert!(ph.predict(Instant::now()).is_none());
    }
}
