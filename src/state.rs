//! State shared between the I/O threads, the NMOS callbacks and the web API.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};

use serde::Serialize;

use crate::audiomix::AudioMap;
use crate::av::AvDelay;
use crate::channel::{ChannelSpec, Direction};
use crate::reader::Route;

/// Status of an NDI input (NDI → MXL), refreshed by its thread.
#[derive(Debug, Clone, Default, Serialize)]
pub struct InputStatus {
    pub index: usize,
    /// Channel id and NMOS label base
    pub id: String,
    pub label: String,
    pub enabled: bool,
    pub source: String,
    /// no_source, connecting, ok, holding, no_signal, unsupported
    pub state: String,
    pub error: Option<String>,
    pub sender: Option<String>,
    /// Format of the last frame received
    pub codec: Option<String>,
    pub width: u32,
    pub height: u32,
    pub frame_rate: Option<String>,
    pub interlaced: bool,
    pub scaled: bool,
    pub audio_rate: u32,
    pub audio_channels: u32,
    /// Frames per second received (video) over the last second
    pub fps_in: f64,
    /// Grains written per second
    pub fps_out: f64,
    pub frames_received: u64,
    pub grains_written: u64,
    /// Frames not written: a second frame for a grain already written (a
    /// faster source), or one that came after its grain was filled
    pub dropped: u64,
    /// Frames skipped as stale (a sender's cached last frame at connection)
    /// or while the time base was being decided
    pub stale: u64,
    /// Grains filled with the last frame (a slower source, a late frame)
    pub repeated: u64,
    /// Grains filled with black (no source, lost too long, unsupported)
    pub black: u64,
    /// The input's delay was picked again (source clock jumped or drifted)
    pub resyncs: u64,
    pub audio_frames: u64,
    pub audio_resyncs: u64,
    /// Audio blocks of silence written (no audio from the source)
    pub audio_silence: u64,
    /// What the input places frames by: `timecode` (the sender stamps TAI
    /// grain times, as this bridge does), `timestamp` (the sending SDK's UTC
    /// submit time), `arrival`, or `framesync` (NDI's frame-sync)
    pub timing: Option<String>,
    /// TAI arrival − the sender's time: network, encode and decode time
    /// (with `timestamp`: from submission at the sender)
    pub transit_ms: Option<f64>,
    pub transit_max_ms: Option<f64>,
    /// How long before their time the input wrote its video grains and audio
    /// samples (ms, the least of the last second; `tai` mode). Below
    /// `NDI_IN_MARGIN_MS` the input places itself later.
    pub video_early_min_ms: Option<f64>,
    pub audio_early_min_ms: Option<f64>,
    /// Times the input placed itself later because a frame landed less than
    /// the margin before its time, and times it trimmed back
    pub raises: u64,
    pub trims: u64,
    /// MXL grain time − the sender's timestamp: the delay this input adds
    /// from the sender's frame time to the grain it writes
    pub latency_ms: Option<f64>,
    /// Mean deviation of the sender's video frame times from its cadence
    /// (ms): timestamp jitter the input smooths out
    pub ts_jitter_ms: Option<f64>,
    /// Time to convert a frame to v210 (ms, last second)
    pub convert_ms: f64,
    /// Time `NDIlib_recv_capture_v3` took for a video frame already queued
    /// (ms, last second); the SDK decodes in its own threads, so this is
    /// near 0 (frame-sync mode: the frame-sync call)
    pub capture_ms: f64,
    /// The SDK's counters: frames dropped by the receiver (it fell behind),
    /// and its queue depth now
    pub ndi_dropped_video: i64,
    pub ndi_dropped_audio: i64,
    pub ndi_queue_video: i32,
    /// Frame-sync: audio samples queued
    pub fs_audio_queue: i32,
    /// Sender timestamps of the last video and audio frame modulo the grain
    /// period (ms), and the samples per audio frame: diagnostics of A/V
    /// alignment at the sender
    pub video_ts_phase_ms: f64,
    pub audio_ts_phase_ms: f64,
    pub audio_samples: u32,
    pub video_flow: String,
    pub audio_flow: String,
}

/// Status of an NDI output (MXL → NDI).
#[derive(Debug, Clone, Default, Serialize)]
pub struct OutputStatus {
    pub index: usize,
    /// Channel id and NMOS label base
    pub id: String,
    pub label: String,
    pub enabled: bool,
    pub name: String,
    pub address: String,
    pub connections: i32,
    pub video_route: Option<Route>,
    /// The route and state of audio receiver 1 (as `audio_flows[0]`)
    pub audio_route: Option<Route>,
    /// The MXL reader's state (ok, holding, no_signal, no_route, ...)
    pub state: String,
    pub error: Option<String>,
    pub audio_state: String,
    /// Every audio receiver (`OUTPUT_AUDIO_FLOWS`), receiver 1 first
    pub audio_flows: Vec<AudioFlowStatus>,
    /// Channels the output sends (`OUTPUT_AUDIO_CHANNELS`)
    pub audio_channels: usize,
    /// Per output channel `[receiver (1-based), channel (1-based)]`, or null
    /// (silence): the IS-08 map
    pub audio_map: Vec<Option<[usize; 2]>>,
    pub fps: f64,
    pub frames_sent: u64,
    /// Frames sent from an older grain than wanted, held, or black
    pub late: u64,
    pub held: u64,
    pub black: u64,
    /// Ticks the output thread was more than a frame late (skipped)
    pub skipped: u64,
    pub audio_frames: u64,
    pub audio_gaps: u64,
    /// Time to convert v210 (ms), and to hand the frame to the NDI SDK,
    /// which compresses it in the call (SpeedHQ) and queues it
    pub convert_ms: f64,
    pub send_ms: f64,
    pub audio_send_ms: f64,
}

/// One audio receiver of an output.
#[derive(Debug, Clone, Default, Serialize)]
pub struct AudioFlowStatus {
    pub route: Option<Route>,
    /// no_route, waiting: …, ok, unsupported: …, error: …
    pub state: String,
    /// Channels of the flow, once open
    pub channels: usize,
}

/// One NDI input: its thread reads `source` and `enabled`; the API writes
/// them. `stop` ends the thread (the channel was removed).
pub struct InputSlot {
    pub id: String,
    /// NMOS / MXL flow key base (`in-<id>`)
    pub key: String,
    pub label: Mutex<String>,
    /// The source to connect to (changed by the API)
    pub source: Mutex<String>,
    pub enabled: AtomicBool,
    pub stop: AtomicBool,
    /// A/V delays (the API writes, the thread applies them live)
    pub av: Mutex<AvDelay>,
    /// The delays the thread applies now
    pub av_applied: Mutex<AvDelay>,
    pub status: Mutex<InputStatus>,
}

impl InputSlot {
    pub fn new(c: &ChannelSpec) -> Arc<InputSlot> {
        Arc::new(InputSlot {
            id: c.id.clone(),
            key: c.key(),
            label: Mutex::new(c.label.clone()),
            source: Mutex::new(c.source.clone()),
            enabled: AtomicBool::new(c.enabled),
            stop: AtomicBool::new(false),
            av: Mutex::new(c.av),
            av_applied: Mutex::new(AvDelay::default()),
            status: Mutex::new(InputStatus {
                id: c.id.clone(),
                label: c.label.clone(),
                enabled: c.enabled,
                ..Default::default()
            }),
        })
    }

    /// The source the input should be connected to now (none while disabled).
    pub fn wanted(&self) -> String {
        if self.enabled.load(Ordering::Relaxed) {
            lock(&self.source).clone()
        } else {
            String::new()
        }
    }

    /// The input of a discovered source: key `src-…`, its NDI name as id,
    /// label and source.
    pub fn discovered(key: &str, name: &str) -> Arc<InputSlot> {
        Arc::new(InputSlot {
            id: key.to_string(),
            key: key.to_string(),
            label: Mutex::new(name.to_string()),
            source: Mutex::new(name.to_string()),
            enabled: AtomicBool::new(true),
            stop: AtomicBool::new(false),
            av: Mutex::new(AvDelay::default()),
            av_applied: Mutex::new(AvDelay::default()),
            status: Mutex::new(InputStatus {
                id: key.to_string(),
                label: name.to_string(),
                enabled: true,
                source: name.to_string(),
                ..Default::default()
            }),
        })
    }

    pub fn spec(&self) -> ChannelSpec {
        ChannelSpec {
            id: self.id.clone(),
            label: lock(&self.label).clone(),
            direction: Direction::Input,
            enabled: self.enabled.load(Ordering::Relaxed),
            source: lock(&self.source).clone(),
            name: String::new(),
            av: *lock(&self.av),
        }
    }
}

/// One NDI output: routes from IS-05, the NDI name from the API (the output
/// thread re-creates its NDI sender when it changes).
pub struct OutputSlot {
    pub id: String,
    /// NMOS key base (`out-<id>`)
    pub key: String,
    pub label: Mutex<String>,
    pub name: Mutex<String>,
    pub enabled: AtomicBool,
    pub stop: AtomicBool,
    pub video_route: Mutex<Option<Route>>,
    /// One per audio receiver (`OUTPUT_AUDIO_FLOWS`), receiver 1 first
    pub audio_routes: Mutex<Vec<Option<Route>>>,
    /// The IS-08 map (`OUTPUT_AUDIO_CHANNELS` entries)
    pub audio_map: Mutex<Arc<AudioMap>>,
    pub revision: AtomicU64,
    /// A/V delays (the API writes, the thread applies them live)
    pub av: Mutex<AvDelay>,
    /// Ring depth of the routed flows as the thread opened them: video
    /// grains, audio buffer samples (the API checks a read delay against it)
    pub ring: Mutex<(Option<u64>, Option<u64>)>,
    /// The delays the thread applies now
    pub av_applied: Mutex<AvDelay>,
    pub status: Mutex<OutputStatus>,
}

impl OutputSlot {
    /// `flows` audio receivers, `channels` output channels (identity map).
    pub fn new(c: &ChannelSpec, flows: usize, channels: usize) -> Arc<OutputSlot> {
        Arc::new(OutputSlot {
            id: c.id.clone(),
            key: c.key(),
            label: Mutex::new(c.label.clone()),
            name: Mutex::new(c.name.clone()),
            enabled: AtomicBool::new(c.enabled),
            stop: AtomicBool::new(false),
            video_route: Mutex::new(None),
            audio_routes: Mutex::new(vec![None; flows]),
            audio_map: Mutex::new(Arc::new(crate::audiomix::identity(channels))),
            revision: AtomicU64::new(0),
            av: Mutex::new(c.av),
            ring: Mutex::new((None, None)),
            av_applied: Mutex::new(AvDelay::default()),
            status: Mutex::new(OutputStatus {
                id: c.id.clone(),
                label: c.label.clone(),
                enabled: c.enabled,
                ..Default::default()
            }),
        })
    }

    pub fn spec(&self) -> ChannelSpec {
        ChannelSpec {
            id: self.id.clone(),
            label: lock(&self.label).clone(),
            direction: Direction::Output,
            enabled: self.enabled.load(Ordering::Relaxed),
            source: String::new(),
            name: lock(&self.name).clone(),
            av: *lock(&self.av),
        }
    }
}

pub struct Shared {
    pub stop: AtomicBool,
    /// In channel order (status page, `PUT /api/inputs/<n>`)
    pub inputs: RwLock<Vec<Arc<InputSlot>>>,
    pub outputs: RwLock<Vec<Arc<OutputSlot>>>,
    /// Thread CPU (% of one core) by thread name, and the process total
    pub cpu: Mutex<(f64, Vec<(String, f64)>)>,
    /// The discovered sources (`NDI_DISCOVERED`), set once at start
    pub discovered: OnceLock<Arc<crate::discovered::Discovered>>,
}

impl Shared {
    pub fn new() -> Arc<Shared> {
        Arc::new(Shared {
            stop: AtomicBool::new(false),
            inputs: RwLock::new(Vec::new()),
            outputs: RwLock::new(Vec::new()),
            cpu: Mutex::new((0.0, Vec::new())),
            discovered: OnceLock::new(),
        })
    }

    pub fn stopping(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    pub fn inputs(&self) -> Vec<Arc<InputSlot>> {
        self.inputs
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn outputs(&self) -> Vec<Arc<OutputSlot>> {
        self.outputs
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn output_by_key(&self, key: &str) -> Option<Arc<OutputSlot>> {
        self.outputs().into_iter().find(|o| o.key == key)
    }
}

pub fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}
