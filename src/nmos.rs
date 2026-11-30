//! The NMOS node (IS-04, IS-05 with the MXL transport, BCP-007-03) on
//! LeeO86's `mxl-nmos`, laid out like mxl-decklink's: one Device; each NDI
//! input is a video and an audio Sender (its MXL flows); each NDI output is
//! a video and an audio Receiver (the MXL flows it sends). Their BCP-002-01
//! group hint is `<label>:Video` / `<label>:Audio`: one group per input or
//! output, which a controller (livemixer) turns into one Source per input.

use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use mxl_nmos::{
    media_types, ActiveConnection, Component, Device, Flow, Format, MxlDomain, Node,
    NodeImplementation, Rational, Receiver, ReceiverCaps, ResourceType, Role, Sender, Source,
    StagedConnection,
};
use serde_json::json;
use uuid::Uuid;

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
            "urn:x-nmos:cap:format:channel_count": {"minimum": 1, "maximum": 32},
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

/// The node with its device; inputs and outputs are added with
/// [`add_input`] / [`add_output`] (at start and through the channel API).
pub fn build(config: &Config, shared: Arc<Shared>, connections: PathBuf) -> Result<Node, String> {
    let scan = config.scan_path.clone();
    let own = config.output_domain_dir.clone();
    let implementation = NodeImplementation::new(move |activation| {
        let shared = shared.clone();
        Box::pin(async move {
            if activation.role != Role::Receiver {
                return Ok(());
            }
            let Some(base) = activation
                .key
                .strip_suffix("-video")
                .or_else(|| activation.key.strip_suffix("-audio"))
            else {
                return Ok(());
            };
            let Some(slot) = shared.output_by_key(base) else {
                return Ok(());
            };
            let video = activation.key.ends_with("-video");
            let route = match (
                activation.master_enable,
                activation.domain_path.clone(),
                activation.mxl_flow_id,
            ) {
                (true, Some(domain), Some(flow)) => Some(Route { domain, flow }),
                _ => None,
            };
            tracing::info!("IS-05: {} → {:?}", activation.key, route);
            if video {
                *lock(&slot.video_route) = route;
            } else {
                *lock(&slot.audio_route) = route;
            }
            slot.revision.fetch_add(1, Ordering::AcqRel);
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
    });
    let node = Node::new(config.nmos_settings()?, implementation).map_err(|e| e.to_string())?;
    node.insert_device(Device::new(DEVICE, "NDI bridge").description("MXL ⇄ NDI® (lm-mxl-ndi)"))
        .map_err(|e| e.to_string())?;
    Ok(node)
}

/// IS-04 Sources, Flows and Senders of an input (video and audio), active
/// on its MXL flows. Called again with a new label, it replaces the
/// documents (same IDs).
pub fn add_input(node: &Node, config: &Config, slot: &InputSlot) -> Result<(), String> {
    let err = |e: mxl_nmos::Error| e.to_string();
    let f = &config.format;
    let label = lock(&slot.label).clone();
    let (vl, al) = input::labels(&label);
    // Video
    let key = format!("{}-video", slot.key);
    let mut source = Source::video(&key, DEVICE);
    source.label = vl.clone();
    source.grain_rate = Some(Rational::new(f.rate_n, f.rate_d));
    mxl_nmos::add_group_hint(&mut source.tags, &label, "Video");
    node.insert_source(source).map_err(err)?;
    let mut flow = Flow::video(
        &key,
        &key,
        DEVICE,
        media_types::VIDEO_V210,
        Rational::new(f.rate_n, f.rate_d),
        f.width,
        f.height,
        Component::ycbcr_422(f.width, f.height, 10),
    );
    flow.label = vl.clone();
    mxl_nmos::add_group_hint(&mut flow.tags, &label, "Video");
    node.insert_flow(flow).map_err(err)?;
    let flow_id = input::video_flow_id(&config.seed, &slot.key);
    let mut sender = Sender::mxl(&key, &key, DEVICE);
    sender.label = vl.clone();
    sender.description = format!("NDI input {label}: video");
    sender.mxl_domain_id = Some(config.output_domain_id);
    sender.mxl_flow_id = Some(flow_id);
    mxl_nmos::add_group_hint(&mut sender.tags, &label, "Video");
    node.insert_sender(sender).map_err(err)?;
    activate_sender(node, config, &key, flow_id).map_err(err)?;
    // Audio
    let key = format!("{}-audio", slot.key);
    let channels: Vec<mxl_nmos::Channel> = (0..config.audio_channels)
        .map(|c| mxl_nmos::Channel::new(format!("Ch {}", c + 1)))
        .collect();
    let mut source = Source::audio(&key, DEVICE, channels);
    source.label = al.clone();
    mxl_nmos::add_group_hint(&mut source.tags, &label, "Audio");
    node.insert_source(source).map_err(err)?;
    let mut flow = Flow::audio(
        &key,
        &key,
        DEVICE,
        media_types::AUDIO_FLOAT32,
        Rational::new(48_000, 1),
        Some(32),
    );
    flow.label = al.clone();
    mxl_nmos::add_group_hint(&mut flow.tags, &label, "Audio");
    node.insert_flow(flow).map_err(err)?;
    let flow_id = input::audio_flow_id(&config.seed, &slot.key);
    let mut sender = Sender::mxl(&key, &key, DEVICE);
    sender.label = al.clone();
    sender.description = format!("NDI input {label}: audio");
    sender.mxl_domain_id = Some(config.output_domain_id);
    sender.mxl_flow_id = Some(flow_id);
    mxl_nmos::add_group_hint(&mut sender.tags, &label, "Audio");
    node.insert_sender(sender).map_err(err)?;
    activate_sender(node, config, &key, flow_id).map_err(err)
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

/// IS-05 Receivers of an output (video and audio). Called again with a new
/// label, it replaces them (same IDs, connection kept).
pub fn add_output(node: &Node, slot: &OutputSlot) -> Result<(), String> {
    let label = lock(&slot.label).clone();
    let (vl, al) = output::labels(&label);
    let (vk, ak) = out_keys(&slot.key);
    node.insert_receiver(video_receiver(&vk, &vl, &label))
        .map_err(|e| e.to_string())?;
    node.insert_receiver(audio_receiver(&ak, &al, &label))
        .map_err(|e| e.to_string())
}

pub fn remove_output(node: &Node, key: &str) {
    let (vk, ak) = out_keys(key);
    for k in [vk, ak] {
        let _ = node.erase(ResourceType::Receiver, &k);
    }
}

/// The saved IS-05 connections of the last run.
pub fn load_connections(path: &std::path::Path) -> Vec<mxl_nmos::SavedConnection> {
    std::fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}
