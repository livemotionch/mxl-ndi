//! The NMOS node (IS-04, IS-05 with the MXL transport, BCP-007-03) on
//! LeeO86's `mxl-nmos`, laid out like mxl-decklink's: one Device; each NDI
//! input is a video and an audio Sender (its MXL flows); each NDI output is
//! a video and an audio Receiver (the MXL flows it sends). Their BCP-002-01
//! group hint is `<label>:Video` / `<label>:Audio`: one group per input or
//! output, which a controller (livemixer) turns into one Source per input.
//!
//! Output audio (lm-mxl-stack `docs/output-audio-contract.md`): each output
//! has `OUTPUT_AUDIO_FLOWS` audio Receivers (the first as before, `<label>
//! Audio`; then `<label> Audio 2` … with the tag `urn:x-livemotion:audio-flow`),
//! one IS-08 input per Receiver (`<output>-audio-<n>`, 64 channels) and one
//! IS-08 output (`<output>`, `OUTPUT_AUDIO_CHANNELS` channels) routing them;
//! `<output>` is the output's key (`out-<id>`) with characters outside
//! `[A-Za-z0-9_-]` as `_`. The map is saved in `channel_map.json` next to the
//! IS-05 connections.

use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use mxl_nmos::{
    media_types, ActiveConnection, ChannelMap, ChannelMapInput, ChannelMapOutput, Component,
    Device, Flow, Format, MxlDomain, Node, NodeImplementation, Rational, Receiver, ReceiverCaps,
    ResourceType, Role, Sender, Source, StagedConnection, Tags,
};
use serde_json::json;
use uuid::Uuid;

use crate::audiomix;
use crate::config::Config;
use crate::mxlio::domain;
use crate::reader::Route;
use crate::state::{lock, InputSlot, OutputSlot, Shared};
use crate::{input, output};

pub const DEVICE: &str = "ndi";

fn video_receiver(key: &str, label: &str, group: &str) -> Receiver {
    let types = vec![media_types::VIDEO_V210.to_string()];
    let mut r = Receiver::mxl(key, DEVICE, Format::Video, types.clone());
    r.description = format!("{label}: MXL video sent as an NDI source");
    r.label = label.to_string();
    r.caps = ReceiverCaps {
        media_types: types,
        constraint_sets: vec![json!({
            "urn:x-nmos:cap:format:frame_width": {"minimum": 2, "maximum": 3840},
            "urn:x-nmos:cap:format:frame_height": {"minimum": 2, "maximum": 2160},
            "urn:x-nmos:cap:format:interlace_mode": {"enum": ["progressive"]},
        })],
        version: None,
    };
    mxl_nmos::add_group_hint(&mut r.tags, group, "Video");
    r
}

fn audio_receiver(key: &str, label: &str, group: &str) -> Receiver {
    let types = vec![media_types::AUDIO_FLOAT32.to_string()];
    let mut r = Receiver::mxl(key, DEVICE, Format::Audio, types.clone());
    r.description = format!("{label}: MXL audio (float32, 48 kHz) sent with the NDI source");
    r.label = label.to_string();
    r.caps = ReceiverCaps {
        media_types: types,
        constraint_sets: vec![json!({
            "urn:x-nmos:cap:format:channel_count": {"minimum": 1, "maximum": 64},
            "urn:x-nmos:cap:format:sample_rate": {"enum": [{"numerator": 48000, "denominator": 1}]},
            "urn:x-nmos:cap:format:sample_depth": {"enum": [32]}
        })],
        version: None,
    };
    mxl_nmos::add_group_hint(&mut r.tags, group, "Audio");
    r
}

fn activate_sender(
    node: &Node,
    config: &Config,
    key: &str,
    flow_id: Uuid,
) -> Result<(), mxl_nmos::Error> {
    node.set_staged(
        Role::Sender,
        key,
        StagedConnection {
            master_enable: true,
            peer_id: None,
            mxl_domain_id: Some(config.output_domain_id).into(),
            mxl_flow_id: Some(flow_id).into(),
        },
    )?;
    node.set_active(
        Role::Sender,
        key,
        ActiveConnection {
            master_enable: true,
            peer_id: None,
            mxl_domain_id: Some(config.output_domain_id),
            mxl_flow_id: Some(flow_id),
        },
    )
}

/// Receiver keys of an output with key base `key` (`out-<id>`).
pub fn out_keys(key: &str) -> (String, String) {
    (format!("{key}-video"), format!("{key}-audio"))
}

/// The key of audio receiver `n` (1-based) of output `key`: `<key>-audio`,
/// then `<key>-audio-<n>`.
pub fn audio_key(key: &str, n: usize) -> String {
    if n <= 1 {
        format!("{key}-audio")
    } else {
        format!("{key}-audio-{n}")
    }
}

/// What a Receiver key is: an output's video, or its audio receiver (0-based).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutReceiver {
    Video,
    Audio(usize),
}

/// The output key and receiver of a Receiver key.
pub fn parse_receiver_key(key: &str) -> Option<(&str, OutReceiver)> {
    if let Some(base) = key.strip_suffix("-video") {
        return Some((base, OutReceiver::Video));
    }
    if let Some(base) = key.strip_suffix("-audio") {
        return Some((base, OutReceiver::Audio(0)));
    }
    let (base, n) = key.rsplit_once("-audio-")?;
    let n: usize = n.parse().ok().filter(|n| (2..=16).contains(n))?;
    Some((base, OutReceiver::Audio(n - 1)))
}

/// Takes an output's IS-08 map into its slot (the thread applies it at the
/// next audio block).
pub fn apply_map(slot: &OutputSlot, map: &ChannelMap, channels: usize) {
    let cm = audiomix::cm_id(&slot.key);
    let Some(routes) = map.output(&cm) else {
        return;
    };
    let new = audiomix::from_routes(&cm, routes, channels);
    let mut cur = lock(&slot.audio_map);
    if **cur != new {
        tracing::info!("{}: IS-08 map {:?}", slot.key, new);
        *cur = Arc::new(new);
        drop(cur);
        slot.revision.fetch_add(1, Ordering::AcqRel);
    }
}

/// An IS-05 activation of an output's video or audio Receiver: its route,
/// which the output thread takes at the next grain.
pub fn route_receiver(shared: &Shared, activation: &mxl_nmos::Activation) {
    let Some((base, receiver)) = parse_receiver_key(&activation.key) else {
        return;
    };
    let Some(slot) = shared.output_by_key(base) else {
        return;
    };
    let route = match (
        activation.master_enable,
        activation.domain_path.clone(),
        activation.mxl_flow_id,
    ) {
        (true, Some(domain), Some(flow)) => Some(Route { domain, flow }),
        _ => None,
    };
    tracing::info!("IS-05: {} → {:?}", activation.key, route);
    match receiver {
        OutReceiver::Video => *lock(&slot.video_route) = route,
        OutReceiver::Audio(i) => {
            if let Some(r) = lock(&slot.audio_routes).get_mut(i) {
                *r = route;
            }
        }
    }
    slot.revision.fetch_add(1, Ordering::AcqRel);
}

/// The IS-08 map callback: every output takes its map, and the map is saved
/// in `path`.
pub fn channel_map_changed(
    shared: Arc<Shared>,
    channels: usize,
    path: PathBuf,
) -> impl Fn(&ChannelMap) + Send + Sync + 'static {
    move |map| {
        for slot in shared.outputs() {
            apply_map(&slot, map, channels);
        }
        if let Err(e) = std::fs::write(&path, serde_json::to_vec_pretty(map).unwrap_or_default()) {
            tracing::error!("saving the IS-08 map failed: {e}");
        }
    }
}

/// The node with its device; inputs and outputs are added with
/// [`add_input`] / [`add_output`] (at start and through the channel API).
pub fn build(
    config: &Config,
    shared: Arc<Shared>,
    connections: PathBuf,
    channel_map: PathBuf,
) -> Result<Node, String> {
    let scan = config.scan_path.clone();
    let own = config.output_domain_dir.clone();
    let map_shared = shared.clone();
    let channels = config.out_audio_channels;
    let implementation = NodeImplementation::new(move |activation| {
        let shared = shared.clone();
        Box::pin(async move {
            if activation.role == Role::Sender {
                return match shared.discovered.get() {
                    Some(d) if crate::discovered::is_key(&activation.key) => {
                        let d = d.clone();
                        tokio::task::spawn_blocking(move || d.activate(&activation))
                            .await
                            .map_err(|e| mxl_nmos::Rejected(e.to_string()))?
                            .map_err(mxl_nmos::Rejected)
                    }
                    _ => Ok(()),
                };
            }
            route_receiver(&shared, &activation);
            Ok(())
        })
    })
    .domains(move || {
        domain::scan(&scan, &own)
            .into_iter()
            .map(|d| MxlDomain {
                id: d.id,
                label: d.label,
                path: d.path,
            })
            .collect()
    })
    .on_connections_changed(move |all| {
        if let Err(e) = std::fs::write(
            &connections,
            serde_json::to_vec_pretty(&all).unwrap_or_default(),
        ) {
            tracing::error!("saving the IS-05 connections failed: {e}");
        }
    })
    .on_channel_map(channel_map_changed(map_shared, channels, channel_map));
    let node = Node::new(config.nmos_settings()?, implementation).map_err(|e| e.to_string())?;
    node.insert_device(Device::new(DEVICE, "NDI bridge").description("MXL ⇄ NDI® (lm-mxl-ndi)"))
        .map_err(|e| e.to_string())?;
    Ok(node)
}

/// IS-04 Sources, Flows and Senders of an input (video and audio), active
/// on its MXL flows. Called again with a new label, it replaces the
/// documents (same IDs).
pub fn add_input(node: &Node, config: &Config, slot: &InputSlot) -> Result<(), String> {
    let label = lock(&slot.label).clone();
    add_senders(
        node,
        config,
        &slot.key,
        &label,
        &format!("NDI input {label}"),
        &Tags::new(),
    )?;
    activate_sender(
        node,
        config,
        &format!("{}-video", slot.key),
        input::video_flow_id(&config.seed, &slot.key),
    )
    .and_then(|_| {
        activate_sender(
            node,
            config,
            &format!("{}-audio", slot.key),
            input::audio_flow_id(&config.seed, &slot.key),
        )
    })
    .map_err(|e| e.to_string())
}

/// NMOS tags of a discovered source's Senders: the source it is (the key a
/// controller groups by), its name and host, and whether discovery lost it.
pub const TAG_SOURCE: &str = "urn:x-livemotion:source";
pub const TAG_NAME: &str = "urn:x-livemotion:source-name";
pub const TAG_HOST: &str = "urn:x-livemotion:source-host";
pub const TAG_OFFLINE: &str = "urn:x-livemotion:offline";

/// The tags of discovered source `name` (`HOST (Name)`).
pub fn discovered_tags(name: &str, offline: bool) -> Tags {
    let (host, short) = crate::discovered::split_name(name);
    let mut t = Tags::new();
    t.insert(TAG_SOURCE.into(), vec![name.to_string()]);
    t.insert(TAG_NAME.into(), vec![short.to_string()]);
    if !host.is_empty() {
        t.insert(TAG_HOST.into(), vec![host.to_string()]);
    }
    if offline {
        t.insert(TAG_OFFLINE.into(), vec!["true".into()]);
    }
    t
}

/// The Senders of a discovered source (key `src-…`), off until a controller
/// enables them (IS-05 `master_enable`): their MXL flow ids are staged, the
/// flows are only made when enabled. Called again (offline changes), it
/// replaces the documents and keeps the connection state.
pub fn add_discovered(
    node: &Node,
    config: &Config,
    key: &str,
    name: &str,
    offline: bool,
) -> Result<(), String> {
    let fresh = node.active(Role::Sender, &format!("{key}-video")).is_none();
    add_senders(
        node,
        config,
        key,
        name,
        &format!("NDI source {name}"),
        &discovered_tags(name, offline),
    )?;
    if fresh {
        for (k, flow) in [
            (
                format!("{key}-video"),
                input::video_flow_id(&config.seed, key),
            ),
            (
                format!("{key}-audio"),
                input::audio_flow_id(&config.seed, key),
            ),
        ] {
            let r = node
                .set_staged(
                    Role::Sender,
                    &k,
                    StagedConnection {
                        master_enable: false,
                        peer_id: None,
                        mxl_domain_id: Some(config.output_domain_id).into(),
                        mxl_flow_id: Some(flow).into(),
                    },
                )
                .and_then(|_| {
                    node.set_active(
                        Role::Sender,
                        &k,
                        ActiveConnection {
                            master_enable: false,
                            peer_id: None,
                            mxl_domain_id: Some(config.output_domain_id),
                            mxl_flow_id: Some(flow),
                        },
                    )
                });
            r.map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

/// A video and an audio Source, Flow and Sender with key base `key`, labels
/// `<label> Video` / `<label> Audio`, group hint `<label>:Video|Audio`, and
/// `tags` on each Sender.
fn add_senders(
    node: &Node,
    config: &Config,
    key: &str,
    label: &str,
    what: &str,
    tags: &Tags,
) -> Result<(), String> {
    let err = |e: mxl_nmos::Error| e.to_string();
    let f = &config.format;
    let (vl, al) = input::labels(label);
    // Video
    let k = format!("{key}-video");
    let mut source = Source::video(&k, DEVICE);
    source.label = vl.clone();
    source.grain_rate = Some(Rational::new(f.rate_n, f.rate_d));
    mxl_nmos::add_group_hint(&mut source.tags, label, "Video");
    node.insert_source(source).map_err(err)?;
    let mut flow = Flow::video(
        &k,
        &k,
        DEVICE,
        media_types::VIDEO_V210,
        Rational::new(f.rate_n, f.rate_d),
        f.width,
        f.height,
        Component::ycbcr_422(f.width, f.height, 10),
    );
    flow.label = vl.clone();
    mxl_nmos::add_group_hint(&mut flow.tags, label, "Video");
    node.insert_flow(flow).map_err(err)?;
    let mut sender = Sender::mxl(&k, &k, DEVICE);
    sender.label = vl.clone();
    sender.description = format!("{what}: video");
    sender.mxl_domain_id = Some(config.output_domain_id);
    sender.mxl_flow_id = Some(input::video_flow_id(&config.seed, key));
    sender.tags = tags.clone();
    mxl_nmos::add_group_hint(&mut sender.tags, label, "Video");
    node.insert_sender(sender).map_err(err)?;
    // Audio
    let k = format!("{key}-audio");
    let channels: Vec<mxl_nmos::Channel> = (0..config.audio_channels)
        .map(|c| mxl_nmos::Channel::new(format!("Ch {}", c + 1)))
        .collect();
    let mut source = Source::audio(&k, DEVICE, channels);
    source.label = al.clone();
    mxl_nmos::add_group_hint(&mut source.tags, label, "Audio");
    node.insert_source(source).map_err(err)?;
    let mut flow = Flow::audio(
        &k,
        &k,
        DEVICE,
        media_types::AUDIO_FLOAT32,
        Rational::new(48_000, 1),
        Some(32),
    );
    flow.label = al.clone();
    mxl_nmos::add_group_hint(&mut flow.tags, label, "Audio");
    node.insert_flow(flow).map_err(err)?;
    let mut sender = Sender::mxl(&k, &k, DEVICE);
    sender.label = al.clone();
    sender.description = format!("{what}: audio");
    sender.mxl_domain_id = Some(config.output_domain_id);
    sender.mxl_flow_id = Some(input::audio_flow_id(&config.seed, key));
    sender.tags = tags.clone();
    mxl_nmos::add_group_hint(&mut sender.tags, label, "Audio");
    node.insert_sender(sender).map_err(err)
}

/// Removes an input's Senders, Flows and Sources.
pub fn remove_input(node: &Node, key: &str) {
    for k in [format!("{key}-video"), format!("{key}-audio")] {
        for t in [
            ResourceType::Sender,
            ResourceType::Flow,
            ResourceType::Source,
        ] {
            let _ = node.erase(t, &k);
        }
    }
}

/// IS-05 Receivers of an output (video and `OUTPUT_AUDIO_FLOWS` audio), an
/// IS-08 input per audio Receiver and the output's IS-08 output. Called
/// again with a new label, it replaces them (same IDs, connections and map
/// kept).
pub fn add_output(node: &Node, config: &Config, slot: &OutputSlot) -> Result<(), String> {
    add_output_with(
        node,
        config.out_audio_flows,
        config.out_audio_channels,
        slot,
    )
}

/// [`add_output`] with `flows` audio Receivers and `channels` output channels.
pub fn add_output_with(
    node: &Node,
    flows: usize,
    channels: usize,
    slot: &OutputSlot,
) -> Result<(), String> {
    let err = |e: mxl_nmos::Error| e.to_string();
    let label = lock(&slot.label).clone();
    let (vl, al) = output::labels(&label);
    let (vk, _) = out_keys(&slot.key);
    node.insert_receiver(video_receiver(&vk, &vl, &label))
        .map_err(err)?;
    let first = audio_receiver(&audio_key(&slot.key, 1), &al, &label);
    let cm = audiomix::cm_id(&slot.key);
    let mut inputs = Vec::new();
    for n in 1..=flows {
        let key = audio_key(&slot.key, n);
        let mut r = first.clone();
        if n > 1 {
            r.key = key.clone();
            r.label = format!("{al} {n}");
            r.description = format!("{}: MXL audio flow {n} of the NDI source", r.label);
            r.tags
                .insert("urn:x-livemotion:audio-flow".into(), vec![n.to_string()]);
        }
        let name = r.label.clone();
        node.insert_receiver(r).map_err(err)?;
        let id = audiomix::input_id(&cm, n);
        node.insert_channel_map_input(
            ChannelMapInput::receiver(&id, &key, 64)
                .name(name)
                .description(format!("audio receiver {n} of NDI output {label}")),
        )
        .map_err(err)?;
        inputs.push(id);
    }
    node.insert_channel_map_output(
        ChannelMapOutput::new(&cm, DEVICE, channels)
            .name(label.clone())
            .description(format!("the audio channels NDI output {label} sends"))
            .routable_inputs(inputs),
    )
    .map_err(err)?;
    apply_map(slot, &node.channel_map(), channels);
    Ok(())
}

pub fn remove_output(node: &Node, key: &str) {
    node.erase_channel_map_output(&audiomix::cm_id(key));
    let (vk, _) = out_keys(key);
    let _ = node.erase(ResourceType::Receiver, &vk);
    for n in 1..=16 {
        // The IS-08 inputs go with their receivers.
        let _ = node.erase(ResourceType::Receiver, &audio_key(key, n));
    }
}

/// The IS-08 map saved at the last run.
pub fn load_channel_map(path: &std::path::Path) -> Option<ChannelMap> {
    std::fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
}

/// The saved IS-05 connections of the last run.
pub fn load_connections(path: &std::path::Path) -> Vec<mxl_nmos::SavedConnection> {
    std::fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::channel::{ChannelSpec, Direction};
    use axum::body::Body;
    use axum::http::Request;
    use serde_json::Value;
    use tower::ServiceExt;

    const FLOWS: usize = 3;
    const CHANNELS: usize = 16;
    const DOMAIN: Uuid = Uuid::from_u128(0x3310f209_9351_47c0_b9a2_14c59b6a4c23);

    struct T {
        node: Node,
        slot: Arc<OutputSlot>,
        shared: Arc<Shared>,
        dir: tempfile::TempDir,
    }

    fn spec() -> ChannelSpec {
        ChannelSpec {
            id: "1".into(),
            label: "NDI Out 1".into(),
            direction: Direction::Output,
            enabled: true,
            source: String::new(),
            name: "Out 1".into(),
            av: Default::default(),
        }
    }

    /// The node as `build` makes it (receiver routing, the IS-08 callback),
    /// with one output of `FLOWS` audio receivers and `CHANNELS` channels.
    fn node(dir: tempfile::TempDir) -> T {
        let shared = Shared::new();
        let path = dir.path().join("channel_map.json");
        let routing = shared.clone();
        let implementation = NodeImplementation::new(move |activation| {
            route_receiver(&routing, &activation);
            Box::pin(async { Ok(()) })
        })
        .domains(|| {
            vec![MxlDomain {
                id: DOMAIN,
                label: "d".into(),
                path: "/dev/shm/d".into(),
            }]
        })
        .on_channel_map(channel_map_changed(shared.clone(), CHANNELS, path));
        let mut settings = mxl_nmos::Settings::new("NDI bridge", 3335);
        settings.seed = Some("test".into());
        settings.registration = false;
        settings.host = Some("192.0.2.10".parse().unwrap());
        let node = Node::new(settings, implementation).unwrap();
        node.insert_device(Device::new(DEVICE, "NDI bridge"))
            .unwrap();
        let slot = OutputSlot::new(&spec(), FLOWS, CHANNELS);
        shared.outputs.write().unwrap().push(slot.clone());
        add_output_with(&node, FLOWS, CHANNELS, &slot).unwrap();
        T {
            node,
            slot,
            shared,
            dir,
        }
    }

    async fn call(node: &Node, method: &str, uri: &str, body: Option<Value>) -> (u16, Value) {
        let req = Request::builder()
            .method(method)
            .uri(uri)
            .header("content-type", "application/json")
            .body(body.map_or(Body::empty(), |b| Body::from(b.to_string())))
            .unwrap();
        let res = node.router().oneshot(req).await.unwrap();
        let status = res.status().as_u16();
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    fn receivers(node: &Node) -> Vec<Value> {
        node.resources()
            .into_iter()
            .filter(|d| d.get("transport").is_some() && d.get("flow_id").is_none())
            .collect()
    }

    #[test]
    fn receiver_keys() {
        assert_eq!(
            parse_receiver_key("out-1-video"),
            Some(("out-1", OutReceiver::Video))
        );
        assert_eq!(
            parse_receiver_key("out-1-audio"),
            Some(("out-1", OutReceiver::Audio(0)))
        );
        assert_eq!(
            parse_receiver_key("out-1-audio-8"),
            Some(("out-1", OutReceiver::Audio(7)))
        );
        assert_eq!(parse_receiver_key("out-1-audio-1"), None);
        assert_eq!(parse_receiver_key("out-1-audio-17"), None);
        assert_eq!(audio_key("out-1", 1), "out-1-audio");
        assert_eq!(audio_key("out-1", 2), "out-1-audio-2");
    }

    /// Contract §4, IS-04: N audio receivers per output, the first unchanged.
    #[tokio::test]
    async fn n_audio_receivers_the_first_unchanged() {
        let t = node(tempfile::tempdir().unwrap());
        let all = receivers(&t.node);
        let audio: Vec<&Value> = all
            .iter()
            .filter(|r| r["format"] == "urn:x-nmos:format:audio")
            .collect();
        assert_eq!(audio.len(), FLOWS);
        let first = audio
            .iter()
            .find(|r| r["label"] == "NDI Out 1 Audio")
            .unwrap();
        assert_eq!(
            first["id"],
            t.node
                .resource_id(ResourceType::Receiver, "out-1-audio")
                .to_string()
        );
        assert_eq!(
            first["description"],
            "NDI Out 1 Audio: MXL audio (float32, 48 kHz) sent with the NDI source"
        );
        assert_eq!(
            first["tags"],
            json!({"urn:x-nmos:tag:grouphint/v1.0": ["NDI Out 1:Audio"]})
        );
        let third = audio
            .iter()
            .find(|r| r["label"] == "NDI Out 1 Audio 3")
            .unwrap();
        assert_eq!(
            third["tags"],
            json!({"urn:x-nmos:tag:grouphint/v1.0": ["NDI Out 1:Audio"],
                   "urn:x-livemotion:audio-flow": ["3"]})
        );
        assert_eq!(third["transport"], "urn:x-nmos:transport:mxl");
        assert_eq!(
            third["caps"]["constraint_sets"][0]["urn:x-nmos:cap:format:channel_count"],
            json!({"minimum": 1, "maximum": 64})
        );
        // IS-05 on receiver 3 routes audio receiver 3 only.
        let id = t.node.resource_id(ResourceType::Receiver, "out-1-audio-3");
        let flow = Uuid::new_v4();
        let (status, body) = call(
            &t.node,
            "PATCH",
            &format!("/x-nmos/connection/v1.2/single/receivers/{id}/staged"),
            Some(json!({
                "master_enable": true,
                "activation": {"mode": "activate_immediate"},
                "transport_params": [{"mxl_domain_id": DOMAIN, "mxl_flow_id": flow}]
            })),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        let routes = lock(&t.slot.audio_routes).clone();
        assert_eq!(
            routes,
            vec![
                None,
                None,
                Some(Route {
                    domain: "/dev/shm/d".into(),
                    flow
                })
            ]
        );
    }

    /// Contract §4, IS-08: /io, an activation over two inputs, /map/active,
    /// the output's map, unrouted channels, the map after a restart.
    #[tokio::test]
    async fn is08_maps_two_inputs_onto_the_output() {
        let t = node(tempfile::tempdir().unwrap());
        let (_, io) = call(&t.node, "GET", "/x-nmos/channelmapping/v1.0/io", None).await;
        let input = &io["inputs"]["out-1-audio-2"];
        assert_eq!(
            input["parent"],
            json!({"type": "receiver", "id": t.node.resource_id(ResourceType::Receiver, "out-1-audio-2").to_string()})
        );
        assert_eq!(input["channels"].as_array().unwrap().len(), 64);
        assert_eq!(input["caps"], json!({"reordering": true, "block_size": 1}));
        assert_eq!(input["properties"]["name"], "NDI Out 1 Audio 2");
        let output = &io["outputs"]["out-1"];
        assert_eq!(output["channels"].as_array().unwrap().len(), CHANNELS);
        assert_eq!(output["source_id"], Value::Null);
        assert_eq!(output["properties"]["name"], "NDI Out 1");
        assert_eq!(
            output["caps"]["routable_inputs"],
            json!(["out-1-audio-1", "out-1-audio-2", "out-1-audio-3", null])
        );
        let devices: Vec<Value> = t
            .node
            .resources()
            .into_iter()
            .filter(|d| d.get("controls").is_some())
            .collect();
        assert!(devices[0]["controls"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["type"] == "urn:x-nmos:control:cm-ctrl/v1.0"));
        // Default: today's behaviour.
        assert_eq!(**lock(&t.slot.audio_map), audiomix::identity(CHANNELS));

        let (status, body) = call(
            &t.node,
            "POST",
            "/x-nmos/channelmapping/v1.0/map/activations",
            Some(json!({
                "activation": {"mode": "activate_immediate"},
                "action": {"out-1": {
                    "0": {"input": "out-1-audio-1", "channel_index": 0},
                    "1": {"input": "out-1-audio-1", "channel_index": 1},
                    "2": {"input": "out-1-audio-2", "channel_index": 3},
                    "3": {"input": "out-1-audio-2", "channel_index": 3},
                    "4": {"input": null, "channel_index": null}
                }}
            })),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        let (_, active) = call(
            &t.node,
            "GET",
            "/x-nmos/channelmapping/v1.0/map/active",
            None,
        )
        .await;
        assert_eq!(
            active["map"]["out-1"]["2"],
            json!({"input": "out-1-audio-2", "channel_index": 3})
        );
        let map = lock(&t.slot.audio_map).clone();
        assert_eq!(
            &map[..6],
            &[
                Some((0, 0)),
                Some((0, 1)),
                Some((1, 3)),
                Some((1, 3)),
                None,
                Some((0, 5))
            ]
        );

        // Restart: the saved map comes back.
        let saved = load_channel_map(&t.dir.path().join("channel_map.json")).unwrap();
        let again = node(tempfile::tempdir().unwrap());
        assert_eq!(**lock(&again.slot.audio_map), audiomix::identity(CHANNELS));
        again.node.restore_channel_map(saved);
        assert_eq!(*lock(&again.slot.audio_map), map);
        let (_, active) = call(
            &again.node,
            "GET",
            "/x-nmos/channelmapping/v1.0/map/active",
            None,
        )
        .await;
        assert_eq!(
            active["map"]["out-1"]["4"],
            json!({"input": null, "channel_index": null})
        );
        drop(again.shared);
    }

    #[tokio::test]
    async fn removing_an_output_removes_its_receivers_and_io() {
        let t = node(tempfile::tempdir().unwrap());
        remove_output(&t.node, &t.slot.key);
        assert!(receivers(&t.node).is_empty());
        let (_, io) = call(&t.node, "GET", "/x-nmos/channelmapping/v1.0/io", None).await;
        assert_eq!(io, json!({"inputs": {}, "outputs": {}}));
    }
}
