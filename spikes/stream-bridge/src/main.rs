//! Throwaway spike: present one x86sim device in the wire formats T3 Code's Device
//! panel already decodes for iOS (serve-sim's AVCC stream and input WebSocket).
//!
//! Video is taken from `x86sim serve`'s WebSocket (H.264 Annex B access units) and
//! repackaged, not re-encoded. Input goes to the device's documented `simhid.sock`
//! line protocol. Nothing here is linked against or copied from x86sim.
//!
//!   stream-bridge serve [--listen 127.0.0.1:7391] [--hub 127.0.0.1:7380] [--var DIR]
//!   stream-bridge send  [--bridge 127.0.0.1:7391] DEVICE OP...
//!       OP: home | lock | tap:X:Y (0..1) | key:USAGE | wait:MS

use std::{collections::HashMap, path::PathBuf, sync::Arc, time::Duration};

use axum::{
    Router,
    body::Body,
    extract::{
        Path, Query, State,
        ws::{Message as AxMsg, WebSocket, WebSocketUpgrade},
    },
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use bytes::{BufMut, Bytes, BytesMut};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::{io::AsyncWriteExt, net::UnixStream, sync::mpsc};
use tokio_stream::wrappers::ReceiverStream;
use tokio_tungstenite::tungstenite::Message as TgMsg;

// serve-sim envelope tags, as T3 Code's viewer reads them.
const TAG_DESCRIPTION: u8 = 1;
const TAG_KEYFRAME: u8 = 2;
const TAG_DELTA: u8 = 3;

// serve-sim input WebSocket tags.
const WS_CONFIG: u8 = 0x82;
const WS_READY: u8 = 0x83;
const WS_TOUCH: u8 = 0x03;
const WS_BUTTON: u8 = 0x04;
const WS_KEY: u8 = 0x06;
const WS_ORIENTATION: u8 = 0x07;

// x86sim serve video packet: kind, flags, w u16le, h u16le, t_us u64le, payload.
const HUB_HEADER_LEN: usize = 14;
const HUB_KIND_H264: u8 = 1;

struct Config {
    hub: String,
    var: PathBuf,
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("serve") => serve(&args[1..]).await,
        Some("send") => send(&args[1..]).await,
        _ => Err("usage: stream-bridge serve|send ... (see the top of main.rs)".into()),
    };
    if let Err(e) = result {
        eprintln!("stream-bridge: {e}");
        std::process::exit(1);
    }
}

fn flag(args: &[String], name: &str) -> Option<String> {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1).cloned())
}

fn positional(args: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut skip = false;
    for a in args {
        if skip {
            skip = false;
        } else if a.starts_with("--") {
            skip = true;
        } else {
            out.push(a.clone());
        }
    }
    out
}

type AnyError = Box<dyn std::error::Error + Send + Sync>;

async fn serve(args: &[String]) -> Result<(), AnyError> {
    let listen = flag(args, "--listen").unwrap_or_else(|| "127.0.0.1:7391".into());
    let var = match flag(args, "--var") {
        Some(v) => PathBuf::from(v),
        None => PathBuf::from(std::env::var("HOME")?).join(".local/share/x86sim/var"),
    };
    let cfg = Arc::new(Config {
        hub: flag(args, "--hub").unwrap_or_else(|| "127.0.0.1:7380".into()),
        var,
    });
    let app = Router::new()
        .route("/health", get(|| async { "ok" }))
        .route("/vendor/serve-sim/helper/{id}/stream.avcc", get(stream_avcc))
        .route("/vendor/serve-sim/helper/ws", get(input_ws))
        .with_state(cfg);
    let listener = tokio::net::TcpListener::bind(&listen).await?;
    eprintln!("stream-bridge: listening on http://{listen}");
    axum::serve(listener, app).await?;
    Ok(())
}

// ---- video -------------------------------------------------------------------

async fn stream_avcc(
    State(cfg): State<Arc<Config>>,
    Path(id): Path<String>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if !valid_device_id(&id) {
        return (StatusCode::BAD_REQUEST, "bad device id").into_response();
    }
    let width = q.get("w").and_then(|v| v.parse::<u32>().ok()).unwrap_or(800);
    let fps = q.get("fps").and_then(|v| v.parse::<u32>().ok()).unwrap_or(30);
    let url = format!("ws://{}/ws/{id}?codec=h264&w={width}&fps={fps}", cfg.hub);
    let (hub, _) = match tokio_tungstenite::connect_async(&url).await {
        Ok(ok) => ok,
        Err(e) => return (StatusCode::BAD_GATEWAY, format!("hub: {e}")).into_response(),
    };
    let (tx, rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(64);
    tokio::spawn(pump_video(hub, tx));
    Response::builder()
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header(header::CACHE_CONTROL, "no-cache, no-store")
        .body(Body::from_stream(ReceiverStream::new(rx)))
        .unwrap()
}

type HubSocket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn pump_video(hub: HubSocket, tx: mpsc::Sender<Result<Bytes, std::io::Error>>) {
    let (mut hub_tx, mut hub_rx) = hub.split();
    // Every new viewer must start on a key frame.
    let _ = hub_tx
        .send(TgMsg::Text(r#"{"t":"key-frame"}"#.into()))
        .await;
    let mut sent_config: Option<Vec<u8>> = None;
    let mut started = false;
    while let Some(Ok(msg)) = hub_rx.next().await {
        let TgMsg::Binary(packet) = msg else { continue };
        if packet.len() <= HUB_HEADER_LEN || packet[0] != HUB_KIND_H264 {
            continue;
        }
        let key = packet[1] & 1 != 0;
        let unit = AccessUnit::parse(&packet[HUB_HEADER_LEN..]);
        if let Some(config) = unit.avc_config() {
            if sent_config.as_deref() != Some(&config[..]) {
                if tx.send(Ok(envelope(TAG_DESCRIPTION, &config))).await.is_err() {
                    break;
                }
                sent_config = Some(config);
                started = false;
            }
        }
        if sent_config.is_none() || unit.frame.is_empty() {
            continue;
        }
        if !started {
            if !key {
                continue; // deltas before the first key frame cannot be decoded
            }
            started = true;
        }
        let tag = if key { TAG_KEYFRAME } else { TAG_DELTA };
        if tx.send(Ok(envelope(tag, &unit.frame))).await.is_err() {
            break; // viewer went away
        }
    }
    let _ = hub_tx.close().await;
}

/// `[u32 big-endian: payload length + 1][tag][payload]`
fn envelope(tag: u8, payload: &[u8]) -> Bytes {
    let mut out = BytesMut::with_capacity(payload.len() + 5);
    out.put_u32(payload.len() as u32 + 1);
    out.put_u8(tag);
    out.put_slice(payload);
    out.freeze()
}

/// One H.264 access unit split out of Annex B: parameter sets kept apart, every
/// other NAL unit re-framed with a 4-byte big-endian length (AVC format).
#[derive(Default)]
struct AccessUnit {
    sps: Option<Vec<u8>>,
    pps: Option<Vec<u8>>,
    frame: Vec<u8>,
}

impl AccessUnit {
    fn parse(annex_b: &[u8]) -> Self {
        let mut unit = Self::default();
        for nal in split_annex_b(annex_b) {
            match nal[0] & 0x1f {
                7 => unit.sps = Some(nal.to_vec()),
                8 => unit.pps = Some(nal.to_vec()),
                9 => {} // access unit delimiter: not needed in AVC format
                _ => {
                    unit.frame.extend_from_slice(&(nal.len() as u32).to_be_bytes());
                    unit.frame.extend_from_slice(nal);
                }
            }
        }
        unit
    }

    /// AVCDecoderConfigurationRecord for this unit's SPS and PPS, when it has both.
    fn avc_config(&self) -> Option<Vec<u8>> {
        let (sps, pps) = (self.sps.as_ref()?, self.pps.as_ref()?);
        if sps.len() < 4 {
            return None;
        }
        let mut c = vec![1, sps[1], sps[2], sps[3], 0xff, 0xe1];
        c.extend_from_slice(&(sps.len() as u16).to_be_bytes());
        c.extend_from_slice(sps);
        c.push(1);
        c.extend_from_slice(&(pps.len() as u16).to_be_bytes());
        c.extend_from_slice(pps);
        Some(c)
    }
}

/// NAL units between Annex B start codes (`00 00 01` or `00 00 00 01`).
fn split_annex_b(data: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new(); // (index of the start code, index of the NAL's first byte)
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            let code_at = if i > 0 && data[i - 1] == 0 { i - 1 } else { i };
            starts.push((code_at, i + 3));
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut nals = Vec::with_capacity(starts.len());
    for (n, &(_, begin)) in starts.iter().enumerate() {
        let end = starts.get(n + 1).map_or(data.len(), |next| next.0);
        if begin < end {
            nals.push(&data[begin..end]);
        }
    }
    nals
}

// ---- input -------------------------------------------------------------------

async fn input_ws(
    State(cfg): State<Arc<Config>>,
    Query(q): Query<HashMap<String, String>>,
    upgrade: WebSocketUpgrade,
) -> Response {
    let Some(id) = q.get("device").cloned().filter(|id| valid_device_id(id)) else {
        return (StatusCode::BAD_REQUEST, "missing or bad ?device=").into_response();
    };
    upgrade.on_upgrade(move |socket| async move {
        if let Err(e) = run_input(socket, &cfg, &id).await {
            eprintln!("stream-bridge: input for {id}: {e}");
        }
    })
}

async fn run_input(mut socket: WebSocket, cfg: &Config, id: &str) -> Result<(), AnyError> {
    let device = cfg.var.join(id);
    let (width, height) = screen_size(&device).await?;
    let mut hid = UnixStream::connect(device.join("data/simhid.sock")).await?;

    socket.send(AxMsg::Binary(Bytes::from_static(&[WS_READY]))).await?;
    let config = json!({
        "width": width, "height": height,
        "orientation": "portrait", "inputUnavailable": false,
    });
    socket.send(AxMsg::Binary(tagged(WS_CONFIG, &config))).await?;

    while let Some(msg) = socket.recv().await {
        let AxMsg::Binary(data) = msg? else { continue };
        let Some((&tag, body)) = data.split_first() else { continue };
        let Ok(v) = serde_json::from_slice::<Value>(body) else { continue };
        for line in hid_lines(tag, &v) {
            hid.write_all(line.as_bytes()).await?;
            hid.write_all(b"\n").await?;
        }
    }
    Ok(())
}

fn tagged(tag: u8, value: &Value) -> Bytes {
    let mut out = vec![tag];
    out.extend_from_slice(value.to_string().as_bytes());
    Bytes::from(out)
}

/// One serve-sim input message as simhid.sock lines. Both sides use 0..1
/// coordinates in the framebuffer's own orientation, so touches pass straight through.
fn hid_lines(tag: u8, v: &Value) -> Vec<String> {
    match tag {
        WS_TOUCH => {
            let phase = match v["type"].as_str() {
                Some("begin") => "down",
                Some("move") => "move",
                Some("end") => "up",
                _ => return vec![],
            };
            match (v["x"].as_f64(), v["y"].as_f64()) {
                (Some(x), Some(y)) => vec![format!(
                    "touch {phase} {:.5} {:.5}",
                    x.clamp(0.0, 1.0),
                    y.clamp(0.0, 1.0)
                )],
                _ => vec![],
            }
        }
        WS_BUTTON => match v["button"].as_str() {
            Some(name @ ("home" | "lock")) => {
                vec![format!("button {name} down"), format!("button {name} up")]
            }
            Some("app_switcher") => vec!["appswitcher".into()],
            _ => vec![],
        },
        WS_KEY => match (v["type"].as_str(), v["usage"].as_u64()) {
            (Some(phase @ ("down" | "up")), Some(usage)) if usage <= 0xff => {
                vec![format!("key {phase} {usage}")]
            }
            _ => vec![],
        },
        WS_ORIENTATION => {
            let name = match v["orientation"].as_str() {
                Some("portrait") => "portrait",
                Some("portrait_upside_down") => "portraitUpsideDown",
                Some("landscape_left") => "landscapeLeft",
                Some("landscape_right") => "landscapeRight",
                _ => return vec![],
            };
            vec![format!("orientation {name}")]
        }
        _ => vec![],
    }
}

/// Device folder names only: the id becomes a path segment and part of a URL.
fn valid_device_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && !id.starts_with('.')
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.')
}

/// The main screen's pixel size, from the device's `sim.env`.
async fn screen_size(device: &std::path::Path) -> Result<(u32, u32), AnyError> {
    let env = std::fs::read_to_string(device.join("sim.env"))?;
    let find = |key: &str| {
        env.lines().find_map(|line| {
            let line = line.trim().trim_start_matches("export ");
            let value = line.strip_prefix(key)?.strip_prefix('=')?;
            value.trim_matches(|c| c == '"' || c == '\'').parse::<u32>().ok()
        })
    };
    match (
        find("SIMULATOR_MAINSCREEN_WIDTH"),
        find("SIMULATOR_MAINSCREEN_HEIGHT"),
    ) {
        (Some(w), Some(h)) => Ok((w, h)),
        _ => Err("screen size not found in sim.env".into()),
    }
}

// ---- test client ---------------------------------------------------------------

/// Speaks the viewer's side of the input WebSocket, to exercise the bridge.
async fn send(args: &[String]) -> Result<(), AnyError> {
    let bridge = flag(args, "--bridge").unwrap_or_else(|| "127.0.0.1:7391".into());
    let pos = positional(args);
    let (device, ops) = pos.split_first().ok_or("send: DEVICE OP...")?;
    let url = format!("ws://{bridge}/vendor/serve-sim/helper/ws?device={device}");
    let (mut ws, _) = tokio_tungstenite::connect_async(&url).await?;

    // The viewer sends nothing until it has seen 0x83, then expects 0x82 + config.
    let mut ready = false;
    let mut config = None;
    while !(ready && config.is_some()) {
        let msg = tokio::time::timeout(Duration::from_secs(5), ws.next())
            .await?
            .ok_or("bridge closed before ready")??;
        if let TgMsg::Binary(data) = msg {
            match data.first() {
                Some(&WS_READY) => ready = true,
                Some(&WS_CONFIG) => config = Some(String::from_utf8_lossy(&data[1..]).into_owned()),
                _ => {}
            }
        }
    }
    println!("config {}", config.unwrap_or_default());

    for op in ops {
        let parts: Vec<&str> = op.split(':').collect();
        let messages: Vec<(u8, Value)> = match parts.as_slice() {
            ["home"] | ["lock"] => vec![(WS_BUTTON, json!({ "button": parts[0] }))],
            ["tap", x, y] => {
                let (x, y): (f64, f64) = (x.parse()?, y.parse()?);
                vec![
                    (WS_TOUCH, json!({"type": "begin", "x": x, "y": y})),
                    (WS_TOUCH, json!({"type": "end", "x": x, "y": y})),
                ]
            }
            ["key", usage] => {
                let usage: u64 = usage.parse()?;
                vec![
                    (WS_KEY, json!({"type": "down", "usage": usage})),
                    (WS_KEY, json!({"type": "up", "usage": usage})),
                ]
            }
            ["wait", ms] => {
                tokio::time::sleep(Duration::from_millis(ms.parse()?)).await;
                vec![]
            }
            _ => return Err(format!("unknown op {op}").into()),
        };
        for (i, (tag, value)) in messages.iter().enumerate() {
            if i > 0 {
                tokio::time::sleep(Duration::from_millis(60)).await; // a tap has a duration
            }
            ws.send(TgMsg::Binary(tagged(*tag, value))).await?;
        }
        println!("sent {op}");
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    ws.close(None).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_three_and_four_byte_start_codes() {
        let data = [0, 0, 0, 1, 0x67, 1, 2, 3, 0, 0, 1, 0x68, 9, 0, 0, 0, 1, 0x65, 7, 7];
        let nals = split_annex_b(&data);
        assert_eq!(nals, vec![&[0x67, 1, 2, 3][..], &[0x68, 9][..], &[0x65, 7, 7][..]]);
    }

    #[test]
    fn key_frame_becomes_config_plus_length_prefixed_frame() {
        let data = [0, 0, 0, 1, 0x67, 0x42, 0xc0, 0x1f, 0, 0, 0, 1, 0x68, 0xce, 0, 0, 1, 0x65, 1, 2];
        let unit = AccessUnit::parse(&data);
        assert_eq!(unit.frame, vec![0, 0, 0, 3, 0x65, 1, 2]);
        assert_eq!(
            unit.avc_config().unwrap(),
            vec![1, 0x42, 0xc0, 0x1f, 0xff, 0xe1, 0, 4, 0x67, 0x42, 0xc0, 0x1f, 1, 0, 2, 0x68, 0xce]
        );
    }

    #[test]
    fn envelope_length_counts_the_tag() {
        assert_eq!(&envelope(TAG_DELTA, &[9, 9])[..], &[0, 0, 0, 3, 3, 9, 9]);
    }

    #[test]
    fn touch_and_buttons_map_to_hid_lines() {
        let touch = json!({"type": "begin", "x": 0.5, "y": 0.25});
        assert_eq!(hid_lines(WS_TOUCH, &touch), vec!["touch down 0.50000 0.25000"]);
        assert_eq!(
            hid_lines(WS_BUTTON, &json!({"button": "home"})),
            vec!["button home down", "button home up"]
        );
        assert_eq!(hid_lines(WS_KEY, &json!({"type": "up", "usage": 40})), vec!["key up 40"]);
        assert!(hid_lines(WS_BUTTON, &json!({"button": "rm -rf"})).is_empty());
    }

    #[test]
    fn device_ids_cannot_escape_the_var_folder() {
        assert!(valid_device_id("device-a64-crab1"));
        assert!(!valid_device_id("../etc"));
        assert!(!valid_device_id("a/b"));
        assert!(!valid_device_id(""));
    }
}
