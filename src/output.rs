//! MXL → NDI: one thread per output, one NDI sender each (not clocked by
//! the SDK). Per grain `N` of the house rate, at TAI `t(N)`, it reads the
//! video grain of `t(N − NDI_OUT_READ_OFFSET_GRAINS)` (a writer finishes
//! grain `M` shortly after `t(M)`), converts v210 to UYVY or P216, and sends
//! it with that grain's TAI time as the NDI `timecode` (100 ns units), then
//! the audio samples of the same grain period (FLTP), with the same
//! timecode. A receiver (this bridge's NDI input) can so keep A/V sync and
//! measure the latency.
//!
//! Audio (lm-mxl-stack `docs/output-audio-contract.md`): `OUTPUT_AUDIO_FLOWS`
//! audio receivers, all read at the same sample index (with the audio delay),
//! and `OUTPUT_AUDIO_CHANNELS` channels sent, each taken from one receiver's
//! channel by the IS-08 map (`crate::audiomix`) or silent. A receiver without
//! a flow, or whose samples are not there in time, is silence on the channels
//! mapped from it; the output keeps sending. A new map applies at the next
//! audio block. (NDI's `timestamp` is set by the SDK itself, to the
//! UTC submit time.)
//!
//! A/V delays (`crate::av`, the channel's `av`): video is read
//! `frames` grains earlier, audio `samples` earlier, both against the same
//! output grain (the NDI timecode stays `t(N − offset)`): the delayed path
//! shows older content. The routed flows must keep that much history.
//!
//! The MXL side is the vision mixer's input reader (`reader.rs`): a stalled
//! or re-created flow holds the last grain for `NDI_OUT_HOLD_MS`, then black.
//! Without a route the output sends black and silence (`NDI_OUT_IDLE_BLACK`),
//! so the NDI source stays up. Without receivers it sends nothing (the SDK
//! would compress every frame for no one).

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Instant;

use crate::audiomix::{self, AudioMap};
use crate::av::{Applied, AvDelay};
use crate::config::{Config, OutPixel};
use crate::convert;
use crate::mxlio::{self, Api, AudioReader, Clock};
use crate::ndi::{self, fourcc, NdiApi};
use crate::reader::{Instances, Route, VideoInput};
use crate::state::{lock, AudioFlowStatus, OutputSlot, Shared};

/// NMOS receiver labels of a label base: `<label> Video`, `<label> Audio`.
pub fn labels(label: &str) -> (String, String) {
    (format!("{label} Video"), format!("{label} Audio"))
}

/// One audio receiver of the output.
#[derive(Default)]
pub struct AudioIn {
    pub route: Option<Route>,
    pub reader: Option<AudioReader>,
    /// When to try opening the reader again (TAI ns)
    pub retry: u64,
    pub state: String,
}

/// Reads `count` samples ending at sample index `end` from every receiver
/// in `need` that has a reader, all at the same index, into `bufs[i]`. The
/// writers may finish this period's samples a little after the video grain:
/// waits for them up to 5 ms, all receivers together. Returns which
/// receivers were read; a reader that fails is dropped (opened again later).
pub fn read_block(
    inputs: &mut [AudioIn],
    bufs: &mut [Vec<Vec<f32>>],
    need: &[bool],
    end: u64,
    count: usize,
) -> Vec<bool> {
    let mut ok = vec![false; inputs.len()];
    for attempt in 0..6 {
        let mut missing = false;
        for (i, a) in inputs.iter_mut().enumerate() {
            if ok[i] || !need.get(i).copied().unwrap_or(false) {
                continue;
            }
            let Some(r) = &a.reader else {
                continue;
            };
            let buf = &mut bufs[i];
            buf.resize(r.channels.max(1), Vec::new());
            match r.read(end, count, buf) {
                Ok(true) => ok[i] = true,
                Ok(false) => missing = true,
                Err(e) => {
                    a.state = format!("error: {e}");
                    a.reader = None;
                }
            }
        }
        if !missing {
            break;
        }
        if attempt < 5 {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }
    ok
}

#[derive(Default)]
struct Second {
    frames: u64,
    convert_ns: u64,
    send_ns: u64,
    audio_send_ns: u64,
    audio_frames: u64,
}

pub struct Output {
    slot: Arc<OutputSlot>,
    config: Arc<Config>,
    shared: Arc<Shared>,
    api: Api,
    ndi: NdiApi,
    clock: Clock,
    /// None while the output is disabled
    sender: Option<ndi::Sender>,
    /// The NDI name `sender` was made with
    sender_name: String,
    rate: mxl_sys::Rational,
    arate: mxl_sys::Rational,
    period: u64,
    video: VideoInput,
    instances: Instances,
    /// One per audio receiver
    audio_in: Vec<AudioIn>,
    /// Samples of the current block, per receiver and channel
    audio_bufs: Vec<Vec<Vec<f32>>>,
    audio_map: Arc<AudioMap>,
    planar_audio: Vec<f32>,
    frame_buf: Vec<u8>,
    black: Vec<u8>,
    black_size: (usize, usize),
    revision: u64,
    connections: i32,
    /// A/V delays applied
    av: AvDelay,
    av_applied: Applied,
    sec: Second,
    sec_start: Instant,
}

impl Output {
    pub fn new(
        api: &Api,
        ndi: &NdiApi,
        config: Arc<Config>,
        shared: Arc<Shared>,
        slot: Arc<OutputSlot>,
    ) -> Result<Output, String> {
        let f = config.format;
        let mut o = Output {
            video: VideoInput::new(slot.key.clone()),
            slot,
            rate: mxlio::rational(f.rate_n, f.rate_d),
            arate: mxlio::rational(48_000, 1),
            period: f.frame_ns(),
            config,
            shared,
            api: api.clone(),
            ndi: ndi.clone(),
            clock: Clock::new(api.clone()),
            sender: None,
            sender_name: String::new(),
            instances: Instances::default(),
            audio_in: Vec::new(),
            audio_bufs: Vec::new(),
            audio_map: Arc::new(AudioMap::new()),
            planar_audio: Vec::new(),
            frame_buf: Vec::new(),
            black: Vec::new(),
            black_size: (0, 0),
            revision: u64::MAX,
            connections: 0,
            av: AvDelay::default(),
            av_applied: Applied::default(),
            sec: Second::default(),
            sec_start: Instant::now(),
        };
        o.check_sender()?;
        Ok(o)
    }

    /// (Re)creates the NDI sender when the name changed or the output was
    /// enabled; drops it when disabled (no NDI source announced).
    fn check_sender(&mut self) -> Result<(), String> {
        let enabled = self.slot.enabled.load(Ordering::Relaxed);
        let name = lock(&self.slot.name).clone();
        if !enabled {
            if self.sender.take().is_some() {
                tracing::info!("{}: disabled, NDI sender closed", self.slot.key);
            }
            self.sender_name.clear();
            self.connections = 0;
            let mut st = lock(&self.slot.status);
            st.name = name;
            st.address.clear();
            st.connections = 0;
            st.state = "disabled".into();
            return Ok(());
        }
        if self.sender.is_some() && name == self.sender_name {
            return Ok(());
        }
        self.sender = None;
        let sender = ndi::Sender::new(&self.ndi, &name, self.config.ndi_groups.as_deref());
        let mut st = lock(&self.slot.status);
        st.name = name.clone();
        match sender {
            Ok(sender) => {
                let address = sender.source_name();
                tracing::info!("{}: NDI sender {address:?}", self.slot.key);
                st.address = address;
                st.error = None;
                if st.state.is_empty() || st.state == "disabled" {
                    st.state = "no_route".into();
                }
                self.sender = Some(sender);
                self.sender_name = name;
                self.connections = 0;
                Ok(())
            }
            Err(e) => {
                st.address.clear();
                st.error = Some(e.clone());
                self.sender_name.clear();
                Err(e)
            }
        }
    }

    fn routes(&mut self) {
        let slot = self.slot.clone();
        let rev = slot.revision.load(Ordering::Acquire);
        if rev == self.revision {
            return;
        }
        self.revision = rev;
        let v = lock(&slot.video_route).clone();
        let routes = lock(&slot.audio_routes).clone();
        self.audio_map = lock(&slot.audio_map).clone();
        self.video.set_route(v.clone());
        self.audio_in.resize_with(routes.len(), AudioIn::default);
        self.audio_bufs.resize(routes.len(), Vec::new());
        for (a, route) in self.audio_in.iter_mut().zip(&routes) {
            if a.route != *route {
                a.route = route.clone();
                a.reader = None;
                a.retry = 0;
            }
        }
        let mut st = lock(&slot.status);
        st.video_route = v;
        st.audio_route = routes.first().cloned().flatten();
        st.audio_channels = self.audio_map.len();
        st.audio_map = self
            .audio_map
            .iter()
            .map(|e| e.map(|(r, c)| [r + 1, c + 1]))
            .collect();
    }

    /// Opens the routed audio receivers' readers (retried once a second).
    fn open_audio(&mut self, now: u64) {
        for (i, a) in self.audio_in.iter_mut().enumerate() {
            if a.reader.is_some() || now < a.retry {
                continue;
            }
            let Some(route) = a.route.clone() else {
                a.state = "no_route".into();
                continue;
            };
            a.retry = now + 1_000_000_000;
            let r = self
                .instances
                .get(&self.api, &route.domain)
                .and_then(|inst| inst.audio_reader(route.flow).map_err(|e| e.to_string()));
            match r {
                Ok(r) if r.rate.numerator == 48_000 && r.rate.denominator == 1 => {
                    tracing::info!(
                        "{}: audio {}: reading {} ({} channels)",
                        self.slot.key,
                        i + 1,
                        route.flow,
                        r.channels
                    );
                    a.reader = Some(r);
                    a.state = "ok".into();
                }
                Ok(r) => a.state = format!("unsupported: {} Hz (48 kHz only)", r.rate.numerator),
                Err(e) => a.state = format!("waiting: {e}"),
            }
        }
    }

    pub fn run(mut self) {
        let mut n = self.clock.index_now(&self.rate) + 1;
        let mut retry = Instant::now();
        while !self.shared.stopping() && !self.slot.stop.load(Ordering::Relaxed) {
            let t = self.clock.index_to_time(&self.rate, n);
            self.clock.sleep_until(t + 500_000);
            let now = self.clock.now();
            if now > t + 2 * self.period {
                // Fell behind (a stall): skip to now.
                let behind = self.clock.index_now(&self.rate);
                lock(&self.slot.status).skipped += behind - n;
                n = behind;
                continue;
            }
            self.routes();
            if Instant::now() >= retry && self.check_sender().is_err() {
                retry = Instant::now() + std::time::Duration::from_secs(1);
            }
            // Nobody connected (or disabled): keep the reader current, send nothing
            // (the SDK would compress every frame for no one).
            if self.connections == 0 || self.sender.is_none() {
                self.video
                    .poll(&self.api, &mut self.instances, &self.clock, now);
                if self.sender.is_some() {
                    lock(&self.slot.status).state = "idle".into();
                }
                n += 1;
                if self.sec_start.elapsed().as_secs_f64() >= 1.0 {
                    self.publish();
                }
                continue;
            }
            self.check_av();
            let src_idx = n.saturating_sub(self.config.out_read_offset);
            let src_t = self.clock.index_to_time(&self.rate, src_idx);
            let video_t = self.clock.index_to_time(
                &self.rate,
                src_idx.saturating_sub(self.av_applied.video_frames),
            );
            self.video_frame(video_t, src_t, now);
            self.audio_frame(src_t);
            n += 1;
            if self.sec_start.elapsed().as_secs_f64() >= 1.0 {
                self.publish();
            }
        }
    }

    /// Applies the channel's A/V delays when they changed.
    fn check_av(&mut self) {
        let want = *lock(&self.slot.av);
        if want == self.av {
            return;
        }
        let f = self.config.format;
        self.av_applied = want.applied(f.rate_n, f.rate_d);
        tracing::info!(
            "{}: A/V delay video {} frames, audio {} samples",
            self.slot.key,
            self.av_applied.video_frames,
            self.av_applied.audio_samples
        );
        self.av = want;
        *lock(&self.slot.av_applied) = want;
    }

    /// Reads the video of TAI `src_t` (delayed) and sends it stamped
    /// `timecode_t` (the output grain).
    fn video_frame(&mut self, src_t: u64, timecode_t: u64, now: u64) {
        let (w, h, out_codec) = (
            self.config.format.width as usize,
            self.config.format.height as usize,
            match self.config.out_pixel {
                OutPixel::Uyvy => fourcc::UYVY,
                OutPixel::P216 => fourcc::P216,
            },
        );
        let frame = self.video.frame(
            &self.api,
            &mut self.instances,
            &self.clock,
            src_t,
            now,
            0,
            self.config.out_hold_max.as_nanos() as u64,
        );
        let t0 = Instant::now();
        let (fw, fh) = match &frame {
            Some(f) => (f.width, f.height),
            None => (w, h),
        };
        let bpp = if out_codec == fourcc::P216 { 4 } else { 2 };
        let size = fw * fh * bpp;
        let data: &[u8] = match &frame {
            Some(f) => {
                // SAFETY: the reader stays open while the grain is used.
                let g = unsafe { f.grain.data() };
                if g.len() < convert::v210_frame_bytes(fw, fh) {
                    return;
                }
                self.frame_buf.resize(size, 0);
                if out_codec == fourcc::P216 {
                    convert::v210_to_p216(g, fw, fh, &mut self.frame_buf);
                } else {
                    convert::v210_to_uyvy(g, fw, fh, &mut self.frame_buf);
                }
                &self.frame_buf
            }
            None => {
                let mut st = lock(&self.slot.status);
                st.black += 1;
                drop(st);
                if !self.config.out_idle_black {
                    return;
                }
                if self.black_size != (fw, fh) || self.black.len() != size {
                    let mut v = vec![0u8; convert::v210_frame_bytes(fw, fh)];
                    convert::v210_black(fw, fh, &mut v);
                    self.black.resize(size, 0);
                    if out_codec == fourcc::P216 {
                        convert::v210_to_p216(&v, fw, fh, &mut self.black);
                    } else {
                        convert::v210_to_uyvy(&v, fw, fh, &mut self.black);
                    }
                    self.black_size = (fw, fh);
                }
                &self.black
            }
        };
        let t1 = Instant::now();
        let f = self.config.format;
        // UYVY: 2 bytes a pixel; P216: a 16-bit Y plane and a CbCr plane,
        // both with a stride of 2 bytes a pixel.
        let vf = ndi::VideoFrame {
            xres: fw as i32,
            yres: fh as i32,
            fourcc: out_codec,
            frame_rate_n: f.rate_n as i32,
            frame_rate_d: f.rate_d as i32,
            picture_aspect_ratio: fw as f32 / fh.max(1) as f32,
            frame_format_type: ndi::frame_format::PROGRESSIVE,
            timecode: (timecode_t / 100) as i64,
            p_data: data.as_ptr() as *mut u8,
            line_stride_in_bytes: (fw * 2) as i32,
            p_metadata: std::ptr::null(),
            timestamp: 0,
        };
        debug_assert!(data.len() >= size);
        if let Some(sender) = &self.sender {
            sender.send_video(&vf);
        }
        self.sec.convert_ns += (t1 - t0).as_nanos() as u64;
        self.sec.send_ns += t1.elapsed().as_nanos() as u64;
        self.sec.frames += 1;
        let mut st = lock(&self.slot.status);
        st.frames_sent += 1;
        st.state = serde_json::to_value(self.video.state)
            .ok()
            .and_then(|v| v.as_str().map(String::from))
            .unwrap_or_default();
        st.error = self.video.error.clone();
        st.late = self.video.counters.late;
        st.held = self.video.counters.held;
    }

    fn audio_frame(&mut self, src_t: u64) {
        self.open_audio(self.clock.now());
        let s0 = self.clock.time_to_index(&self.arate, src_t);
        let s1 = self.clock.time_to_index(&self.arate, src_t + self.period);
        let count = (s1 - s0) as usize;
        // The audio delay: samples that much older, the same index for every
        // receiver.
        let s1 = s1.saturating_sub(self.av_applied.audio_samples);
        if count == 0 || count > 48_000 {
            return;
        }
        let open = self.audio_in.iter().any(|a| a.reader.is_some());
        if !open && !self.config.out_idle_black {
            return;
        }
        let need = audiomix::needed(&self.audio_map, self.audio_in.len());
        let ok = read_block(&mut self.audio_in, &mut self.audio_bufs, &need, s1, count);
        let gap = self
            .audio_in
            .iter()
            .enumerate()
            .any(|(i, a)| need[i] && a.reader.is_some() && !ok[i]);
        audiomix::mix(
            &self.audio_map,
            &self.audio_bufs,
            &ok,
            count,
            &mut self.planar_audio,
        );
        let channels = self.audio_map.len().max(1);
        self.planar_audio.resize(channels * count, 0.0);
        let af = ndi::AudioFrame {
            sample_rate: 48_000,
            no_channels: channels as i32,
            no_samples: count as i32,
            timecode: (src_t / 100) as i64,
            fourcc: fourcc::FLTP,
            p_data: self.planar_audio.as_mut_ptr() as *mut u8,
            channel_stride_in_bytes: (count * 4) as i32,
            p_metadata: std::ptr::null(),
            timestamp: 0,
        };
        let t0 = Instant::now();
        if let Some(sender) = &self.sender {
            sender.send_audio(&af);
        }
        self.sec.audio_send_ns += t0.elapsed().as_nanos() as u64;
        self.sec.audio_frames += 1;
        let mut st = lock(&self.slot.status);
        st.audio_frames += 1;
        if gap {
            st.audio_gaps += 1;
        }
    }

    fn publish(&mut self) {
        let secs = self.sec_start.elapsed().as_secs_f64();
        let s = std::mem::take(&mut self.sec);
        self.sec_start = Instant::now();
        *lock(&self.slot.ring) = (
            self.video.grain_count(),
            self.audio_in
                .iter()
                .filter_map(|a| a.reader.as_ref().map(|r| r.buffer_length))
                .min(),
        );
        let mut st = lock(&self.slot.status);
        st.audio_flows = self
            .audio_in
            .iter()
            .map(|a| AudioFlowStatus {
                route: a.route.clone(),
                state: a.state.clone(),
                channels: a.reader.as_ref().map_or(0, |r| r.channels),
            })
            .collect();
        if let Some(first) = st.audio_flows.first() {
            st.audio_state = first.state.clone();
        }
        st.fps = s.frames as f64 / secs;
        if s.frames > 0 {
            st.convert_ms = s.convert_ns as f64 / s.frames as f64 / 1e6;
            st.send_ms = s.send_ns as f64 / s.frames as f64 / 1e6;
        }
        self.connections = self.sender.as_ref().map_or(0, |s| s.connections());
        st.connections = self.connections;
        if self.connections == 0 {
            st.fps = 0.0;
        }
        if s.audio_frames > 0 {
            st.audio_send_ms = s.audio_send_ns as f64 / s.audio_frames as f64 / 1e6;
        }
        if let Some(sender) = self.sender.as_ref().filter(|_| st.address.is_empty()) {
            st.address = sender.source_name();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mxlio::{flowdef, Instance};
    use uuid::Uuid;

    fn tone(flow: usize, channel: usize, sample: u64) -> f32 {
        let hz = [440.0, 1000.0][flow] * (channel + 1) as f64;
        (0.1 * (flow + 1) as f64
            * (2.0 * std::f64::consts::PI * hz * sample as f64 / 48_000.0).sin()) as f32
    }

    /// Contract §4 (media): two MXL flows with known tones on receivers 1
    /// and 2 end up on the mapped channels of the block the output sends, read
    /// at the same sample index; an unrouted channel and a receiver without a
    /// flow are silent. Needs libmxl (`LD_LIBRARY_PATH`):
    /// `cargo test -- --ignored two_mxl_flows`.
    #[test]
    #[ignore]
    fn two_mxl_flows_on_the_mapped_channels() {
        let api = mxlio::load().expect("libmxl");
        let dir = tempfile::tempdir().unwrap();
        let inst = Instance::new(&api, dir.path()).unwrap();
        let clock = Clock::new(api.clone());
        let end = clock.index_now(&mxlio::rational(48_000, 1));
        let count = 960;
        let mut writers = Vec::new();
        let mut inputs = Vec::new();
        for (flow, channels) in [(0usize, 2usize), (1, 4)] {
            let id = Uuid::new_v4();
            let (mut w, _) = inst
                .writer(&flowdef::audio(id, "t", "t", "test", channels))
                .unwrap();
            w.write_samples(end, count, |slices| {
                for (c, (a, b)) in slices.iter_mut().enumerate() {
                    let la = a.len();
                    let first = end - count as u64;
                    for (k, v) in a.iter_mut().enumerate() {
                        *v = tone(flow, c, first + k as u64);
                    }
                    for (k, v) in b.iter_mut().enumerate() {
                        *v = tone(flow, c, first + (la + k) as u64);
                    }
                }
            })
            .unwrap();
            inputs.push(AudioIn {
                reader: Some(inst.audio_reader(id).unwrap()),
                ..AudioIn::default()
            });
            writers.push(w);
        }
        inputs.push(AudioIn::default()); // receiver 3: no flow
                                         // out 0–1 ← in1 0–1, out 2 ← in2 3, out 3 ← in2 3, out 4 unrouted,
                                         // out 5 ← in3 0 (no flow).
        let map: AudioMap = vec![
            Some((0, 0)),
            Some((0, 1)),
            Some((1, 3)),
            Some((1, 3)),
            None,
            Some((2, 0)),
        ];
        let need = audiomix::needed(&map, inputs.len());
        let mut bufs = vec![Vec::new(); inputs.len()];
        let ok = read_block(&mut inputs, &mut bufs, &need, end, count);
        assert_eq!(ok, vec![true, true, false]);
        let mut out = Vec::new();
        audiomix::mix(&map, &bufs, &ok, count, &mut out);
        let first = end - count as u64;
        for (k, want) in [
            (0, Some((0, 0))),
            (1, Some((0, 1))),
            (2, Some((1, 3))),
            (3, Some((1, 3))),
            (4, None),
            (5, None),
        ] {
            for s in 0..count {
                let expect = want.map_or(0.0, |(f, c)| tone(f, c, first + s as u64));
                assert_eq!(out[k * count + s], expect, "out {k} sample {s}");
            }
        }
    }
}
