//! Adding, changing and removing NDI inputs and outputs while the others
//! keep running: each has its own thread, MXL flows and NMOS resources.
//! Used at start (the configured channels) and by the channel API.
//!
//! - Input: the source and `enabled` change live (the thread reconnects);
//!   removing it stops its thread, removes its Senders and lets MXL delete
//!   its flows.
//! - Output: the NDI name and `enabled` change live (the thread re-creates
//!   its NDI sender; routes stay); removing it removes its Receivers.
//! - A new label replaces the NMOS documents (same IDs).
//!
//! In channel mode (`NDI_CHANNELS_JSON`) the list is saved to
//! `NDI_STATE_DIR/channels.json` after every change (see
//! [`crate::channel::Saved`]).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use serde_json::{json, Value};

use crate::av::{self, AvDelay};
use crate::channel::{self, ChannelSpec, Direction, Saved};
use crate::config::Config;
use crate::input::Input;
use crate::mxlio::{self, Api};
use crate::ndi::NdiApi;
use crate::nmos;
use crate::output::Output;
use crate::state::{lock, InputSlot, OutputSlot, Shared};

/// An error of the channel API: HTTP status and message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelError(pub u16, pub String);

impl ChannelError {
    fn bad(m: impl Into<String>) -> Self {
        ChannelError(400, m.into())
    }
    fn not_found(id: &str) -> Self {
        ChannelError(404, format!("no channel {id:?}"))
    }
    fn conflict(m: impl Into<String>) -> Self {
        ChannelError(409, m.into())
    }
    fn failed(m: impl Into<String>) -> Self {
        ChannelError(500, m.into())
    }
    fn unprocessable(m: impl Into<String>) -> Self {
        ChannelError(422, m.into())
    }
}

/// A channel's A/V slot: an input or an output.
enum AvSlot {
    Input(Arc<InputSlot>),
    Output(Arc<OutputSlot>),
}

pub struct Channels {
    api: Api,
    ndi: NdiApi,
    config: Arc<Config>,
    shared: Arc<Shared>,
    node: mxl_nmos::Node,
    threads: Mutex<HashMap<String, JoinHandle<()>>>,
    /// One change at a time
    ops: Mutex<()>,
    saved_path: PathBuf,
}

impl Channels {
    pub fn new(
        api: Api,
        ndi: NdiApi,
        config: Arc<Config>,
        shared: Arc<Shared>,
        node: mxl_nmos::Node,
    ) -> Arc<Channels> {
        let saved_path = config.state_dir.join("channels.json");
        Arc::new(Channels {
            api,
            ndi,
            config,
            shared,
            node,
            threads: Mutex::new(HashMap::new()),
            ops: Mutex::new(()),
            saved_path,
        })
    }

    /// Whether channels may be changed at run time (`NDI_CHANNELS_JSON`).
    pub fn dynamic(&self) -> bool {
        self.config.channels_seed.is_some()
    }

    /// The saved list of an earlier run, if any.
    pub fn load_saved(path: &std::path::Path) -> Option<Saved> {
        std::fs::read(path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
    }

    pub fn saved_path(&self) -> &std::path::Path {
        &self.saved_path
    }

    /// Every channel in order: inputs, then outputs.
    pub fn specs(&self) -> Vec<ChannelSpec> {
        let mut v: Vec<ChannelSpec> = self.shared.inputs().iter().map(|s| s.spec()).collect();
        v.extend(self.shared.outputs().iter().map(|s| s.spec()));
        v
    }

    fn find(&self, id: &str) -> Option<ChannelSpec> {
        self.specs().into_iter().find(|c| c.id == id)
    }

    /// Channel bodies with their state (`GET /api/v1/channels`).
    pub fn list(&self) -> Vec<Value> {
        let mut v: Vec<Value> = self
            .shared
            .inputs()
            .iter()
            .map(|s| {
                let (state, error) = {
                    let st = lock(&s.status);
                    (st.state.clone(), st.error.clone())
                };
                with_status(s.spec(), &state, error)
            })
            .collect();
        v.extend(self.shared.outputs().iter().map(|s| {
            let (state, error) = {
                let st = lock(&s.status);
                (st.state.clone(), st.error.clone())
            };
            with_status(s.spec(), &state, error)
        }));
        v
    }

    pub fn get(&self, id: &str) -> Option<Value> {
        self.list()
            .into_iter()
            .find(|c| c.get("id").and_then(Value::as_str) == Some(id))
    }

    /// Starts one channel: flows, NMOS resources, thread.
    pub fn start(&self, c: &ChannelSpec) -> Result<(), String> {
        match c.direction {
            Direction::Input => {
                let slot = InputSlot::new(c);
                let input = Input::new(
                    &self.api,
                    &self.ndi,
                    &self.config.output_domain_dir,
                    self.config.clone(),
                    self.shared.clone(),
                    slot.clone(),
                )?;
                nmos::add_input(&self.node, &self.config, &slot)?;
                let mut list = self
                    .shared
                    .inputs
                    .write()
                    .unwrap_or_else(|e| e.into_inner());
                list.push(slot.clone());
                reindex_inputs(&list);
                drop(list);
                let t = std::thread::Builder::new()
                    .name(thread_name(&slot.key))
                    .spawn(move || input.run())
                    .map_err(|e| e.to_string())?;
                lock(&self.threads).insert(slot.key.clone(), t);
            }
            Direction::Output => {
                let slot = OutputSlot::new(
                    c,
                    self.config.out_audio_flows,
                    self.config.out_audio_channels,
                );
                let output = Output::new(
                    &self.api,
                    &self.ndi,
                    self.config.clone(),
                    self.shared.clone(),
                    slot.clone(),
                )?;
                nmos::add_output(&self.node, &self.config, &slot)?;
                let mut list = self
                    .shared
                    .outputs
                    .write()
                    .unwrap_or_else(|e| e.into_inner());
                list.push(slot.clone());
                reindex_outputs(&list);
                drop(list);
                let t = std::thread::Builder::new()
                    .name(thread_name(&slot.key))
                    .spawn(move || output.run())
                    .map_err(|e| e.to_string())?;
                lock(&self.threads).insert(slot.key.clone(), t);
            }
        }
        Ok(())
    }

    /// Stops one channel and removes what it made.
    fn stop(&self, c: &ChannelSpec) {
        let key = c.key();
        match c.direction {
            Direction::Input => {
                let mut list = self
                    .shared
                    .inputs
                    .write()
                    .unwrap_or_else(|e| e.into_inner());
                if let Some(s) = list.iter().find(|s| s.key == key) {
                    s.stop.store(true, Ordering::Relaxed);
                }
                list.retain(|s| s.key != key);
                reindex_inputs(&list);
                drop(list);
                nmos::remove_input(&self.node, &key);
            }
            Direction::Output => {
                let mut list = self
                    .shared
                    .outputs
                    .write()
                    .unwrap_or_else(|e| e.into_inner());
                if let Some(s) = list.iter().find(|s| s.key == key) {
                    s.stop.store(true, Ordering::Relaxed);
                }
                list.retain(|s| s.key != key);
                reindex_outputs(&list);
                drop(list);
                nmos::remove_output(&self.node, &key);
            }
        }
        let t = lock(&self.threads).remove(&key);
        if let Some(t) = t {
            let _ = t.join();
        }
        if c.direction == Direction::Input {
            // The input's writers are gone with its thread: let MXL delete
            // its flows (unless a reader still holds them).
            match mxlio::Instance::new(&self.api, &self.config.output_domain_dir) {
                Ok(i) => {
                    if let Err(e) = i.garbage_collect() {
                        tracing::debug!("MXL garbage collection: {e}");
                    }
                }
                Err(e) => tracing::debug!("MXL garbage collection: {e}"),
            }
        }
        tracing::info!("{key}: removed");
    }

    /// Joins every thread (shutdown; `Shared::stop` is set).
    pub fn join_all(&self) {
        let threads: Vec<JoinHandle<()>> = lock(&self.threads).drain().map(|(_, t)| t).collect();
        for t in threads {
            let _ = t.join();
        }
    }

    fn require_dynamic(&self) -> Result<(), ChannelError> {
        if self.dynamic() {
            Ok(())
        } else {
            Err(ChannelError::conflict(
                "channels are fixed by NDI_INPUTS / NDI_OUTPUTS; start with NDI_CHANNELS_JSON to change them at run time",
            ))
        }
    }

    /// `POST /api/v1/channels`.
    pub fn create(&self, body: &Value) -> Result<Value, ChannelError> {
        let _ops = lock(&self.ops);
        self.require_dynamic()?;
        let c = ChannelSpec::from_json(body, None).map_err(ChannelError::bad)?;
        if self.find(&c.id).is_some() {
            return Err(ChannelError::conflict(format!("channel {:?} exists", c.id)));
        }
        let mut all = self.specs();
        all.push(c.clone());
        channel::check_list(&all).map_err(ChannelError::bad)?;
        self.start(&c).map_err(|e| {
            // Undo what was made before the failure.
            self.stop(&c);
            ChannelError::failed(e)
        })?;
        tracing::info!("{}: added ({:?})", c.key(), c.label);
        self.save();
        Ok(self.get(&c.id).unwrap_or_else(|| c.to_json()))
    }

    /// `PUT /api/v1/channels/{id}`: only what changed is touched; a
    /// direction change replaces the channel.
    pub fn update(&self, id: &str, body: &Value) -> Result<Value, ChannelError> {
        let _ops = lock(&self.ops);
        self.require_dynamic()?;
        let cur = self.find(id).ok_or_else(|| ChannelError::not_found(id))?;
        let mut c = ChannelSpec::from_json(body, Some(id)).map_err(ChannelError::bad)?;
        if body.get("av").is_none() && c.direction == cur.direction {
            // A body without `av` keeps the channel's delays.
            c.av = cur.av;
        }
        if c.direction == Direction::Output && c.av != cur.av {
            if let Some(AvSlot::Output(o)) = self.av_slot(&c.key()) {
                self.check_output_av(&o, c.av)
                    .map_err(ChannelError::unprocessable)?;
            }
        }
        let all: Vec<ChannelSpec> = self
            .specs()
            .into_iter()
            .map(|x| if x.id == id { c.clone() } else { x })
            .collect();
        channel::check_list(&all).map_err(ChannelError::bad)?;
        if c.direction != cur.direction {
            self.stop(&cur);
            self.start(&c).map_err(ChannelError::failed)?;
        } else if c != cur {
            self.apply(&cur, &c).map_err(ChannelError::failed)?;
        }
        self.save();
        Ok(self.get(id).unwrap_or_else(|| c.to_json()))
    }

    fn apply(&self, cur: &ChannelSpec, c: &ChannelSpec) -> Result<(), String> {
        let key = c.key();
        match c.direction {
            Direction::Input => {
                let slot = self
                    .shared
                    .inputs()
                    .into_iter()
                    .find(|s| s.key == key)
                    .ok_or("input gone")?;
                *lock(&slot.source) = c.source.clone();
                *lock(&slot.av) = c.av;
                slot.enabled.store(c.enabled, Ordering::Relaxed);
                {
                    let mut st = lock(&slot.status);
                    st.enabled = c.enabled;
                    st.label = c.label.clone();
                }
                if c.label != cur.label {
                    *lock(&slot.label) = c.label.clone();
                    nmos::add_input(&self.node, &self.config, &slot)?;
                }
            }
            Direction::Output => {
                let slot = self
                    .shared
                    .outputs()
                    .into_iter()
                    .find(|s| s.key == key)
                    .ok_or("output gone")?;
                *lock(&slot.name) = c.name.clone();
                *lock(&slot.av) = c.av;
                slot.enabled.store(c.enabled, Ordering::Relaxed);
                {
                    let mut st = lock(&slot.status);
                    st.enabled = c.enabled;
                    st.label = c.label.clone();
                }
                if c.label != cur.label {
                    *lock(&slot.label) = c.label.clone();
                    nmos::add_output(&self.node, &self.config, &slot)?;
                }
            }
        }
        tracing::info!("{key}: changed");
        Ok(())
    }

    /// `DELETE /api/v1/channels/{id}`.
    pub fn delete(&self, id: &str) -> Result<(), ChannelError> {
        let _ops = lock(&self.ops);
        self.require_dynamic()?;
        let cur = self.find(id).ok_or_else(|| ChannelError::not_found(id))?;
        self.stop(&cur);
        self.save();
        Ok(())
    }

    /// `PUT /api/inputs/<n>` (the status page): input `n` (1-based, in
    /// order) gets `source`.
    pub fn set_input_source(&self, n: usize, source: &str) -> Result<(), ChannelError> {
        let _ops = lock(&self.ops);
        let inputs = self.shared.inputs();
        let slot = n
            .checked_sub(1)
            .and_then(|i| inputs.get(i))
            .ok_or_else(|| ChannelError(404, "no such input".into()))?;
        *lock(&slot.source) = source.to_string();
        if self.dynamic() {
            self.save();
        } else {
            // As before channels: the sources by input number.
            let all: Vec<String> = inputs.iter().map(|s| lock(&s.source).clone()).collect();
            let path = self.config.state_dir.join("sources.json");
            if let Err(e) =
                std::fs::write(&path, serde_json::to_vec_pretty(&all).unwrap_or_default())
            {
                tracing::error!("saving {}: {e}", path.display());
            }
        }
        Ok(())
    }

    /// The slot of a channel by id, or by key (`in-<id>`, `out-<id>`: with
    /// `NDI_INPUTS` / `NDI_OUTPUTS` an input and an output share ids).
    fn av_slot(&self, id: &str) -> Option<AvSlot> {
        let ins = self.shared.inputs();
        let outs = self.shared.outputs();
        if let Some(s) = ins.iter().find(|s| s.key == id) {
            return Some(AvSlot::Input(s.clone()));
        }
        if let Some(s) = outs.iter().find(|s| s.key == id) {
            return Some(AvSlot::Output(s.clone()));
        }
        let i = ins.iter().find(|s| s.id == id);
        let o = outs.iter().find(|s| s.id == id);
        match (i, o) {
            (Some(i), None) => Some(AvSlot::Input(i.clone())),
            (None, Some(o)) => Some(AvSlot::Output(o.clone())),
            _ => None,
        }
    }

    /// Whether an output's routed flows keep enough history for `d`.
    fn check_output_av(&self, o: &OutputSlot, d: AvDelay) -> Result<(), String> {
        let f = self.config.format;
        let applied = d.applied(f.rate_n, f.rate_d);
        let (grains, samples) = *lock(&o.ring);
        let per_grain = av::AUDIO_RATE * f.rate_d as u64 / f.rate_n.max(1) as u64;
        match av::output_too_deep(
            &applied,
            self.config.out_read_offset,
            per_grain,
            grains,
            samples,
        ) {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    fn av_entry(&self, slot: &AvSlot) -> Value {
        let f = self.config.format;
        match slot {
            AvSlot::Input(s) => av::entry(
                &s.id,
                "input",
                *lock(&s.av),
                *lock(&s.av_applied),
                None,
                (f.rate_n, f.rate_d),
            ),
            AvSlot::Output(s) => {
                let want = *lock(&s.av);
                let error = self.check_output_av(s, want).err();
                av::entry(
                    &s.id,
                    "output",
                    want,
                    *lock(&s.av_applied),
                    error,
                    (f.rate_n, f.rate_d),
                )
            }
        }
    }

    /// `GET /api/v1/av`.
    pub fn av_list(&self) -> Value {
        let mut list: Vec<Value> = self
            .shared
            .inputs()
            .into_iter()
            .map(|s| self.av_entry(&AvSlot::Input(s)))
            .collect();
        list.extend(
            self.shared
                .outputs()
                .into_iter()
                .map(|s| self.av_entry(&AvSlot::Output(s))),
        );
        json!({"version": 1, "channels": list})
    }

    /// `PUT /api/v1/av/{id}`: applied live; a key left out keeps its value.
    pub fn set_av(&self, id: &str, body: &Value) -> Result<Value, ChannelError> {
        let _ops = lock(&self.ops);
        let slot = self
            .av_slot(id)
            .ok_or_else(|| ChannelError::not_found(id))?;
        let cur = match &slot {
            AvSlot::Input(s) => *lock(&s.av),
            AvSlot::Output(s) => *lock(&s.av),
        };
        let d = AvDelay::from_json(body, cur).map_err(ChannelError::unprocessable)?;
        match &slot {
            AvSlot::Input(s) => *lock(&s.av) = d,
            AvSlot::Output(s) => {
                self.check_output_av(s, d)
                    .map_err(ChannelError::unprocessable)?;
                *lock(&s.av) = d;
            }
        }
        if d != cur {
            tracing::info!("{id}: A/V delays {}", d.to_json());
            self.save();
        }
        Ok(self.av_entry(&slot))
    }

    /// Applied delays by channel id (metrics): (id, video ms, audio ms);
    /// an output whose id an input has too is listed by its key.
    pub fn av_applied(&self) -> Vec<(String, f64, f64)> {
        let f = self.config.format;
        let mut v: Vec<(String, f64, f64)> = Vec::new();
        for s in self.shared.inputs() {
            let a = lock(&s.av_applied).applied(f.rate_n, f.rate_d);
            v.push((s.id.clone(), a.video_ms, a.audio_ms));
        }
        let n_in = v.len();
        for s in self.shared.outputs() {
            let a = lock(&s.av_applied).applied(f.rate_n, f.rate_d);
            // NDI_INPUTS / NDI_OUTPUTS: an output may share an input's id.
            let id = if v[..n_in].iter().any(|e| e.0 == s.id) {
                s.key.clone()
            } else {
                s.id.clone()
            };
            v.push((id, a.video_ms, a.audio_ms));
        }
        v
    }

    fn save(&self) {
        let Some(seed) = &self.config.channels_seed else {
            return;
        };
        let saved = Saved {
            seed: seed.clone(),
            channels: self.specs().iter().map(ChannelSpec::to_json).collect(),
        };
        let tmp = self.saved_path.with_extension("json.tmp");
        let r = std::fs::write(&tmp, serde_json::to_vec_pretty(&saved).unwrap_or_default())
            .and_then(|_| std::fs::rename(&tmp, &self.saved_path));
        if let Err(e) = r {
            tracing::error!("saving {}: {e}", self.saved_path.display());
        }
    }
}

/// A channel body plus `state` (the input's or output's state, e.g. `ok`,
/// `no_source`, `connecting`, `idle`) and `error`.
fn with_status(c: ChannelSpec, state: &str, error: Option<String>) -> Value {
    let mut v = c.to_json();
    if let Some(o) = v.as_object_mut() {
        o.insert("state".into(), json!(state));
        o.insert("error".into(), json!(error));
    }
    v
}

fn reindex_inputs(list: &[Arc<InputSlot>]) {
    for (i, s) in list.iter().enumerate() {
        lock(&s.status).index = i + 1;
    }
}

fn reindex_outputs(list: &[Arc<OutputSlot>]) {
    for (i, s) in list.iter().enumerate() {
        lock(&s.status).index = i + 1;
    }
}

/// Thread names are at most 15 bytes on Linux (`in-cam-ndi`, ...).
fn thread_name(key: &str) -> String {
    key.chars().take(15).collect()
}
