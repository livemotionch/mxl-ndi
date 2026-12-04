//! Discovered sources (`NDI_DISCOVERED=true`): every NDI source discovery
//! finds gets a video and an audio Sender in NMOS, **off** (IS-05
//! `master_enable: false`) and with no MXL flow. A controller that routes
//! one enables its Sender (the livemixer orchestrator does so before it
//! connects a receiver); only then does the bridge make the flows, connect
//! to the source and convert it. When no Sender of it is enabled any more,
//! it keeps running for `NDI_DISCOVERED_LINGER_S` (a quick re-take does not
//! reconnect), then stops and lets MXL delete its flows.
//!
//! - Keys: `src-<12 hex>` from the NDI name, so a source keeps its NMOS ids
//!   (and a controller's patches) when it goes away and comes back, and
//!   across restarts.
//! - Tags on the Senders: `urn:x-livemotion:source` (the full NDI name, the
//!   key a controller groups by), `…:source-name` (the name in brackets),
//!   `…:source-host` (the machine), `…:offline` while discovery lost it.
//! - A source discovery no longer lists for `NDI_DISCOVERED_GRACE_S` is
//!   removed, **unless a Sender of it is enabled**: then it stays, tagged
//!   offline, and its input writes black and silence (as any input whose
//!   source is gone) and reconnects by itself when the source is back. So a
//!   controller's selection survives a source that is switched off.
//! - The names of the enabled ones are saved (`NDI_STATE_DIR/discovered.json`)
//!   and registered again at start, before the saved IS-05 connections are
//!   restored, so they come back enabled after a restart even before
//!   discovery has found them.
//! - `NDI_DISCOVERED_EXCLUDE` (`*` globs on the full name) leaves sources
//!   out; the bridge's own outputs are always left out. At most
//!   `NDI_DISCOVERED_MAX` are registered and `NDI_DISCOVERED_RUNNING_MAX`
//!   received at once (an activation beyond that is refused).

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::config::Config;
use crate::input::Input;
use crate::mxlio::{self, Api};
use crate::ndi::NdiApi;
use crate::nmos;
use crate::state::{lock, InputSlot, InputStatus, Shared};

const PREFIX: &str = "src-";

/// The key of discovered source `name`: `src-<12 hex>`.
pub fn key(name: &str) -> String {
    let id = mxl_nmos::ids::derive_id("lm-mxl-ndi/discovered", name)
        .simple()
        .to_string();
    format!("{PREFIX}{}", &id[..12])
}

/// Whether an NMOS resource key (`src-…-video`) belongs to a discovered source.
pub fn is_key(k: &str) -> bool {
    k.starts_with(PREFIX)
}

/// `HOST (Name)` → (`HOST`, `Name`); a name without brackets has no host.
pub fn split_name(name: &str) -> (&str, &str) {
    match (name.find(" ("), name.ends_with(')')) {
        (Some(i), true) if i > 0 => (&name[..i], &name[i + 2..name.len() - 1]),
        _ => ("", name),
    }
}

/// `*` glob, case-insensitive.
pub fn glob(pattern: &str, text: &str) -> bool {
    let (p, t) = (pattern.to_lowercase(), text.to_lowercase());
    let parts: Vec<&str> = p.split('*').collect();
    if parts.len() == 1 {
        return p == t;
    }
    let mut rest = t.as_str();
    for (i, part) in parts.iter().enumerate() {
        if i == 0 {
            match rest.strip_prefix(part) {
                Some(r) => rest = r,
                None => return false,
            }
        } else if i == parts.len() - 1 {
            return rest.ends_with(part);
        } else {
            match rest.find(part) {
                Some(at) => rest = &rest[at + part.len()..],
                None => return false,
            }
        }
    }
    true
}

struct Running {
    slot: Arc<InputSlot>,
    thread: JoinHandle<()>,
}

struct Entry {
    name: String,
    /// Last listed by discovery (or registered)
    seen: Instant,
    /// Listed now (else tagged offline)
    online: bool,
    video: bool,
    audio: bool,
    /// Both Senders off since
    off_since: Option<Instant>,
    run: Option<Running>,
}

impl Entry {
    fn enabled(&self) -> bool {
        self.video || self.audio
    }
}

/// What a tick decided, done after it.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Plan {
    /// New names to register
    pub add: Vec<String>,
    /// Keys back in the list (offline tag off)
    pub online: Vec<String>,
    /// Keys gone but enabled (offline tag on)
    pub offline: Vec<String>,
    /// Keys gone and off: removed
    pub remove: Vec<String>,
    /// Keys off for the linger time: stop receiving
    pub stop: Vec<String>,
}

pub struct Discovered {
    api: Api,
    ndi: NdiApi,
    config: Arc<Config>,
    shared: Arc<Shared>,
    node: mxl_nmos::Node,
    entries: Mutex<BTreeMap<String, Entry>>,
    path: PathBuf,
    warned_max: std::sync::atomic::AtomicBool,
}

impl Discovered {
    pub fn new(
        api: Api,
        ndi: NdiApi,
        config: Arc<Config>,
        shared: Arc<Shared>,
        node: mxl_nmos::Node,
    ) -> Arc<Discovered> {
        let path = config.state_dir.join("discovered.json");
        Arc::new(Discovered {
            api,
            ndi,
            config,
            shared,
            node,
            entries: Mutex::new(BTreeMap::new()),
            path,
            warned_max: std::sync::atomic::AtomicBool::new(false),
        })
    }

    /// Registers the sources that were enabled at the last run (call before
    /// the saved IS-05 connections are restored).
    pub fn load_saved(&self) {
        let names: Vec<String> = std::fs::read(&self.path)
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .and_then(|v| v.get("enabled").cloned())
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default();
        let mut entries = lock(&self.entries);
        for name in names {
            let k = key(&name);
            if entries.contains_key(&k) {
                continue;
            }
            match nmos::add_discovered(&self.node, &self.config, &k, &name, false) {
                Ok(()) => {
                    tracing::info!("{k}: {name:?} registered again (enabled at the last run)");
                    entries.insert(k, new_entry(name));
                }
                Err(e) => tracing::warn!("{k}: {name:?}: {e}"),
            }
        }
    }

    /// Starts the discovery thread.
    pub fn spawn(self: &Arc<Self>) -> std::io::Result<JoinHandle<()>> {
        let me = self.clone();
        std::thread::Builder::new()
            .name("discovery".into())
            .spawn(move || {
                while !me.shared.stopping() {
                    me.tick();
                    let until = Instant::now() + me.config.discovered.interval;
                    while Instant::now() < until && !me.shared.stopping() {
                        std::thread::sleep(Duration::from_millis(100));
                    }
                }
            })
    }

    /// The names to offer now: discovery's list without the excluded ones
    /// and the bridge's own outputs.
    fn listed(&self) -> BTreeSet<String> {
        let own: BTreeSet<String> = self
            .shared
            .outputs()
            .iter()
            .map(|o| lock(&o.status).address.clone())
            .filter(|a| !a.is_empty())
            .collect();
        self.ndi
            .sources()
            .into_iter()
            .map(|(name, _)| name)
            .filter(|n| !own.contains(n))
            .filter(|n| !self.config.discovered.exclude.iter().any(|p| glob(p, n)))
            .collect()
    }

    /// One round: read the list, register, tag, remove, stop.
    pub fn tick(&self) {
        let listed = self.listed();
        let now = Instant::now();
        let mut entries = lock(&self.entries);
        let view: Vec<EntryView> = entries
            .iter()
            .map(|(k, e)| EntryView {
                key: k.clone(),
                name: e.name.clone(),
                since_seen: now.saturating_duration_since(e.seen),
                online: e.online,
                enabled: e.enabled(),
                running: e.run.is_some(),
                off_for: e.off_since.map(|t| now.saturating_duration_since(t)),
            })
            .collect();
        let plan = plan(&view, &listed, &self.config.discovered);
        for k in entries.values_mut().filter(|e| listed.contains(&e.name)) {
            k.seen = now;
        }
        for name in &plan.add {
            if entries.len() >= self.config.discovered.max {
                if !self.warned_max.swap(true, Ordering::Relaxed) {
                    tracing::warn!(
                        "NDI_DISCOVERED_MAX ({}) reached: further sources are not offered",
                        self.config.discovered.max
                    );
                }
                break;
            }
            let k = key(name);
            match nmos::add_discovered(&self.node, &self.config, &k, name, false) {
                Ok(()) => {
                    tracing::info!("{k}: discovered {name:?}");
                    entries.insert(k, new_entry(name.clone()));
                }
                Err(e) => tracing::warn!("{k}: {name:?}: {e}"),
            }
        }
        for (keys, offline) in [(&plan.online, false), (&plan.offline, true)] {
            for k in keys {
                let Some(e) = entries.get_mut(k) else {
                    continue;
                };
                e.online = !offline;
                if let Err(err) =
                    nmos::add_discovered(&self.node, &self.config, k, &e.name, offline)
                {
                    tracing::warn!("{k}: {err}");
                }
                tracing::info!(
                    "{k}: {:?} {}",
                    e.name,
                    if offline {
                        "is gone; kept (enabled), offline"
                    } else {
                        "is back"
                    }
                );
            }
        }
        for k in &plan.stop {
            if let Some(e) = entries.get_mut(k) {
                if let Some(r) = e.run.take() {
                    tracing::info!("{k}: {:?} stopped (no Sender enabled)", e.name);
                    self.stop_running(r);
                }
            }
        }
        for k in &plan.remove {
            if let Some(mut e) = entries.remove(k) {
                if let Some(r) = e.run.take() {
                    self.stop_running(r);
                }
                nmos::remove_input(&self.node, k);
                tracing::info!("{k}: {:?} removed (gone from discovery)", e.name);
            }
        }
    }

    /// An IS-05 activation of a discovered source's Sender (`src-…-video` /
    /// `-audio`): enabled starts receiving it, disabled lets it stop after
    /// the linger time.
    pub fn activate(&self, a: &mxl_nmos::Activation) -> Result<(), String> {
        let (base, video) = match (a.key.strip_suffix("-video"), a.key.strip_suffix("-audio")) {
            (Some(b), _) => (b, true),
            (_, Some(b)) => (b, false),
            _ => return Err(format!("unknown sender {}", a.key)),
        };
        let mut entries = lock(&self.entries);
        let running = entries.values().filter(|e| e.run.is_some()).count();
        let e = entries
            .get_mut(base)
            .ok_or_else(|| format!("unknown source {base}"))?;
        let was = e.enabled();
        if a.master_enable && e.run.is_none() {
            if running >= self.config.discovered.max_running {
                return Err(format!(
                    "{} discovered sources are received already (NDI_DISCOVERED_RUNNING_MAX)",
                    running
                ));
            }
            let slot = InputSlot::discovered(base, &e.name);
            let input = Input::new(
                &self.api,
                &self.ndi,
                &self.config.output_domain_dir,
                self.config.clone(),
                self.shared.clone(),
                slot.clone(),
            )?;
            let thread = std::thread::Builder::new()
                .name(base.chars().take(15).collect())
                .spawn(move || input.run())
                .map_err(|e| e.to_string())?;
            tracing::info!("{base}: receiving {:?} ({:?})", e.name, a.cause);
            e.run = Some(Running { slot, thread });
        }
        if video {
            e.video = a.master_enable;
        } else {
            e.audio = a.master_enable;
        }
        if e.enabled() {
            e.off_since = None;
        } else if e.off_since.is_none() {
            e.off_since = Some(Instant::now());
        }
        if was != e.enabled() {
            tracing::info!(
                "{base}: {:?} {}",
                e.name,
                if e.enabled() { "enabled" } else { "disabled" }
            );
            self.save(&entries);
        }
        Ok(())
    }

    fn stop_running(&self, r: Running) {
        r.slot.stop.store(true, Ordering::Relaxed);
        let _ = r.thread.join();
        // Its writers are gone: let MXL delete the flows (unless a reader
        // still holds them).
        if let Ok(i) = mxlio::Instance::new(&self.api, &self.config.output_domain_dir) {
            if let Err(e) = i.garbage_collect() {
                tracing::debug!("MXL garbage collection: {e}");
            }
        }
    }

    fn save(&self, entries: &BTreeMap<String, Entry>) {
        let names: Vec<&str> = entries
            .values()
            .filter(|e| e.enabled())
            .map(|e| e.name.as_str())
            .collect();
        let tmp = self.path.with_extension("json.tmp");
        let r = std::fs::write(
            &tmp,
            serde_json::to_vec_pretty(&json!({"enabled": names})).unwrap_or_default(),
        )
        .and_then(|_| std::fs::rename(&tmp, &self.path));
        if let Err(e) = r {
            tracing::error!("saving {}: {e}", self.path.display());
        }
    }

    /// Every discovered source with its state (`/api/status`, `/api/v1/discovered`).
    pub fn list(&self) -> Vec<Value> {
        let entries = lock(&self.entries);
        entries
            .iter()
            .map(|(k, e)| {
                let (host, short) = split_name(&e.name);
                json!({
                    "key": k,
                    "name": e.name,
                    "host": host,
                    "short_name": short,
                    "online": e.online,
                    "enabled": e.enabled(),
                    "running": e.run.is_some(),
                    "input": e.run.as_ref().map(|r| lock(&r.slot.status).clone()),
                })
            })
            .collect()
    }

    /// The inputs of the sources being received (metrics).
    pub fn running(&self) -> Vec<InputStatus> {
        lock(&self.entries)
            .values()
            .filter_map(|e| e.run.as_ref().map(|r| lock(&r.slot.status).clone()))
            .collect()
    }

    /// Joins the input threads (shutdown; `Shared::stop` is set).
    pub fn join_all(&self) {
        let runs: Vec<Running> = lock(&self.entries)
            .values_mut()
            .filter_map(|e| e.run.take())
            .collect();
        for r in runs {
            let _ = r.thread.join();
        }
    }
}

fn new_entry(name: String) -> Entry {
    Entry {
        name,
        seen: Instant::now(),
        online: true,
        video: false,
        audio: false,
        off_since: None,
        run: None,
    }
}

/// What [`plan`] knows of an entry.
#[derive(Debug, Clone)]
pub struct EntryView {
    pub key: String,
    pub name: String,
    pub since_seen: Duration,
    pub online: bool,
    pub enabled: bool,
    pub running: bool,
    pub off_for: Option<Duration>,
}

/// The decisions of one tick, pure.
pub fn plan(
    entries: &[EntryView],
    listed: &BTreeSet<String>,
    s: &crate::config::Discovered,
) -> Plan {
    let mut p = Plan::default();
    let known: BTreeSet<&str> = entries.iter().map(|e| e.name.as_str()).collect();
    p.add = listed
        .iter()
        .filter(|n| !known.contains(n.as_str()))
        .cloned()
        .collect();
    for e in entries {
        let here = listed.contains(&e.name);
        let gone = !here && e.since_seen >= s.grace;
        if here && !e.online {
            p.online.push(e.key.clone());
        }
        if gone && !e.enabled && !(e.running && e.off_for.is_some_and(|d| d < s.linger)) {
            p.remove.push(e.key.clone());
            continue;
        }
        if gone && e.enabled && e.online {
            p.offline.push(e.key.clone());
        }
        if e.running && !e.enabled && e.off_for.is_some_and(|d| d >= s.linger) {
            p.stop.push(e.key.clone());
        }
    }
    p
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view(
        name: &str,
        since_seen: u64,
        online: bool,
        enabled: bool,
        running: bool,
        off_for: Option<u64>,
    ) -> EntryView {
        EntryView {
            key: key(name),
            name: name.into(),
            since_seen: Duration::from_secs(since_seen),
            online,
            enabled,
            running,
            off_for: off_for.map(Duration::from_secs),
        }
    }

    fn listed(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn keys_and_names() {
        assert_eq!(key("CAM (1)"), key("CAM (1)"));
        assert_ne!(key("CAM (1)"), key("CAM (2)"));
        assert!(is_key(&format!("{}-video", key("A (B)"))));
        assert_eq!(key("A (B)").len(), 16);
        assert_eq!(
            split_name("STUDIO-PC (Camera 1)"),
            ("STUDIO-PC", "Camera 1")
        );
        assert_eq!(split_name("HOST (A (B))"), ("HOST", "A (B)"));
        assert_eq!(split_name("plain"), ("", "plain"));
        assert!(glob("*(NDI Out*", "HOST (NDI Out 1)"));
        assert!(glob("host*", "HOST (x)"));
        assert!(!glob("other*", "HOST (x)"));
    }

    #[test]
    fn new_sources_are_added_and_vanished_ones_removed_after_the_grace() {
        let s = crate::config::Discovered::default();
        let e = [
            view("A (1)", 5, true, false, false, None),
            view("B (1)", 31, true, false, false, None),
        ];
        let p = plan(&e, &listed(&["C (1)"]), &s);
        assert_eq!(p.add, vec!["C (1)".to_string()]);
        assert_eq!(p.remove, vec![key("B (1)")]);
        assert!(p.offline.is_empty() && p.stop.is_empty());
    }

    #[test]
    fn an_enabled_source_stays_offline_and_comes_back() {
        let s = crate::config::Discovered::default();
        let p = plan(
            &[view("A (1)", 60, true, true, true, None)],
            &listed(&[]),
            &s,
        );
        assert_eq!((p.offline.len(), p.remove.len(), p.stop.len()), (1, 0, 0));
        // Already offline: nothing more to do.
        let p = plan(
            &[view("A (1)", 60, false, true, true, None)],
            &listed(&[]),
            &s,
        );
        assert_eq!(p, Plan::default());
        let p = plan(
            &[view("A (1)", 0, false, true, true, None)],
            &listed(&["A (1)"]),
            &s,
        );
        assert_eq!(p.online, vec![key("A (1)")]);
    }

    #[test]
    fn disabled_sources_linger_then_stop() {
        let s = crate::config::Discovered::default();
        let p = plan(
            &[view("A (1)", 0, true, false, true, Some(3))],
            &listed(&["A (1)"]),
            &s,
        );
        assert_eq!(p, Plan::default());
        let p = plan(
            &[view("A (1)", 0, true, false, true, Some(10))],
            &listed(&["A (1)"]),
            &s,
        );
        assert_eq!(p.stop, vec![key("A (1)")]);
        // Gone and disabled: removed once the linger is over.
        let p = plan(
            &[view("A (1)", 60, false, false, true, Some(3))],
            &listed(&[]),
            &s,
        );
        assert!(p.remove.is_empty());
        let p = plan(
            &[view("A (1)", 60, false, false, true, Some(11))],
            &listed(&[]),
            &s,
        );
        assert_eq!(p.remove, vec![key("A (1)")]);
    }
}
