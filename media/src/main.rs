//! Windows SMTC + Master Audio Volume Media Controller Managed Widget for WristRig.
//!
//! Reads currently playing media (Spotify, Chrome, Edge, YouTube Music, Apple Music, VLC, etc.)
//! via Windows GlobalSystemMediaTransportControls (SMTC) and controls playback & master volume.

use std::env;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;

const WIDGET_ID: &str = "media";
const WIDGET_VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, Clone, PartialEq, Eq)]
struct MediaSnapshot {
    title: String,
    artist: String,
    source: String,
    status: String,
    play_label: String,
    volume_label: String,
    /// Master volume in percent, for the volume slider.
    volume: u32,
}

impl Default for MediaSnapshot {
    fn default() -> Self {
        Self {
            title: "No media playing".to_string(),
            artist: "Start Spotify, YouTube, or any player".to_string(),
            source: "IDLE".to_string(),
            status: "STOPPED".to_string(),
            play_label: "Play".to_string(),
            volume_label: "VOL --%".to_string(),
            volume: 0,
        }
    }
}

#[tokio::main]
async fn main() {
    let ws_port: u16 = env::var("WRISTRIG_WS_PORT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(42100);
    let url = format!("ws://127.0.0.1:{ws_port}");

    let vol_step_pct = Arc::new(AtomicU32::new(5));
    let poll_ms = Arc::new(AtomicU64::new(1000));

    loop {
        let Ok((ws_stream, _)) = connect_async(&url).await else {
            tokio::time::sleep(Duration::from_secs(2)).await;
            continue;
        };

        let (mut write, mut read) = ws_stream.split();
        let register = json!({
            "type": "register",
            "protocol_version": 1,
            "widget": WIDGET_ID,
            "version": WIDGET_VERSION,
        });
        if write.send(Message::Text(register.to_string().into())).await.is_err() {
            tokio::time::sleep(Duration::from_secs(1)).await;
            continue;
        }

        let mut last_snapshot: Option<MediaSnapshot> = None;

        // Initial push
        let snap = tokio::task::spawn_blocking(read_media_snapshot)
            .await
            .unwrap_or_default();
        if write
            .send(Message::Text(snapshot_to_msg(&snap).into()))
            .await
            .is_err()
        {
            continue;
        }
        last_snapshot = Some(snap);

        loop {
            let interval = Duration::from_millis(poll_ms.load(Ordering::Relaxed).clamp(250, 5000));
            tokio::select! {
                _ = tokio::time::sleep(interval) => {
                    let snap = tokio::task::spawn_blocking(read_media_snapshot)
                        .await
                        .unwrap_or_default();
                    if last_snapshot.as_ref() != Some(&snap) {
                        if write.send(Message::Text(snapshot_to_msg(&snap).into())).await.is_err() {
                            break;
                        }
                        last_snapshot = Some(snap);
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
                            let payload = val.get("value");

                            if ev == "setting_changed" {
                                match target {
                                    "vol_step" => {
                                        if let Some(s) = payload.and_then(Value::as_str) {
                                            let pct = s.trim_end_matches('%').parse::<u32>().unwrap_or(5);
                                            vol_step_pct.store(pct.clamp(1, 25), Ordering::Relaxed);
                                        }
                                    }
                                    "poll_ms" => {
                                        if let Some(s) = payload.and_then(Value::as_str) {
                                            if let Ok(ms) = s.parse::<u64>() {
                                                poll_ms.store(ms.clamp(250, 5000), Ordering::Relaxed);
                                            }
                                        }
                                    }
                                    _ => {}
                                }
                            } else if ev == "click" || ev.is_empty() {
                                let step = vol_step_pct.load(Ordering::Relaxed) as f32 / 100.0;
                                let action = target.to_string();
                                let snap = tokio::task::spawn_blocking(move || {
                                    if let Some(percent) = parse_volume_target(&action) {
                                        // Dragging the slider sends many of these; answer at once.
                                        set_master_volume(percent / 100.0);
                                    } else {
                                        execute_media_action(&action, step);
                                        std::thread::sleep(Duration::from_millis(80));
                                    }
                                    read_media_snapshot()
                                })
                                .await
                                .unwrap_or_default();
                                if write.send(Message::Text(snapshot_to_msg(&snap).into())).await.is_err() {
                                    break;
                                }
                                last_snapshot = Some(snap);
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

fn snapshot_to_msg(snap: &MediaSnapshot) -> String {
    json!({
        "type": "state_update",
        "widget": WIDGET_ID,
        "data": {
            "title": snap.title,
            "artist": snap.artist,
            "source": snap.source,
            "status": snap.status,
            "play_label": snap.play_label,
            "volume_label": snap.volume_label,
            "volume": snap.volume,
        }
    })
    .to_string()
}

#[cfg(target_os = "windows")]
fn read_media_snapshot() -> MediaSnapshot {
    use windows::Media::Control::{
        GlobalSystemMediaTransportControlsSessionManager,
        GlobalSystemMediaTransportControlsSessionPlaybackStatus,
    };
    use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize};

    unsafe {
        let _ = RoInitialize(RO_INIT_MULTITHREADED);
    }

    let mut snap = MediaSnapshot::default();
    snap.volume_label = read_master_volume_label();
    snap.volume = read_master_volume_percent();

    let Ok(op) = GlobalSystemMediaTransportControlsSessionManager::RequestAsync() else {
        return snap;
    };
    let Ok(mgr) = op.get() else {
        return snap;
    };
    let Ok(session) = mgr.GetCurrentSession() else {
        return snap;
    };

    if let Ok(app_id) = session.SourceAppUserModelId() {
        let raw = app_id.to_string();
        let clean = raw
            .rsplit(['\\', '!'])
            .next()
            .unwrap_or(&raw)
            .trim_end_matches(".exe")
            .trim_end_matches(".EXE");
        if !clean.is_empty() {
            snap.source = clean.chars().take(16).collect();
        }
    }

    if let Ok(info) = session.GetPlaybackInfo() {
        if let Ok(st) = info.PlaybackStatus() {
            match st {
                GlobalSystemMediaTransportControlsSessionPlaybackStatus::Playing => {
                    snap.status = "PLAYING".to_string();
                    snap.play_label = "Pause".to_string();
                }
                GlobalSystemMediaTransportControlsSessionPlaybackStatus::Paused => {
                    snap.status = "PAUSED".to_string();
                    snap.play_label = "Play".to_string();
                }
                _ => {
                    snap.status = "STOPPED".to_string();
                    snap.play_label = "Play".to_string();
                }
            }
        }
    }

    if let Ok(props_op) = session.TryGetMediaPropertiesAsync() {
        if let Ok(props) = props_op.get() {
            if let Ok(t) = props.Title() {
                let s = t.to_string();
                if !s.trim().is_empty() {
                    snap.title = s;
                }
            }
            if let Ok(a) = props.Artist() {
                let s = a.to_string();
                if !s.trim().is_empty() {
                    snap.artist = s;
                } else if let Ok(al) = props.AlbumTitle() {
                    let al_s = al.to_string();
                    if !al_s.trim().is_empty() {
                        snap.artist = al_s;
                    }
                }
            }
        }
    }

    snap
}

#[cfg(target_os = "windows")]
fn execute_media_action(action: &str, vol_step: f32) {
    use windows::Media::Control::GlobalSystemMediaTransportControlsSessionManager;
    use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize};
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        VK_MEDIA_NEXT_TRACK, VK_MEDIA_PLAY_PAUSE, VK_MEDIA_PREV_TRACK,
    };

    unsafe {
        let _ = RoInitialize(RO_INIT_MULTITHREADED);
    }

    match action {
        "vol_up" => {
            adjust_master_volume(vol_step);
            return;
        }
        "vol_down" => {
            adjust_master_volume(-vol_step);
            return;
        }
        "mute" => {
            toggle_master_mute();
            return;
        }
        _ => {}
    }

    let handled = (|| -> Option<bool> {
        let mgr = GlobalSystemMediaTransportControlsSessionManager::RequestAsync()
            .ok()?
            .get()
            .ok()?;
        let session = mgr.GetCurrentSession().ok()?;
        let ok = match action {
            "play_pause" => session.TryTogglePlayPauseAsync().ok()?.get().ok()?,
            "next" => session.TrySkipNextAsync().ok()?.get().ok()?,
            "prev" => session.TrySkipPreviousAsync().ok()?.get().ok()?,
            _ => false,
        };
        Some(ok)
    })()
    .unwrap_or(false);

    if !handled {
        match action {
            "play_pause" => send_media_vk(VK_MEDIA_PLAY_PAUSE.0),
            "next" => send_media_vk(VK_MEDIA_NEXT_TRACK.0),
            "prev" => send_media_vk(VK_MEDIA_PREV_TRACK.0),
            _ => {}
        }
    }
}

#[cfg(target_os = "windows")]
fn send_media_vk(vk: u16) {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, SendInput, VIRTUAL_KEY,
    };
    let inputs = [
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(vk),
                    ..Default::default()
                },
            },
        },
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(vk),
                    dwFlags: KEYEVENTF_KEYUP,
                    ..Default::default()
                },
            },
        },
    ];
    unsafe {
        let _ = SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
    }
}

#[cfg(target_os = "windows")]
fn with_endpoint_volume<T>(f: impl FnOnce(&windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume) -> T) -> Option<T> {
    use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
    use windows::Win32::Media::Audio::{
        IMMDeviceEnumerator, MMDeviceEnumerator, eMultimedia, eRender,
    };
    use windows::Win32::System::Com::{
        CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
    };

    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()?;
        let device = enumerator
            .GetDefaultAudioEndpoint(eRender, eMultimedia)
            .ok()?;
        let vol: IAudioEndpointVolume = device.Activate(CLSCTX_ALL, None).ok()?;
        Some(f(&vol))
    }
}

#[cfg(target_os = "windows")]
fn read_master_volume_label() -> String {
    with_endpoint_volume(|vol| unsafe {
        let muted = vol.GetMute().map(|b| b.as_bool()).unwrap_or(false);
        let scalar = vol.GetMasterVolumeLevelScalar().unwrap_or(0.0);
        let pct = (scalar * 100.0).round() as i32;
        if muted {
            format!("MUTED ({pct}%)")
        } else {
            format!("VOL {pct}%")
        }
    })
    .unwrap_or_else(|| "VOL --%".to_string())
}

/// The slider's command arrives as the target `volume=<percent>`.
fn parse_volume_target(target: &str) -> Option<f32> {
    let percent = target.strip_prefix("volume=")?.trim().parse::<f32>().ok()?;
    percent.is_finite().then(|| percent.clamp(0.0, 100.0))
}

#[cfg(target_os = "windows")]
fn read_master_volume_percent() -> u32 {
    with_endpoint_volume(|vol| unsafe {
        (vol.GetMasterVolumeLevelScalar().unwrap_or(0.0) * 100.0).round().clamp(0.0, 100.0) as u32
    })
    .unwrap_or(0)
}

#[cfg(target_os = "windows")]
fn set_master_volume(scalar: f32) {
    let _ = with_endpoint_volume(|vol| unsafe {
        let _ = vol.SetMasterVolumeLevelScalar(scalar.clamp(0.0, 1.0), std::ptr::null());
        if scalar > 0.0 {
            let _ = vol.SetMute(false, std::ptr::null());
        }
    });
}

#[cfg(target_os = "windows")]
fn adjust_master_volume(delta: f32) {
    let _ = with_endpoint_volume(|vol| unsafe {
        if let Ok(cur) = vol.GetMasterVolumeLevelScalar() {
            let next = (cur + delta).clamp(0.0, 1.0);
            let _ = vol.SetMasterVolumeLevelScalar(next, std::ptr::null());
            if delta > 0.0 {
                let _ = vol.SetMute(false, std::ptr::null());
            }
        }
    });
}

#[cfg(target_os = "windows")]
fn toggle_master_mute() {
    let _ = with_endpoint_volume(|vol| unsafe {
        if let Ok(muted) = vol.GetMute() {
            let _ = vol.SetMute(!muted.as_bool(), std::ptr::null());
        }
    });
}

#[cfg(not(target_os = "windows"))]
fn read_media_snapshot() -> MediaSnapshot {
    MediaSnapshot::default()
}

#[cfg(not(target_os = "windows"))]
fn execute_media_action(_action: &str, _vol_step: f32) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slider_targets_carry_a_percentage() {
        assert_eq!(parse_volume_target("volume=42.5"), Some(42.5));
        assert_eq!(parse_volume_target("volume=250"), Some(100.0));
        assert_eq!(parse_volume_target("volume=-3"), Some(0.0));
        assert_eq!(parse_volume_target("volume=NaN"), None);
        assert_eq!(parse_volume_target("vol_up"), None);
    }
}
