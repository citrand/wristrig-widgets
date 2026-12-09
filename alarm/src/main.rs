//! Alarms and a countdown timer for WristRig.
//!
//! Up to four alarms (once, daily or on weekdays) and one timer. When one goes off the app
//! raises a WristRig notification and loops a Windows alarm sound until it is stopped,
//! snoozed, or a minute has passed. Alarms are kept in `%APPDATA%\WristRig\alarm\alarms.json`
//! so they survive restarts and app updates.

mod logic;

use std::env;
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::PathBuf;
use std::time::Duration;

use chrono::Local;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;

use logic::{Book, Fired};

const WIDGET_ID: &str = "alarm";
const WIDGET_VERSION: &str = env!("CARGO_PKG_VERSION");

fn data_file() -> PathBuf {
    let base = env::var_os("APPDATA")
        .map(PathBuf::from)
        .or_else(|| env::current_exe().ok().and_then(|p| p.parent().map(|d| d.to_path_buf())))
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("WristRig").join("alarm").join("alarms.json")
}

fn load_book() -> Book {
    std::fs::read_to_string(data_file())
        .ok()
        .and_then(|raw| serde_json::from_str::<Book>(&raw).ok())
        .map(Book::sanitized)
        .unwrap_or_default()
}

fn save_book(book: &Book) {
    let path = data_file();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(raw) = serde_json::to_string_pretty(book) {
        let _ = std::fs::write(path, raw);
    }
}

/// Tell WristRig to pop a notification up. Failing is harmless: the sound still plays.
fn post_notification(http_url: &str, title: &str, content: &str) {
    let Some(authority) = http_url.strip_prefix("http://").and_then(|r| r.split('/').next()) else { return };
    let Some(addr) = authority.to_socket_addrs().ok().and_then(|mut a| a.next()) else { return };
    let Ok(mut stream) = TcpStream::connect_timeout(&addr, Duration::from_secs(2)) else { return };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let payload = json!({ "title": title, "content": content, "source": "Alarm", "timeout_ms": 10000 }).to_string();
    let request = format!(
        "POST /api/notifications HTTP/1.1\r\nHost: {authority}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
        payload.len()
    );
    if stream.write_all(request.as_bytes()).is_ok() {
        let mut reply = [0u8; 16];
        let _ = stream.read(&mut reply);
    }
}

#[cfg(windows)]
mod sound {
    use windows::Win32::Media::Audio::{PlaySoundW, SND_ASYNC, SND_FILENAME, SND_LOOP, SND_NODEFAULT};
    use windows::core::{HSTRING, PCWSTR};

    /// Loop one of the alarm sounds that ship with Windows (`Alarm01` .. `Alarm10`, `Ring01` ..).
    pub fn start(name: &str) {
        if name.eq_ignore_ascii_case("none") || !name.chars().all(|c| c.is_ascii_alphanumeric()) {
            return;
        }
        let windir = std::env::var("WINDIR").unwrap_or_else(|_| r"C:\Windows".to_string());
        let path = HSTRING::from(format!(r"{windir}\Media\{name}.wav"));
        unsafe {
            let _ = PlaySoundW(&path, None, SND_FILENAME | SND_ASYNC | SND_LOOP | SND_NODEFAULT);
        }
    }

    pub fn stop() {
        unsafe {
            let _ = PlaySoundW(PCWSTR::null(), None, SND_ASYNC);
        }
    }
}

#[cfg(not(windows))]
mod sound {
    pub fn start(_name: &str) {}
    pub fn stop() {}
}

#[tokio::main]
async fn main() {
    let ws_url = env::var("WRISTRIG_WS_URL").unwrap_or_else(|_| "ws://127.0.0.1:42100".to_string());
    let http_url = env::var("WRISTRIG_HTTP_URL").unwrap_or_else(|_| "http://127.0.0.1:42101".to_string());

    let mut book = load_book();
    let mut sound_name = "Alarm01".to_string();
    let mut snooze_minutes: i64 = 5;

    loop {
        let Ok((ws_stream, _)) = connect_async(&ws_url).await else {
            // Keep time even while WristRig's socket is away.
            tick(&mut book, &http_url, &sound_name);
            tokio::time::sleep(Duration::from_secs(1)).await;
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

        let mut sent: Option<Value> = None;
        loop {
            let view = book.view(Local::now().naive_local());
            if sent.as_ref() != Some(&view) {
                let msg = json!({ "type": "state_update", "widget": WIDGET_ID, "data": view });
                if write.send(Message::Text(msg.to_string().into())).await.is_err() {
                    break;
                }
                sent = Some(view);
            }
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_millis(500)) => {
                    tick(&mut book, &http_url, &sound_name);
                }
                msg_opt = read.next() => {
                    let Some(Ok(msg)) = msg_opt else { break };
                    let Message::Text(text) = msg else { continue };
                    let Ok(val) = serde_json::from_str::<Value>(&text) else { continue };
                    match val.get("type").and_then(Value::as_str) {
                        Some("shutdown") => {
                            sound::stop();
                            return;
                        }
                        Some("ui_event") => {
                            let event = val.get("event").and_then(Value::as_str).unwrap_or("");
                            let target = val.get("target").and_then(Value::as_str).unwrap_or("");
                            if event == "setting_changed" {
                                let text = val.get("value").and_then(Value::as_str).unwrap_or("");
                                match target {
                                    "sound" if !text.is_empty() => sound_name = text.to_string(),
                                    "snooze" => {
                                        snooze_minutes = text.trim_end_matches('m').parse().unwrap_or(5).clamp(1, 60);
                                    }
                                    _ => {}
                                }
                            } else {
                                let now = Local::now().naive_local();
                                let was_ringing = book.ringing.is_some();
                                if book.apply(target, now, snooze_minutes) {
                                    save_book(&book);
                                }
                                if was_ringing && book.ringing.is_none() {
                                    sound::stop();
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

/// Advance the clock: start ringing for whatever is due, stop a ring nobody answered.
fn tick(book: &mut Book, http_url: &str, sound_name: &str) {
    let now = Local::now().naive_local();
    let was_ringing = book.ringing.is_some();
    let fired = book.advance(now);
    if !fired.is_empty() {
        save_book(book);
        for item in &fired {
            let (title, content) = match item {
                Fired::Alarm(label) => (format!("Alarm {label}"), "Open Alarm to stop or snooze.".to_string()),
                Fired::Timer => ("Timer finished".to_string(), "Open Alarm to stop.".to_string()),
                Fired::Snooze(label) => (format!("Alarm {label}"), "Snooze is over.".to_string()),
            };
            let url = http_url.to_string();
            std::thread::spawn(move || post_notification(&url, &title, &content));
        }
        sound::start(sound_name);
    } else if was_ringing && book.ringing.is_none() {
        sound::stop();
    }
}
