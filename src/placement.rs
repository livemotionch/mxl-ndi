//! Putting a sender's video frames on the grain clock without letting
//! timestamp jitter move them between grains.
//!
//! Software senders stamp frames a few ms early or late (the time they were
//! submitted, not the frame's time). Placed raw, a sender whose frames sit
//! near a grain edge then has every few frames land in the grain before or
//! after: a drop and a repeat each time, visible judder. Three things keep
//! that from happening:
//!
//! - [`Smoother`] runs the sender times through a phase/period loop, so the
//!   time used for placement follows the sender's cadence, not each frame's
//!   jitter (a frame off by more than [`OUTLIER`] of a period is placed by
//!   the cadence; a few in a row restart the loop: the sender's clock moved).
//! - The input centres the delay once the loop settled, so frames sit on
//!   the time of the grain they go to, half a period from either edge.
//! - [`Placer`] keeps a sender at the house rate on its grain until it is
//!   [`HYSTERESIS`] past the edge, so a sender drifting through an edge gives
//!   one clean drop or repeat, not a burst of them.
//!
//! Positions are in grains: `j.0` is grain `j`'s time (`mxlIndexToTimestamp`).
//! The grain a position belongs to is decided here, so placement does not
//! depend on how `mxlTimestampToIndex` rounds.

/// Phase gain of the loop (and the floor of the start-up gain `1/n`).
const ALPHA: f64 = 0.1;
/// Period gain: about `ALPHA² / 4` (critically damped).
const BETA: f64 = 0.0025;
/// A frame further than this (in periods) from the cadence is an outlier.
pub const OUTLIER: f64 = 0.45;
/// Outliers in a row that restart the loop.
const OUTLIER_RUN: u32 = 3;
/// A gap of more periods than this restarts the loop.
const MAX_GAP: f64 = 25.0;
/// Frames after which the loop's phase is trusted (and the delay centred).
pub const SETTLED: u32 = 16;
/// How far past a grain edge (in grains) a sender at the house rate stays on
/// its grain.
pub const HYSTERESIS: f64 = 0.25;

/// Phase/period loop over a sender's frame times (ns).
#[derive(Debug, Clone, Default)]
pub struct Smoother {
    /// The last smoothed time and the period estimate (ns)
    last: Option<i64>,
    period: f64,
    n: u32,
    outliers: u32,
    /// Mean |frame time − cadence| (ns)
    jitter: f64,
}

impl Smoother {
    pub fn reset(&mut self) {
        *self = Smoother::default();
    }

    /// Frames since the loop (re)started.
    pub fn frames(&self) -> u32 {
        self.n
    }

    pub fn settled(&self) -> bool {
        self.n >= SETTLED
    }

    /// Mean deviation of the sender's times from its cadence (ms).
    pub fn jitter_ms(&self) -> Option<f64> {
        (self.n >= 2).then_some(self.jitter / 1e6)
    }

    /// The smoothed time of a frame stamped `ts`; `nominal`: the frame
    /// interval the sender announces (ns).
    pub fn update(&mut self, ts: i64, nominal: f64) -> i64 {
        let Some(last) = self.last else {
            return self.restart(ts, nominal);
        };
        let k = ((ts - last) as f64 / self.period).round();
        if !(1.0..=MAX_GAP).contains(&k) {
            // Backwards, two frames for one period, or a long gap.
            return self.restart(ts, nominal);
        }
        let pred = last + (k * self.period).round() as i64;
        let e = (ts - pred) as f64;
        if e.abs() > OUTLIER * self.period {
            self.outliers += 1;
            if self.outliers >= OUTLIER_RUN {
                return self.restart(ts, nominal);
            }
            self.last = Some(pred);
            return pred;
        }
        self.outliers = 0;
        self.n += 1;
        let a = (1.0 / self.n as f64).max(ALPHA);
        self.period += BETA * e / k;
        self.jitter += (e.abs() - self.jitter) / (self.n.min(32) as f64);
        let out = pred + (a * e).round() as i64;
        self.last = Some(out);
        out
    }

    fn restart(&mut self, ts: i64, nominal: f64) -> i64 {
        *self = Smoother {
            last: Some(ts),
            period: nominal,
            n: 1,
            ..Smoother::default()
        };
        ts
    }
}

/// Picks the grain of each video frame from its position (in grains).
#[derive(Debug, Clone, Default)]
pub struct Placer {
    last: Option<(u64, f64)>,
}

impl Placer {
    pub fn reset(&mut self) {
        self.last = None;
    }

    /// `interval`: the sender's frame interval in grains (1.0 at the house
    /// rate).
    pub fn place(&mut self, pos: f64, interval: f64) -> u64 {
        let j = self.peek(pos, interval);
        self.last = Some((j, pos));
        j
    }

    /// The grain [`place`](Placer::place) would pick, without taking it.
    pub fn peek(&self, pos: f64, interval: f64) -> u64 {
        let nearest = pos.round().max(0.0);
        let j = match self.last {
            Some((lj, lp)) => {
                // A sender at the house rate (or a multiple of its period):
                // stay on the grain the cadence predicts while near it.
                let cadence = interval >= 0.99 && (interval - interval.round()).abs() < 0.01;
                let whole = ((pos - lp) / interval).round() * interval.round();
                let predicted = lj as f64 + whole;
                if cadence && whole >= 1.0 && (pos - predicted).abs() <= 0.5 + HYSTERESIS {
                    predicted
                } else {
                    nearest
                }
            }
            None => nearest,
        };
        j as u64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const P: f64 = 20_000_000.0;

    /// A deterministic, uniform ±`amp` ns jitter (splitmix64).
    fn jitter(i: u64, amp: f64) -> i64 {
        let mut z = i.wrapping_add(1).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^= z >> 31;
        let x = (z >> 11) as f64 / (1u64 << 53) as f64;
        ((x * 2.0 - 1.0) * amp) as i64
    }

    /// Frames of a 50 fps sender whose frames sit `phase` into the period,
    /// with ±`amp` jitter and `ppm` clock error; returns (drops, repeats)
    /// over `n` frames placed like the input does.
    fn run(phase: f64, amp: f64, ppm: f64, n: u64, smooth: bool) -> (u32, u32) {
        let mut s = Smoother::default();
        let mut pl = Placer::default();
        let t0: i64 = 1_800_000_000_000_000_000;
        let mut delay = phase as i64;
        let (mut drops, mut repeats) = (0, 0);
        let mut last: Option<u64> = None;
        let mut centred = false;
        for i in 0..n {
            let ideal = t0 + (i as f64 * P * (1.0 + ppm * 1e-6)) as i64;
            let raw = ideal + jitter(i, amp);
            let ts = if smooth { s.update(raw, P) } else { raw };
            if smooth && s.settled() && !centred {
                let pos = (ts + delay - t0) as f64 / P;
                delay += ((pl.peek(pos, 1.0) as f64 - pos) * P).round() as i64;
                centred = true;
            }
            let pos = (ts + delay - t0) as f64 / P;
            let j = if smooth {
                pl.place(pos, 1.0)
            } else {
                pos.round() as u64
            };
            if let Some(l) = last {
                if j <= l {
                    drops += 1;
                    continue;
                }
                repeats += (j - l - 1) as u32;
            }
            last = Some(j);
        }
        (drops, repeats)
    }

    #[test]
    fn raw_jitter_at_an_edge_judders() {
        // The dev VM's sender: ±3 ms, frames near the grain edge.
        let (d, r) = run(0.45 * P, 3e6, 0.0, 1500, false);
        assert!(d > 100 && r > 100, "{d} {r}");
    }

    #[test]
    fn smoothed_and_centred_jitter_never_moves_frames() {
        for phase in [0.0, 0.2, 0.45, 0.5, 0.55, 0.91] {
            let (d, r) = run(phase * P, 3e6, 0.0, 3000, true);
            assert_eq!((d, r), (0, 0), "phase {phase}");
        }
        // Up to ±7 ms (35 % of a period).
        for phase in [0.0, 0.5] {
            let (d, r) = run(phase * P, 7e6, 0.0, 3000, true);
            assert_eq!((d, r), (0, 0), "±7 ms, phase {phase}");
        }
    }

    #[test]
    fn drift_gives_single_clean_events() {
        // 200 ppm slow: the sender loses a frame every 5000; over 20000
        // frames about 4 repeats, each alone (no drop next to it).
        let (d, r) = run(0.0, 3e6, 200.0, 20_000, true);
        assert_eq!(d, 0);
        assert!((3..=5).contains(&r), "{r}");
        let (d, r) = run(0.0, 3e6, -200.0, 20_000, true);
        assert_eq!(r, 0);
        assert!((3..=5).contains(&d), "{d}");
    }

    #[test]
    fn other_rates_use_the_nearest_grain() {
        // 59.94 into 50: about one frame in six dropped, none repeated.
        let mut pl = Placer::default();
        let pin = 1e9 * 1001.0 / 60000.0;
        let mut seen = std::collections::BTreeSet::new();
        for i in 0..600u64 {
            let pos = 1000.0 + i as f64 * pin / P;
            let j = pl.place(pos, pin / P);
            assert!((j as f64 - pos).abs() <= 0.5);
            seen.insert(j);
        }
        assert!(seen.len() >= 498 && seen.len() <= 502, "{}", seen.len());
        // 25 into 50: every second grain.
        let mut pl = Placer::default();
        let js: Vec<u64> = (0..10)
            .map(|i| pl.place(100.0 + 2.0 * i as f64 + 0.48, 2.0))
            .collect();
        assert!(js.windows(2).all(|w| w[1] - w[0] == 2));
    }

    #[test]
    fn smoother_restarts_on_a_clock_jump_and_skips_outliers() {
        let mut s = Smoother::default();
        let t0 = 1_000_000_000_000i64;
        for i in 0..40 {
            s.update(t0 + i * P as i64, P);
        }
        assert!(s.settled());
        // One outlier: placed by the cadence.
        assert_eq!(
            s.update(t0 + 40 * P as i64 + 9_500_000, P),
            t0 + 40 * P as i64
        );
        assert!(s.settled());
        // A jump back: the loop starts again.
        for i in 41..44 {
            s.update(t0 + i * P as i64 - 500_000_000, P);
        }
        assert!(!s.settled());
        // A gap of a few frames is fine.
        let mut s = Smoother::default();
        for i in [0, 1, 2, 5, 6] {
            s.update(t0 + i * P as i64, P);
        }
        assert_eq!(s.frames(), 5);
    }
}
