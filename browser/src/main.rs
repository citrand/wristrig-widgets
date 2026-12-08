//! Real Edge / Chrome / Brave Browser + PWA App Mode & PWA Pinning App for WristRig.
//!
//! Launches a real Chromium browser (Edge by default, configurable to Chrome/Brave/Default)
//! in either `--app=<URL>` (PWA App mode) or Full Browser mode, captures it at 90Hz via
//! Windows.Graphics.Capture + `D3D11_RESOURCE_MISC_SHARED` GPU zero-copy, forwards VR
//! `surface_click` / `surface_scroll` + navigation hotkeys, and lets users pin any site
//! as a standalone WristRig App (`apps/pwa-<slug>/app.json`).

use std::collections::HashSet;
use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::sync::{Notify, mpsc};
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;

const APP_ID: &str = "browser";
const APP_VERSION: &str = "2.0.0";

fn preset_url(name: &str) -> (&'static str, &'static str) {
    match name.to_ascii_lowercase().as_str() {
        "nav_x" | "x" => ("https://x.com", "X"),
        "nav_youtube" | "youtube" => ("https://www.youtube.com", "YouTube"),
        "nav_ytmusic" | "yt music" => ("https://music.youtube.com", "YT Music"),
        "nav_discord" | "discord" => ("https://discord.com/app", "Discord"),
        "nav_vrchat" | "vrchat" => ("https://vrchat.com/home", "VRChat"),
        _ => ("https://www.google.com", "Google"),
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

#[derive(Debug, Clone)]
struct InstalledBrowser {
    name: String,
    exe_path: Option<String>,
    supports_app_flag: bool,
}

fn discover_installed_browsers() -> Vec<InstalledBrowser> {
    #[cfg(target_os = "windows")]
    let mut found = win_capture::enumerate_os_browsers();
    #[cfg(not(target_os = "windows"))]
    let mut found: Vec<InstalledBrowser> = Vec::new();

    // Sort so Microsoft Edge is first (default), then alphabetically.
    found.sort_by(|a, b| {
        let a_edge = a.name.to_ascii_lowercase().contains("edge");
        let b_edge = b.name.to_ascii_lowercase().contains("edge");
        b_edge.cmp(&a_edge).then_with(|| a.name.cmp(&b.name))
    });

    // Always append OS Default (ShellExecute) as a fallback option.
    found.push(InstalledBrowser {
        name: "OS Default".to_string(),
        exe_path: None,
        supports_app_flag: false,
    });
    found
}

fn resolve_apps_dir() -> Option<PathBuf> {
    let exe = env::current_exe().ok()?;
    let browser_dir = exe.parent()?;
    let apps_dir = browser_dir.parent()?;
    Some(apps_dir.to_path_buf())
}

fn pin_pwa_app(url: &str, browser: &InstalledBrowser) -> Result<String, String> {
    let apps_dir = resolve_apps_dir().ok_or_else(|| "apps dir not found".to_string())?;
    let host = extract_host(url);
    let slug: String = host
        .split('.')
        .next()
        .unwrap_or("web")
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .take(18)
        .collect();
    let slug = if slug.is_empty() { "web".to_string() } else { slug };
    let app_id = format!("pwa-{slug}");
    let display_name = {
        let mut chars = slug.chars();
        match chars.next() {
            Some(c) => format!("{}{}", c.to_ascii_uppercase(), chars.as_str()),
            None => "PWA".to_string(),
        }
    };

    let (program, args) = if let Some(exe) = &browser.exe_path {
        if browser.supports_app_flag {
            (exe.clone(), vec!["--new-window".to_string(), format!("--app={url}")])
        } else {
            (exe.clone(), vec!["--new-window".to_string(), url.to_string()])
        }
    } else {
        (url.to_string(), Vec::new())
    };

    let manifest = json!({
        "id": app_id,
        "name": display_name,
        "version": "1.0.0",
        "author": "Pinned via WristRig Browser",
        "license": "MIT",
        "description": format!("Pinned PWA shortcut for {url}"),
        "tags": ["pwa", "web"],
        "min_wristrig_version": "0.1.0",
        "icon": "browser",
        "actions": {
            "open": {
                "label": display_name,
                "presentation": "inline",
                "launch": {
                    "program": program,
                    "args": args
                }
            }
        }
    });

    let target_dir = apps_dir.join(&app_id);
    fs::create_dir_all(&target_dir).map_err(|e| e.to_string())?;
    let json_str = serde_json::to_string_pretty(&manifest).map_err(|e| e.to_string())?;
    fs::write(target_dir.join("app.json"), json_str).map_err(|e| e.to_string())?;
    Ok(display_name)
}

fn url_encode_simple(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 2);
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

#[tokio::main]
async fn main() {
    #[cfg(target_os = "windows")]
    win_capture::enable_per_monitor_dpi();

    let ws_port: u16 = env::var("WRISTRIG_WS_PORT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(42100);
    let url = format!("ws://127.0.0.1:{ws_port}");

    #[cfg(target_os = "windows")]
    let gpu = win_capture::GpuDevice::new().map(Arc::new);

    let allow_click = Arc::new(AtomicBool::new(true));
    let browsers = discover_installed_browsers();
    let mut browser_idx: usize = 0;
    let mut pwa_mode = true;
    let mut current_url = "https://x.com".to_string();
    let mut title = "Select a site (X / YouTube / ...)".to_string();
    let mut status = "READY".to_string();
    let mut visible = false;
    let mut attached_hwnd: Option<isize> = None;
    let mut owned_hwnd: Option<isize> = None;

    let state_notify = Arc::new(Notify::new());
    let (hwnd_tx, mut hwnd_rx) = mpsc::unbounded_channel::<(isize, bool)>();
    #[cfg(target_os = "windows")]
    let mut capture_session: Option<win_capture::WgcSession> = None;

    loop {
        let Ok((ws_stream, _)) = connect_async(&url).await else {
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

        let make_payload = |title: &str,
                            cur_url: &str,
                            engine: &str,
                            status: &str,
                            handle: u64,
                            w: u32,
                            h: u32|
         -> String {
            json!({
                "type": "state_update",
                "widget": APP_ID,
                "data": {
                    "title": title,
                    "host": extract_host(cur_url),
                    "url": cur_url,
                    "engine": engine,
                    "status": status,
                    "gpu_handle": handle,
                    "gpu_w": w,
                    "gpu_h": h,
                }
            })
            .to_string()
        };

        let cur_engine = browsers[browser_idx].name.clone();
        let _ = write
            .send(Message::Text(
                make_payload(&title, &current_url, &cur_engine, &status, 0, 0, 0).into(),
            ))
            .await;

        let mut tick = tokio::time::interval(Duration::from_secs(2));

        loop {
            tokio::select! {
                Some((new_hwnd, is_owned)) = hwnd_rx.recv() => {
                    #[cfg(target_os = "windows")]
                    {
                        if let Some(prev) = owned_hwnd.take() {
                            if prev != new_hwnd {
                                win_capture::close_window(prev);
                            }
                        }
                        if is_owned {
                            owned_hwnd = Some(new_hwnd);
                            win_capture::tuck_window_to_back(new_hwnd);
                        }
                        attached_hwnd = Some(new_hwnd);
                        if let Some(t) = win_capture::get_window_title(new_hwnd) {
                            title = t;
                        }
                        if visible {
                            if let Some(g) = &gpu {
                                capture_session = win_capture::WgcSession::start(
                                    Arc::clone(g),
                                    new_hwnd,
                                    Arc::clone(&state_notify),
                                );
                            }
                            status = "LIVE".to_string();
                        }
                        state_notify.notify_one();
                    }
                }
                _ = tick.tick() => {
                    #[cfg(target_os = "windows")]
                    if visible {
                        if let Some(hwnd) = attached_hwnd {
                            if !win_capture::is_window_valid(hwnd) {
                                capture_session = None;
                                attached_hwnd = None;
                                if owned_hwnd == Some(hwnd) {
                                    owned_hwnd = None;
                                }
                                status = "CLOSED".to_string();
                                let _ = write
                                    .send(Message::Text(
                                        make_payload(&title, &current_url, &browsers[browser_idx].name, &status, 0, 0, 0).into(),
                                    ))
                                    .await;
                            } else if let Some(t) = win_capture::get_window_title(hwnd) {
                                if t != title {
                                    title = t;
                                    let (h, w, hh) = capture_session
                                        .as_ref()
                                        .map(|s| s.current_shared_info())
                                        .unwrap_or((0, 0, 0));
                                    let _ = write
                                        .send(Message::Text(
                                            make_payload(&title, &current_url, &browsers[browser_idx].name, &status, h, w, hh).into(),
                                        ))
                                        .await;
                                }
                            }
                        }
                    }
                }
                _ = state_notify.notified() => {
                    #[cfg(target_os = "windows")]
                    let (h, w, hh) = capture_session
                        .as_ref()
                        .map(|s| s.current_shared_info())
                        .unwrap_or((0, 0, 0));
                    #[cfg(not(target_os = "windows"))]
                    let (h, w, hh) = (0u64, 0u32, 0u32);
                    let msg = make_payload(&title, &current_url, &browsers[browser_idx].name, &status, h, w, hh);
                    if write.send(Message::Text(msg.into())).await.is_err() {
                        break;
                    }
                }
                msg_opt = read.next() => {
                    let Some(Ok(msg)) = msg_opt else { break; };
                    let Message::Text(text) = msg else { continue; };
                    let Ok(val) = serde_json::from_str::<Value>(&text) else { continue; };
                    match val.get("type").and_then(Value::as_str) {
                        Some("shutdown") => return,
                        Some("ui_event") => {
                            let ev = val.get("event").and_then(Value::as_str).unwrap_or("");
                            let target = val.get("target").and_then(Value::as_str).unwrap_or("");
                            let payload = val.get("value");

                            match ev {
                                "slot_shown" => {
                                    visible = true;
                                    #[cfg(target_os = "windows")]
                                    {
                                        if let Some(hwnd) = attached_hwnd.filter(|&h| win_capture::is_window_valid(h)) {
                                            if capture_session.is_none() {
                                                if let Some(g) = &gpu {
                                                    capture_session = win_capture::WgcSession::start(
                                                        Arc::clone(g),
                                                        hwnd,
                                                        Arc::clone(&state_notify),
                                                    );
                                                }
                                            }
                                            status = "LIVE".to_string();
                                        } else {
                                            status = "Launching...".to_string();
                                            let b_clone = browsers[browser_idx].clone();
                                            let u_clone = current_url.clone();
                                            let tx_clone = hwnd_tx.clone();
                                            tokio::spawn(async move {
                                                if let Some(res) = launch_browser_and_find_hwnd(&b_clone, pwa_mode, &u_clone).await {
                                                    let _ = tx_clone.send(res);
                                                }
                                            });
                                        }
                                    }
                                    state_notify.notify_one();
                                }
                                "slot_hidden" | "slot_closed" => {
                                    visible = false;
                                    #[cfg(target_os = "windows")]
                                    {
                                        capture_session = None;
                                        if ev == "slot_closed" {
                                            if let Some(prev) = owned_hwnd.take() {
                                                win_capture::close_window(prev);
                                            }
                                            attached_hwnd = None;
                                        }
                                    }
                                    status = "PAUSED".to_string();
                                    let _ = write
                                        .send(Message::Text(
                                            make_payload(&title, &current_url, &browsers[browser_idx].name, &status, 0, 0, 0).into(),
                                        ))
                                        .await;
                                }
                                "setting_changed" => {
                                    match target {
                                        "window_mode" => {
                                            if let Some(s) = payload.and_then(Value::as_str) {
                                                pwa_mode = !s.to_ascii_lowercase().contains("full");
                                                state_notify.notify_one();
                                            }
                                        }
                                        "allow_click" => {
                                            if let Some(b) = payload.and_then(Value::as_bool) {
                                                allow_click.store(b, Ordering::Relaxed);
                                            }
                                        }
                                        _ => {}
                                    }
                                }
                                "surface_click" | "pointer_click" => {
                                    if allow_click.load(Ordering::Relaxed) && visible {
                                        if let (Some(hwnd), Some(obj)) = (attached_hwnd, payload.and_then(Value::as_object)) {
                                            let u = obj.get("u").and_then(Value::as_f64).unwrap_or(0.5) as f32;
                                            let v = obj.get("v").and_then(Value::as_f64).unwrap_or(0.5) as f32;
                                            #[cfg(target_os = "windows")]
                                            win_capture::send_click_to_window(hwnd, u, v);
                                        }
                                    }
                                }
                                "surface_scroll" | "pointer_scroll" => {
                                    if allow_click.load(Ordering::Relaxed) && visible {
                                        if let (Some(hwnd), Some(obj)) = (attached_hwnd, payload.and_then(Value::as_object)) {
                                            let u = obj.get("u").and_then(Value::as_f64).unwrap_or(0.5) as f32;
                                            let v = obj.get("v").and_then(Value::as_f64).unwrap_or(0.5) as f32;
                                            let dy = obj.get("dy").and_then(Value::as_f64).unwrap_or(0.0) as f32;
                                            #[cfg(target_os = "windows")]
                                            win_capture::send_scroll_to_window(hwnd, u, v, dy);
                                        }
                                    }
                                }
                                "click" | "" => {
                                    let mut navigate_to: Option<(String, Option<bool>)> = None;
                                    match target {
                                        "back" => {
                                            #[cfg(target_os = "windows")]
                                            if let Some(hwnd) = attached_hwnd {
                                                win_capture::send_hotkey(hwnd, 0x25, true, false); // Alt+Left
                                            }
                                        }
                                        "forward" => {
                                            #[cfg(target_os = "windows")]
                                            if let Some(hwnd) = attached_hwnd {
                                                win_capture::send_hotkey(hwnd, 0x27, true, false); // Alt+Right
                                            }
                                        }
                                        "reload" => {
                                            #[cfg(target_os = "windows")]
                                            if let Some(hwnd) = attached_hwnd {
                                                win_capture::send_hotkey(hwnd, 0x74, false, false); // F5
                                            }
                                        }
                                        "cycle_browser" => {
                                            if !browsers.is_empty() {
                                                browser_idx = (browser_idx + 1) % browsers.len();
                                                status = browsers[browser_idx].name.clone();
                                                state_notify.notify_one();
                                            }
                                        }
                                        "open_full" => {
                                            navigate_to = Some((current_url.clone(), Some(false)));
                                        }
                                        "pin_pwa" => {
                                            match pin_pwa_app(&current_url, &browsers[browser_idx]) {
                                                Ok(name) => {
                                                    status = format!("Pinned {name}!");
                                                }
                                                Err(_) => {
                                                    status = "Pin failed".to_string();
                                                }
                                            }
                                            state_notify.notify_one();
                                        }
                                        "open_clipboard" => {
                                            #[cfg(target_os = "windows")]
                                            if let Some(clip) = win_capture::read_clipboard_text() {
                                                let trimmed = clip.trim();
                                                if !trimmed.is_empty() {
                                                    let nav = if trimmed.starts_with("http://")
                                                        || trimmed.starts_with("https://")
                                                    {
                                                        trimmed.to_string()
                                                    } else if trimmed.contains('.') && !trimmed.contains(' ') {
                                                        format!("https://{trimmed}")
                                                    } else {
                                                        format!(
                                                            "https://www.google.com/search?q={}",
                                                            url_encode_simple(trimmed)
                                                        )
                                                    };
                                                    navigate_to = Some((nav, None));
                                                }
                                            }
                                        }
                                        "nav_x" | "nav_youtube" | "nav_ytmusic" | "nav_discord"
                                        | "nav_google" | "nav_vrchat" => {
                                            let (u, lbl) = preset_url(target);
                                            title = lbl.to_string();
                                            navigate_to = Some((u.to_string(), None));
                                        }
                                        _ => {}
                                    }

                                    if let Some((target_url, force_pwa)) = navigate_to {
                                        current_url = target_url;
                                        let use_pwa = force_pwa.unwrap_or(pwa_mode);
                                        status = "Launching...".to_string();
                                        state_notify.notify_one();
                                        #[cfg(target_os = "windows")]
                                        {
                                            let b_clone = browsers[browser_idx].clone();
                                            let u_clone = current_url.clone();
                                            let tx_clone = hwnd_tx.clone();
                                            tokio::spawn(async move {
                                                if let Some(res) = launch_browser_and_find_hwnd(&b_clone, use_pwa, &u_clone).await {
                                                    let _ = tx_clone.send(res);
                                                }
                                            });
                                        }
                                    }
                                }
                                _ => {}
                            }
                        }
                        _ => {}
                    }
                }
            }
        }

        #[cfg(target_os = "windows")]
        {
            capture_session = None;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

#[cfg(target_os = "windows")]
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

    let before: HashSet<isize> = win_capture::list_browser_hwnds(expected_exe.as_deref())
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
        win_capture::open_default_url(url);
    }

    for _ in 0..60 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        let current = win_capture::list_browser_hwnds(expected_exe.as_deref());
        if let Some(&new_hwnd) = current.iter().find(|h| !before.contains(h)) {
            return Some((new_hwnd, true));
        }
    }

    // Fallback: pick an existing window belonging to the SAME browser executable.
    win_capture::list_browser_hwnds(expected_exe.as_deref())
        .into_iter()
        .next()
        .map(|h| (h, false))
}

#[cfg(target_os = "windows")]
mod win_capture {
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
    use windows::Graphics::SizeInt32;
    use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, RECT, WPARAM};
    use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0};
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
        D3D11_RESOURCE_MISC_SHARED, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
        D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
    };
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
    use windows::Win32::Graphics::Dxgi::{IDXGIDevice, IDXGIResource};
    use windows::Win32::System::DataExchange::{CloseClipboard, GetClipboardData, OpenClipboard};
    use windows::Win32::System::Memory::{GlobalLock, GlobalUnlock};
    use windows::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, REG_VALUE_TYPE, RegCloseKey,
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
        KEYEVENTF_KEYUP, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_WHEEL, MOUSEINPUT,
        SendInput, VIRTUAL_KEY,
    };
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::{
        BringWindowToTop, EnumWindows, GetClassNameW, GetWindowRect, GetWindowTextLengthW,
        GetWindowTextW, GetWindowThreadProcessId, HWND_BOTTOM, IsIconic, IsWindow,
        IsWindowVisible, PostMessageW, SW_SHOWNORMAL, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
        SetCursorPos, SetForegroundWindow, SetWindowPos, WM_CLOSE,
    };
    use windows::core::{BOOL, Interface, PCWSTR, PWSTR};

    const CF_UNICODETEXT: u32 = 13;

    pub fn enable_per_monitor_dpi() {
        unsafe {
            let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        }
    }

    fn read_reg_default_str(root: HKEY, subkey: &str) -> Option<String> {
        let wide: Vec<u16> = OsStr::new(subkey).encode_wide().chain(Some(0)).collect();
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
                PCWSTR::null(),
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
        let trimmed = raw.trim();
        let path = if let Some(rest) = trimmed.strip_prefix('"') {
            rest.split('"').next().unwrap_or("").trim()
        } else {
            trimmed.split_whitespace().next().unwrap_or("").trim()
        };
        if path.is_empty() || !std::path::Path::new(path).is_file() {
            return None;
        }
        Some(path.to_string())
    }

    pub fn enumerate_os_browsers() -> Vec<crate::InstalledBrowser> {
        let mut results = Vec::new();
        let mut seen_paths = std::collections::HashSet::new();
        let base_subkey = r"SOFTWARE\Clients\StartMenuInternet";
        let base_wide: Vec<u16> = OsStr::new(base_subkey).encode_wide().chain(Some(0)).collect();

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
                        Some(windows::core::PWSTR(name_buf.as_mut_ptr())),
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
                    let is_firefox = key_lower.contains("firefox") || key_lower.contains("floorp") || key_lower.contains("waterfox");
                    results.push(crate::InstalledBrowser {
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

    pub fn is_window_valid(hwnd_raw: isize) -> bool {
        let hwnd = HWND(hwnd_raw as *mut _);
        unsafe { IsWindow(Some(hwnd)).as_bool() && IsWindowVisible(hwnd).as_bool() && !IsIconic(hwnd).as_bool() }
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

    pub fn send_hotkey(hwnd_raw: isize, vk: u16, alt: bool, ctrl: bool) {
        let hwnd = HWND(hwnd_raw as *mut _);
        let mk = |k: u16, up: bool| INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(k),
                    dwFlags: if up { KEYEVENTF_KEYUP } else { KEYBD_EVENT_FLAGS(0) },
                    ..Default::default()
                },
            },
        };
        let mut inputs = Vec::with_capacity(6);
        if ctrl { inputs.push(mk(0x11, false)); }
        if alt { inputs.push(mk(0x12, false)); }
        inputs.push(mk(vk, false));
        inputs.push(mk(vk, true));
        if alt { inputs.push(mk(0x12, true)); }
        if ctrl { inputs.push(mk(0x11, true)); }
        unsafe {
            let _ = SetForegroundWindow(hwnd);
            let _ = SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
        }
    }

    pub fn send_click_to_window(hwnd_raw: isize, u: f32, v: f32) {
        let hwnd = HWND(hwnd_raw as *mut _);
        unsafe {
            let mut rect = RECT::default();
            if GetWindowRect(hwnd, &mut rect).is_err() {
                return;
            }
            let x = rect.left + ((rect.right - rect.left) as f32 * u.clamp(0.0, 1.0)).round() as i32;
            let y = rect.top + ((rect.bottom - rect.top) as f32 * v.clamp(0.0, 1.0)).round() as i32;
            let _ = BringWindowToTop(hwnd);
            let _ = SetForegroundWindow(hwnd);
            let _ = SetCursorPos(x, y);
            let inputs = [
                INPUT {
                    r#type: INPUT_MOUSE,
                    Anonymous: INPUT_0 {
                        mi: MOUSEINPUT { dwFlags: MOUSEEVENTF_LEFTDOWN, ..Default::default() },
                    },
                },
                INPUT {
                    r#type: INPUT_MOUSE,
                    Anonymous: INPUT_0 {
                        mi: MOUSEINPUT { dwFlags: MOUSEEVENTF_LEFTUP, ..Default::default() },
                    },
                },
            ];
            let _ = SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
        }
    }

    pub fn send_scroll_to_window(hwnd_raw: isize, u: f32, v: f32, dy: f32) {
        let hwnd = HWND(hwnd_raw as *mut _);
        unsafe {
            let mut rect = RECT::default();
            if GetWindowRect(hwnd, &mut rect).is_err() {
                return;
            }
            let x = rect.left + ((rect.right - rect.left) as f32 * u.clamp(0.0, 1.0)).round() as i32;
            let y = rect.top + ((rect.bottom - rect.top) as f32 * v.clamp(0.0, 1.0)).round() as i32;
            let _ = SetCursorPos(x, y);
            let wheel = (dy * 180.0).round() as i32;
            if wheel == 0 {
                return;
            }
            let inputs = [INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        mouseData: wheel as u32,
                        dwFlags: MOUSEEVENTF_WHEEL,
                        ..Default::default()
                    },
                },
            }];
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
                let dxgi: IDXGIDevice = d3d.cast().ok()?;
                let inspectable = CreateDirect3D11DeviceFromDXGIDevice(&dxgi).ok()?;
                let winrt_dev: IDirect3DDevice = inspectable.cast().ok()?;
                Some(Self { d3d, ctx, winrt_dev })
            }
        }
    }

    struct SharedTexState {
        shared_tex: ID3D11Texture2D,
        _prev_tex: Option<ID3D11Texture2D>,
        shared_handle: u64,
        width: u32,
        height: u32,
    }

    unsafe impl Send for SharedTexState {}

    pub struct WgcSession {
        frame_pool: Direct3D11CaptureFramePool,
        _session: GraphicsCaptureSession,
        tex_state: Arc<Mutex<SharedTexState>>,
        _frame_counter: Arc<AtomicU32>,
    }

    impl WgcSession {
        pub fn start(
            gpu: Arc<GpuDevice>,
            hwnd_raw: isize,
            notify: Arc<tokio::sync::Notify>,
        ) -> Option<Self> {
            let hwnd = HWND(hwnd_raw as *mut _);
            let interop =
                windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>().ok()?;
            let item: GraphicsCaptureItem = unsafe { interop.CreateForWindow(hwnd).ok()? };
            let size = item.Size().ok()?;
            let width = size.Width.max(16) as u32;
            let height = size.Height.max(16) as u32;

            let (shared_tex, shared_handle) = create_shared_texture(&gpu.d3d, width, height)?;
            let frame_pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
                &gpu.winrt_dev,
                DirectXPixelFormat::B8G8R8A8UIntNormalized,
                3,
                SizeInt32 {
                    Width: width as i32,
                    Height: height as i32,
                },
            )
            .ok()?;

            let session = frame_pool.CreateCaptureSession(&item).ok()?;
            let _ = session.SetIsBorderRequired(false);
            let _ = session.SetIsCursorCaptureEnabled(true);
            let _ = session.SetMinUpdateInterval(TimeSpan { Duration: 0 });

            let tex_state = Arc::new(Mutex::new(SharedTexState {
                shared_tex,
                _prev_tex: None,
                shared_handle,
                width,
                height,
            }));
            let frame_counter = Arc::new(AtomicU32::new(0));

            let gpu_cb = Arc::clone(&gpu);
            let tex_cb = Arc::clone(&tex_state);
            let cnt_cb = Arc::clone(&frame_counter);
            let notify_cb = Arc::clone(&notify);

            let handler = TypedEventHandler::<
                Direct3D11CaptureFramePool,
                windows::core::IInspectable,
            >::new(move |pool_opt, _| {
                let Some(pool) = pool_opt.as_ref() else {
                    return Ok(());
                };
                let mut latest = None;
                while let Ok(f) = pool.TryGetNextFrame() {
                    if let Some(old) = latest.replace(f) {
                        let _ = old.Close();
                    }
                }
                let Some(frame) = latest else {
                    return Ok(());
                };
                if let (Ok(sz), Ok(surface)) = (frame.ContentSize(), frame.Surface()) {
                    let fw = sz.Width.max(16) as u32;
                    let fh = sz.Height.max(16) as u32;
                    if let Ok(access) = surface.cast::<IDirect3DDxgiInterfaceAccess>() {
                        if let Ok(src_tex) = unsafe { access.GetInterface::<ID3D11Texture2D>() } {
                            if let Ok(mut st) = tex_cb.lock() {
                                let mut resized = false;
                                if fw != st.width || fh != st.height {
                                    let _ = pool.Recreate(
                                        &gpu_cb.winrt_dev,
                                        DirectXPixelFormat::B8G8R8A8UIntNormalized,
                                        3,
                                        SizeInt32 {
                                            Width: fw as i32,
                                            Height: fh as i32,
                                        },
                                    );
                                    if let Some((nt, nh)) =
                                        create_shared_texture(&gpu_cb.d3d, fw, fh)
                                    {
                                        let old = std::mem::replace(&mut st.shared_tex, nt);
                                        st._prev_tex = Some(old);
                                        st.shared_handle = nh;
                                        st.width = fw;
                                        st.height = fh;
                                        resized = true;
                                    }
                                }
                                if fw == st.width && fh == st.height {
                                    unsafe {
                                        gpu_cb.ctx.CopyResource(&st.shared_tex, &src_tex);
                                        gpu_cb.ctx.Flush();
                                    }
                                    let prev = cnt_cb.fetch_add(1, Ordering::Relaxed);
                                    if prev == 0 || resized {
                                        notify_cb.notify_one();
                                    }
                                }
                            }
                        }
                    }
                }
                let _ = frame.Close();
                Ok(())
            });

            let _ = frame_pool.FrameArrived(&handler);
            session.StartCapture().ok()?;
            notify.notify_one();

            Some(Self {
                frame_pool,
                _session: session,
                tex_state,
                _frame_counter: frame_counter,
            })
        }

        pub fn current_shared_info(&self) -> (u64, u32, u32) {
            if let Ok(st) = self.tex_state.lock() {
                (st.shared_handle, st.width, st.height)
            } else {
                (0, 0, 0)
            }
        }
    }

    impl Drop for WgcSession {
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
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: D3D11_RESOURCE_MISC_SHARED.0 as u32,
        };
        unsafe {
            let mut tex = None;
            d3d.CreateTexture2D(&desc, None, Some(&mut tex)).ok()?;
            let tex = tex?;
            let res: IDXGIResource = tex.cast().ok()?;
            let handle = res.GetSharedHandle().ok()?;
            Some((tex, handle.0 as usize as u64))
        }
    }
}
