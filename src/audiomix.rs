//! An NDI output's audio from several MXL audio flows (lm-mxl-stack
//! `docs/output-audio-contract.md`): each output has `OUTPUT_AUDIO_FLOWS`
//! audio receivers, all read at the same sample index, and an IS-08 map that
//! takes each of its `OUTPUT_AUDIO_CHANNELS` channels from one receiver's
//! channel, or leaves it silent.

use mxl_nmos::ChannelRoute;

/// Per output channel: `(receiver index, channel)` (both 0-based), or
/// `None` (silence).
pub type AudioMap = Vec<Option<(usize, usize)>>;

/// The default map: channel `k` ← receiver 1, channel `k` (the first flow's
/// channels in order, as before there were several receivers).
pub fn identity(channels: usize) -> AudioMap {
    (0..channels).map(|k| Some((0, k))).collect()
}

/// The IS-08 input id of receiver `n` (1-based) of the output with IS-08 id
/// `output`: `<output>-audio-<n>`.
pub fn input_id(output: &str, n: usize) -> String {
    format!("{output}-audio-{n}")
}

/// An NMOS key as an IS-08 id (`^[a-zA-Z0-9\-_]+$`): other characters
/// (a channel id may hold `.`) become `_`.
pub fn cm_id(key: &str) -> String {
    key.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// The receiver index (0-based) of IS-08 input `input` of output `output`.
pub fn receiver_of(output: &str, input: &str) -> Option<usize> {
    let n: usize = input
        .strip_prefix(output)?
        .strip_prefix("-audio-")?
        .parse()
        .ok()?;
    n.checked_sub(1)
}

/// An output's IS-08 map as an [`AudioMap`] of `channels` channels.
pub fn from_routes(output: &str, routes: &[Option<ChannelRoute>], channels: usize) -> AudioMap {
    (0..channels)
        .map(|k| {
            let r = routes.get(k)?.as_ref()?;
            Some((receiver_of(output, &r.input)?, r.channel_index))
        })
        .collect()
}

/// Which of `flows` receivers the map reads from.
pub fn needed(map: &AudioMap, flows: usize) -> Vec<bool> {
    let mut need = vec![false; flows];
    for (r, _) in map.iter().flatten() {
        if let Some(n) = need.get_mut(*r) {
            *n = true;
        }
    }
    need
}

/// Planar output audio (`map.len()` channels of `count` samples): output
/// channel `k` gets `bufs[r][c]` for `map[k] = (r, c)` when receiver `r` was
/// read (`ok[r]`) and has channel `c`, else silence.
pub fn mix(map: &AudioMap, bufs: &[Vec<Vec<f32>>], ok: &[bool], count: usize, out: &mut Vec<f32>) {
    out.clear();
    out.resize(map.len() * count, 0.0);
    for (k, entry) in map.iter().enumerate() {
        let Some((r, c)) = *entry else {
            continue;
        };
        if !ok.get(r).copied().unwrap_or(false) {
            continue;
        }
        let Some(src) = bufs.get(r).and_then(|b| b.get(c)) else {
            continue;
        };
        let n = src.len().min(count);
        out[k * count..k * count + n].copy_from_slice(&src[..n]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids() {
        assert_eq!(cm_id("out-cam.1"), "out-cam_1");
        assert_eq!(input_id("out-1", 3), "out-1-audio-3");
        assert_eq!(receiver_of("out-1", "out-1-audio-1"), Some(0));
        assert_eq!(receiver_of("out-1", "out-1-audio-8"), Some(7));
        assert_eq!(receiver_of("out-1", "out-12-audio-1"), None);
        assert_eq!(receiver_of("out-1", "out-1-audio-0"), None);
    }

    #[test]
    fn routes_to_map() {
        let routes = vec![
            Some(ChannelRoute::new("out-1-audio-1", 0)),
            Some(ChannelRoute::new("out-1-audio-2", 3)),
            None,
        ];
        assert_eq!(
            from_routes("out-1", &routes, 4),
            vec![Some((0, 0)), Some((1, 3)), None, None]
        );
        assert_eq!(
            needed(&from_routes("out-1", &routes, 4), 3),
            vec![true, true, false]
        );
    }

    /// Contract §4: out 0–1 ← in1 0–1, out 2 ← in2 3, out 3 ← in2 3; the
    /// rest silent; a receiver that could not be read is silent.
    #[test]
    fn two_flows_on_their_mapped_channels() {
        let count = 4;
        let tone = |v: f32| vec![v; count];
        let flow1 = vec![tone(0.1), tone(0.2)];
        let flow2 = vec![tone(1.0), tone(1.1), tone(1.2), tone(1.3)];
        let map = vec![
            Some((0, 0)),
            Some((0, 1)),
            Some((1, 3)),
            Some((1, 3)),
            None,
            Some((0, 5)),
        ];
        let mut out = Vec::new();
        mix(
            &map,
            &[flow1.clone(), flow2.clone()],
            &[true, true],
            count,
            &mut out,
        );
        let ch = |k: usize| &out[k * count..(k + 1) * count];
        assert_eq!(ch(0), tone(0.1).as_slice());
        assert_eq!(ch(1), tone(0.2).as_slice());
        assert_eq!(ch(2), tone(1.3).as_slice());
        assert_eq!(ch(3), tone(1.3).as_slice());
        assert_eq!(ch(4), tone(0.0).as_slice(), "unrouted");
        assert_eq!(ch(5), tone(0.0).as_slice(), "past the flow's channels");
        mix(&map, &[flow1, flow2], &[true, false], count, &mut out);
        assert_eq!(
            &out[2 * count..3 * count],
            tone(0.0).as_slice(),
            "receiver 2 missing"
        );
        assert_eq!(&out[0..count], tone(0.1).as_slice());
    }
}
