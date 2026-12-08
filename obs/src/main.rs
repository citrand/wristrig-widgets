//! OBS Studio WebSocket v5 Remote Control App for WristRig.
//!
//! Connects to OBS Studio's built-in WebSocket v5 server (`ws://127.0.0.1:4455`),
//! tracks live Stream/Record/Scene state, and forwards VR button clicks to OBS.

use std::env;
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::{Mutex, Notify, mpsc};
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;

const APP_ID: &str = "obs";
const APP_VERSION: &str = "1.0.0";

#[derive(Debug, Clone)]
struct ObsState {
    obs_connected: bool,
    streaming: bool,
    recording: bool,
    scene: String,
    scenes: Vec<String>,
    last_msg: String,
}

impl Default for ObsState {
    fn default() -> Self {
        Self {
            obs_connected: false,
            streaming: false,
            recording: false,
            scene: "--".to_string(),
            scenes: Vec::new(),
            last_msg: "Waiting for OBS (WS 4455)".to_string(),
        }
    }
}

impl ObsState {
    fn to_state_msg(&self) -> String {
        json!({
            "type": "state_update",
            "widget": APP_ID,
            "data": {
                "obs_status": if self.obs_connected { "OBS LIVE" } else { "OBS OFFLINE" },
                "stream_state": if self.streaming { "LIVE" } else { "OFFLINE" },
                "stream_label": if self.streaming { "Stop Stream" } else { "Start Stream" },
                "record_state": if self.recording { "REC" } else { "IDLE" },
                "record_label": if self.recording { "Stop Rec" } else { "Start Rec" },
                "scene": self.scene,
                "last_msg": self.last_msg,
            }
        })
        .to_string()
    }
}

#[derive(Debug, Clone)]
enum ObsCmd {
    ToggleStream,
    ToggleRecord,
    SaveReplay,
    StepScene(i32),
    Reconnect,
}

#[tokio::main]
async fn main() {
    let wr_port: u16 = env::var("WRISTRIG_WS_PORT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(42100);
    let obs_port = Arc::new(AtomicU16::new(
        env::var("WRISTRIG_OBS_PORT")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(4455),
    ));
    let obs_password = env::var("WRISTRIG_OBS_PASSWORD").unwrap_or_default();

    let state = Arc::new(Mutex::new(ObsState::default()));
    let state_notify = Arc::new(Notify::new());
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel::<ObsCmd>();

    // Spawn OBS WebSocket v5 client loop.
    let state_obs = Arc::clone(&state);
    let notify_obs = Arc::clone(&state_notify);
    let port_obs = Arc::clone(&obs_port);
    tokio::spawn(async move {
        run_obs_client(port_obs, obs_password, state_obs, notify_obs, cmd_rx).await;
    });

    // Main WristRig IPC loop.
    let wr_url = format!("ws://127.0.0.1:{wr_port}");
    loop {
        let Ok((ws_stream, _)) = connect_async(&wr_url).await else {
            tokio::time::sleep(Duration::from_secs(2)).await;
            continue;
        };
        let (mut write, mut read) = ws_stream.split();
        let register = json!({
            "type": "register",
            "protocol_version": 1,
            "widget": APP_ID,
            "version": APP_VERSION,
        });
        if write.send(Message::Text(register.to_string().into())).await.is_err() {
            tokio::time::sleep(Duration::from_secs(1)).await;
            continue;
        }
        let initial = state.lock().await.to_state_msg();
        let _ = write.send(Message::Text(initial.into())).await;

        loop {
            tokio::select! {
                _ = state_notify.notified() => {
                    let msg = state.lock().await.to_state_msg();
                    if write.send(Message::Text(msg.into())).await.is_err() {
                        break;
                    }
                }
                msg_opt = read.next() => {
                    let Some(Ok(msg)) = msg_opt else {
                        break;
                    };
                    let Message::Text(text) = msg else {
                        continue;
                    };
                    let Ok(val) = serde_json::from_str::<Value>(&text) else {
                        continue;
                    };
                    match val.get("type").and_then(Value::as_str) {
                        Some("shutdown") => return,
                        Some("ui_event") => {
                            let ev = val.get("event").and_then(Value::as_str).unwrap_or("");
                            let target = val.get("target").and_then(Value::as_str).unwrap_or("");
                            if ev == "setting_changed" && target == "port" {
                                if let Some(p) = val.get("value").and_then(Value::as_str).and_then(|s| s.parse::<u16>().ok()) {
                                    obs_port.store(p, Ordering::Relaxed);
                                    let _ = cmd_tx.send(ObsCmd::Reconnect);
                                }
                            } else if ev == "click" || ev.is_empty() {
                                match target {
                                    "toggle_stream" => { let _ = cmd_tx.send(ObsCmd::ToggleStream); }
                                    "toggle_record" => { let _ = cmd_tx.send(ObsCmd::ToggleRecord); }
                                    "save_replay" => { let _ = cmd_tx.send(ObsCmd::SaveReplay); }
                                    "prev_scene" => { let _ = cmd_tx.send(ObsCmd::StepScene(-1)); }
                                    "next_scene" => { let _ = cmd_tx.send(ObsCmd::StepScene(1)); }
                                    _ => {}
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

fn compute_obs_auth(password: &str, salt: &str, challenge: &str) -> String {
    let b64 = base64::engine::general_purpose::STANDARD;
    let mut h1 = Sha256::new();
    h1.update(password.as_bytes());
    h1.update(salt.as_bytes());
    let secret = b64.encode(h1.finalize());

    let mut h2 = Sha256::new();
    h2.update(secret.as_bytes());
    h2.update(challenge.as_bytes());
    b64.encode(h2.finalize())
}

async fn run_obs_client(
    port: Arc<AtomicU16>,
    password: String,
    state: Arc<Mutex<ObsState>>,
    notify: Arc<Notify>,
    mut cmd_rx: mpsc::UnboundedReceiver<ObsCmd>,
) {
    let mut req_seq: u64 = 1;
    loop {
        let p = port.load(Ordering::Relaxed);
        let url = format!("ws://127.0.0.1:{p}");
        let Ok((ws_stream, _)) = connect_async(&url).await else {
            {
                let mut st = state.lock().await;
                if st.obs_connected {
                    st.obs_connected = false;
                    st.streaming = false;
                    st.recording = false;
                    st.last_msg = format!("OBS Offline (port {p})");
                    notify.notify_one();
                }
            }
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(3)) => {}
                _ = cmd_rx.recv() => {}
            }
            continue;
        };

        let (mut write, mut read) = ws_stream.split();

        // Wait for OBS Hello (op: 0)
        let hello_opt = match read.next().await {
            Some(Ok(Message::Text(t))) => serde_json::from_str::<Value>(&t).ok(),
            _ => None,
        };
        let Some(hello) = hello_opt else {
            tokio::time::sleep(Duration::from_secs(2)).await;
            continue;
        };

        let mut identify_d = json!({ "rpcVersion": 1 });
        if let Some(auth) = hello.get("d").and_then(|d| d.get("authentication")) {
            let challenge = auth.get("challenge").and_then(Value::as_str).unwrap_or("");
            let salt = auth.get("salt").and_then(Value::as_str).unwrap_or("");
            if !challenge.is_empty() && !salt.is_empty() {
                identify_d["authentication"] = Value::String(compute_obs_auth(&password, salt, challenge));
            }
        }
        let identify = json!({ "op": 1, "d": identify_d });
        if write.send(Message::Text(identify.to_string().into())).await.is_err() {
            continue;
        }

        // Wait for Identified (op: 2)
        let identified = match read.next().await {
            Some(Ok(Message::Text(t))) => serde_json::from_str::<Value>(&t)
                .ok()
                .and_then(|v| v.get("op").and_then(Value::as_u64))
                == Some(2),
            _ => false,
        };
        if !identified {
            tokio::time::sleep(Duration::from_secs(3)).await;
            continue;
        }

        {
            let mut st = state.lock().await;
            st.obs_connected = true;
            st.last_msg = "Connected to OBS".to_string();
        }
        notify.notify_one();

        // Query initial stream, record, and scene status.
        for req_type in ["GetStreamStatus", "GetRecordStatus", "GetSceneList"] {
            req_seq += 1;
            let req = json!({
                "op": 6,
                "d": {
                    "requestType": req_type,
                    "requestId": format!("init_{req_seq}")
                }
            });
            let _ = write.send(Message::Text(req.to_string().into())).await;
        }

        loop {
            tokio::select! {
                cmd_opt = cmd_rx.recv() => {
                    let Some(cmd) = cmd_opt else { return; };
                    match cmd {
                        ObsCmd::Reconnect => break,
                        ObsCmd::ToggleStream => {
                            req_seq += 1;
                            let req = json!({ "op": 6, "d": { "requestType": "ToggleStream", "requestId": format!("req_{req_seq}") } });
                            if write.send(Message::Text(req.to_string().into())).await.is_err() { break; }
                        }
                        ObsCmd::ToggleRecord => {
                            req_seq += 1;
                            let req = json!({ "op": 6, "d": { "requestType": "ToggleRecord", "requestId": format!("req_{req_seq}") } });
                            if write.send(Message::Text(req.to_string().into())).await.is_err() { break; }
                        }
                        ObsCmd::SaveReplay => {
                            req_seq += 1;
                            let req = json!({ "op": 6, "d": { "requestType": "SaveReplayBuffer", "requestId": format!("req_{req_seq}") } });
                            if write.send(Message::Text(req.to_string().into())).await.is_err() { break; }
                        }
                        ObsCmd::StepScene(delta) => {
                            let next_scene = {
                                let st = state.lock().await;
                                if st.scenes.is_empty() {
                                    None
                                } else {
                                    let cur = st.scenes.iter().position(|s| s == &st.scene).unwrap_or(0) as i32;
                                    let len = st.scenes.len() as i32;
                                    let next = ((cur + delta) % len + len) % len;
                                    st.scenes.get(next as usize).cloned()
                                }
                            };
                            if let Some(sc) = next_scene {
                                req_seq += 1;
                                let req = json!({
                                    "op": 6,
                                    "d": {
                                        "requestType": "SetCurrentProgramScene",
                                        "requestId": format!("req_{req_seq}"),
                                        "requestData": { "sceneName": sc }
                                    }
                                });
                                if write.send(Message::Text(req.to_string().into())).await.is_err() { break; }
                            }
                        }
                    }
                }
                msg_opt = read.next() => {
                    let Some(Ok(msg)) = msg_opt else { break; };
                    let Message::Text(text) = msg else { continue; };
                    let Ok(val) = serde_json::from_str::<Value>(&text) else { continue; };
                    let op = val.get("op").and_then(Value::as_u64).unwrap_or(0);
                    let d = val.get("d");

                    if op == 5 {
                        // Event from OBS
                        let ev_type = d.and_then(|x| x.get("eventType")).and_then(Value::as_str).unwrap_or("");
                        let ed = d.and_then(|x| x.get("eventData"));
                        let mut changed = false;
                        let mut st = state.lock().await;
                        match ev_type {
                            "StreamStateChanged" => {
                                if let Some(active) = ed.and_then(|x| x.get("outputActive")).and_then(Value::as_bool) {
                                    st.streaming = active;
                                    changed = true;
                                }
                            }
                            "RecordStateChanged" => {
                                if let Some(active) = ed.and_then(|x| x.get("outputActive")).and_then(Value::as_bool) {
                                    st.recording = active;
                                    changed = true;
                                }
                            }
                            "CurrentProgramSceneChanged" => {
                                if let Some(name) = ed.and_then(|x| x.get("sceneName")).and_then(Value::as_str) {
                                    st.scene = name.to_string();
                                    changed = true;
                                }
                            }
                            _ => {}
                        }
                        if changed {
                            notify.notify_one();
                        }
                    } else if op == 7 {
                        // RequestResponse from OBS
                        let rtype = d.and_then(|x| x.get("requestType")).and_then(Value::as_str).unwrap_or("");
                        let rd = d.and_then(|x| x.get("responseData"));
                        let mut changed = false;
                        let mut st = state.lock().await;
                        match rtype {
                            "GetStreamStatus" => {
                                if let Some(active) = rd.and_then(|x| x.get("outputActive")).and_then(Value::as_bool) {
                                    st.streaming = active;
                                    changed = true;
                                }
                            }
                            "GetRecordStatus" => {
                                if let Some(active) = rd.and_then(|x| x.get("outputActive")).and_then(Value::as_bool) {
                                    st.recording = active;
                                    changed = true;
                                }
                            }
                            "GetSceneList" => {
                                if let Some(cur) = rd.and_then(|x| x.get("currentProgramSceneName")).and_then(Value::as_str) {
                                    st.scene = cur.to_string();
                                    changed = true;
                                }
                                if let Some(arr) = rd.and_then(|x| x.get("scenes")).and_then(Value::as_array) {
                                    st.scenes = arr
                                        .iter()
                                        .filter_map(|s| s.get("sceneName").and_then(Value::as_str).map(|x| x.to_string()))
                                        .collect();
                                    st.scenes.reverse();
                                    changed = true;
                                }
                            }
                            _ => {}
                        }
                        if changed {
                            notify.notify_one();
                        }
                    }
                }
            }
        }

        {
            let mut st = state.lock().await;
            st.obs_connected = false;
        }
        notify.notify_one();
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}
