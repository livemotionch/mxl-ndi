//! NDI inputs and outputs as *channels*: what `NDI_CHANNELS_JSON` seeds and
//! the channel API (`/api/v1/channels`) adds, changes and removes at run time
//! without touching the others (the livemixer orchestrator's pooled model,
//! like mxl-srt-gateway's channels).
//!
//! A channel body:
//!
//! ```json
//! {"id": "cam-ndi", "label": "cam-ndi", "direction": "input", "enabled": true,
//!  "ndi": {"source": "HOST (Name)"}}
//! {"id": "pgm-ndi", "label": "pgm-ndi", "direction": "output", "enabled": true,
//!  "ndi": {"name": "PGM"}}
//! ```
//!
//! `ndi.source` / `ndi.name` may also be given at the top level (`source`,
//! `name`). Unknown fields are ignored (the orchestrator sends its own).
//!
//! `av: {"video_delay_ms": 0, "audio_delay_ms": 40}` (optional, 0–1000 ms
//! each) is the channel's A/V delay (`crate::av`, the stack's A/V sync
//! contract v1); it changes live, without restarting the channel. A `PUT`
//! without `av` keeps the channel's delays.
//!
//! NMOS IDs and MXL flow IDs derive from the node seed and the channel's
//! key, `in-<id>` / `out-<id>`, so they stay the same across restarts and
//! changes. With `NDI_INPUTS` / `NDI_OUTPUTS` (no channel JSON) the channels
//! are `1`, `2`, … labelled `NDI In 1`, …: the keys and IDs of earlier
//! versions.

use serde::Serialize;
use serde_json::{json, Value};

use crate::av::AvDelay;

/// Most inputs and outputs per container (each).
pub const MAX_PER_DIRECTION: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Direction {
    Input,
    Output,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ChannelSpec {
    pub id: String,
    /// NMOS label base: senders/receivers are `<label> Video`, `<label> Audio`
    pub label: String,
    pub direction: Direction,
    pub enabled: bool,
    /// Input: the NDI source (`HOST (Name)`, `ndi://ip:port`,
    /// `HOST (Name)@ip:port`); empty = none (black and silence)
    pub source: String,
    /// Output: the NDI source name it sends as (`HOST (name)`)
    pub name: String,
    /// A/V delays (`av` in the body)
    pub av: AvDelay,
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

fn text(v: &Value, ndi_key: &str) -> Option<String> {
    v.get("ndi")
        .and_then(|n| n.get(ndi_key))
        .or_else(|| v.get(ndi_key))
        .and_then(Value::as_str)
        .map(|s| s.trim().to_string())
}

impl ChannelSpec {
    /// From a channel body. `id_hint` is the id from the URL (PUT), which
    /// wins over a missing `id` and must match a given one.
    pub fn from_json(v: &Value, id_hint: Option<&str>) -> Result<ChannelSpec, String> {
        if !v.is_object() {
            return Err("a channel is a JSON object".into());
        }
        let id = match (v.get("id").and_then(Value::as_str), id_hint) {
            (Some(a), Some(b)) if a != b => {
                return Err(format!("id {a:?} does not match the URL ({b:?})"))
            }
            (Some(a), _) => a.to_string(),
            (None, Some(b)) => b.to_string(),
            (None, None) => return Err("id is required".into()),
        };
        if !valid_id(&id) {
            return Err(format!("id {id:?}: 1-64 letters, digits, `-`, `_` or `.`"));
        }
        let direction = match v.get("direction").and_then(Value::as_str) {
            Some("input") | Some("in") => Direction::Input,
            Some("output") | Some("out") => Direction::Output,
            Some(d) => return Err(format!("direction {d:?}: input or output")),
            None => return Err("direction is required (input or output)".into()),
        };
        let label = v
            .get("label")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&id)
            .to_string();
        let enabled = v.get("enabled").and_then(Value::as_bool).unwrap_or(true);
        let (source, name) = match direction {
            Direction::Input => (text(v, "source").unwrap_or_default(), String::new()),
            Direction::Output => {
                let name = text(v, "name")
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| label.clone());
                (String::new(), name)
            }
        };
        if name.contains(['(', ')']) {
            return Err(format!(
                "ndi.name {name:?}: no parentheses (NDI adds `HOST (…)`)"
            ));
        }
        let av = match v.get("av") {
            None | Some(Value::Null) => AvDelay::default(),
            Some(a) => AvDelay::from_json(a, AvDelay::default()).map_err(|e| format!("av: {e}"))?,
        };
        Ok(ChannelSpec {
            id,
            label,
            direction,
            enabled,
            source,
            name,
            av,
        })
    }

    /// The NMOS / MXL flow key base: `in-<id>`, `out-<id>`.
    pub fn key(&self) -> String {
        match self.direction {
            Direction::Input => format!("in-{}", self.id),
            Direction::Output => format!("out-{}", self.id),
        }
    }

    pub fn to_json(&self) -> Value {
        let ndi = match self.direction {
            Direction::Input => json!({"source": self.source}),
            Direction::Output => json!({"name": self.name}),
        };
        json!({
            "id": self.id,
            "label": self.label,
            "direction": self.direction,
            "enabled": self.enabled,
            "ndi": ndi,
            "av": self.av.to_json(),
        })
    }
}

/// Checks a whole channel list: unique ids, unique output names, at most
/// [`MAX_PER_DIRECTION`] each way.
pub fn check_list(list: &[ChannelSpec]) -> Result<(), String> {
    for (i, a) in list.iter().enumerate() {
        if list[..i].iter().any(|b| b.id == a.id) {
            return Err(format!("channel id {:?} is used twice", a.id));
        }
        if a.direction == Direction::Output
            && list[..i]
                .iter()
                .any(|b| b.direction == Direction::Output && b.name == a.name)
        {
            return Err(format!("NDI output name {:?} is used twice", a.name));
        }
    }
    for d in [Direction::Input, Direction::Output] {
        if list.iter().filter(|c| c.direction == d).count() > MAX_PER_DIRECTION {
            return Err(format!(
                "more than {MAX_PER_DIRECTION} {}s",
                if d == Direction::Input {
                    "input"
                } else {
                    "output"
                }
            ));
        }
    }
    Ok(())
}

/// Parses `NDI_CHANNELS_JSON` (an array of channel bodies, or
/// `{"channels": [...]}`).
pub fn parse_list(s: &str) -> Result<Vec<ChannelSpec>, String> {
    let v: Value = serde_json::from_str(s).map_err(|e| format!("not JSON: {e}"))?;
    let arr = v
        .as_array()
        .or_else(|| v.get("channels").and_then(Value::as_array))
        .ok_or("an array of channels")?;
    let list = arr
        .iter()
        .map(|c| ChannelSpec::from_json(c, None))
        .collect::<Result<Vec<_>, _>>()?;
    check_list(&list)?;
    Ok(list)
}

/// What is saved in `NDI_STATE_DIR/channels.json`: the channel list as the
/// API left it, and the `NDI_CHANNELS_JSON` it started from. At start the
/// saved list is used when the environment still holds that same seed (a
/// restart: the API's later changes win); a new seed (the container was
/// re-created with a newer list) wins over the saved list.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct Saved {
    pub seed: String,
    pub channels: Vec<Value>,
}

/// The channels to start with: the saved ones when `saved.seed == seed`.
pub fn initial(seed: &str, env: Vec<ChannelSpec>, saved: Option<Saved>) -> Vec<ChannelSpec> {
    match saved {
        Some(s) if s.seed == seed => {
            let list: Result<Vec<_>, _> = s
                .channels
                .iter()
                .map(|c| ChannelSpec::from_json(c, None))
                .collect();
            match list {
                Ok(l) if check_list(&l).is_ok() => l,
                _ => env,
            }
        }
        _ => env,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_bodies() {
        let c = ChannelSpec::from_json(
            &json!({"id": "cam-ndi", "label": "Cam NDI", "direction": "input", "enabled": true,
                    "ndi": {"source": " PC (Slides) "}, "extra": 1}),
            None,
        )
        .unwrap();
        assert_eq!(c.source, "PC (Slides)");
        assert_eq!(c.key(), "in-cam-ndi");
        assert_eq!(c.label, "Cam NDI");
        // Output: the name defaults to the label; top-level fields too.
        let o = ChannelSpec::from_json(&json!({"id": "pgm", "direction": "output"}), None).unwrap();
        assert_eq!(
            (o.label.as_str(), o.name.as_str(), o.enabled),
            ("pgm", "pgm", true)
        );
        let o = ChannelSpec::from_json(&json!({"direction": "output", "name": "PGM"}), Some("pgm"))
            .unwrap();
        assert_eq!(
            (o.id.as_str(), o.name.as_str(), o.key().as_str()),
            ("pgm", "PGM", "out-pgm")
        );
        assert_eq!(ChannelSpec::from_json(&o.to_json(), None).unwrap(), o);
        assert_eq!(o.av, AvDelay::default());
        // A/V delays in the body.
        let a = ChannelSpec::from_json(
            &json!({"id": "a", "direction": "input", "av": {"video_delay_ms": 30, "audio_delay_ms": 0}}),
            None,
        )
        .unwrap();
        assert_eq!(a.av, AvDelay::ms(30.0, 0.0));
        assert_eq!(
            a.to_json()["av"],
            json!({"video_delay_ms": 30, "audio_delay_ms": 0})
        );
        assert_eq!(ChannelSpec::from_json(&a.to_json(), None).unwrap(), a);
    }

    #[test]
    fn refuses_bad_bodies() {
        let e = |v: Value| ChannelSpec::from_json(&v, None).unwrap_err();
        assert!(e(json!({"direction": "input"})).contains("id"));
        assert!(e(json!({"id": "a b", "direction": "input"})).contains("letters"));
        assert!(e(json!({"id": "a", "direction": "sideways"})).contains("input or output"));
        assert!(e(json!({"id": "a"})).contains("direction"));
        assert!(
            e(json!({"id": "a", "direction": "output", "ndi": {"name": "X (Y)"}}))
                .contains("parentheses")
        );
        assert!(
            e(json!({"id": "a", "direction": "input", "av": {"audio_delay_ms": 1001}}))
                .contains("av")
        );
        assert!(
            ChannelSpec::from_json(&json!({"id": "a", "direction": "input"}), Some("b"))
                .unwrap_err()
                .contains("match")
        );
    }

    #[test]
    fn lists() {
        assert!(parse_list("[]").unwrap().is_empty());
        let l = parse_list(r#"{"channels": [{"id": "a", "direction": "input"}, {"id": "b", "direction": "output"}]}"#).unwrap();
        assert_eq!(l.len(), 2);
        assert!(parse_list(
            r#"[{"id": "a", "direction": "input"}, {"id": "a", "direction": "output"}]"#
        )
        .unwrap_err()
        .contains("twice"));
        assert!(parse_list(r#"[{"id": "a", "direction": "output", "name": "X"}, {"id": "b", "direction": "output", "name": "X"}]"#)
            .unwrap_err()
            .contains("name"));
        let many: Vec<Value> = (0..33)
            .map(|i| json!({"id": format!("i{i}"), "direction": "input"}))
            .collect();
        assert!(parse_list(&Value::Array(many).to_string())
            .unwrap_err()
            .contains("32"));
    }

    #[test]
    fn saved_list_only_for_the_same_seed() {
        let env = parse_list(r#"[{"id": "a", "direction": "input"}]"#).unwrap();
        let later = ChannelSpec::from_json(
            &json!({"id": "a", "direction": "input", "source": "H (S)"}),
            None,
        )
        .unwrap();
        let saved = Saved {
            seed: "S1".into(),
            channels: vec![later.to_json()],
        };
        assert_eq!(initial("S1", env.clone(), Some(saved.clone())), vec![later]);
        assert_eq!(initial("S2", env.clone(), Some(saved)), env);
        assert_eq!(initial("S1", env.clone(), None), env);
    }
}
