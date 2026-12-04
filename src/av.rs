//! A/V sync contract v1 (lm-mxl-stack `docs/av-sync-contract.md`): per
//! channel a delay per path (`video_delay_ms`, `audio_delay_ms`, 0–1000 ms,
//! never an advance).
//!
//! - Input: the path is *stamped* that much later than today. The input
//!   places frames and samples as before (the "natural" index), and a delay
//!   line here holds them back: grain `k` is written as grain `k + frames`,
//!   sample `s` as `s + samples`, at the time the natural index `k + frames`
//!   (or `s + samples`) is written. Writes stay at real time (the flow's
//!   head index is never ahead of the clock), so the MXL ring depth does not
//!   limit an input's delay; the frames are held in memory (a 1080p v210
//!   frame is 5.5 MB: 1 s at 50p is 276 MB).
//! - Output: the path is *read* that much later: video grain `i − frames`,
//!   audio samples `s − samples`, both against the same output clock (the
//!   NDI timecode stays the output grain's time). The source flow's ring
//!   must hold that much history, else the delay is refused (422).
//!
//! Video moves in whole frames: the video delay is rounded **up** to whole
//! frames and the excess added to the audio delay, so the A/V difference
//! stays exact to the sample.

use std::collections::VecDeque;

use serde_json::{json, Value};

/// Largest delay per path (ms).
pub const MAX_MS: f64 = 1000.0;
/// Audio sample rate of every flow of this bridge.
pub const AUDIO_RATE: u64 = 48_000;

/// The delays of one channel, in µs (exact for any ms with three decimals).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub struct AvDelay {
    pub video_us: u32,
    pub audio_us: u32,
}

fn parse_ms(v: Option<&Value>, key: &str) -> Result<Option<u32>, String> {
    let Some(v) = v else { return Ok(None) };
    if v.is_null() {
        return Ok(None);
    }
    let ms = v
        .as_f64()
        .ok_or_else(|| format!("{key}: a number of ms (0–{MAX_MS})"))?;
    if !ms.is_finite() || !(0.0..=MAX_MS).contains(&ms) {
        return Err(format!(
            "{key} {ms}: 0–{MAX_MS} ms (a delay, never an advance)"
        ));
    }
    Ok(Some((ms * 1000.0).round() as u32))
}

/// `40` for a whole number of ms, else `40.5`.
fn ms_json(us: u32) -> Value {
    if us.is_multiple_of(1000) {
        json!(us / 1000)
    } else {
        json!(us as f64 / 1000.0)
    }
}

impl AvDelay {
    pub fn ms(video_ms: f64, audio_ms: f64) -> AvDelay {
        AvDelay {
            video_us: (video_ms * 1000.0).round() as u32,
            audio_us: (audio_ms * 1000.0).round() as u32,
        }
    }

    /// From `{"video_delay_ms": …, "audio_delay_ms": …}`; a key left out
    /// keeps its value in `base`.
    pub fn from_json(v: &Value, base: AvDelay) -> Result<AvDelay, String> {
        if !v.is_object() {
            return Err("av: an object {video_delay_ms, audio_delay_ms}".into());
        }
        Ok(AvDelay {
            video_us: parse_ms(v.get("video_delay_ms"), "video_delay_ms")?.unwrap_or(base.video_us),
            audio_us: parse_ms(v.get("audio_delay_ms"), "audio_delay_ms")?.unwrap_or(base.audio_us),
        })
    }

    pub fn is_zero(&self) -> bool {
        self.video_us == 0 && self.audio_us == 0
    }

    pub fn to_json(&self) -> Value {
        json!({
            "video_delay_ms": ms_json(self.video_us),
            "audio_delay_ms": ms_json(self.audio_us),
        })
    }

    /// The delays as applied at grain rate `rate_n / rate_d`: video rounded
    /// up to whole frames, the excess added to the audio.
    pub fn applied(&self, rate_n: u32, rate_d: u32) -> Applied {
        let (n, d) = (rate_n.max(1) as i128, rate_d.max(1) as i128);
        let v_us = self.video_us as i128;
        let a_us = self.audio_us as i128;
        // frames = ceil(video_us / frame_us), frame_us = 1e6 · d / n
        let frames = (v_us * n + 1_000_000 * d - 1) / (1_000_000 * d);
        // audio = audio_us + frames · frame_us − video_us, in samples (rounded)
        let num = (a_us * n + frames * 1_000_000 * d - v_us * n) * AUDIO_RATE as i128;
        let den = 1_000_000 * n;
        let samples = (2 * num + den) / (2 * den);
        Applied {
            video_frames: frames.max(0) as u64,
            audio_samples: samples.max(0) as u64,
            video_ms: frames as f64 * 1000.0 * d as f64 / n as f64,
            audio_ms: samples as f64 * 1000.0 / AUDIO_RATE as f64,
        }
    }
}

impl serde::Serialize for AvDelay {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        self.to_json().serialize(s)
    }
}

/// What a channel applies (after rounding).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Applied {
    pub video_frames: u64,
    pub audio_samples: u64,
    pub video_ms: f64,
    pub audio_ms: f64,
}

fn round3(x: f64) -> f64 {
    (x * 1000.0).round() / 1000.0
}

impl Applied {
    pub fn to_json(&self) -> Value {
        json!({
            "video_frames": self.video_frames,
            "audio_samples": self.audio_samples,
            "video_ms": round3(self.video_ms),
            "audio_ms": round3(self.audio_ms),
        })
    }
}

/// One channel of `GET /api/v1/av` (and the answer of `PUT`): the wanted
/// delays, what they apply at the house rate, and the state (`pending`
/// until the channel's thread applied them, `error` with why).
pub fn entry(
    id: &str,
    direction: &str,
    want: AvDelay,
    now: AvDelay,
    error: Option<String>,
    rate: (u32, u32),
) -> Value {
    let state = if error.is_some() {
        "error"
    } else if want != now {
        "pending"
    } else {
        "ok"
    };
    json!({
        "id": id,
        "direction": direction,
        "video_delay_ms": ms_json(want.video_us),
        "audio_delay_ms": ms_json(want.audio_us),
        "applied": want.applied(rate.0, rate.1).to_json(),
        "state": state,
        "error": error,
    })
}

/// The ring depth an output's read delay needs: video grains and audio
/// samples of history (MXL keeps `grainCount` grains and half its audio
/// `bufferLength` readable). `None`: fits.
pub fn output_too_deep(
    applied: &Applied,
    read_offset: u64,
    samples_per_grain: u64,
    grain_count: Option<u64>,
    audio_buffer: Option<u64>,
) -> Option<String> {
    if let Some(g) = grain_count {
        // Grain `n − offset − frames` while the writer writes about `n + 1`.
        let need = applied.video_frames + read_offset + 2;
        if applied.video_frames > 0 && need > g {
            return Some(format!(
                "video delay {} frames: the routed video flow keeps {g} grains, {need} needed (raise the source domain's history)",
                applied.video_frames
            ));
        }
    }
    if let Some(b) = audio_buffer {
        let readable = b / 2;
        let need = applied.audio_samples + (read_offset + 2) * samples_per_grain;
        if applied.audio_samples > 0 && need > readable {
            return Some(format!(
                "audio delay {} samples: the routed audio flow keeps {readable} samples readable, {need} needed (raise the source domain's history)",
                applied.audio_samples
            ));
        }
    }
    None
}

/// Input video delay line: natural grain `k` is written as `k + frames`
/// when the natural index reaches `k + frames`. `None` content: black.
#[derive(Default)]
pub struct VideoLine {
    frames: u64,
    queue: VecDeque<(u64, Option<Vec<u8>>)>,
    pool: Vec<Vec<u8>>,
    /// Highest grain index handed out for writing
    last_out: u64,
    /// After a delay increase: grains up to this may be filled with the
    /// last content (the one repeat of the change)
    fill_until: u64,
}

/// What the input writes now: grain `index`, the queued frame or black.
pub enum VideoOut<'a> {
    Frame(u64, &'a [u8]),
    Black(u64),
}

impl VideoLine {
    pub fn frames(&self) -> u64 {
        self.frames
    }

    /// Changes the delay. An increase repeats the last frame for the grains
    /// that open up; a decrease drops the natural frames that would land on
    /// grains already written (the picture skips ahead once).
    pub fn set_frames(&mut self, frames: u64) {
        if frames > self.frames && self.last_out > 0 {
            self.fill_until = self.last_out + (frames - self.frames);
        }
        self.frames = frames;
    }

    /// A buffer of at least `len` bytes for a queued frame.
    fn buffer(&mut self, src: &[u8]) -> Vec<u8> {
        let mut b = self.pool.pop().unwrap_or_default();
        b.clear();
        b.extend_from_slice(src);
        b
    }

    /// Natural grain `k` with `content` (None: black). Calls `write` for
    /// every grain now due, in order; returns how many natural grains were
    /// dropped (a delay decrease).
    pub fn push(
        &mut self,
        k: u64,
        content: Option<&[u8]>,
        mut write: impl FnMut(VideoOut<'_>),
    ) -> u64 {
        let out = k + self.frames;
        let mut dropped = 0;
        if self.frames == 0 && self.queue.is_empty() {
            // Today's path: written at once, no copy.
            match content {
                Some(c) => write(VideoOut::Frame(out, c)),
                None => write(VideoOut::Black(out)),
            }
            self.last_out = self.last_out.max(out);
            return 0;
        }
        let last_queued = self.queue.back().map(|e| e.0).unwrap_or(self.last_out);
        if self.last_out > 0 && out <= last_queued {
            dropped = 1;
        } else {
            // The grains a delay increase opened up: the last content again.
            if self.fill_until > 0 && last_queued > 0 && out > last_queued + 1 {
                let until = self.fill_until.min(out - 1);
                for g in last_queued + 1..=until {
                    let prev = match self.queue.back() {
                        Some((_, Some(b))) => Some(b.clone()),
                        Some((_, None)) => None,
                        None => content.map(|c| c.to_vec()),
                    };
                    self.queue.push_back((g, prev));
                }
            }
            self.fill_until = 0;
            let b = content.map(|c| self.buffer(c));
            self.queue.push_back((out, b));
        }
        // Everything due: grains up to the natural index (a stall leaves
        // grains more than 8 back unwritten, as the filler does).
        while let Some((g, _)) = self.queue.front() {
            if *g > k {
                break;
            }
            let (g, b) = self.queue.pop_front().unwrap();
            if g + 8 >= k && g > self.last_out {
                match &b {
                    Some(b) => write(VideoOut::Frame(g, b)),
                    None => write(VideoOut::Black(g)),
                }
                self.last_out = g;
            }
            if let Some(b) = b {
                if self.pool.len() < 4 {
                    self.pool.push(b);
                }
            }
        }
        dropped
    }

    /// Frames held now.
    pub fn queued(&self) -> usize {
        self.queue.len()
    }
}

/// Input audio delay line: natural sample `s` is written as `s + samples`,
/// once the natural stream reaches that index. Planar, per channel.
pub struct AudioLine {
    samples: u64,
    pending: Vec<VecDeque<f32>>,
    /// Output index of `pending[..][0]` and one past the last pending
    start: u64,
    end: Option<u64>,
}

impl AudioLine {
    pub fn new(channels: usize) -> AudioLine {
        AudioLine {
            samples: 0,
            pending: vec![VecDeque::new(); channels],
            start: 0,
            end: None,
        }
    }

    pub fn samples(&self) -> u64 {
        self.samples
    }

    /// Changes the delay: an increase inserts silence once, a decrease drops
    /// the natural samples that would land on what is written or queued.
    pub fn set_samples(&mut self, samples: u64) {
        self.samples = samples;
    }

    pub fn reset(&mut self) {
        for p in &mut self.pending {
            p.clear();
        }
        self.end = None;
    }

    /// Samples held now (per channel).
    pub fn queued(&self) -> usize {
        self.pending.first().map_or(0, |p| p.len())
    }

    /// Natural samples `[s, s + count)`: channel `c`'s sample `i` is
    /// `get(c, i)`. Calls `write(out_start, count, fill)` for the samples now
    /// due (in chunks of at most 1920), where `fill(c, i)` gives a due
    /// sample. Returns false when a write failed (the line is reset).
    pub fn push(
        &mut self,
        s: u64,
        count: usize,
        get: impl Fn(usize, usize) -> f32,
        mut write: impl FnMut(u64, usize, &dyn Fn(usize, usize) -> f32) -> bool,
    ) -> bool {
        let horizon = s + count as u64;
        let out = s + self.samples;
        let empty = self.pending.first().is_none_or(|p| p.is_empty());
        if self.samples == 0 && empty && self.end.is_none_or(|e| e <= out) {
            // Nothing pending: today's path, written as given.
            if !write(s, count, &get) {
                self.reset();
                return false;
            }
            self.start = horizon;
            self.end = Some(horizon);
            return true;
        }
        let mut skip = 0usize;
        match self.end {
            Some(e) if out > e && out - e < AUDIO_RATE => {
                // A gap (a delay increase): silence up to the new position.
                for p in &mut self.pending {
                    p.extend(std::iter::repeat_n(0.0, (out - e) as usize));
                }
            }
            Some(e) if out < e && e - out < AUDIO_RATE => {
                // Over what is queued or written (a decrease): dropped.
                skip = ((e - out) as usize).min(count);
            }
            Some(e) if out == e => {}
            _ => {
                // First samples, or far off (the input placed audio again).
                self.reset();
                self.start = out;
            }
        }
        for (c, p) in self.pending.iter_mut().enumerate() {
            p.extend((skip..count).map(|i| get(c, i)));
        }
        self.end = Some(self.start + self.pending.first().map_or(0, |p| p.len()) as u64);
        // Flush what is due (output index < the natural horizon).
        while self.start < horizon && self.pending.first().is_some_and(|p| !p.is_empty()) {
            let n = ((horizon - self.start) as usize)
                .min(self.pending[0].len())
                .min(1920);
            let pending = &self.pending;
            let ok = write(self.start, n, &|c, i| {
                pending
                    .get(c)
                    .and_then(|p| p.get(i))
                    .copied()
                    .unwrap_or(0.0)
            });
            if !ok {
                self.reset();
                return false;
            }
            for p in &mut self.pending {
                p.drain(..n.min(p.len()));
            }
            self.start += n as u64;
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rounds_video_up_and_moves_the_excess_to_audio() {
        // The contract's example: 50p, video 30 ms → 2 frames (40 ms), audio 10 ms.
        let a = AvDelay::ms(30.0, 0.0).applied(50, 1);
        assert_eq!((a.video_frames, a.audio_samples), (2, 480));
        assert_eq!((a.video_ms, a.audio_ms), (40.0, 10.0));
        // Both 0: nothing.
        assert_eq!(AvDelay::default().applied(50, 1), Applied::default());
        // Whole frames stay; audio only.
        let a = AvDelay::ms(40.0, 40.0).applied(50, 1);
        assert_eq!((a.video_frames, a.audio_samples), (2, 1920));
        let a = AvDelay::ms(0.0, 40.0).applied(25, 1);
        assert_eq!((a.video_frames, a.audio_samples), (0, 1920));
        // 1 ms of video at 25p: a frame (40 ms), 39 ms more audio.
        let a = AvDelay::ms(1.0, 0.0).applied(25, 1);
        assert_eq!((a.video_frames, a.audio_samples), (1, 39 * 48));
        // 59.94: frame 16.683 ms; 20 ms → 2 frames (33.367 ms), audio +13.367 ms.
        let a = AvDelay::ms(20.0, 5.0).applied(60000, 1001);
        assert_eq!(a.video_frames, 2);
        assert_eq!(a.audio_samples, (18.366_666 * 48.0_f64).round() as u64);
        // The A/V difference is exact to the sample: video_ms − audio_ms.
        for (v, au) in [
            (0.0, 0.0),
            (7.0, 3.0),
            (999.0, 1000.0),
            (1000.0, 0.0),
            (12.5, 0.25),
        ] {
            for (n, d) in [(50, 1), (25, 1), (30000, 1001), (24000, 1001), (60, 1)] {
                let a = AvDelay::ms(v, au).applied(n, d);
                let diff = (a.video_ms - a.audio_ms) - (v - au);
                assert!(diff.abs() <= 0.5 / 48.0 + 1e-9, "{v} {au} {n}/{d}: {a:?}");
                assert!(a.video_ms + 1e-9 >= v);
                assert!(a.video_ms < v + 1000.0 * d as f64 / n as f64 + 1e-9);
            }
        }
    }

    #[test]
    fn parses_and_prints_delays() {
        let d = AvDelay::from_json(
            &json!({"video_delay_ms": 0, "audio_delay_ms": 40}),
            AvDelay::default(),
        )
        .unwrap();
        assert_eq!(
            d,
            AvDelay {
                video_us: 0,
                audio_us: 40_000
            }
        );
        assert_eq!(
            d.to_json(),
            json!({"video_delay_ms": 0, "audio_delay_ms": 40})
        );
        // A key left out keeps its value.
        let e = AvDelay::from_json(&json!({"video_delay_ms": 12.5}), d).unwrap();
        assert_eq!(
            e.to_json(),
            json!({"video_delay_ms": 12.5, "audio_delay_ms": 40})
        );
        for bad in [
            json!({"video_delay_ms": -1}),
            json!({"audio_delay_ms": 1000.5}),
            json!({"video_delay_ms": "x"}),
            json!(3),
        ] {
            assert!(AvDelay::from_json(&bad, d).is_err(), "{bad}");
        }
        assert!(
            AvDelay::from_json(&json!({"video_delay_ms": 1000, "audio_delay_ms": 0}), d).is_ok()
        );
    }

    #[test]
    fn api_entries() {
        let want = AvDelay::ms(0.0, 40.0);
        // The contract's example entry.
        assert_eq!(
            entry("SDI in 2", "input", want, want, None, (50, 1)),
            json!({"id": "SDI in 2", "direction": "input",
                   "video_delay_ms": 0, "audio_delay_ms": 40,
                   "applied": {"video_frames": 0, "audio_samples": 1920, "video_ms": 0.0, "audio_ms": 40.0},
                   "state": "ok", "error": null})
        );
        let e = entry(
            "pgm",
            "output",
            AvDelay::ms(30.0, 0.0),
            AvDelay::default(),
            None,
            (50, 1),
        );
        assert_eq!(e["state"], "pending");
        assert_eq!(e["applied"]["video_frames"], 2);
        assert_eq!(e["applied"]["audio_ms"], 10.0);
        let e = entry(
            "pgm",
            "output",
            want,
            want,
            Some("too deep".into()),
            (50, 1),
        );
        assert_eq!(
            (e["state"].as_str(), e["error"].as_str()),
            (Some("error"), Some("too deep"))
        );
        // 59.94: the applied ms rounded to µs.
        let e = entry(
            "a",
            "input",
            AvDelay::ms(20.0, 0.0),
            AvDelay::ms(20.0, 0.0),
            None,
            (60000, 1001),
        );
        assert_eq!(e["applied"]["video_ms"], 33.367);
    }

    #[test]
    fn output_ring_check() {
        let a = AvDelay::ms(140.0, 0.0).applied(50, 1); // 7 frames
                                                        // 200 ms history at 50p: 10 grains; 7 + 1 + 2 = 10 fits, 8 does not.
        assert!(output_too_deep(&a, 1, 960, Some(10), Some(19_200)).is_none());
        let b = AvDelay::ms(160.0, 0.0).applied(50, 1);
        assert!(output_too_deep(&b, 1, 960, Some(10), None)
            .unwrap()
            .contains("10 grains"));
        // Audio: 200 ms history = 19200 buffer, 9600 readable.
        let c = AvDelay::ms(0.0, 100.0).applied(50, 1);
        assert!(output_too_deep(&c, 1, 960, None, Some(19_200)).is_none());
        let c = AvDelay::ms(0.0, 180.0).applied(50, 1);
        assert!(output_too_deep(&c, 1, 960, None, Some(19_200))
            .unwrap()
            .contains("audio"));
        // Unknown ring (no route): accepted.
        assert!(output_too_deep(&c, 1, 960, None, None).is_none());
    }

    /// Runs a video line over natural grains `from..to`, the content being
    /// the natural index; returns (grain, content) written.
    fn run_video(line: &mut VideoLine, from: u64, to: u64, out: &mut Vec<(u64, u64)>) {
        for k in from..to {
            let c = k.to_le_bytes();
            line.push(k, Some(&c), |o| match o {
                VideoOut::Frame(g, b) => {
                    out.push((g, u64::from_le_bytes(b[..8].try_into().unwrap())))
                }
                VideoOut::Black(g) => out.push((g, 0)),
            });
        }
    }

    #[test]
    fn video_line_delays_and_changes_cleanly() {
        let mut l = VideoLine::default();
        let mut out = Vec::new();
        run_video(&mut l, 100, 105, &mut out);
        assert_eq!(out, (100..105).map(|k| (k, k)).collect::<Vec<_>>());
        // +2 frames: one frame held for two more grains, then grain = natural + 2.
        l.set_frames(2);
        out.clear();
        run_video(&mut l, 105, 110, &mut out);
        // Grain 105 shows natural 105 undelayed, held for the two grains that open up.
        assert_eq!(
            out,
            vec![(105, 105), (106, 105), (107, 105), (108, 106), (109, 107)]
        );
        assert_eq!(l.queued(), 2);
        // Steady: every grain once, in order, content = grain − 2.
        out.clear();
        run_video(&mut l, 110, 120, &mut out);
        assert!(out.iter().all(|(g, c)| g - c == 2));
        assert_eq!(out.first().unwrap().0, 110);
        // −2 frames: natural 120, 121 would land on 120, 121 (queued) and
        // are dropped; the picture skips ahead once, no grain twice.
        l.set_frames(0);
        out.clear();
        run_video(&mut l, 120, 126, &mut out);
        let grains: Vec<u64> = out.iter().map(|e| e.0).collect();
        assert_eq!(grains, (120..126).collect::<Vec<_>>());
        assert_eq!(out.last().unwrap(), &(125, 125));
        assert_eq!(l.queued(), 0);
    }

    /// Runs an audio line over natural blocks of `n` samples, the sample
    /// value being its natural index; returns written (index, value).
    fn run_audio(
        line: &mut AudioLine,
        from: u64,
        blocks: u64,
        n: usize,
        out: &mut Vec<(u64, f32)>,
    ) {
        for b in 0..blocks {
            let s = from + b * n as u64;
            line.push(
                s,
                n,
                |_, i| (s + i as u64) as f32,
                |o, c, f| {
                    for i in 0..c {
                        out.push((o + i as u64, f(0, i)));
                    }
                    true
                },
            );
        }
    }

    #[test]
    fn audio_line_delays_and_changes_cleanly() {
        let mut l = AudioLine::new(2);
        let mut out = Vec::new();
        run_audio(&mut l, 1000, 2, 100, &mut out);
        assert_eq!(out.len(), 200);
        assert!(out.iter().all(|(i, v)| *i as f32 == *v));
        // +50 samples: 50 of silence once, then everything 50 later.
        l.set_samples(50);
        out.clear();
        run_audio(&mut l, 1200, 3, 100, &mut out);
        let idx: Vec<u64> = out.iter().map(|e| e.0).collect();
        assert_eq!(
            idx,
            (1200..1500).collect::<Vec<_>>(),
            "contiguous, written up to the natural horizon"
        );
        assert!(out[..50].iter().all(|e| e.1 == 0.0));
        assert!(out[50..].iter().all(|(i, v)| *i as f32 - *v == 50.0));
        // −30: 30 natural samples dropped, still contiguous, then 20 later.
        l.set_samples(20);
        out.clear();
        run_audio(&mut l, 1500, 3, 100, &mut out);
        let idx: Vec<u64> = out.iter().map(|e| e.0).collect();
        assert_eq!(idx, (1500..1800).collect::<Vec<_>>());
        assert!(out[out.len() - 50..]
            .iter()
            .all(|(i, v)| *i as f32 - *v == 20.0));
        // Back to 0: drops 20, then today's path.
        l.set_samples(0);
        out.clear();
        run_audio(&mut l, 1800, 3, 100, &mut out);
        let idx: Vec<u64> = out.iter().map(|e| e.0).collect();
        assert_eq!(idx, (1800..2100).collect::<Vec<_>>());
        assert!(out[out.len() - 50..].iter().all(|(i, v)| *i as f32 == *v));
    }
}
