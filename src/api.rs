//! Web UI, JSON API, health and Prometheus metrics on `WEB_PORT`.
//!
//! - `GET /` the status page; `GET /api/status` everything as JSON
//! - `GET /api/sources` NDI sources the finder knows (`[{name, url}]`)
//! - `PUT /api/inputs/{n}` `{"source": "HOST (Name)" | "ndi://ip:port" | ""}`
//! - `GET|POST /api/v1/channels`, `GET|PUT|DELETE /api/v1/channels/{id}`:
//!   NDI inputs and outputs as channels (`crate::channel`); changes need
//!   `NDI_CHANNELS_JSON` mode (else 409)
//! - `GET /api/v1/av`, `PUT /api/v1/av/{id}` `{"video_delay_ms", "audio_delay_ms"}`:
//!   A/V delays per channel (`crate::av`; the stack's A/V sync contract v1),
//!   applied live; 404 unknown channel, 422 invalid or too deep
//! - `GET /livez`, `/readyz`, `/metrics`
//!
//! Unauthenticated, like the other mxl-stack functions: keep it on a
//! protected network (the test VM puts Caddy with basic auth in front).

use std::sync::Arc;
use std::time::Instant;

use axum::extract::{Path, State};
use axum::http::{header, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, put};
use axum::{Json, Router};
use serde_json::json;

use crate::channels::{ChannelError, Channels};
use crate::config::Config;
use crate::ndi::NdiApi;
use crate::state::{lock, InputStatus, Shared};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
const UI: &str = include_str!(env!("NDI_UI_HTML"));

#[derive(Clone)]
pub struct App {
    pub config: Arc<Config>,
    pub shared: Arc<Shared>,
    pub ndi: NdiApi,
    pub node: mxl_nmos::Node,
    pub started: Instant,
    pub channels: Arc<Channels>,
}

pub fn router(app: App) -> Router {
    Router::new()
        .route("/", get(|| async { Html(UI) }))
        .route("/api/status", get(status))
        .route("/api/sources", get(sources))
        .route("/api/v1/discovered", get(discovered))
        .route("/api/inputs/{n}", put(set_input))
        .route("/api/v1/channels", get(channels_list).post(channel_create))
        .route(
            "/api/v1/channels/{id}",
            get(channel_get).put(channel_update).delete(channel_delete),
        )
        .route("/api/v1/av", get(av_list))
        .route("/api/v1/av/{id}", put(av_set))
        .route("/livez", get(|| async { "ok" }))
        .route("/readyz", get(|| async { "ok" }))
        .route("/metrics", get(metrics))
        .with_state(app)
}

async fn status(State(app): State<App>) -> Json<serde_json::Value> {
    let inputs: Vec<_> = app
        .shared
        .inputs()
        .iter()
        .map(|s| lock(&s.status).clone())
        .collect();
    let outputs: Vec<_> = app
        .shared
        .outputs()
        .iter()
        .map(|s| lock(&s.status).clone())
        .collect();
    let (cpu, threads) = lock(&app.shared.cpu).clone();
    let c = &app.config;
    Json(json!({
        "version": VERSION,
        "uptime_s": app.started.elapsed().as_secs(),
        "format": c.format.name(),
        "label": c.nmos_label,
        "ndi": {"version": app.ndi.version, "runtime": app.ndi.path},
        "nmos": {"node_id": app.node.node_id(), "registered": app.node.is_registered(), "port": c.nmos_port},
        "output_domain": {"id": c.output_domain_id, "path": c.output_domain_dir},
        "channel_api": app.channels.dynamic(),
        "settings": {
            "in_loss": c.in_loss, "in_hold_ms": c.in_hold.as_millis() as u64,
            "in_delay_ms": c.in_delay_ns / 1_000_000, "in_margin_ms": c.in_margin_ns / 1_000_000, "in_scale": c.in_scale,
            "in_sync": c.in_sync, "in_color": c.in_color, "in_bandwidth": c.in_bandwidth,
            "out_pixel": c.out_pixel,
            "out_read_offset_grains": c.out_read_offset, "audio_channels": c.audio_channels,
            "output_audio_flows": c.out_audio_flows, "output_audio_channels": c.out_audio_channels,
            "discovery_server": c.ndi_discovery_server, "extra_ips": c.ndi_extra_ips, "groups": c.ndi_groups,
        },
        "cpu_percent": cpu,
        "threads": threads,
        "inputs": inputs,
        "outputs": outputs,
        "discovered": app.shared.discovered.get().map(|d| d.list()),
    }))
}

/// The discovered sources (`NDI_DISCOVERED`): `{enabled, sources: [...]}`.
async fn discovered(State(app): State<App>) -> Json<serde_json::Value> {
    Json(match app.shared.discovered.get() {
        Some(d) => json!({"enabled": true, "sources": d.list()}),
        None => json!({"enabled": false, "sources": []}),
    })
}

async fn sources(State(app): State<App>) -> Json<serde_json::Value> {
    let ndi = app.ndi.clone();
    let list = tokio::task::spawn_blocking(move || ndi.sources())
        .await
        .unwrap_or_default();
    Json(serde_json::Value::Array(
        list.into_iter()
            .map(|(name, url)| json!({"name": name, "url": url}))
            .collect(),
    ))
}

#[derive(serde::Deserialize)]
struct SetInput {
    source: String,
}

async fn set_input(
    State(app): State<App>,
    Path(n): Path<usize>,
    Json(body): Json<SetInput>,
) -> Response {
    let source = body.source.trim().to_string();
    let ch = app.channels.clone();
    let src = source.clone();
    match tokio::task::spawn_blocking(move || ch.set_input_source(n, &src)).await {
        Ok(Ok(())) => Json(json!({"input": n, "source": source})).into_response(),
        Ok(Err(e)) => channel_error(e),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

fn channel_error(e: ChannelError) -> Response {
    let code = StatusCode::from_u16(e.0).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (code, Json(json!({"error": e.1}))).into_response()
}

/// Runs a channel change off the async runtime (it may join a thread).
async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, ChannelError> + Send + 'static,
) -> Result<T, ChannelError> {
    tokio::task::spawn_blocking(f)
        .await
        .unwrap_or_else(|e| Err(ChannelError(500, e.to_string())))
}

async fn channels_list(State(app): State<App>) -> Json<serde_json::Value> {
    Json(serde_json::Value::Array(app.channels.list()))
}

async fn channel_get(State(app): State<App>, Path(id): Path<String>) -> Response {
    match app.channels.get(&id) {
        Some(c) => Json(c).into_response(),
        None => channel_error(ChannelError(404, format!("no channel {id:?}"))),
    }
}

async fn channel_create(State(app): State<App>, Json(body): Json<serde_json::Value>) -> Response {
    let ch = app.channels.clone();
    match blocking(move || ch.create(&body)).await {
        Ok(c) => (StatusCode::CREATED, Json(c)).into_response(),
        Err(e) => channel_error(e),
    }
}

async fn channel_update(
    State(app): State<App>,
    Path(id): Path<String>,
    Json(body): Json<serde_json::Value>,
) -> Response {
    let ch = app.channels.clone();
    match blocking(move || ch.update(&id, &body)).await {
        Ok(c) => Json(c).into_response(),
        Err(e) => channel_error(e),
    }
}

async fn channel_delete(State(app): State<App>, Path(id): Path<String>) -> Response {
    let ch = app.channels.clone();
    match blocking(move || ch.delete(&id)).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => channel_error(e),
    }
}

async fn av_list(State(app): State<App>) -> Json<serde_json::Value> {
    Json(app.channels.av_list())
}

async fn av_set(
    State(app): State<App>,
    Path(id): Path<String>,
    body: Result<Json<serde_json::Value>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let Ok(Json(body)) = body else {
        return channel_error(ChannelError(
            422,
            "a JSON object {video_delay_ms, audio_delay_ms}".into(),
        ));
    };
    let ch = app.channels.clone();
    match blocking(move || ch.set_av(&id, &body)).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => channel_error(e),
    }
}

async fn metrics(State(app): State<App>) -> Response {
    use std::fmt::Write;
    let mut m = String::new();
    let (cpu, _) = lock(&app.shared.cpu).clone();
    let _ = writeln!(
        m,
        "# TYPE lm_mxl_ndi_cpu_percent gauge\nlm_mxl_ndi_cpu_percent {cpu:.1}"
    );
    let mut ins: Vec<(String, InputStatus)> = app
        .shared
        .inputs()
        .iter()
        .map(|s| {
            let st = lock(&s.status).clone();
            (format!("input=\"{}\",id=\"{}\"", st.index, st.id), st)
        })
        .collect();
    if let Some(d) = app.shared.discovered.get() {
        ins.extend(d.running().into_iter().map(|st| {
            (
                format!(
                    "input=\"discovered\",id=\"{}\",source=\"{}\"",
                    st.id,
                    st.source.replace('\\', "\\\\").replace('"', "\\\"")
                ),
                st,
            )
        }));
    }
    let _ = writeln!(
        m,
        "# TYPE lm_mxl_ndi_discovered_running gauge\nlm_mxl_ndi_discovered_running {}",
        app.shared
            .discovered
            .get()
            .map(|d| d.running().len())
            .unwrap_or(0)
    );
    for (l, st) in ins {
        for (k, v) in [
            ("frames_received_total", st.frames_received as f64),
            ("grains_written_total", st.grains_written as f64),
            ("dropped_total", st.dropped as f64),
            ("repeated_total", st.repeated as f64),
            ("black_total", st.black as f64),
            ("resyncs_total", st.resyncs as f64),
            ("audio_resyncs_total", st.audio_resyncs as f64),
            ("fps_in", st.fps_in),
            ("ndi_dropped_video_total", st.ndi_dropped_video as f64),
            ("capture_ms", st.capture_ms),
            ("latency_ms", st.latency_ms.unwrap_or(f64::NAN)),
            ("transit_ms", st.transit_ms.unwrap_or(f64::NAN)),
            ("ts_jitter_ms", st.ts_jitter_ms.unwrap_or(f64::NAN)),
        ] {
            let _ = writeln!(m, "lm_mxl_ndi_in_{k}{{{l}}} {v}");
        }
    }
    for s in app.shared.outputs() {
        let st = lock(&s.status).clone();
        let l = format!("output=\"{}\",id=\"{}\"", st.index, st.id);
        for (k, v) in [
            ("frames_sent_total", st.frames_sent as f64),
            ("late_total", st.late as f64),
            ("held_total", st.held as f64),
            ("black_total", st.black as f64),
            ("skipped_total", st.skipped as f64),
            ("audio_gaps_total", st.audio_gaps as f64),
            ("connections", st.connections as f64),
            ("fps", st.fps),
            ("send_ms", st.send_ms),
        ] {
            let _ = writeln!(m, "lm_mxl_ndi_out_{k}{{{l}}} {v}");
        }
    }
    let av = app.channels.av_applied();
    let _ = writeln!(m, "# TYPE lm_mxl_ndi_av_delay_ms gauge");
    for (channel, v, a) in av {
        let c = channel.replace('\\', "\\\\").replace('"', "\\\"");
        let _ = writeln!(
            m,
            "lm_mxl_ndi_av_delay_ms{{channel=\"{c}\",essence=\"video\"}} {v}"
        );
        let _ = writeln!(
            m,
            "lm_mxl_ndi_av_delay_ms{{channel=\"{c}\",essence=\"audio\"}} {a}"
        );
    }
    ([(header::CONTENT_TYPE, "text/plain; version=0.0.4")], m).into_response()
}

/// Sample CPU once a second: the process, and each thread by name (`in-1`,
/// `out-1`, and the NDI SDK's own threads), in % of one core.
pub fn spawn_cpu_sampler(shared: Arc<Shared>) {
    std::thread::Builder::new()
        .name("cpu".into())
        .spawn(move || {
            let tick = unsafe { libc::sysconf(libc::_SC_CLK_TCK) }.max(1) as f64;
            let read = |p: &std::path::Path| -> Option<(String, u64)> {
                let s = std::fs::read_to_string(p.join("stat")).ok()?;
                let (l, r) = (s.find('(')?, s.rfind(')')?);
                let name = s[l + 1..r].to_string();
                let f: Vec<&str> = s[r + 2..].split(' ').collect();
                Some((
                    name,
                    f.get(11)?.parse::<u64>().ok()? + f.get(12)?.parse::<u64>().ok()?,
                ))
            };
            let mut prev: std::collections::HashMap<String, u64> = Default::default();
            let mut prev_total = None;
            let mut last = Instant::now();
            while !shared.stopping() {
                std::thread::sleep(std::time::Duration::from_secs(1));
                let dt = last.elapsed().as_secs_f64();
                last = Instant::now();
                let total = read(std::path::Path::new("/proc/self")).map(|(_, t)| t);
                let mut now: std::collections::HashMap<String, u64> = Default::default();
                let mut by_name: std::collections::BTreeMap<String, f64> = Default::default();
                if let Ok(dir) = std::fs::read_dir("/proc/self/task") {
                    for e in dir.flatten() {
                        if let Some((name, t)) = read(&e.path()) {
                            let tid = e.file_name().to_string_lossy().into_owned();
                            if let Some(p) = prev.get(&tid) {
                                *by_name.entry(name).or_default() +=
                                    (t.saturating_sub(*p)) as f64 / tick / dt * 100.0;
                            }
                            now.insert(tid, t);
                        }
                    }
                }
                prev = now;
                let cpu = match (total, prev_total) {
                    (Some(t), Some(p)) => (t - p) as f64 / tick / dt * 100.0,
                    _ => 0.0,
                };
                prev_total = total;
                let mut threads: Vec<(String, f64)> =
                    by_name.into_iter().filter(|(_, v)| *v >= 0.5).collect();
                threads.sort_by(|a, b| b.1.total_cmp(&a.1));
                *lock(&shared.cpu) = (cpu, threads);
            }
        })
        .expect("cpu thread");
}
