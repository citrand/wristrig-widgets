#![recursion_limit = "256"]

//! WristRig Unified Zero-Copy GPU PC Window Capture & PWA App Host (`wristrig-desktop`).
//!
//! - Captures up to 4 PC windows simultaneously via Windows.Graphics.Capture (WGC) +
//!   D3D11 `D3D11_RESOURCE_MISC_SHARED` zero-copy GPU textures at 60-90 FPS.
//! - Discovers installed browsers and the Windows default browser from the registry
//!   and lets users generate zero-process declarative PWA Apps (`apps/pwa-<slug>/app.json`)
//!   directly from VR using URL keys, clipboard paste, or presets, triggering live app rescan.
//! - Hosts every generated PWA App's floating VR window (launch -> capture -> VR click/scroll
//!   -> Back/Forward/Reload hotkeys -> auto-close on VR panel close).

use std::collections::{HashMap, HashSet};
use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Map, Value, json};
use tokio::sync::{Notify, mpsc};
use tokio::time::sleep;
use tokio_tungstenite::{connect_async, tungstenite::Message};

const MAX_SLOTS: usize = 4;
const OS_DEFAULT: &str = "OS Default";
const MAX_URL_CHARS: usize = 2048;
/// How long a hidden or closed slot keeps its capture session before it is released.
const SESSION_LINGER: Duration = Duration::from_millis(2000);
/// How long to wait before starting a capture again for a target that just failed.
const CAPTURE_RETRY_DELAY: Duration = Duration::from_millis(1000);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CaptureTarget {
    Monitor {
        hmonitor: isize,
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    },
    Window(isize),
}

#[derive(Debug, Clone)]
struct WindowEntry {
    target: CaptureTarget,
    title: String,
}

#[derive(Debug, Clone, PartialEq)]
struct InstalledBrowser {
    name: String,
    exe_path: Option<String>,
    supports_app_flag: bool,
}

impl InstalledBrowser {
    fn from_exe(exe: String) -> Self {
        let filename = exe.rsplit(['/', '\\']).next().unwrap_or(&exe);
        let (name, supports_app_flag) = match filename.to_ascii_lowercase().as_str() {
            "msedge.exe" => ("Microsoft Edge", true),
            "chrome.exe" => ("Google Chrome", true),
            "brave.exe" => ("Brave", true),
            "vivaldi.exe" => ("Vivaldi", true),
            "chromium.exe" => ("Chromium", true),
            "opera.exe" => ("Opera", true),
            "firefox.exe" => ("Firefox", false),
            _ => (filename, false),
        };
        Self { name: name.to_string(), exe_path: Some(exe), supports_app_flag }
    }
}

struct BrowserChoices {
    os_default: InstalledBrowser,
    installed: Vec<InstalledBrowser>,
}

impl BrowserChoices {
    /// The flag records when an explicit preference had to fall back to Windows.
    fn resolve(&self, option: &str) -> (&InstalledBrowser, bool) {
        if option == OS_DEFAULT || option == self.os_default.name {
            return (&self.os_default, false);
        }
        match self.installed.iter().find(|browser| browser.name == option) {
            Some(browser) => (browser, false),
            None => (&self.os_default, true),
        }
    }
}

#[derive(Default)]
struct UrlDraft {
    text: String,
    shift: bool,
}

impl UrlDraft {
    fn replace(&mut self, text: String) -> &'static str {
        if text.chars().count() > MAX_URL_CHARS {
            return "URL exceeds 2048 characters";
        }
        self.text = text;
        self.shift = false;
        "Ready"
    }

    fn edit_key(&mut self, key: &str) -> Option<&'static str> {
        let insert = match key {
            "clear" => return Some(self.replace(String::new())),
            "backspace" => {
                self.text.pop();
                return Some("Editing");
            }
            "shift" => {
                self.shift = !self.shift;
                return Some("Editing");
            }
            "https" => "https://",
            "www" => "www.",
            "com" => ".com",
            "jp" => ".jp",
            "net" => ".net",
            "org" => ".org",
            "io" => ".io",
            "colon" => ":",
            "dot" => ".",
            "slash" => "/",
            "dash" => "-",
            "underscore" => "_",
            "question" => "?",
            "equals" => "=",
            "amp" => "&",
            "percent" => "%",
            "hash" => "#",
            "at" => "@",
            "tilde" => "~",
            "plus" => "+",
            key if key.len() == 1 && (key.as_bytes()[0].is_ascii_alphanumeric()
                || "./-_?=&%#@~+".contains(key)) => key,
            _ => return None,
        };
        if self.text.chars().count() + insert.len() > MAX_URL_CHARS {
            return Some("URL exceeds 2048 characters");
        }
        if self.shift && key.len() == 1 && key.as_bytes()[0].is_ascii_alphabetic() {
            self.text.push((key.as_bytes()[0] as char).to_ascii_uppercase());
            self.shift = false;
        } else {
            self.text.push_str(insert);
        }
        Some("Editing")
    }

    // The core renders text on one line. Keep the insertion point visible on long URLs.
    fn preview(&self) -> String {
        let mut columns = 0;
        for (i, c) in self.text.char_indices().rev() {
            columns += if c.is_ascii() { 1 } else { 2 };
            if columns > 82 {
                return format!("…{}", &self.text[i + c.len_utf8()..]);
            }
        }
        self.text.clone()
    }
}

#[derive(Debug, Clone)]
struct SlotState {
    active: bool,
    selected_idx: usize,
    status: String,
    gpu_handle: u64,
    gpu_w: u32,
    gpu_h: u32,
}

impl Default for SlotState {
    fn default() -> Self {
        Self {
            active: false,
            selected_idx: 0,
            status: "Ready".to_string(),
            gpu_handle: 0,
            gpu_w: 0,
            gpu_h: 0,
        }
    }
}

#[derive(Debug, Clone)]
struct PwaRuntimeState {
    slug: String,
    url: String,
    title: String,
    status: String,
    active: bool,
    hwnd: Option<isize>,
    owned_hwnd: Option<isize>,
    gpu_handle: u64,
    gpu_w: u32,
    gpu_h: u32,
}

struct DesktopState {
    windows: Vec<WindowEntry>,
    slots: [SlotState; MAX_SLOTS],
    fps: u64,
    allow_click: bool,
    /// Two-phase VR left click vs drag: `(target, start_u, start_v, pressed_at, dragging)`.
    pending_left: Option<(String, f32, f32, std::time::Instant, bool)>,
    // Integrated Browser / PWA Creator & Host state
    browsers: BrowserChoices,
    browser_option: String,
    pwa_mode: bool,
    pwa_draft: UrlDraft,
    pwa_creator_status: String,
    pwas: HashMap<String, PwaRuntimeState>,
}

impl DesktopState {
    fn new() -> Self {
        let mut s = Self {
            windows: Vec::new(),
            slots: std::array::from_fn(|_| SlotState::default()),
            fps: 60,
            allow_click: true,
            pending_left: None,
            browsers: discover_installed_browsers(),
            browser_option: OS_DEFAULT.to_string(),
            pwa_mode: true,
            pwa_draft: UrlDraft::default(),
            pwa_creator_status: "Enter or paste a URL".to_string(),
            pwas: HashMap::new(),
        };
        s.refresh_windows();
        s
    }

    fn current_browser(&self) -> InstalledBrowser {
        self.browsers.resolve(&self.browser_option).0.clone()
    }

    fn refresh_windows(&mut self) {
        let prev_targets: [Option<CaptureTarget>; MAX_SLOTS] =
            std::array::from_fn(|i| self.window_for_slot(i).map(|w| w.target));
        self.windows = win32_wgc::enumerate_targets();
        for i in 0..MAX_SLOTS {
            if let Some(prev) = prev_targets[i] {
                if let Some(idx) = self.windows.iter().position(|w| w.target == prev) {
                    self.slots[i].selected_idx = idx;
                } else {
                    self.slots[i].selected_idx = i.min(self.windows.len().saturating_sub(1));
                }
            } else {
                self.slots[i].selected_idx = i.min(self.windows.len().saturating_sub(1));
            }
            self.slots[i].status = format!("{} srcs", self.windows.len());
        }
    }

    fn open_slot(&mut self, slot_idx: usize) {
        if slot_idx >= MAX_SLOTS {
            return;
        }
        self.refresh_windows();
        let used: Vec<usize> = self
            .slots
            .iter()
            .enumerate()
            .filter(|(i, s)| *i != slot_idx && s.active)
            .map(|(_, s)| s.selected_idx)
            .collect();
        let chosen = (0..self.windows.len())
            .find(|idx| !used.contains(idx))
            .unwrap_or(0);
        self.slots[slot_idx].active = true;
        self.slots[slot_idx].selected_idx = chosen;
        self.slots[slot_idx].gpu_handle = 0;
        self.slots[slot_idx].status = if self.windows.is_empty() {
            "0 wins".to_string()
        } else {
            format!("{}/{}", chosen + 1, self.windows.len())
        };
    }

    fn close_slot(&mut self, slot_idx: usize) {
        if slot_idx < MAX_SLOTS {
            self.slots[slot_idx].active = false;
            self.slots[slot_idx].gpu_handle = 0;
            self.slots[slot_idx].gpu_w = 0;
            self.slots[slot_idx].gpu_h = 0;
        }
    }

    fn window_for_slot(&self, slot_idx: usize) -> Option<&WindowEntry> {
        let slot = self.slots.get(slot_idx)?;
        self.windows.get(slot.selected_idx)
    }

    fn next_window(&mut self, slot_idx: usize) {
        if slot_idx >= MAX_SLOTS {
            return;
        }
        if self.windows.is_empty() {
            self.refresh_windows();
            return;
        }
        let next = (self.slots[slot_idx].selected_idx + 1) % self.windows.len();
        self.slots[slot_idx].selected_idx = next;
        self.slots[slot_idx].status = format!("{}/{}", next + 1, self.windows.len());
    }

    fn prev_window(&mut self, slot_idx: usize) {
        if slot_idx >= MAX_SLOTS {
            return;
        }
        if self.windows.is_empty() {
            self.refresh_windows();
            return;
        }
        let cur = self.slots[slot_idx].selected_idx;
        let prev = if cur == 0 {
            self.windows.len() - 1
        } else {
            cur - 1
        };
        self.slots[slot_idx].selected_idx = prev;
        self.slots[slot_idx].status = format!("{}/{}", prev + 1, self.windows.len());
    }

    fn state_payload(&self) -> Value {
        let mut data = Map::new();
        for i in 0..MAX_SLOTS {
            let n = i + 1;
            let title = self
                .window_for_slot(i)
                .map(|w| w.title.clone())
                .unwrap_or_else(|| "No window found".to_string());
            let counter = if self.windows.is_empty() {
                "0/0".to_string()
            } else {
                format!("{}/{}", self.slots[i].selected_idx + 1, self.windows.len())
            };
            data.insert(format!("s{n}_title"), Value::String(title));
            data.insert(format!("s{n}_counter"), Value::String(counter));
            data.insert(
                format!("s{n}_status"),
                Value::String(self.slots[i].status.clone()),
            );
            data.insert(
                format!("s{n}_gpu_handle"),
                Value::from(self.slots[i].gpu_handle),
            );
            data.insert(format!("s{n}_gpu_w"), Value::from(self.slots[i].gpu_w));
            data.insert(format!("s{n}_gpu_h"), Value::from(self.slots[i].gpu_h));
        }

        // Publish selectable Displays & Windows list for the in-VR dropdown picker.
        let sources_arr: Vec<Value> = self
            .windows
            .iter()
            .map(|w| {
                let kind = match w.target {
                    CaptureTarget::Monitor { .. } => "DISPLAY",
                    CaptureTarget::Window(_) => "WINDOW",
                };
                json!({
                    "title": w.title,
                    "source": kind,
                    "content": ""
                })
            })
            .collect();
        data.insert("sources".into(), Value::Array(sources_arr));

        // PWA Creator UI state
        data.insert("pwa_url".into(), Value::String(self.pwa_draft.text.clone()));
        data.insert(
            "pwa_url_preview".into(),
            Value::String(if self.pwa_draft.text.is_empty() {
                "Press here to type a web address".to_string()
            } else {
                self.pwa_draft.preview()
            }),
        );
        data.insert("pwa_shift_label".into(), json!(if self.pwa_draft.shift { "Shift on" } else { "Shift" }));
        let (browser, fallback) = self.browsers.resolve(&self.browser_option);
        let using_default = fallback || self.browser_option == OS_DEFAULT;
        data.insert(
            "pwa_engine".into(),
            Value::String(if using_default && browser.exe_path.is_some() {
                format!("{OS_DEFAULT} ({})", browser.name)
            } else {
                browser.name.clone()
            }),
        );
        data.insert(
            "pwa_status".into(),
            Value::String(if fallback {
                format!("{}  •  {} unavailable, using {OS_DEFAULT}", self.pwa_creator_status, self.browser_option)
            } else {
                self.pwa_creator_status.clone()
            }),
        );

        // Hosted PWA window slots (`pwa_<slug>_*`)
        for pwa in self.pwas.values() {
            let p = &pwa.slug;
            data.insert(format!("pwa_{p}_title"), Value::String(pwa.title.clone()));
            data.insert(format!("pwa_{p}_status"), Value::String(pwa.status.clone()));
            data.insert(
                format!("pwa_{p}_gpu_handle"),
                Value::from(pwa.gpu_handle),
            );
            data.insert(format!("pwa_{p}_gpu_w"), Value::from(pwa.gpu_w));
            data.insert(format!("pwa_{p}_gpu_h"), Value::from(pwa.gpu_h));
        }

        json!({
            "type": "state_update",
            "widget": "desktop",
            "data": data
        })
    }
}

fn parse_slot_index(s: &str) -> Option<usize> {
    let digits = s.rsplit('_').next()?;
    let n: usize = digits.parse().ok()?;
    if (1..=MAX_SLOTS).contains(&n) {
        Some(n - 1)
    } else {
        None
    }
}

fn extract_host(url: &str) -> String {
    let trimmed = url
        .trim()
        .strip_prefix("https://")
        .or_else(|| url.trim().strip_prefix("http://"))
        .unwrap_or(url.trim());
    let host = trimmed.split('/').next().unwrap_or("");
    host.strip_prefix("www.").unwrap_or(host).to_string()
}

fn url_to_slug_and_name(url: &str) -> (String, String) {
    let host = extract_host(url);
    let first = host.split('.').next().unwrap_or("web");
    let slug: String = first
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .take(18)
        .collect();
    let slug = if slug.is_empty() {
        "web".to_string()
    } else {
        slug
    };
    let display_name = match slug.as_str() {
        "x" => "X".to_string(),
        "youtube" => "YouTube".to_string(),
        "music" => "YT Music".to_string(),
        "discord" => "Discord".to_string(),
        "vrchat" => "VRChat".to_string(),
        _ => {
            let mut chars = slug.chars();
            match chars.next() {
                Some(c) => format!("{}{}", c.to_ascii_uppercase(), chars.as_str()),
                None => "PWA".to_string(),
            }
        }
    };
    (slug, display_name)
}

fn normalize_url_input(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        Some(trimmed.to_string())
    } else if trimmed.contains('.') && !trimmed.contains(' ') {
        Some(format!("https://{trimmed}"))
    } else {
        let mut encoded = String::with_capacity(trimmed.len() * 2);
        for b in trimmed.bytes() {
            match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                    encoded.push(b as char);
                }
                b' ' => encoded.push('+'),
                _ => encoded.push_str(&format!("%{b:02X}")),
            }
        }
        Some(format!("https://www.google.com/search?q={encoded}"))
    }
}

fn resolve_apps_dir() -> Option<PathBuf> {
    let exe = env::current_exe().ok()?;
    let desktop_dir = exe.parent()?;
    let apps_dir = desktop_dir.parent()?;
    Some(apps_dir.to_path_buf())
}

/// Generate a zero-process declarative PWA App (`apps/pwa-<slug>/app.json`) hosted by `desktop`.
fn create_pwa_widget_manifest(url: &str) -> Result<(String, String), String> {
    let apps_dir = resolve_apps_dir().ok_or_else(|| "apps dir not found".to_string())?;
    let (slug, display_name) = url_to_slug_and_name(url);
    let app_id = format!("pwa-{slug}");
    let host = extract_host(url);
    let target_dir = apps_dir.join(&app_id);
    fs::create_dir_all(&target_dir).map_err(|e| e.to_string())?;
    let icon_value = if download_pwa_favicon(&host, &target_dir.join("icon.png")) {
        "icon.png"
    } else {
        "browser"
    };

    let manifest = json!({
        "id": app_id,
        "name": display_name,
        "version": "1.0.0",
        "author": "Generated via WristRig Desktop",
        "license": "MIT",
        "description": format!("VR PWA App for {url} (hosted by Desktop WGC)"),
        "tags": ["pwa", "web"],
        "min_wristrig_version": "0.1.0",
        "icon": icon_value,
        "actions": {
            "open": {
                "label": display_name,
                "presentation": "floating",
                "floating": {
                    "title": display_name,
                    "width_meters": 0.96,
                    "distance_meters": 0.95,
                    "curvature": 0.04,
                    "canvas_width": 980,
                    "canvas_height": 146,
                    "host_widget": "desktop",
                    "host_payload": {
                        "url": url,
                        "slug": slug,
                        "name": display_name
                    },
                    "video_source": {
                        "handle_key": format!("desktop.pwa_{slug}_gpu_handle"),
                        "width_key": format!("desktop.pwa_{slug}_gpu_w"),
                        "height_key": format!("desktop.pwa_{slug}_gpu_h"),
                        "widget_id": "desktop",
                        "target": app_id
                    },
                    "content": {
                        "type": "row",
                        "gap": 8,
                        "align": "center",
                        "children": [
                            { "type": "button", "w": 56, "h": 44, "shape": "pill", "label": "<",      "on_click": format!("widget:desktop:pwa_back:{app_id}") },
                            { "type": "button", "w": 56, "h": 44, "shape": "pill", "label": ">",      "on_click": format!("widget:desktop:pwa_fwd:{app_id}") },
                            { "type": "button", "w": 84, "h": 44, "shape": "pill", "label": "Reload", "on_click": format!("widget:desktop:pwa_reload:{app_id}") },
                            {
                                "type": "row",
                                "flex": 1,
                                "h": 44,
                                "padding": 12,
                                "align": "center",
                                "card": "surface",
                                "radius": 14,
                                "children": [
                                    { "type": "text", "flex": 1, "text": format!("{{desktop.pwa_{slug}_title}}"), "size": 15, "color": "text" },
                                    { "type": "text", "text": format!("{host} • {{desktop.pwa_{slug}_status}}"), "size": 12, "font": "mono", "color": "muted" }
                                ]
                            },
                            { "type": "button", "w": 100, "h": 44, "shape": "pill", "label": "Full Win", "on_click": format!("widget:desktop:pwa_full:{app_id}") }
                        ]
                    }
                }
            }
        }
    });

    let json_str = serde_json::to_string_pretty(&manifest).map_err(|e| e.to_string())?;
    fs::write(target_dir.join("app.json"), json_str).map_err(|e| e.to_string())?;
    Ok((app_id, display_name))
}

/// Download a crisp PNG favicon for `host` into `dest` using system `curl.exe` (no extra crates, no console flash).
fn download_pwa_favicon(host: &str, dest: &std::path::Path) -> bool {
    if host.is_empty() || host.contains(char::is_whitespace) {
        return false;
    }
    let favicon_url = format!("https://www.google.com/s2/favicons?domain={host}&sz=128");
    let mut cmd = Command::new("curl.exe");
    cmd.args(["-fsSL", "--max-time", "4", "-o"])
        .arg(dest)
        .arg(&favicon_url);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    if let Ok(status) = cmd.status() {
        if status.success() {
            if let Ok(bytes) = fs::read(dest) {
                // Verify PNG magic signature `\x89PNG\r\n\x1a\n` and non-trivial payload.
                if bytes.len() >= 64 && bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
                    return true;
                }
            }
        }
    }
    let _ = fs::remove_file(dest);
    false
}

fn discover_installed_browsers() -> BrowserChoices {
    #[cfg(windows)]
    let (found, default_exe) = (win32_wgc::enumerate_os_browsers(), win32_wgc::default_browser_exe());
    #[cfg(not(windows))]
    let (found, default_exe): (Vec<InstalledBrowser>, Option<String>) = (Vec::new(), None);

    // Name browsers by their executable so they match the fixed option list in app.json.
    let installed = found
        .into_iter()
        .filter_map(|b| {
            let mut named = InstalledBrowser::from_exe(b.exe_path?);
            named.supports_app_flag |= b.supports_app_flag && !is_gecko_exe(named.exe_path.as_deref());
            Some(named)
        })
        .collect();
    let os_default = match default_exe {
        Some(exe) => InstalledBrowser::from_exe(exe),
        // Unknown default: hand the URL to Windows and let it pick.
        None => InstalledBrowser { name: OS_DEFAULT.to_string(), exe_path: None, supports_app_flag: false },
    };
    BrowserChoices { os_default, installed }
}

fn is_gecko_exe(exe: Option<&str>) -> bool {
    let lower = exe.unwrap_or("").to_ascii_lowercase();
    ["firefox", "floorp", "waterfox", "librewolf", "zen"].iter().any(|n| lower.contains(n))
}

/// The executable named by a registry `shell\open\command` value, e.g.
/// `"C:\Program Files\App\app.exe" --single-argument %1` or `C:\App\app.exe -url "%1"`.
fn exe_path_from_command(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let path = if let Some(rest) = trimmed.strip_prefix('"') {
        rest.split('"').next().unwrap_or("").trim()
    } else {
        // An unquoted path may contain spaces: it ends with its `.exe`.
        let lower = trimmed.to_ascii_lowercase();
        match lower.find(".exe") {
            Some(end) => trimmed[..end + 4].trim(),
            None => trimmed.split_whitespace().next().unwrap_or(""),
        }
    };
    (!path.is_empty()).then(|| path.to_string())
}

#[cfg(windows)]
async fn launch_browser_and_find_hwnd(
    browser: &InstalledBrowser,
    pwa_mode: bool,
    url: &str,
) -> Option<(isize, bool)> {
    let expected_exe = browser
        .exe_path
        .as_deref()
        .and_then(|p| std::path::Path::new(p).file_name())
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase());

    let before: HashSet<isize> = win32_wgc::list_browser_hwnds(expected_exe.as_deref())
        .into_iter()
        .collect();

    if let Some(exe) = &browser.exe_path {
        let mut cmd = Command::new(exe);
        cmd.arg("--new-window");
        if browser.supports_app_flag {
            cmd.arg("--disable-backgrounding-occluded-windows");
            cmd.arg("--disable-renderer-backgrounding");
            cmd.arg("--disable-features=CalculateNativeWinOcclusion");
            cmd.arg("--window-size=1280,720");
            if pwa_mode {
                cmd.arg(format!("--app={url}"));
            } else {
                cmd.arg(url);
            }
        } else {
            cmd.arg(url);
        }
        let _ = cmd.spawn();
    } else {
        win32_wgc::open_default_url(url);
    }

    for _ in 0..60 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        let current = win32_wgc::list_browser_hwnds(expected_exe.as_deref());
        if let Some(&new_hwnd) = current.iter().find(|h| !before.contains(h)) {
            return Some((new_hwnd, true));
        }
    }

    win32_wgc::list_browser_hwnds(expected_exe.as_deref())
        .into_iter()
        .next()
        .map(|h| (h, false))
}

#[cfg(windows)]
mod win32_wgc {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::{Arc, Mutex};

    use windows::Foundation::{TimeSpan, TypedEventHandler};
    use windows::Graphics::Capture::{
        Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
    };
    use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
    use windows::Graphics::DirectX::DirectXPixelFormat;
    use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, RECT, WPARAM};
    use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0};
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_BIND_SHADER_RESOURCE, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_RESOURCE_MISC_SHARED,
        D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11CreateDevice,
        ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D,
    };
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
    use windows::Win32::Graphics::Dxgi::{IDXGIDevice, IDXGIResource};
    use windows::Win32::Graphics::Gdi::{
        EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFOEXW,
    };
    use windows::Win32::System::DataExchange::{CloseClipboard, GetClipboardData, OpenClipboard};
    use windows::Win32::System::Memory::{GlobalLock, GlobalUnlock};
    use windows::Win32::System::Registry::{
        HKEY, HKEY_CLASSES_ROOT, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, REG_VALUE_TYPE, RegCloseKey,
        RegEnumKeyExW, RegOpenKeyExW, RegQueryValueExW,
    };
    use windows::Win32::System::Threading::{
        OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
        QueryFullProcessImageNameW,
    };
    use windows::Win32::System::WinRT::Direct3D11::{
        CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
    };
    use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
    use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize};
    use windows::Win32::UI::HiDpi::{
        DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
    };
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBD_EVENT_FLAGS, KEYBDINPUT,
        KEYEVENTF_KEYUP, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN,
        MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_WHEEL,
        MOUSEINPUT, SendInput, VIRTUAL_KEY,
    };
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::{
        BringWindowToTop, EnumWindows, GetClassNameW, GetWindowRect, GetWindowTextLengthW,
        GetWindowTextW, GetWindowThreadProcessId, HWND_BOTTOM, IsIconic, IsWindow,
        IsWindowVisible, PostMessageW, SW_SHOWNORMAL, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
        SetCursorPos, SetForegroundWindow, SetWindowPos, WM_CLOSE,
    };
    use windows::core::{BOOL, Interface, PCWSTR, PWSTR};

    use crate::{CaptureTarget, InstalledBrowser, WindowEntry};

    const CF_UNICODETEXT: u32 = 13;

    pub fn enable_per_monitor_dpi() {
        unsafe {
            let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        }
    }

    pub fn is_window_valid(hwnd_raw: isize) -> bool {
        let hwnd = HWND(hwnd_raw as *mut _);
        unsafe {
            IsWindow(Some(hwnd)).as_bool()
                && IsWindowVisible(hwnd).as_bool()
                && !IsIconic(hwnd).as_bool()
        }
    }

    pub fn get_window_title(hwnd_raw: isize) -> Option<String> {
        let hwnd = HWND(hwnd_raw as *mut _);
        unsafe {
            let len = GetWindowTextLengthW(hwnd);
            if len <= 0 {
                return None;
            }
            let mut buf = vec![0u16; (len + 1) as usize];
            let got = GetWindowTextW(hwnd, &mut buf);
            if got <= 0 {
                return None;
            }
            Some(String::from_utf16_lossy(&buf[..got as usize]))
        }
    }

    pub fn close_window(hwnd_raw: isize) {
        let hwnd = HWND(hwnd_raw as *mut _);
        unsafe {
            if IsWindow(Some(hwnd)).as_bool() {
                let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
        }
    }

    pub fn tuck_window_to_back(hwnd_raw: isize) {
        let hwnd = HWND(hwnd_raw as *mut _);
        unsafe {
            if IsWindow(Some(hwnd)).as_bool() {
                let _ = SetWindowPos(
                    hwnd,
                    Some(HWND_BOTTOM),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                );
            }
        }
    }

    pub fn read_clipboard_text() -> Option<String> {
        unsafe {
            if OpenClipboard(None).is_err() {
                return None;
            }
            let result = (|| {
                let handle = GetClipboardData(CF_UNICODETEXT).ok()?;
                let ptr = GlobalLock(windows::Win32::Foundation::HGLOBAL(handle.0)) as *const u16;
                if ptr.is_null() {
                    return None;
                }
                let mut len = 0usize;
                while *ptr.add(len) != 0 && len < 2048 {
                    len += 1;
                }
                let text = String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len));
                let _ = GlobalUnlock(windows::Win32::Foundation::HGLOBAL(handle.0));
                Some(text)
            })();
            let _ = CloseClipboard();
            result
        }
    }

    pub fn open_default_url(url: &str) {
        let op: Vec<u16> = OsStr::new("open").encode_wide().chain(Some(0)).collect();
        let target: Vec<u16> = OsStr::new(url).encode_wide().chain(Some(0)).collect();
        unsafe {
            let _ = ShellExecuteW(
                None,
                PCWSTR(op.as_ptr()),
                PCWSTR(target.as_ptr()),
                PCWSTR::null(),
                PCWSTR::null(),
                SW_SHOWNORMAL,
            );
        }
    }

    fn read_reg_default_str(root: HKEY, subkey: &str) -> Option<String> {
        read_reg_str(root, subkey, None)
    }

    fn read_reg_str(root: HKEY, subkey: &str, value: Option<&str>) -> Option<String> {
        let wide: Vec<u16> = OsStr::new(subkey).encode_wide().chain(Some(0)).collect();
        let value_wide: Option<Vec<u16>> =
            value.map(|v| OsStr::new(v).encode_wide().chain(Some(0)).collect());
        unsafe {
            let mut hkey = HKEY::default();
            if RegOpenKeyExW(root, PCWSTR(wide.as_ptr()), Some(0), KEY_READ, &mut hkey).is_err() {
                return None;
            }
            let mut buf_bytes = vec![0u8; 1024];
            let mut size = buf_bytes.len() as u32;
            let mut vtype = REG_VALUE_TYPE(0);
            let ok = RegQueryValueExW(
                hkey,
                value_wide.as_ref().map_or(PCWSTR::null(), |v| PCWSTR(v.as_ptr())),
                None,
                Some(&mut vtype),
                Some(buf_bytes.as_mut_ptr()),
                Some(&mut size),
            )
            .is_ok();
            let _ = RegCloseKey(hkey);
            if !ok || size < 2 {
                return None;
            }
            let u16s: Vec<u16> = buf_bytes[..size as usize]
                .chunks_exact(2)
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .take_while(|&v| v != 0)
                .collect();
            Some(String::from_utf16_lossy(&u16s))
        }
    }

    fn extract_exe_from_command(raw: &str) -> Option<String> {
        super::exe_path_from_command(raw).filter(|path| std::path::Path::new(path).is_file())
    }

    /// The browser Windows opens `https` links with: the user's choice names a ProgId, whose
    /// open command names the executable.
    pub fn default_browser_exe() -> Option<String> {
        let choice = r"Software\Microsoft\Windows\Shell\Associations\UrlAssociations\https\UserChoice";
        let prog_id = read_reg_str(HKEY_CURRENT_USER, choice, Some("ProgId"))?;
        let command = read_reg_default_str(HKEY_CLASSES_ROOT, &format!(r"{prog_id}\shell\open\command"))?;
        extract_exe_from_command(&command)
    }

    pub fn enumerate_os_browsers() -> Vec<InstalledBrowser> {
        let mut results = Vec::new();
        let mut seen_paths = std::collections::HashSet::new();
        let base_subkey = r"SOFTWARE\Clients\StartMenuInternet";
        let base_wide: Vec<u16> = OsStr::new(base_subkey)
            .encode_wide()
            .chain(Some(0))
            .collect();

        for root in [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE] {
            unsafe {
                let mut hkey = HKEY::default();
                if RegOpenKeyExW(root, PCWSTR(base_wide.as_ptr()), Some(0), KEY_READ, &mut hkey)
                    .is_err()
                {
                    continue;
                }
                let mut idx = 0u32;
                loop {
                    let mut name_buf = [0u16; 256];
                    let mut name_len = name_buf.len() as u32;
                    let res = RegEnumKeyExW(
                        hkey,
                        idx,
                        Some(PWSTR(name_buf.as_mut_ptr())),
                        &mut name_len,
                        None,
                        None,
                        None,
                        None,
                    );
                    if res.is_err() {
                        break;
                    }
                    idx += 1;
                    let sub_name = String::from_utf16_lossy(&name_buf[..name_len as usize]);
                    let item_key = format!(r"{base_subkey}\{sub_name}");
                    let cmd_key = format!(r"{item_key}\shell\open\command");
                    let Some(cmd_raw) = read_reg_default_str(root, &cmd_key) else {
                        continue;
                    };
                    let Some(exe) = extract_exe_from_command(&cmd_raw) else {
                        continue;
                    };
                    let key_lower = exe.to_ascii_lowercase();
                    if key_lower.contains("iexplore.exe") || !seen_paths.insert(key_lower.clone()) {
                        continue;
                    }
                    let display = read_reg_default_str(root, &item_key)
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or(sub_name);
                    let short_name = display
                        .replace("Microsoft ", "")
                        .replace("Google ", "")
                        .replace("Mozilla ", "")
                        .trim()
                        .to_string();
                    let is_firefox = key_lower.contains("firefox")
                        || key_lower.contains("floorp")
                        || key_lower.contains("waterfox");
                    results.push(InstalledBrowser {
                        name: short_name,
                        exe_path: Some(exe),
                        supports_app_flag: !is_firefox,
                    });
                }
                let _ = RegCloseKey(hkey);
            }
        }
        results
    }

    fn process_exe_name_for_hwnd(hwnd: HWND) -> Option<String> {
        unsafe {
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            if pid == 0 {
                return None;
            }
            let proc_handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
            let mut buf = [0u16; 512];
            let mut len = buf.len() as u32;
            let ok = QueryFullProcessImageNameW(
                proc_handle,
                PROCESS_NAME_WIN32,
                PWSTR(buf.as_mut_ptr()),
                &mut len,
            )
            .is_ok();
            let _ = CloseHandle(proc_handle);
            if !ok || len == 0 {
                return None;
            }
            let full = String::from_utf16_lossy(&buf[..len as usize]);
            std::path::Path::new(&full)
                .file_name()
                .and_then(|s| s.to_str())
                .map(|s| s.to_ascii_lowercase())
        }
    }

    pub fn list_browser_hwnds(expected_exe_name: Option<&str>) -> Vec<isize> {
        struct Ctx<'a> {
            expected: Option<&'a str>,
            out: Vec<isize>,
        }
        let mut ctx = Ctx {
            expected: expected_exe_name,
            out: Vec::new(),
        };
        unsafe extern "system" fn cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
            unsafe {
                if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
                    return BOOL(1);
                }
                let mut cls = [0u16; 128];
                let clen = GetClassNameW(hwnd, &mut cls);
                if clen <= 0 {
                    return BOOL(1);
                }
                let class_name = String::from_utf16_lossy(&cls[..clen as usize]);
                if class_name == "Chrome_WidgetWin_1" || class_name == "MozillaWindowClass" {
                    let tlen = GetWindowTextLengthW(hwnd);
                    if tlen > 0 {
                        let ctx = &mut *(lparam.0 as *mut Ctx<'_>);
                        if let Some(exp) = ctx.expected {
                            let actual = process_exe_name_for_hwnd(hwnd);
                            if actual.as_deref() != Some(exp) {
                                return BOOL(1);
                            }
                        }
                        ctx.out.push(hwnd.0 as isize);
                    }
                }
                BOOL(1)
            }
        }
        unsafe {
            let _ = EnumWindows(Some(cb), LPARAM(&mut ctx as *mut Ctx<'_> as isize));
        }
        ctx.out
    }

    pub fn send_hotkey(hwnd_raw: isize, vk: u16, alt: bool, ctrl: bool) {
        let hwnd = HWND(hwnd_raw as *mut _);
        let mk = |k: u16, up: bool| INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(k),
                    dwFlags: if up {
                        KEYEVENTF_KEYUP
                    } else {
                        KEYBD_EVENT_FLAGS(0)
                    },
                    ..Default::default()
                },
            },
        };
        let mut inputs = Vec::with_capacity(6);
        if ctrl {
            inputs.push(mk(0x11, false));
        }
        if alt {
            inputs.push(mk(0x12, false));
        }
        inputs.push(mk(vk, false));
        inputs.push(mk(vk, true));
        if alt {
            inputs.push(mk(0x12, true));
        }
        if ctrl {
            inputs.push(mk(0x11, true));
        }
        unsafe {
            let _ = SetForegroundWindow(hwnd);
            let _ = SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
        }
    }

    pub struct GpuDevice {
        pub d3d: ID3D11Device,
        pub ctx: ID3D11DeviceContext,
        pub winrt_dev: IDirect3DDevice,
    }

    unsafe impl Send for GpuDevice {}
    unsafe impl Sync for GpuDevice {}

    impl GpuDevice {
        pub fn new() -> Option<Self> {
            unsafe {
                let _ = RoInitialize(RO_INIT_MULTITHREADED);
                let feature_levels = [D3D_FEATURE_LEVEL_11_0];
                let mut device = None;
                let mut context = None;
                D3D11CreateDevice(
                    None,
                    D3D_DRIVER_TYPE_HARDWARE,
                    Default::default(),
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    Some(&feature_levels),
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    Some(&mut context),
                )
                .ok()?;
                let d3d = device?;
                let ctx = context?;
                // Every capture session copies its frames on a WGC worker thread through this one
                // immediate context, which is not thread-safe unless told to lock itself.
                if let Ok(multithread) = ctx.cast::<ID3D11Multithread>() {
                    let _ = multithread.SetMultithreadProtected(true);
                }
                let dxgi: IDXGIDevice = d3d.cast().ok()?;
                let inspectable = CreateDirect3D11DeviceFromDXGIDevice(&dxgi).ok()?;
                let winrt_dev: IDirect3DDevice = inspectable.cast().ok()?;
                Some(Self {
                    d3d,
                    ctx,
                    winrt_dev,
                })
            }
        }
    }

    struct SharedTexState {
        shared_tex: ID3D11Texture2D,
        _prev_tex: Option<ID3D11Texture2D>,
        shared_handle: u64,
        width: u32,
        height: u32,
        handle_changed: bool,
    }

    unsafe impl Send for SharedTexState {}

    pub struct WgcSlotSession {
        pub target: CaptureTarget,
        frame_pool: Direct3D11CaptureFramePool,
        _session: GraphicsCaptureSession,
        tex_state: Arc<Mutex<SharedTexState>>,
        frame_counter: Arc<AtomicU32>,
    }

    impl WgcSlotSession {
        pub fn start(
            gpu: Arc<GpuDevice>,
            hwnd_raw: isize,
            notify: Arc<tokio::sync::Notify>,
        ) -> Option<Self> {
            Self::start_target(gpu, CaptureTarget::Window(hwnd_raw), notify)
        }

        pub fn start_target(
            gpu: Arc<GpuDevice>,
            target: CaptureTarget,
            notify: Arc<tokio::sync::Notify>,
        ) -> Option<Self> {
            let interop =
                windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>().ok()?;
            let item: GraphicsCaptureItem = unsafe {
                match target {
                    CaptureTarget::Window(hwnd_raw) => {
                        interop.CreateForWindow(HWND(hwnd_raw as *mut _)).ok()?
                    }
                    CaptureTarget::Monitor { hmonitor, .. } => {
                        interop.CreateForMonitor(HMONITOR(hmonitor as *mut _)).ok()?
                    }
                }
            };
            let size = item.Size().ok()?;
            let width = size.Width.max(16) as u32;
            let height = size.Height.max(16) as u32;

            let frame_pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
                &gpu.winrt_dev,
                DirectXPixelFormat::B8G8R8A8UIntNormalized,
                3,
                size,
            )
            .ok()?;
            let session = frame_pool.CreateCaptureSession(&item).ok()?;
            let _ = session.SetIsBorderRequired(false);
            let _ = session.SetIsCursorCaptureEnabled(true);
            let _ = session.SetMinUpdateInterval(TimeSpan { Duration: 0 });

            let (shared_tex, shared_handle) = create_shared_texture(&gpu.d3d, width, height)?;
            let tex_state = Arc::new(Mutex::new(SharedTexState {
                shared_tex,
                _prev_tex: None,
                shared_handle,
                width,
                height,
                handle_changed: false,
            }));
            let frame_counter = Arc::new(AtomicU32::new(0));

            let cb_gpu = Arc::clone(&gpu);
            let cb_state = Arc::clone(&tex_state);
            let cb_notify = Arc::clone(&notify);
            let cb_counter = Arc::clone(&frame_counter);
            let handler =
                TypedEventHandler::<Direct3D11CaptureFramePool, windows::core::IInspectable>::new(
                    move |pool_opt, _| {
                        let Some(pool) = pool_opt.as_ref() else {
                            return Ok(());
                        };
                        let mut latest: Option<
                            windows::Graphics::Capture::Direct3D11CaptureFrame,
                        > = None;
                        while let Ok(f) = pool.TryGetNextFrame() {
                            if let Some(old) = latest.replace(f) {
                                let _ = old.Close();
                            }
                        }
                        let Some(frame) = latest else {
                            return Ok(());
                        };

                        if let Ok(mut st) = cb_state.lock() {
                            if let Ok(content_size) = frame.ContentSize() {
                                let cw = content_size.Width.max(16) as u32;
                                let ch = content_size.Height.max(16) as u32;
                                if cw != st.width || ch != st.height {
                                    if let Some((new_tex, new_handle)) =
                                        create_shared_texture(&cb_gpu.d3d, cw, ch)
                                    {
                                        let old = std::mem::replace(&mut st.shared_tex, new_tex);
                                        st._prev_tex = Some(old);
                                        st.shared_handle = new_handle;
                                        st.width = cw;
                                        st.height = ch;
                                        st.handle_changed = true;
                                        let _ = pool.Recreate(
                                            &cb_gpu.winrt_dev,
                                            DirectXPixelFormat::B8G8R8A8UIntNormalized,
                                            3,
                                            content_size,
                                        );
                                        cb_notify.notify_one();
                                    }
                                }
                            }

                            if let Ok(surface) = frame.Surface() {
                                if let Ok(access) = surface.cast::<IDirect3DDxgiInterfaceAccess>() {
                                    if let Ok(src_tex) =
                                        unsafe { access.GetInterface::<ID3D11Texture2D>() }
                                    {
                                        unsafe {
                                            cb_gpu.ctx.CopyResource(&st.shared_tex, &src_tex);
                                            cb_gpu.ctx.Flush();
                                        }
                                        cb_counter.fetch_add(1, Ordering::Relaxed);
                                    }
                                }
                            }
                        }
                        let _ = frame.Close();
                        Ok(())
                    },
                );
            let _ = frame_pool.FrameArrived(&handler);
            session.StartCapture().ok()?;

            Some(Self {
                target,
                frame_pool,
                _session: session,
                tex_state,
                frame_counter,
            })
        }

        pub fn take_frame_count(&self) -> u32 {
            self.frame_counter.swap(0, Ordering::Relaxed)
        }

        pub fn current_info(&self) -> (u64, u32, u32) {
            let st = self.tex_state.lock().unwrap();
            (st.shared_handle, st.width, st.height)
        }

        pub fn take_handle_changed(&self) -> Option<(u64, u32, u32)> {
            let mut st = self.tex_state.lock().unwrap();
            if st.handle_changed {
                st.handle_changed = false;
                Some((st.shared_handle, st.width, st.height))
            } else {
                None
            }
        }
    }

    impl Drop for WgcSlotSession {
        fn drop(&mut self) {
            let _ = self._session.Close();
            let _ = self.frame_pool.Close();
        }
    }

    fn create_shared_texture(
        d3d: &ID3D11Device,
        width: u32,
        height: u32,
    ) -> Option<(ID3D11Texture2D, u64)> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: D3D11_RESOURCE_MISC_SHARED.0 as u32,
        };
        let mut tex: Option<ID3D11Texture2D> = None;
        unsafe {
            d3d.CreateTexture2D(&desc, None, Some(&mut tex)).ok()?;
            let tex = tex?;
            let dxgi_res: IDXGIResource = tex.cast().ok()?;
            let handle = dxgi_res.GetSharedHandle().ok()?;
            Some((tex, handle.0 as usize as u64))
        }
    }

    pub fn enumerate_targets() -> Vec<WindowEntry> {
        let mut list: Vec<WindowEntry> = Vec::new();

        // 1. Prepend full Monitors (captures right-click context menus, dropdowns, popups, taskbar).
        unsafe extern "system" fn mon_cb(
            hmon: HMONITOR,
            _hdc: HDC,
            _rect: *mut RECT,
            lparam: LPARAM,
        ) -> BOOL {
            let out = unsafe { &mut *(lparam.0 as *mut Vec<WindowEntry>) };
            unsafe {
                let mut info = MONITORINFOEXW::default();
                info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
                if GetMonitorInfoW(hmon, &mut info.monitorInfo as *mut _).as_bool() {
                    let r = info.monitorInfo.rcMonitor;
                    let w = (r.right - r.left).max(1);
                    let h = (r.bottom - r.top).max(1);
                    let idx = out.len() + 1;
                    let primary = if (info.monitorInfo.dwFlags & 1) != 0 {
                        " Primary"
                    } else {
                        ""
                    };
                    out.push(WindowEntry {
                        target: CaptureTarget::Monitor {
                            hmonitor: hmon.0 as isize,
                            left: r.left,
                            top: r.top,
                            right: r.right,
                            bottom: r.bottom,
                        },
                        title: format!("[Display {idx}{primary}] {w}x{h}"),
                    });
                }
            }
            BOOL(1)
        }
        unsafe {
            let _ = EnumDisplayMonitors(
                None,
                None,
                Some(mon_cb),
                LPARAM(&mut list as *mut _ as isize),
            );
        }

        // 2. Append individual visible windows.
        unsafe extern "system" fn enum_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
            let out = unsafe { &mut *(lparam.0 as *mut Vec<WindowEntry>) };
            unsafe {
                if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
                    return BOOL(1);
                }
                let len = GetWindowTextLengthW(hwnd);
                if len <= 0 {
                    return BOOL(1);
                }
                let mut rect = RECT::default();
                if GetWindowRect(hwnd, &mut rect).is_err() {
                    return BOOL(1);
                }
                let w = rect.right - rect.left;
                let h = rect.bottom - rect.top;
                if w < 160 || h < 100 {
                    return BOOL(1);
                }
                let mut buf = vec![0u16; (len + 1) as usize];
                let read = GetWindowTextW(hwnd, &mut buf);
                if read <= 0 {
                    return BOOL(1);
                }
                let title = String::from_utf16_lossy(&buf[..read as usize])
                    .trim()
                    .to_string();
                if title.is_empty()
                    || title == "Program Manager"
                    || title == "Windows Input Experience"
                    || title.starts_with("WristRig")
                {
                    return BOOL(1);
                }
                out.push(WindowEntry {
                    target: CaptureTarget::Window(hwnd.0 as isize),
                    title,
                });
            }
            BOOL(1)
        }

        unsafe {
            let _ = EnumWindows(Some(enum_cb), LPARAM(&mut list as *mut _ as isize));
        }
        list
    }

    pub fn move_target_to(target: CaptureTarget, u: f32, v: f32) {
        match target {
            CaptureTarget::Window(hwnd_raw) => move_window_to(hwnd_raw, u, v),
            CaptureTarget::Monitor {
                left,
                top,
                right,
                bottom,
                ..
            } => unsafe {
                let x = left + ((right - left) as f32 * u.clamp(0.0, 1.0)).round() as i32;
                let y = top + ((bottom - top) as f32 * v.clamp(0.0, 1.0)).round() as i32;
                let _ = SetCursorPos(x, y);
            },
        }
    }

    pub fn move_window_to(hwnd_raw: isize, u: f32, v: f32) {
        let hwnd = HWND(hwnd_raw as *mut _);
        unsafe {
            let mut rect = RECT::default();
            if GetWindowRect(hwnd, &mut rect).is_ok() {
                let x = rect.left
                    + ((rect.right - rect.left) as f32 * u.clamp(0.0, 1.0)).round() as i32;
                let y = rect.top
                    + ((rect.bottom - rect.top) as f32 * v.clamp(0.0, 1.0)).round() as i32;
                let _ = SetCursorPos(x, y);
            }
        }
    }

    pub fn mouse_left_up() {
        unsafe {
            let input = [INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dwFlags: MOUSEEVENTF_LEFTUP,
                        ..Default::default()
                    },
                },
            }];
            let _ = SendInput(&input, std::mem::size_of::<INPUT>() as i32);
        }
    }

    pub fn click_target_at(target: CaptureTarget, u: f32, v: f32, button: u32) -> bool {
        match target {
            CaptureTarget::Window(hwnd_raw) => click_window_at(hwnd_raw, u, v, button),
            CaptureTarget::Monitor {
                left,
                top,
                right,
                bottom,
                ..
            } => unsafe {
                let x = left + ((right - left) as f32 * u.clamp(0.0, 1.0)).round() as i32;
                let y = top + ((bottom - top) as f32 * v.clamp(0.0, 1.0)).round() as i32;
                let _ = SetCursorPos(x, y);
                if button == 1 {
                    let input = [INPUT {
                        r#type: INPUT_MOUSE,
                        Anonymous: INPUT_0 {
                            mi: MOUSEINPUT {
                                dwFlags: MOUSEEVENTF_LEFTDOWN,
                                ..Default::default()
                            },
                        },
                    }];
                    return SendInput(&input, std::mem::size_of::<INPUT>() as i32) == 1;
                }
                let (down_flag, up_flag) = match button {
                    2 => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP),
                    3 => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP),
                    _ => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP),
                };
                let inputs = [
                    INPUT {
                        r#type: INPUT_MOUSE,
                        Anonymous: INPUT_0 {
                            mi: MOUSEINPUT {
                                dwFlags: down_flag,
                                ..Default::default()
                            },
                        },
                    },
                    INPUT {
                        r#type: INPUT_MOUSE,
                        Anonymous: INPUT_0 {
                            mi: MOUSEINPUT {
                                dwFlags: up_flag,
                                ..Default::default()
                            },
                        },
                    },
                ];
                let sent = SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
                sent == 2
            },
        }
    }

    pub fn scroll_target_at(target: CaptureTarget, u: f32, v: f32, dy: f32) {
        match target {
            CaptureTarget::Window(hwnd_raw) => scroll_window_at(hwnd_raw, u, v, dy),
            CaptureTarget::Monitor {
                left,
                top,
                right,
                bottom,
                ..
            } => unsafe {
                let x = left + ((right - left) as f32 * u.clamp(0.0, 1.0)).round() as i32;
                let y = top + ((bottom - top) as f32 * v.clamp(0.0, 1.0)).round() as i32;
                let _ = SetCursorPos(x, y);
                let wheel_delta = (dy * 150.0).round() as i32;
                if wheel_delta == 0 {
                    return;
                }
                let input = [INPUT {
                    r#type: INPUT_MOUSE,
                    Anonymous: INPUT_0 {
                        mi: MOUSEINPUT {
                            mouseData: wheel_delta as u32,
                            dwFlags: MOUSEEVENTF_WHEEL,
                            ..Default::default()
                        },
                    },
                }];
                let _ = SendInput(&input, std::mem::size_of::<INPUT>() as i32);
            },
        }
    }

    pub fn click_window_at(hwnd_raw: isize, u: f32, v: f32, button: u32) -> bool {
        let hwnd = HWND(hwnd_raw as *mut _);
        unsafe {
            let mut rect = RECT::default();
            if GetWindowRect(hwnd, &mut rect).is_err() {
                return false;
            }
            let x =
                rect.left + ((rect.right - rect.left) as f32 * u.clamp(0.0, 1.0)).round() as i32;
            let y =
                rect.top + ((rect.bottom - rect.top) as f32 * v.clamp(0.0, 1.0)).round() as i32;

            let _ = BringWindowToTop(hwnd);
            let _ = SetForegroundWindow(hwnd);
            let _ = SetCursorPos(x, y);

            if button == 1 {
                let input = [INPUT {
                    r#type: INPUT_MOUSE,
                    Anonymous: INPUT_0 {
                        mi: MOUSEINPUT {
                            dwFlags: MOUSEEVENTF_LEFTDOWN,
                            ..Default::default()
                        },
                    },
                }];
                return SendInput(&input, std::mem::size_of::<INPUT>() as i32) == 1;
            }
            let (down_flag, up_flag) = match button {
                2 => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP),
                3 => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP),
                _ => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP),
            };
            let inputs = [
                INPUT {
                    r#type: INPUT_MOUSE,
                    Anonymous: INPUT_0 {
                        mi: MOUSEINPUT {
                            dwFlags: down_flag,
                            ..Default::default()
                        },
                    },
                },
                INPUT {
                    r#type: INPUT_MOUSE,
                    Anonymous: INPUT_0 {
                        mi: MOUSEINPUT {
                            dwFlags: up_flag,
                            ..Default::default()
                        },
                    },
                },
            ];
            let sent = SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
            sent == 2
        }
    }

    pub fn scroll_window_at(hwnd_raw: isize, u: f32, v: f32, dy: f32) {
        let hwnd = HWND(hwnd_raw as *mut _);
        unsafe {
            let mut rect = RECT::default();
            if GetWindowRect(hwnd, &mut rect).is_ok() {
                let x = rect.left
                    + ((rect.right - rect.left) as f32 * u.clamp(0.0, 1.0)).round() as i32;
                let y = rect.top
                    + ((rect.bottom - rect.top) as f32 * v.clamp(0.0, 1.0)).round() as i32;
                let _ = SetCursorPos(x, y);
            }
            let wheel_delta = (dy * 150.0).round() as i32;
            if wheel_delta == 0 {
                return;
            }
            let input = [INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        mouseData: wheel_delta as u32,
                        dwFlags: MOUSEEVENTF_WHEEL,
                        ..Default::default()
                    },
                },
            }];
            let _ = SendInput(&input, std::mem::size_of::<INPUT>() as i32);
        }
    }
}

#[tokio::main]
async fn main() {
    #[cfg(windows)]
    win32_wgc::enable_per_monitor_dpi();

    let ws_port = std::env::var("WRISTRIG_WS_PORT").unwrap_or_else(|_| "42100".to_string());
    let ws_url = format!("ws://127.0.0.1:{ws_port}");
    let shared_state = Arc::new(Mutex::new(DesktopState::new()));
    let state_notify = Arc::new(Notify::new());
    let (pwa_launch_tx, mut pwa_launch_rx) = mpsc::unbounded_channel::<(String, isize, bool)>();

    // Unified WGC session manager thread handling BOTH the 4 PC window slots AND all active PWA windows.
    let cap_state = Arc::clone(&shared_state);
    let cap_notify = Arc::clone(&state_notify);
    std::thread::spawn(move || {
        #[cfg(windows)]
        let Some(gpu) = win32_wgc::GpuDevice::new().map(Arc::new) else {
            return;
        };
        #[cfg(windows)]
        let mut sessions: [Option<win32_wgc::WgcSlotSession>; MAX_SLOTS] =
            std::array::from_fn(|_| None);
        #[cfg(windows)]
        let mut pwa_sessions: HashMap<String, win32_wgc::WgcSlotSession> = HashMap::new();
        let mut last_fps_report = std::time::Instant::now();
        // A hidden slot keeps its session for a moment, so hiding and showing a window in quick
        // succession reuses it instead of tearing a capture down and starting a new one each time.
        let mut idle_since: [Option<std::time::Instant>; MAX_SLOTS] = [None; MAX_SLOTS];
        // A target that failed to start is not retried on every pass of this loop.
        let mut retry_after: [Option<(CaptureTarget, std::time::Instant)>; MAX_SLOTS] = [None; MAX_SLOTS];

        loop {
            #[cfg(windows)]
            {
                let (wanted_slots, wanted_pwas): ([Option<CaptureTarget>; MAX_SLOTS], HashMap<String, isize>) = {
                    let s = cap_state.lock().unwrap();
                    let ws = std::array::from_fn(|i| {
                        if s.slots[i].active {
                            s.window_for_slot(i).map(|w| w.target)
                        } else {
                            None
                        }
                    });
                    let mut wp = HashMap::new();
                    for (id, p) in &s.pwas {
                        if p.active {
                            if let Some(h) = p.hwnd {
                                wp.insert(id.clone(), h);
                            }
                        }
                    }
                    (ws, wp)
                };

                let mut metadata_changed = false;

                // 1. Manage 4 PC monitor/window capture slots.
                for i in 0..MAX_SLOTS {
                    match wanted_slots[i] {
                        Some(target) => {
                            idle_since[i] = None;
                            let need_new = sessions[i]
                                .as_ref()
                                .map(|sess| sess.target != target)
                                .unwrap_or(true);
                            if need_new {
                                let backing_off = retry_after[i]
                                    .is_some_and(|(failed, at)| failed == target && std::time::Instant::now() < at);
                                if backing_off {
                                    continue;
                                }
                                sessions[i] = win32_wgc::WgcSlotSession::start_target(
                                    Arc::clone(&gpu),
                                    target,
                                    Arc::clone(&cap_notify),
                                );
                                let mut s = cap_state.lock().unwrap();
                                if let Some(sess) = sessions[i].as_ref() {
                                    let (h, w, ht) = sess.current_info();
                                    s.slots[i].gpu_handle = h;
                                    s.slots[i].gpu_w = w;
                                    s.slots[i].gpu_h = ht;
                                    retry_after[i] = None;
                                } else {
                                    s.slots[i].gpu_handle = 0;
                                    s.slots[i].status = "Capture err".to_string();
                                    retry_after[i] = Some((target, std::time::Instant::now() + CAPTURE_RETRY_DELAY));
                                }
                                metadata_changed = true;
                            } else if let Some(sess) = sessions[i].as_ref() {
                                let changed = sess.take_handle_changed();
                                let mut s = cap_state.lock().unwrap();
                                // A slot shown again while its session was kept alive has had its handle
                                // cleared by `close_slot`: publish the session's current one again.
                                let republish = s.slots[i].gpu_handle == 0;
                                if changed.is_some() || republish {
                                    let (h, w, ht) = changed.unwrap_or_else(|| sess.current_info());
                                    s.slots[i].gpu_handle = h;
                                    s.slots[i].gpu_w = w;
                                    s.slots[i].gpu_h = ht;
                                    metadata_changed = true;
                                }
                            }
                        }
                        None => {
                            if sessions[i].is_some() {
                                let since = *idle_since[i].get_or_insert_with(std::time::Instant::now);
                                if since.elapsed() >= SESSION_LINGER {
                                    sessions[i] = None;
                                    idle_since[i] = None;
                                    let mut s = cap_state.lock().unwrap();
                                    s.slots[i].gpu_handle = 0;
                                    s.slots[i].gpu_w = 0;
                                    s.slots[i].gpu_h = 0;
                                    metadata_changed = true;
                                }
                            }
                        }
                    }
                }

                // 2. Manage hosted PWA capture sessions.
                let stale_pwas: Vec<String> = pwa_sessions
                    .keys()
                    .filter(|id| !wanted_pwas.contains_key(*id))
                    .cloned()
                    .collect();
                for id in stale_pwas {
                    pwa_sessions.remove(&id);
                    let mut s = cap_state.lock().unwrap();
                    if let Some(p) = s.pwas.get_mut(&id) {
                        p.gpu_handle = 0;
                        p.gpu_w = 0;
                        p.gpu_h = 0;
                    }
                    metadata_changed = true;
                }

                for (id, hwnd) in wanted_pwas {
                    if !win32_wgc::is_window_valid(hwnd) {
                        pwa_sessions.remove(&id);
                        let mut s = cap_state.lock().unwrap();
                        if let Some(p) = s.pwas.get_mut(&id) {
                            p.hwnd = None;
                            p.owned_hwnd = None;
                            p.gpu_handle = 0;
                            p.gpu_w = 0;
                            p.gpu_h = 0;
                            p.status = "Closed".to_string();
                        }
                        metadata_changed = true;
                        continue;
                    }
                    let need_new = pwa_sessions
                        .get(&id)
                        .map(|sess| sess.target != CaptureTarget::Window(hwnd))
                        .unwrap_or(true);
                    if need_new {
                        if let Some(sess) = win32_wgc::WgcSlotSession::start(
                            Arc::clone(&gpu),
                            hwnd,
                            Arc::clone(&cap_notify),
                        ) {
                            let (h, w, ht) = sess.current_info();
                            pwa_sessions.insert(id.clone(), sess);
                            let mut s = cap_state.lock().unwrap();
                            if let Some(p) = s.pwas.get_mut(&id) {
                                p.gpu_handle = h;
                                p.gpu_w = w;
                                p.gpu_h = ht;
                                p.status = "LIVE".to_string();
                            }
                        } else {
                            let mut s = cap_state.lock().unwrap();
                            if let Some(p) = s.pwas.get_mut(&id) {
                                p.gpu_handle = 0;
                                p.status = "Capture err".to_string();
                            }
                        }
                        metadata_changed = true;
                    } else if let Some(sess) = pwa_sessions.get(&id) {
                        if let Some((h, w, ht)) = sess.take_handle_changed() {
                            let mut s = cap_state.lock().unwrap();
                            if let Some(p) = s.pwas.get_mut(&id) {
                                p.gpu_handle = h;
                                p.gpu_w = w;
                                p.gpu_h = ht;
                            }
                            metadata_changed = true;
                        }
                    }
                }

                if last_fps_report.elapsed() >= Duration::from_secs(1) {
                    let secs = last_fps_report.elapsed().as_secs_f32().max(0.1);
                    last_fps_report = std::time::Instant::now();
                    let mut s = cap_state.lock().unwrap();
                    for i in 0..MAX_SLOTS {
                        if let Some(sess) = sessions[i].as_ref() {
                            let fps = (sess.take_frame_count() as f32 / secs).round() as u32;
                            s.slots[i].status = format!("{fps} fps");
                            metadata_changed = true;
                        }
                    }
                    for (id, sess) in &pwa_sessions {
                        let fps = (sess.take_frame_count() as f32 / secs).round() as u32;
                        if let Some(p) = s.pwas.get_mut(id) {
                            p.status = format!("{fps} fps");
                            if let Some(hwnd) = p.hwnd {
                                if let Some(t) = win32_wgc::get_window_title(hwnd) {
                                    p.title = t;
                                }
                            }
                            metadata_changed = true;
                        }
                    }
                }

                if metadata_changed {
                    cap_notify.notify_one();
                }
            }

            std::thread::sleep(Duration::from_millis(60));
        }
    });

    loop {
        match connect_async(&ws_url).await {
            Ok((ws_stream, _)) => {
                let (mut write, mut read) = ws_stream.split();
                let register = json!({
                    "type": "register",
                    "protocol_version": 1,
                    "widget": "desktop",
                    "version": "3.0.1"
                });
                if write
                    .send(Message::Text(register.to_string().into()))
                    .await
                    .is_err()
                {
                    sleep(Duration::from_secs(2)).await;
                    continue;
                }
                let initial = shared_state.lock().unwrap().state_payload();
                let _ = write.send(Message::Text(initial.to_string().into())).await;

                loop {
                    tokio::select! {
                        Some((pwa_id, new_hwnd, is_owned)) = pwa_launch_rx.recv() => {
                            let payload = {
                                let mut st = shared_state.lock().unwrap();
                                if let Some(p) = st.pwas.get_mut(&pwa_id) {
                                    #[cfg(windows)]
                                    {
                                        if let Some(prev) = p.owned_hwnd.take() {
                                            if prev != new_hwnd {
                                                win32_wgc::close_window(prev);
                                            }
                                        }
                                        if is_owned {
                                            p.owned_hwnd = Some(new_hwnd);
                                            win32_wgc::tuck_window_to_back(new_hwnd);
                                        }
                                        if let Some(t) = win32_wgc::get_window_title(new_hwnd) {
                                            p.title = t;
                                        }
                                    }
                                    p.hwnd = Some(new_hwnd);
                                    p.status = "LIVE".to_string();
                                }
                                st.state_payload()
                            };
                            if write.send(Message::Text(payload.to_string().into())).await.is_err() {
                                break;
                            }
                        }
                        _ = state_notify.notified() => {
                            let payload = shared_state.lock().unwrap().state_payload();
                            if write.send(Message::Text(payload.to_string().into())).await.is_err() {
                                break;
                            }
                        }
                        msg_opt = read.next() => {
                            let Some(Ok(msg)) = msg_opt else {
                                break;
                            };
                            let Message::Text(text) = msg else { continue; };
                            let Ok(val) = serde_json::from_str::<Value>(&text) else { continue; };
                            match val.get("type").and_then(|v| v.as_str()) {
                                Some("shutdown") => {
                                    #[cfg(windows)]
                                    if let Ok(mut st) = shared_state.lock() {
                                        for p in st.pwas.values_mut() {
                                            if let Some(h) = p.owned_hwnd.take() {
                                                win32_wgc::close_window(h);
                                            }
                                        }
                                    }
                                    return;
                                }
                                Some("ui_event") => {
                                    let ev = val.get("event").and_then(|v| v.as_str()).unwrap_or("click");
                                    let target = val.get("target").and_then(|v| v.as_str()).unwrap_or("");
                                    let value = val.get("value");

                                    let mut trigger_rescan = false;
                                    let mut spawn_pwa: Option<(String, InstalledBrowser, bool, String)> = None;

                                    let payload = {
                                        let mut st = shared_state.lock().unwrap();
                                        match ev {
                                            "slot_opened" => {
                                                if let Some(idx) = parse_slot_index(target) {
                                                    st.open_slot(idx);
                                                }
                                            }
                                            "slot_closed" | "slot_hidden" => {
                                                if target.starts_with("pwa-") {
                                                    if let Some(p) = st.pwas.get_mut(target) {
                                                        p.active = false;
                                                        p.gpu_handle = 0;
                                                        p.gpu_w = 0;
                                                        p.gpu_h = 0;
                                                        p.status = "Paused".to_string();
                                                        #[cfg(windows)]
                                                        if ev == "slot_closed" {
                                                            if let Some(h) = p.owned_hwnd.take() {
                                                                win32_wgc::close_window(h);
                                                            }
                                                            p.hwnd = None;
                                                        }
                                                    }
                                                } else if let Some(idx) = parse_slot_index(target) {
                                                    st.close_slot(idx);
                                                }
                                            }
                                            "slot_shown" => {
                                                if target.starts_with("pwa-") {
                                                    let url = value
                                                        .and_then(|v| v.get("url"))
                                                        .and_then(Value::as_str)
                                                        .unwrap_or("https://x.com")
                                                        .to_string();
                                                    let slug = value
                                                        .and_then(|v| v.get("slug"))
                                                        .and_then(Value::as_str)
                                                        .map(String::from)
                                                        .unwrap_or_else(|| target.trim_start_matches("pwa-").to_string());
                                                    let name = value
                                                        .and_then(|v| v.get("name"))
                                                        .and_then(Value::as_str)
                                                        .unwrap_or(&slug)
                                                        .to_string();
                                                    let browser = st.current_browser();
                                                    let pwa_mode = st.pwa_mode;
                                                    let entry = st.pwas.entry(target.to_string()).or_insert_with(|| PwaRuntimeState {
                                                        slug,
                                                        url: url.clone(),
                                                        title: name,
                                                        status: "Launching...".to_string(),
                                                        active: true,
                                                        hwnd: None,
                                                        owned_hwnd: None,
                                                        gpu_handle: 0,
                                                        gpu_w: 0,
                                                        gpu_h: 0,
                                                    });
                                                    entry.active = true;
                                                    entry.url = url.clone();
                                                    #[cfg(windows)]
                                                    let already_valid = entry.hwnd.map(win32_wgc::is_window_valid).unwrap_or(false);
                                                    #[cfg(not(windows))]
                                                    let already_valid = false;
                                                    if !already_valid {
                                                        entry.hwnd = None;
                                                        entry.status = "Launching...".to_string();
                                                        spawn_pwa = Some((target.to_string(), browser, pwa_mode, url));
                                                    }
                                                } else if let Some(idx) = parse_slot_index(target) {
                                                    if idx < MAX_SLOTS {
                                                        st.slots[idx].active = true;
                                                    }
                                                }
                                            }
                                            "setting_changed" => {
                                                if target == "fps" {
                                                    if let Some(s) = value.and_then(|v| v.as_str()) {
                                                        if let Ok(f) = s.parse::<u64>() {
                                                            st.fps = f.clamp(15, 90);
                                                        }
                                                    }
                                                } else if target == "allow_click" {
                                                    if let Some(b) = value.and_then(|v| v.as_bool()) {
                                                        st.allow_click = b;
                                                    }
                                                } else if target == "pwa_mode" {
                                                    if let Some(s) = value.and_then(|v| v.as_str()) {
                                                        st.pwa_mode = !s.to_ascii_lowercase().contains("full");
                                                    }
                                                } else if target == "pwa_browser" {
                                                    if let Some(s) = value.and_then(|v| v.as_str()) {
                                                        st.browser_option = s.to_string();
                                                    }
                                                }
                                            }
                                            // Text typed on the WristRig keyboard for the URL field.
                                            "text_input" if target == "pwa_url" => {
                                                let text = value.and_then(|v| v.get("text")).and_then(|t| t.as_str()).unwrap_or("");
                                                let done = value.and_then(|v| v.get("done")).and_then(|d| d.as_bool()).unwrap_or(false);
                                                let status = st.pwa_draft.replace(text.trim().to_string());
                                                st.pwa_creator_status = match (status, done) {
                                                    ("Ready", false) => "Typing",
                                                    (status, _) => status,
                                                }
                                                .to_string();
                                            }
                                            "surface_move" => {
                                                if st.allow_click {
                                                    if let (Some(u), Some(v)) = (
                                                        value.and_then(|x| x.get("u")).and_then(|x| x.as_f64()),
                                                        value.and_then(|x| x.get("v")).and_then(|x| x.as_f64()),
                                                    ) {
                                                        let uf = u as f32;
                                                        let vf = v as f32;
                                                        let mut allow_move = true;
                                                        let mut begin_drag: Option<(String, f32, f32)> = None;
                                                        if let Some((ref p_target, su, sv, pressed_at, ref mut dragging)) = st.pending_left {
                                                            if !*dragging {
                                                                let dist = (uf - su).hypot(vf - sv);
                                                                let held_ms = pressed_at.elapsed().as_millis();
                                                                if (held_ms >= 220 && dist >= 0.022) || dist >= 0.045 {
                                                                    *dragging = true;
                                                                    begin_drag = Some((p_target.clone(), su, sv));
                                                                } else {
                                                                    allow_move = false;
                                                                }
                                                            }
                                                        }
                                                        if let Some((dtgt, su, sv)) = begin_drag {
                                                            if dtgt.starts_with("pwa-") {
                                                                if let Some(hwnd) = st.pwas.get(&dtgt).and_then(|p| p.hwnd) {
                                                                    #[cfg(windows)]
                                                                    let _ = win32_wgc::click_window_at(hwnd, su, sv, 1);
                                                                }
                                                            } else if let Some(idx) = parse_slot_index(&dtgt) {
                                                                if let Some(w) = st.window_for_slot(idx).cloned() {
                                                                    #[cfg(windows)]
                                                                    let _ = win32_wgc::click_target_at(w.target, su, sv, 1);
                                                                }
                                                            }
                                                        }
                                                        if allow_move {
                                                            if target.starts_with("pwa-") {
                                                                if let Some(hwnd) = st.pwas.get(target).and_then(|p| p.hwnd) {
                                                                    #[cfg(windows)]
                                                                    win32_wgc::move_window_to(hwnd, uf, vf);
                                                                }
                                                            } else if let Some(idx) = parse_slot_index(target) {
                                                                if let Some(w) = st.window_for_slot(idx).cloned() {
                                                                    #[cfg(windows)]
                                                                    win32_wgc::move_target_to(w.target, uf, vf);
                                                                }
                                                            }
                                                        }
                                                    }
                                                }
                                                continue;
                                            }
                                            "surface_up" => {
                                                if st.allow_click {
                                                    let btn = value
                                                        .and_then(|x| x.get("button"))
                                                        .and_then(|x| x.as_u64())
                                                        .unwrap_or(1) as u32;
                                                    if btn == 1 {
                                                        if let Some((ptgt, su, sv, _, dragging)) = st.pending_left.take() {
                                                            if dragging {
                                                                #[cfg(windows)]
                                                                win32_wgc::mouse_left_up();
                                                            } else {
                                                                // Atomic click at the original aimed coordinates (zero drag jitter!)
                                                                if ptgt.starts_with("pwa-") {
                                                                    if let Some(hwnd) = st.pwas.get(&ptgt).and_then(|p| p.hwnd) {
                                                                        #[cfg(windows)]
                                                                        {
                                                                            let _ = win32_wgc::click_window_at(hwnd, su, sv, 1);
                                                                            win32_wgc::mouse_left_up();
                                                                        }
                                                                    }
                                                                } else if let Some(idx) = parse_slot_index(&ptgt) {
                                                                    if let Some(w) = st.window_for_slot(idx).cloned() {
                                                                        #[cfg(windows)]
                                                                        let ok = {
                                                                            let res = win32_wgc::click_target_at(w.target, su, sv, 1);
                                                                            win32_wgc::mouse_left_up();
                                                                            res
                                                                        };
                                                                        #[cfg(not(windows))]
                                                                        let ok = false;
                                                                        st.slots[idx].status = if ok { "Clicked" } else { "Blocked (Admin?)" }.to_string();
                                                                    }
                                                                }
                                                            }
                                                        } else {
                                                            #[cfg(windows)]
                                                            win32_wgc::mouse_left_up();
                                                        }
                                                    }
                                                }
                                                continue;
                                            }
                                            "surface_click" => {
                                                if st.allow_click {
                                                    if let (Some(u), Some(v)) = (
                                                        value.and_then(|x| x.get("u")).and_then(|x| x.as_f64()),
                                                        value.and_then(|x| x.get("v")).and_then(|x| x.as_f64()),
                                                    ) {
                                                        let btn = value
                                                            .and_then(|x| x.get("button"))
                                                            .and_then(|x| x.as_u64())
                                                            .unwrap_or(1) as u32;
                                                        if btn == 1 {
                                                            // Defer LEFTDOWN until release (atomic click) or intentional drag threshold.
                                                            let uf = u as f32;
                                                            let vf = v as f32;
                                                            st.pending_left = Some((target.to_string(), uf, vf, std::time::Instant::now(), false));
                                                            if target.starts_with("pwa-") {
                                                                if let Some(hwnd) = st.pwas.get(target).and_then(|p| p.hwnd) {
                                                                    #[cfg(windows)]
                                                                    win32_wgc::move_window_to(hwnd, uf, vf);
                                                                }
                                                            } else if let Some(idx) = parse_slot_index(target) {
                                                                if let Some(w) = st.window_for_slot(idx).cloned() {
                                                                    #[cfg(windows)]
                                                                    win32_wgc::move_target_to(w.target, uf, vf);
                                                                }
                                                            }
                                                            continue;
                                                        }
                                                        let lbl = match btn {
                                                            2 => "R-Click",
                                                            3 => "M-Click",
                                                            _ => "Clicked",
                                                        };
                                                        if target.starts_with("pwa-") {
                                                            if let Some(hwnd) = st.pwas.get(target).and_then(|p| p.hwnd) {
                                                                #[cfg(windows)]
                                                                let _ = win32_wgc::click_window_at(hwnd, u as f32, v as f32, btn);
                                                            }
                                                        } else if let Some(idx) = parse_slot_index(target) {
                                                            if let Some(w) = st.window_for_slot(idx).cloned() {
                                                                #[cfg(windows)]
                                                                let ok = win32_wgc::click_target_at(w.target, u as f32, v as f32, btn);
                                                                #[cfg(not(windows))]
                                                                let ok = false;
                                                                st.slots[idx].status = if ok { lbl } else { "Blocked (Admin?)" }.to_string();
                                                            }
                                                        }
                                                    }
                                                }
                                            }
                                            "surface_scroll" => {
                                                if st.allow_click {
                                                    if let (Some(u), Some(v), Some(dy)) = (
                                                        value.and_then(|x| x.get("u")).and_then(|x| x.as_f64()),
                                                        value.and_then(|x| x.get("v")).and_then(|x| x.as_f64()),
                                                        value.and_then(|x| x.get("dy")).and_then(|x| x.as_f64()),
                                                    ) {
                                                        if target.starts_with("pwa-") {
                                                            if let Some(hwnd) = st.pwas.get(target).and_then(|p| p.hwnd) {
                                                                #[cfg(windows)]
                                                                win32_wgc::scroll_window_at(hwnd, u as f32, v as f32, dy as f32);
                                                            }
                                                        } else if let Some(idx) = parse_slot_index(target) {
                                                            if let Some(w) = st.window_for_slot(idx).cloned() {
                                                                #[cfg(windows)]
                                                                win32_wgc::scroll_target_at(w.target, u as f32, v as f32, dy as f32);
                                                            }
                                                        }
                                                    }
                                                }
                                            }
                                            _ => {
                                                if target == "pwa_paste" {
                                                    #[cfg(windows)]
                                                    if let Some(clip) = win32_wgc::read_clipboard_text() {
                                                        let status = st.pwa_draft.replace(clip.trim().to_string());
                                                        st.pwa_creator_status = if status == "Ready" { "Pasted" } else { status }.to_string();
                                                    }
                                                } else if target == "pwa_create" {
                                                    match normalize_url_input(&st.pwa_draft.text) {
                                                        None => {
                                                            st.pwa_creator_status = "Enter a web address first".to_string();
                                                        }
                                                        Some(url) => match create_pwa_widget_manifest(&url) {
                                                            Ok((_id, name)) => {
                                                                st.pwa_creator_status = format!("Created {name}!");
                                                                trigger_rescan = true;
                                                            }
                                                            Err(_) => {
                                                                st.pwa_creator_status = "Create failed".to_string();
                                                            }
                                                        },
                                                    }
                                                } else if let Some(key) = target.strip_prefix("pwa_key_") {
                                                    if let Some(status) = st.pwa_draft.edit_key(key) {
                                                        st.pwa_creator_status = status.to_string();
                                                    }
                                                } else if let Some(preset) = target.strip_prefix("pwa_preset_") {
                                                    let u = match preset {
                                                        "x" => "https://x.com",
                                                        "youtube" => "https://www.youtube.com",
                                                        "ytmusic" => "https://music.youtube.com",
                                                        "discord" => "https://discord.com/app",
                                                        "vrchat" => "https://vrchat.com/home",
                                                        _ => "https://www.google.com",
                                                    };
                                                    st.pwa_creator_status = st.pwa_draft.replace(u.to_string()).to_string();
                                                } else if let Some(pwa_id) = target.strip_prefix("pwa_back:") {
                                                    #[cfg(windows)]
                                                    if let Some(h) = st.pwas.get(pwa_id).and_then(|p| p.hwnd) {
                                                        win32_wgc::send_hotkey(h, 0x25, true, false);
                                                    }
                                                } else if let Some(pwa_id) = target.strip_prefix("pwa_fwd:") {
                                                    #[cfg(windows)]
                                                    if let Some(h) = st.pwas.get(pwa_id).and_then(|p| p.hwnd) {
                                                        win32_wgc::send_hotkey(h, 0x27, true, false);
                                                    }
                                                } else if let Some(pwa_id) = target.strip_prefix("pwa_reload:") {
                                                    #[cfg(windows)]
                                                    if let Some(h) = st.pwas.get(pwa_id).and_then(|p| p.hwnd) {
                                                        win32_wgc::send_hotkey(h, 0x74, false, false);
                                                    }
                                                } else if let Some(pwa_id) = target.strip_prefix("pwa_full:") {
                                                    let browser = st.current_browser();
                                                    if let Some(p) = st.pwas.get_mut(pwa_id) {
                                                        p.status = "Opening Full...".to_string();
                                                        spawn_pwa = Some((pwa_id.to_string(), browser, false, p.url.clone()));
                                                    }
                                                } else if let Some(rest) = target.strip_prefix("pick_") {
                                                    if let Some((slot_s, idx_s)) = rest.split_once('_') {
                                                        if let (Ok(slot_num), Ok(win_idx)) =
                                                            (slot_s.parse::<usize>(), idx_s.parse::<usize>())
                                                        {
                                                            if (1..=MAX_SLOTS).contains(&slot_num)
                                                                && win_idx < st.windows.len()
                                                            {
                                                                let s_idx = slot_num - 1;
                                                                st.slots[s_idx].selected_idx = win_idx;
                                                                st.slots[s_idx].status = format!(
                                                                    "{}/{}",
                                                                    win_idx + 1,
                                                                    st.windows.len()
                                                                );
                                                            }
                                                        }
                                                    }
                                                } else if let Some(idx) = parse_slot_index(target) {
                                                    if target.starts_with("prev_") {
                                                        st.prev_window(idx);
                                                    } else if target.starts_with("next_") {
                                                        st.next_window(idx);
                                                    } else if target.starts_with("refresh_") {
                                                        st.refresh_windows();
                                                    }
                                                }
                                            }
                                        }
                                        st.state_payload()
                                    };

                                    if write.send(Message::Text(payload.to_string().into())).await.is_err() {
                                        break;
                                    }
                                    if trigger_rescan {
                                        let rescan = json!({ "type": "rescan_apps" }).to_string();
                                        let _ = write.send(Message::Text(rescan.into())).await;
                                    }
                                    #[cfg(windows)]
                                    if let Some((pwa_id, browser, use_pwa, url)) = spawn_pwa {
                                        let tx = pwa_launch_tx.clone();
                                        tokio::spawn(async move {
                                            if let Some((hwnd, is_owned)) =
                                                launch_browser_and_find_hwnd(&browser, use_pwa, &url).await
                                            {
                                                let _ = tx.send((pwa_id, hwnd, is_owned));
                                            }
                                        });
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }
            Err(_) => {}
        }
        sleep(Duration::from_secs(2)).await;
    }
}

#[cfg(test)]
mod pwa_creator_tests {
    use super::*;

    fn browser(name: &str, exe: &str, app: bool) -> InstalledBrowser {
        InstalledBrowser { name: name.into(), exe_path: Some(exe.into()), supports_app_flag: app }
    }

    #[test]
    fn keys_edit_the_draft_and_unknown_targets_are_ignored() {
        let mut draft = UrlDraft::default();
        for key in ["https", "e", "x", "dash", "1", "com", "slash", "a", "question", "q", "equals", "2"] {
            assert_eq!(draft.edit_key(key), Some("Editing"), "{key}");
        }
        assert_eq!(draft.text, "https://ex-1.com/a?q=2");
        draft.edit_key("backspace");
        assert_eq!(draft.text, "https://ex-1.com/a?q=");
        assert_eq!(draft.edit_key("nonsense"), None);
        assert_eq!(draft.edit_key("clear"), Some("Ready"));
        assert_eq!(draft.text, "");
        assert_eq!(draft.edit_key("backspace"), Some("Editing"), "backspace on an empty draft is harmless");
        assert_eq!(draft.text, "");
    }

    #[test]
    fn shift_capitalises_one_letter() {
        let mut draft = UrlDraft::default();
        for key in ["shift", "a", "b"] {
            draft.edit_key(key);
        }
        assert_eq!(draft.text, "Ab");
    }

    #[test]
    fn the_draft_cannot_grow_without_bound() {
        let mut draft = UrlDraft::default();
        assert_eq!(draft.replace("a".repeat(MAX_URL_CHARS)), "Ready");
        assert_eq!(draft.edit_key("b"), Some("URL exceeds 2048 characters"));
        assert_eq!(draft.text.len(), MAX_URL_CHARS);
        assert_eq!(draft.replace("a".repeat(MAX_URL_CHARS + 1)), "URL exceeds 2048 characters");
        assert_eq!(draft.text.len(), MAX_URL_CHARS, "an oversized paste leaves the draft as it was");
    }

    #[test]
    fn a_long_draft_shows_its_end() {
        let mut draft = UrlDraft::default();
        draft.replace(format!("https://example.com/{}", "x".repeat(100)));
        let shown = draft.preview();
        assert!(shown.starts_with('…') && shown.ends_with('x') && shown.chars().count() <= 83, "{shown}");
        draft.replace("https://example.com".into());
        assert_eq!(draft.preview(), "https://example.com");
    }

    #[test]
    fn the_browser_setting_resolves_with_a_fallback_to_the_os_default() {
        let choices = BrowserChoices {
            os_default: browser("Google Chrome", r"C:\Apps\chrome.exe", true),
            installed: vec![browser("Microsoft Edge", r"C:\Apps\msedge.exe", true), browser("Firefox", r"C:\Apps\firefox.exe", false)],
        };
        assert_eq!(choices.resolve(OS_DEFAULT), (&choices.os_default, false));
        assert_eq!(choices.resolve("Firefox"), (&choices.installed[1], false));
        assert_eq!(choices.resolve("Vivaldi"), (&choices.os_default, true), "not installed: OS default, and say so");
    }

    #[test]
    fn browsers_are_named_by_executable_and_only_chromium_ones_get_app_windows() {
        for (exe, name, app) in [
            (r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe", "Microsoft Edge", true),
            (r"C:\Program Files\Google\Chrome\Application\CHROME.EXE", "Google Chrome", true),
            (r"C:\Apps\brave.exe", "Brave", true),
            (r"C:\Apps\vivaldi.exe", "Vivaldi", true),
            (r"C:\Program Files\Mozilla Firefox\firefox.exe", "Firefox", false),
            (r"C:\Apps\somethingelse.exe", "somethingelse.exe", false),
        ] {
            let b = InstalledBrowser::from_exe(exe.to_string());
            assert_eq!((b.name.as_str(), b.supports_app_flag), (name, app), "{exe}");
        }
        assert!(is_gecko_exe(Some(r"C:\Apps\Floorp\floorp.exe")));
        assert!(!is_gecko_exe(Some(r"C:\Apps\chrome.exe")));
    }

    #[test]
    fn registry_open_commands_give_the_executable() {
        for (raw, exe) in [
            (r#""C:\Program Files\Google\Chrome\Application\chrome.exe" --single-argument %1"#, r"C:\Program Files\Google\Chrome\Application\chrome.exe"),
            (r#""C:\Program Files\Mozilla Firefox\firefox.exe" -osint -url "%1""#, r"C:\Program Files\Mozilla Firefox\firefox.exe"),
            (r#"C:\Program Files\App Name\app.exe -url "%1""#, r"C:\Program Files\App Name\app.exe"),
            (r"C:\Apps\b.exe %1", r"C:\Apps\b.exe"),
        ] {
            assert_eq!(exe_path_from_command(raw).as_deref(), Some(exe), "{raw}");
        }
        assert_eq!(exe_path_from_command("   "), None);
    }

    #[test]
    fn every_page_target_in_the_manifest_is_handled() {
        let manifest = include_str!("../app.json");
        serde_json::from_str::<Value>(manifest).expect("app.json is valid JSON");
        assert!(!manifest.contains("pwa_cycle_browser"), "the browser is chosen in settings now");
        let mut draft = UrlDraft::default();
        for key in manifest.split("widget:desktop:pwa_key_").skip(1).map(|rest| rest.split('"').next().unwrap()) {
            assert!(draft.edit_key(key).is_some(), "key {key} is on the page but not handled");
        }
    }
}
