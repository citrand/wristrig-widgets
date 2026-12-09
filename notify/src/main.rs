//! Desktop notification bridge for WristRig.
//!
//! Has no screen of its own: it reads the toasts other Windows apps raise (Discord, mail,
//! messengers, ...) and hands them to WristRig's notification pop-ups over the core's
//! `POST /api/notifications`.
//!
//! `wristrig-notify.exe --probe` prints whether Windows lets this program read notifications
//! and how many toasts it can read, without printing or forwarding any of them.

use std::collections::HashSet;
use std::env;
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;

const WIDGET_ID: &str = "notify";
const WIDGET_VERSION: &str = env!("CARGO_PKG_VERSION");
/// How often the notification centre is read. Windows only pushes changes to packaged apps.
const POLL: Duration = Duration::from_millis(1000);

/// One toast as read from Windows.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Toast {
    id: u32,
    app: String,
    lines: Vec<String>,
}

/// What the user chose in WristRig's settings.
#[derive(Debug)]
struct Options {
    /// Show only which app notified, not what it said.
    hide_text: AtomicBool,
    /// Seconds a pop-up stays; 0 leaves it to WristRig's own setting.
    timeout_secs: AtomicU64,
}

/// What the bridge reports back for display (`notify.status`, `notify.count`, `notify.last_app`).
#[derive(Debug, Clone, PartialEq, Eq)]
struct Status {
    status: String,
    count: u64,
    last_app: String,
}

/// The JSON body for the core, or `None` when there is nothing worth showing.
fn toast_to_payload(toast: &Toast, hide_text: bool, timeout_secs: u64) -> Option<Value> {
    let lines: Vec<&str> = toast.lines.iter().map(|l| l.trim()).filter(|l| !l.is_empty()).collect();
    let app = if toast.app.trim().is_empty() { "Windows" } else { toast.app.trim() };
    if lines.is_empty() && !hide_text {
        return None;
    }
    let (title, content) = if hide_text {
        (app.to_string(), String::new())
    } else {
        (clip(lines[0], 80), clip(&lines[1..].join(" "), 240))
    };
    let mut body = json!({ "title": title, "content": content, "source": app });
    if timeout_secs > 0 {
        body["timeout_ms"] = json!(timeout_secs * 1000);
    }
    Some(body)
}

/// Shorten to `max` characters, marking the cut.
fn clip(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// Toasts that were not there on the previous read. The first read only records what is
/// already in the notification centre, so starting the bridge does not replay old toasts.
struct Tracker {
    seen: HashSet<u32>,
    primed: bool,
}

impl Tracker {
    fn new() -> Self {
        Self { seen: HashSet::new(), primed: false }
    }

    fn fresh(&mut self, current: &[Toast]) -> Vec<Toast> {
        let fresh: Vec<Toast> = if self.primed {
            current.iter().filter(|t| !self.seen.contains(&t.id)).cloned().collect()
        } else {
            Vec::new()
        };
        // Forget dismissed toasts so the set does not grow for ever.
        self.seen = current.iter().map(|t| t.id).collect();
        self.primed = true;
        fresh
    }
}

/// Split `http://host:port` into its address; the core only ever listens on plain HTTP.
fn http_authority(url: &str) -> Option<String> {
    let rest = url.strip_prefix("http://")?;
    let authority = rest.split('/').next()?.trim();
    (!authority.is_empty()).then(|| authority.to_string())
}

fn post_notification(http_url: &str, body: &Value) -> std::io::Result<()> {
    let authority = http_authority(http_url)
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "not an http:// address"))?;
    let addr = authority
        .to_socket_addrs()?
        .next()
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "address did not resolve"))?;
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2))?;
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    let payload = body.to_string();
    let request = format!(
        "POST /api/notifications HTTP/1.1\r\nHost: {authority}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
        payload.len()
    );
    stream.write_all(request.as_bytes())?;
    let mut reply = [0u8; 32];
    let n = stream.read(&mut reply)?;
    let head = String::from_utf8_lossy(&reply[..n]);
    if head.contains(" 200") {
        Ok(())
    } else {
        Err(std::io::Error::other(format!("core answered: {}", head.lines().next().unwrap_or(""))))
    }
}

#[cfg(windows)]
mod toasts {
    use super::Toast;
    use windows::UI::Notifications::Management::{UserNotificationListener, UserNotificationListenerAccessStatus};
    use windows::UI::Notifications::{KnownNotificationBindings, NotificationKinds};

    pub struct Listener(UserNotificationListener);

    /// Ask Windows for access (it shows its own consent prompt the first time, where it
    /// supports one). `Err` carries a short reason for the status line.
    pub fn open() -> Result<Listener, String> {
        let listener = UserNotificationListener::Current().map_err(|e| format!("UNAVAILABLE ({})", e.code()))?;
        let status = listener
            .RequestAccessAsync()
            .and_then(|op| op.get())
            .or_else(|_| listener.GetAccessStatus())
            .map_err(|e| format!("UNAVAILABLE ({})", e.code()))?;
        if status == UserNotificationListenerAccessStatus::Allowed {
            Ok(Listener(listener))
        } else if status == UserNotificationListenerAccessStatus::Denied {
            Err("NO ACCESS".to_string())
        } else {
            Err("ACCESS NOT GRANTED".to_string())
        }
    }

    impl Listener {
        pub fn read(&self) -> Result<Vec<Toast>, String> {
            let list = self
                .0
                .GetNotificationsAsync(NotificationKinds::Toast)
                .and_then(|op| op.get())
                .map_err(|e| format!("READ FAILED ({})", e.code()))?;
            let mut out = Vec::new();
            for item in list {
                let Ok(id) = item.Id() else { continue };
                let app = item
                    .AppInfo()
                    .and_then(|info| info.DisplayInfo())
                    .and_then(|display| display.DisplayName())
                    .map(|name| name.to_string())
                    .unwrap_or_default();
                let mut lines = Vec::new();
                if let Ok(binding) = item
                    .Notification()
                    .and_then(|n| n.Visual())
                    .and_then(|v| v.GetBinding(&KnownNotificationBindings::ToastGeneric()?))
                {
                    if let Ok(elements) = binding.GetTextElements() {
                        for element in elements {
                            if let Ok(text) = element.Text() {
                                lines.push(text.to_string());
                            }
                        }
                    }
                }
                out.push(Toast { id, app, lines });
            }
            Ok(out)
        }
    }
}

#[cfg(not(windows))]
mod toasts {
    use super::Toast;
    pub struct Listener;
    pub fn open() -> Result<Listener, String> {
        Err("WINDOWS ONLY".to_string())
    }
    impl Listener {
        pub fn read(&self) -> Result<Vec<Toast>, String> {
            Ok(Vec::new())
        }
    }
}

/// Read the notification centre until the process ends, forwarding what is new.
fn watch(http_url: String, options: Arc<Options>, status: Arc<Mutex<Status>>) {
    let set_status = |text: &str| {
        if let Ok(mut s) = status.lock() {
            s.status = text.to_string();
        }
    };
    loop {
        let listener = match toasts::open() {
            Ok(listener) => listener,
            Err(reason) => {
                set_status(&reason);
                // The user may grant access in Windows settings while we run.
                std::thread::sleep(Duration::from_secs(10));
                continue;
            }
        };
        set_status("LISTENING");
        let mut tracker = Tracker::new();
        loop {
            match listener.read() {
                Ok(current) => {
                    for toast in tracker.fresh(&current) {
                        let hide = options.hide_text.load(Ordering::Relaxed);
                        let timeout = options.timeout_secs.load(Ordering::Relaxed);
                        let Some(body) = toast_to_payload(&toast, hide, timeout) else { continue };
                        if post_notification(&http_url, &body).is_ok() {
                            if let Ok(mut s) = status.lock() {
                                s.count += 1;
                                s.last_app = body["source"].as_str().unwrap_or("").to_string();
                            }
                        }
                    }
                    set_status("LISTENING");
                }
                Err(reason) => {
                    set_status(&reason);
                    break;
                }
            }
            std::thread::sleep(POLL);
        }
        std::thread::sleep(Duration::from_secs(5));
    }
}

fn status_msg(status: &Status) -> String {
    json!({
        "type": "state_update",
        "widget": WIDGET_ID,
        "data": { "status": status.status, "count": status.count, "last_app": status.last_app }
    })
    .to_string()
}

fn probe() {
    match toasts::open() {
        Ok(listener) => match listener.read() {
            Ok(list) => {
                let readable = list.iter().filter(|t| toast_to_payload(t, false, 0).is_some()).count();
                let named = list.iter().filter(|t| !t.app.trim().is_empty()).count();
                println!(
                    "access: allowed | toasts in the notification centre: {} | with readable text: {readable} | with an app name: {named}",
                    list.len()
                );
            }
            Err(reason) => println!("access: allowed | {reason}"),
        },
        Err(reason) => println!("access: {reason}"),
    }
}

#[tokio::main]
async fn main() {
    if env::args().any(|a| a == "--probe") {
        probe();
        return;
    }

    let ws_url = env::var("WRISTRIG_WS_URL").unwrap_or_else(|_| "ws://127.0.0.1:42100".to_string());
    let http_url = env::var("WRISTRIG_HTTP_URL").unwrap_or_else(|_| "http://127.0.0.1:42101".to_string());

    let options = Arc::new(Options { hide_text: AtomicBool::new(false), timeout_secs: AtomicU64::new(0) });
    let status = Arc::new(Mutex::new(Status {
        status: "STARTING".to_string(),
        count: 0,
        last_app: String::new(),
    }));
    {
        let (options, status) = (Arc::clone(&options), Arc::clone(&status));
        std::thread::spawn(move || watch(http_url, options, status));
    }

    // The socket is only for settings, the status line and the core's shutdown request.
    loop {
        let Ok((ws_stream, _)) = connect_async(&ws_url).await else {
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

        let mut sent: Option<Status> = None;
        loop {
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_millis(1000)) => {
                    let now = status.lock().map(|s| s.clone()).ok();
                    if now.is_some() && now != sent {
                        let msg = status_msg(now.as_ref().unwrap());
                        if write.send(Message::Text(msg.into())).await.is_err() {
                            break;
                        }
                        sent = now;
                    }
                }
                msg_opt = read.next() => {
                    let Some(Ok(msg)) = msg_opt else { break };
                    let Message::Text(text) = msg else { continue };
                    let Ok(val) = serde_json::from_str::<Value>(&text) else { continue };
                    match val.get("type").and_then(Value::as_str) {
                        Some("shutdown") => return,
                        Some("ui_event") if val.get("event").and_then(Value::as_str) == Some("setting_changed") => {
                            let payload = val.get("value");
                            match val.get("target").and_then(Value::as_str).unwrap_or("") {
                                "hide_text" => {
                                    let on = payload.map(setting_is_on).unwrap_or(false);
                                    options.hide_text.store(on, Ordering::Relaxed);
                                }
                                "timeout" => {
                                    let secs = payload.map(setting_seconds).unwrap_or(0);
                                    options.timeout_secs.store(secs, Ordering::Relaxed);
                                }
                                _ => {}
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

/// Toggles arrive as booleans or as "ON" / "OFF" style text.
fn setting_is_on(value: &Value) -> bool {
    match value {
        Value::Bool(b) => *b,
        Value::String(s) => matches!(s.trim().to_ascii_lowercase().as_str(), "on" | "true" | "1" | "yes"),
        _ => false,
    }
}

/// "5s" -> 5; "Default" or anything else -> 0.
fn setting_seconds(value: &Value) -> u64 {
    match value {
        Value::Number(n) => n.as_u64().unwrap_or(0).min(60),
        Value::String(s) => s.trim().trim_end_matches('s').parse::<u64>().unwrap_or(0).min(60),
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn toast(id: u32, app: &str, lines: &[&str]) -> Toast {
        Toast { id, app: app.to_string(), lines: lines.iter().map(|l| l.to_string()).collect() }
    }

    #[test]
    fn first_line_is_the_title_and_the_rest_the_message() {
        let body = toast_to_payload(&toast(1, "Discord", &["Alex", "are you there?", "  ", "join us"]), false, 0).unwrap();
        assert_eq!(body, json!({ "title": "Alex", "content": "are you there? join us", "source": "Discord" }));

        let body = toast_to_payload(&toast(1, "", &["Battery low"]), false, 5).unwrap();
        assert_eq!(body, json!({ "title": "Battery low", "content": "", "source": "Windows", "timeout_ms": 5000 }));

        assert!(toast_to_payload(&toast(1, "Mail", &["", " "]), false, 0).is_none(), "nothing to show");
    }

    #[test]
    fn hidden_text_only_names_the_app() {
        let body = toast_to_payload(&toast(1, "Mail", &["Subject", "secret body"]), true, 0).unwrap();
        assert_eq!(body, json!({ "title": "Mail", "content": "", "source": "Mail" }));
    }

    #[test]
    fn long_text_is_cut_on_a_character_boundary() {
        let long = "あ".repeat(300);
        let body = toast_to_payload(&toast(1, "App", &["t", &long]), false, 0).unwrap();
        let content = body["content"].as_str().unwrap();
        assert_eq!(content.chars().count(), 240);
        assert!(content.ends_with('…'));
    }

    #[test]
    fn old_toasts_are_not_replayed_and_each_new_one_is_reported_once() {
        let mut tracker = Tracker::new();
        let a = toast(1, "A", &["a"]);
        let b = toast(2, "B", &["b"]);
        assert!(tracker.fresh(&[a.clone()]).is_empty(), "already there at start");
        assert_eq!(tracker.fresh(&[a.clone(), b.clone()]), vec![b.clone()]);
        assert!(tracker.fresh(&[a.clone(), b.clone()]).is_empty());
        // Dismissed and raised again under a new id counts as new.
        assert!(tracker.fresh(&[a.clone()]).is_empty());
        assert_eq!(tracker.fresh(&[a, toast(3, "B", &["b"])]).len(), 1);
    }

    #[test]
    fn settings_values_are_read_in_the_forms_the_core_sends() {
        assert!(setting_is_on(&json!(true)) && setting_is_on(&json!("ON")) && !setting_is_on(&json!("OFF")));
        assert_eq!(setting_seconds(&json!("5s")), 5);
        assert_eq!(setting_seconds(&json!("Default")), 0);
        assert_eq!(http_authority("http://127.0.0.1:42101").as_deref(), Some("127.0.0.1:42101"));
        assert_eq!(http_authority("https://example.com"), None);
    }

    #[test]
    fn posts_reach_a_listening_core_and_a_refusal_is_an_error() {
        use std::net::TcpListener;
        for (reply, ok) in [("HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nOK", true), ("HTTP/1.1 415 Nope\r\n\r\n", false)] {
            let server = TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}", server.local_addr().unwrap());
            let handle = std::thread::spawn(move || {
                let (mut socket, _) = server.accept().unwrap();
                let mut buf = vec![0u8; 4096];
                let n = socket.read(&mut buf).unwrap();
                socket.write_all(reply.as_bytes()).unwrap();
                String::from_utf8_lossy(&buf[..n]).to_string()
            });
            let result = post_notification(&url, &json!({ "title": "通知", "content": "x" }));
            let request = handle.join().unwrap();
            assert_eq!(result.is_ok(), ok);
            assert!(request.starts_with("POST /api/notifications HTTP/1.1"));
            assert!(request.contains("Content-Type: application/json"));
            assert!(request.ends_with(r#"{"content":"x","title":"通知"}"#), "{request}");
        }
    }
}
