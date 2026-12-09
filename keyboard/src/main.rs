//! WristRig Floating Keyboard Managed Widget.
//!
//! Two switchable modes:
//! - `PC KEYS`: sends real Win32 virtual keys (`SendInput` with `VK_*` + `VK_OEM_AUTO` IME toggle)
//!   so Windows' OS IME (MS-IME / Google Japanese Input / etc.) works natively in focused apps.
//! - `VRCHAT OSC`: composes romaji-to-hiragana text, converts to Kanji via Windows' built-in
//!   `MSIME.Japan` (`IFELanguage::GetConversion`), and sends to VRChat `/chatbox/input`.

use std::collections::HashMap;
use std::fs;
use std::net::UdpSocket;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use rosc::{OscMessage, OscPacket, OscType};
use serde_json::{Value, json};
use tokio::time::sleep;
use tokio_tungstenite::{connect_async, tungstenite::Message};

mod sfx;

/// Default `sound_volume` setting (percent). Must match the default in `app.json`.
const DEFAULT_SOUND_VOLUME: f32 = 70.0;
/// Minimum spacing between hover ticks so a fast sweep does not smear into hiss.
const HOVER_SOUND_MIN_INTERVAL: Duration = Duration::from_millis(20);
/// Pitch multiplier for large keys (space, enter, backspace), which sound deeper on real boards.
const LARGE_KEY_PITCH: f32 = 0.84;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InputMode {
    PcKeys,
    VrChatOsc,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LanguageMode {
    En,
    JaRomaji,
}

#[derive(Debug, Clone)]
struct LayoutKeyDef {
    label: String,
    shift_label: String,
    vk: u16,
    ch: Option<char>,
    shift_ch: Option<char>,
    modifier: Option<String>,
}

#[derive(Debug, Clone)]
struct ExternalLayout {
    id: String,
    name: String,
    keys: HashMap<String, LayoutKeyDef>,
}

fn load_external_layouts() -> Vec<ExternalLayout> {
    let mut layouts = Vec::new();
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."));
    let layouts_dir = exe_dir.join("layouts");

    if let Ok(entries) = fs::read_dir(&layouts_dir) {
        let mut paths: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("json"))
            .collect();
        paths.sort();
        for p in paths {
            if let Ok(raw) = fs::read_to_string(&p) {
                if let Ok(val) = serde_json::from_str::<Value>(&raw) {
                    if let Some(layout) = parse_layout_json(&val) {
                        layouts.push(layout);
                    }
                }
            }
        }
    }

    if layouts.is_empty() {
        if let Ok(val) = serde_json::from_str::<Value>(include_str!("../layouts/us-tkl.json")) {
            if let Some(l) = parse_layout_json(&val) {
                layouts.push(l);
            }
        }
        if let Ok(val) = serde_json::from_str::<Value>(include_str!("../layouts/jis-tkl.json")) {
            if let Some(l) = parse_layout_json(&val) {
                layouts.push(l);
            }
        }
    }

    // Ensure US TKL comes first by default when present.
    layouts.sort_by(|a, b| {
        let rank = |id: &str| match id {
            "us-tkl" => 0,
            "jis-tkl" => 1,
            _ => 2,
        };
        rank(&a.id).cmp(&rank(&b.id)).then_with(|| a.name.cmp(&b.name))
    });
    layouts
}

fn parse_layout_json(val: &Value) -> Option<ExternalLayout> {
    let id = val.get("id")?.as_str()?.to_string();
    let name = val
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or(&id)
        .to_string();
    let mut keys = HashMap::new();
    if let Some(obj) = val.get("keys").and_then(Value::as_object) {
        for (slot, def) in obj {
            let label = def
                .get("label")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let shift_label = def
                .get("shift_label")
                .and_then(Value::as_str)
                .unwrap_or(&label)
                .to_string();
            let vk = def.get("vk").and_then(Value::as_u64).unwrap_or(0) as u16;
            let ch = def
                .get("char")
                .and_then(Value::as_str)
                .and_then(|s| s.chars().next());
            let shift_ch = def
                .get("shift_char")
                .and_then(Value::as_str)
                .and_then(|s| s.chars().next())
                .or(ch);
            let modifier = def
                .get("modifier")
                .and_then(Value::as_str)
                .map(|s| s.to_ascii_lowercase());
            keys.insert(
                slot.clone(),
                LayoutKeyDef {
                    label,
                    shift_label,
                    vk,
                    ch,
                    shift_ch,
                    modifier,
                },
            );
        }
    }
    Some(ExternalLayout { id, name, keys })
}

struct KeyboardState {
    mode: InputMode,
    lang: LanguageMode,
    layouts: Vec<ExternalLayout>,
    layout_idx: usize,
    shift: bool,
    ctrl: bool,
    alt: bool,
    win: bool,
    buffer: String,
    romaji: String,
    status: String,
    key_sound: bool,
    hover_sound: bool,
    sound_preset: sfx::Preset,
    /// Linear output gain derived from the `sound_volume` percentage setting.
    sound_gain: f32,
    last_hover_sound: Option<Instant>,
    #[cfg(windows)]
    sfx: sfx::KeySfx,
    osc_target: String,
    osc_sock: Option<UdpSocket>,
    /// A text field of another WristRig app being typed into, if any.
    field: Option<FieldTarget>,
}

/// A field of another app that asked for text. While one is active the keyboard composes
/// text in its buffer as in VRChat mode (so Japanese conversion works) and sends the buffer
/// to that app through WristRig instead of to VRChat or Windows.
struct FieldTarget {
    widget: String,
    target: String,
    /// The mode to go back to when the field is finished.
    restore: InputMode,
    /// What the field was last told, to send only real changes.
    sent: Option<String>,
    /// The user pressed Enter: say so once, then let go of the field.
    done: bool,
}

/// Longest text a field accepts (a long URL fits).
const FIELD_MAX_CHARS: usize = 2048;

impl Drop for KeyboardState {
    fn drop(&mut self) {
        self.clear_modifiers();
    }
}

impl KeyboardState {
    fn new() -> Self {
        let osc_target = std::env::var("WRISTRIG_KEYBOARD_OSC_TARGET")
            .unwrap_or_else(|_| "127.0.0.1:9000".to_string());
        let osc_sock = UdpSocket::bind("127.0.0.1:0").ok();
        let layouts = load_external_layouts();
        Self {
            mode: InputMode::PcKeys,
            lang: LanguageMode::En,
            layouts,
            layout_idx: 0,
            shift: false,
            ctrl: false,
            alt: false,
            win: false,
            buffer: String::new(),
            romaji: String::new(),
            status: "Ready".to_string(),
            key_sound: true,
            hover_sound: true,
            sound_preset: sfx::THOCK,
            sound_gain: DEFAULT_SOUND_VOLUME / 100.0,
            last_hover_sound: None,
            #[cfg(windows)]
            sfx: sfx::KeySfx::new(),
            field: None,
            osc_target,
            osc_sock,
        }
    }

    /// Play the key-press sound for a clicked/flicked target.
    fn play_press_sound(&self, target: &str) {
        if !self.key_sound || self.sound_gain <= 0.0 {
            return;
        }
        let large = matches!(target, "space" | "enter" | "shift_enter" | "bs");
        let pitch = sfx::key_pitch(target) * if large { LARGE_KEY_PITCH } else { 1.0 };
        #[cfg(windows)]
        self.sfx.press(self.sound_preset, pitch, self.sound_gain);
        #[cfg(not(windows))]
        let _ = pitch;
    }

    /// Pointer moved onto `target`: play the slide tick and make sure the audio device is open
    /// before the click that usually follows.
    fn handle_hover(&mut self, target: &str) {
        if !self.key_sound || self.sound_gain <= 0.0 {
            return;
        }
        #[cfg(windows)]
        self.sfx.warm_up();
        if !self.hover_sound {
            return;
        }
        let now = Instant::now();
        if self
            .last_hover_sound
            .is_some_and(|prev| now.duration_since(prev) < HOVER_SOUND_MIN_INTERVAL)
        {
            return;
        }
        self.last_hover_sound = Some(now);
        #[cfg(windows)]
        self.sfx.slide(sfx::key_pitch(target), self.sound_gain);
        #[cfg(not(windows))]
        let _ = target;
    }

    fn active_layout(&self) -> Option<&ExternalLayout> {
        self.layouts.get(self.layout_idx).or_else(|| self.layouts.first())
    }

    fn toggle_modifier(&mut self, which: &str) {
        let (flag, vk) = match which {
            "shift" => (&mut self.shift, 0x10u16),
            "ctrl" => (&mut self.ctrl, 0x11u16),
            "alt" => (&mut self.alt, 0x12u16),
            "win" => (&mut self.win, 0x5Bu16),
            _ => return,
        };
        *flag = !*flag;
        if self.mode == InputMode::PcKeys {
            win32_input::set_key_state(vk, *flag);
        }
    }

    fn clear_modifiers(&mut self) {
        if self.shift {
            self.shift = false;
            win32_input::set_key_state(0x10, false);
        }
        if self.ctrl {
            self.ctrl = false;
            win32_input::set_key_state(0x11, false);
        }
        if self.alt {
            self.alt = false;
            win32_input::set_key_state(0x12, false);
        }
        if self.win {
            self.win = false;
            win32_input::set_key_state(0x5B, false);
        }
    }

    fn handle_setting_changed(&mut self, key: &str, value: Option<&Value>) {
        match key {
            "key_sound" => {
                if let Some(b) = value.and_then(Value::as_bool) {
                    self.key_sound = b;
                    self.status = if b { "Sound ON" } else { "Sound OFF" }.to_string();
                }
                return;
            }
            "hover_sound" => {
                if let Some(b) = value.and_then(Value::as_bool) {
                    self.hover_sound = b;
                    self.status = if b { "Hover Sound ON" } else { "Hover Sound OFF" }.to_string();
                }
                return;
            }
            "sound_volume" => {
                if let Some(pct) = value.and_then(Value::as_f64) {
                    let pct = pct.clamp(0.0, 100.0);
                    self.sound_gain = pct as f32 / 100.0;
                    self.status = format!("Volume {pct:.0}%");
                }
                return;
            }
            "sound_type" => {
                if let Some(preset) = value.and_then(Value::as_str).and_then(sfx::preset_by_name) {
                    self.sound_preset = preset;
                    self.status = format!("Sound: {}", value.and_then(Value::as_str).unwrap_or(""));
                }
                return;
            }
            _ => {}
        }
        let Some(val_str) = value.and_then(|v| v.as_str()) else {
            return;
        };
        match key {
            "layout" => {
                if let Some(idx) = self.layouts.iter().position(|l| {
                    l.name.eq_ignore_ascii_case(val_str) || l.id.eq_ignore_ascii_case(val_str)
                }) {
                    self.layout_idx = idx;
                    self.status = self.layouts[idx].name.clone();
                }
            }
            "language" => {
                self.flush_romaji();
                self.lang = if val_str.starts_with("JA") {
                    LanguageMode::JaRomaji
                } else {
                    LanguageMode::En
                };
                self.status = match self.lang {
                    LanguageMode::En => "EN".to_string(),
                    LanguageMode::JaRomaji => "日本語".to_string(),
                };
            }
            "input_mode" => {
                self.flush_romaji();
                self.mode = if val_str.contains("OSC") {
                    InputMode::VrChatOsc
                } else {
                    InputMode::PcKeys
                };
                self.status = match self.mode {
                    InputMode::PcKeys => "PC Keys".to_string(),
                    InputMode::VrChatOsc => "VRChat OSC".to_string(),
                };
            }
            _ => {}
        }
    }

    fn handle_target(&mut self, target: &str) {
        self.play_press_sound(target);
        match target {
            "mode_toggle" => {
                self.flush_romaji();
                self.mode = match self.mode {
                    InputMode::PcKeys => InputMode::VrChatOsc,
                    InputMode::VrChatOsc => InputMode::PcKeys,
                };
                self.status = match self.mode {
                    InputMode::PcKeys => "PC Keys (OS IME)".to_string(),
                    InputMode::VrChatOsc => "VRChat OSC".to_string(),
                };
            }
            "lang_toggle" => {
                self.flush_romaji();
                match self.mode {
                    InputMode::PcKeys => {
                        // Toggle OS IME (Hankaku/Zenkaku) directly for the focused Windows app.
                        if win32_input::send_vk_click(win32_input::VK_HANKAKU_ZENKAKU, false) {
                            self.status = "Toggled OS IME".to_string();
                        } else {
                            self.status = "Blocked (Admin app?)".to_string();
                        }
                    }
                    InputMode::VrChatOsc => {
                        self.lang = match self.lang {
                            LanguageMode::En => LanguageMode::JaRomaji,
                            LanguageMode::JaRomaji => LanguageMode::En,
                        };
                        self.status = match self.lang {
                            LanguageMode::En => "EN".to_string(),
                            LanguageMode::JaRomaji => "日本語 (MS-IME)".to_string(),
                        };
                    }
                }
            }
            "convert" => {
                self.flush_romaji();
                match self.mode {
                    InputMode::PcKeys => {
                        // Press Space to trigger OS IME conversion in focused window.
                        if win32_input::send_vk_click(win32_input::VK_SPACE, false) {
                            self.status = "IME Convert".to_string();
                        } else {
                            self.status = "Blocked (Admin app?)".to_string();
                        }
                    }
                    InputMode::VrChatOsc => {
                        if self.buffer.is_empty() {
                            self.status = "Type hiragana first".to_string();
                        } else {
                            match win32_ime::convert_hiragana_to_kanji(&self.buffer) {
                                Some(converted) if !converted.is_empty() => {
                                    self.buffer = converted;
                                    self.status = "Converted (MS-IME)".to_string();
                                }
                                _ => {
                                    self.status = "No IME candidate".to_string();
                                }
                            }
                        }
                    }
                }
            }
            "layout_cycle" => {
                if !self.layouts.is_empty() {
                    self.layout_idx = (self.layout_idx + 1) % self.layouts.len();
                    self.status = self.layouts[self.layout_idx].name.clone();
                }
            }
            "shift" => {
                self.toggle_modifier("shift");
            }
            "ctrl" => {
                self.toggle_modifier("ctrl");
            }
            "alt" => {
                self.toggle_modifier("alt");
            }
            "win" => {
                self.toggle_modifier("win");
            }
            "clear" => {
                self.buffer.clear();
                self.romaji.clear();
                self.status = "Cleared".to_string();
                if self.mode == InputMode::VrChatOsc {
                    self.send_osc_typing(false);
                }
            }
            "bs" => {
                if !self.romaji.is_empty() {
                    self.romaji.pop();
                    return;
                }
                self.buffer.pop();
                match self.mode {
                    InputMode::PcKeys => {
                        if win32_input::send_vk_with_mods(
                            win32_input::VK_BACK,
                            false,
                            false,
                            false,
                            false,
                        ) {
                            self.status = "Backspace".to_string();
                        } else {
                            self.status = "Blocked (Admin app?)".to_string();
                        }
                        self.clear_modifiers();
                    }
                    InputMode::VrChatOsc => {
                        self.send_osc_typing(!self.buffer.is_empty());
                        self.status = format!("{} chars", self.buffer.chars().count());
                    }
                }
            }
            "space" => {
                self.flush_romaji();
                match self.mode {
                    InputMode::PcKeys => {
                        if win32_input::send_vk_with_mods(
                            win32_input::VK_SPACE,
                            false,
                            false,
                            false,
                            false,
                        ) {
                            if !self.ctrl && !self.alt && !self.win {
                                self.buffer.push(' ');
                                self.trim_preview();
                            }
                            self.status = "Space".to_string();
                        } else {
                            self.status = "Blocked (Admin app?)".to_string();
                        }
                        self.clear_modifiers();
                    }
                    InputMode::VrChatOsc => {
                        self.emit_osc_buffer(" ");
                    }
                }
            }
            "enter" => {
                self.flush_romaji();
                match self.mode {
                    InputMode::PcKeys => {
                        let had_shift = self.shift;
                        if win32_input::send_vk_with_mods(
                            win32_input::VK_RETURN,
                            false,
                            false,
                            false,
                            false,
                        ) {
                            if !had_shift {
                                self.buffer.clear();
                            }
                            self.status = if had_shift { "Shift+Enter" } else { "Enter" }.to_string();
                        } else {
                            self.status = "Blocked (Admin app?)".to_string();
                        }
                    }
                    InputMode::VrChatOsc => {
                        self.send_osc_chatbox();
                    }
                }
            }
            "shift_enter" => {
                self.flush_romaji();
                match self.mode {
                    InputMode::PcKeys => {
                        if win32_input::send_vk_with_mods(win32_input::VK_RETURN, true, false, false, false) {
                            self.status = "Shift+Enter".to_string();
                        } else {
                            self.status = "Blocked (Admin app?)".to_string();
                        }
                        self.clear_modifiers();
                    }
                    InputMode::VrChatOsc => {
                        self.emit_osc_buffer("\n");
                    }
                }
            }
            "copy" => {
                match self.mode {
                    InputMode::PcKeys => {
                        if win32_input::send_vk_with_mods(b'C' as u16, false, true, false, false) {
                            self.status = "Copied (Ctrl+C)".to_string();
                        } else {
                            self.status = "Blocked (Admin app?)".to_string();
                        }
                        self.clear_modifiers();
                    }
                    InputMode::VrChatOsc => {
                        if win32_input::write_clipboard_text(&self.buffer) {
                            self.status = "Copied buffer".to_string();
                        } else {
                            self.status = "Clipboard err".to_string();
                        }
                    }
                }
            }
            "paste" => {
                match self.mode {
                    InputMode::PcKeys => {
                        if win32_input::send_vk_with_mods(b'V' as u16, false, true, false, false) {
                            self.status = "Pasted (Ctrl+V)".to_string();
                        } else {
                            self.status = "Blocked (Admin app?)".to_string();
                        }
                        self.clear_modifiers();
                    }
                    InputMode::VrChatOsc => {
                        if let Some(txt) = win32_input::read_clipboard_text() {
                            self.flush_romaji();
                            self.emit_osc_buffer(&txt);
                            self.status = "Pasted".to_string();
                        } else {
                            self.status = "Clipboard empty".to_string();
                        }
                    }
                }
            }
            "undo" => {
                if self.mode == InputMode::PcKeys {
                    if win32_input::send_vk_with_mods(b'Z' as u16, false, true, false, false) {
                        self.status = "Undo (Ctrl+Z)".to_string();
                    } else {
                        self.status = "Blocked (Admin app?)".to_string();
                    }
                    self.clear_modifiers();
                } else {
                    self.buffer.pop();
                    self.status = "Undo".to_string();
                }
            }
            "f_mod" => {
                self.flush_romaji();
                if let Some(last) = self.buffer.pop() {
                    let cycled = cycle_kana_modifier(last);
                    self.buffer.push(cycled);
                    match self.mode {
                        InputMode::PcKeys => {
                            let _ = win32_input::send_vk_click(win32_input::VK_BACK, false);
                            let _ = win32_input::send_unicode_char(cycled);
                            self.status = format!("{last}→{cycled}");
                        }
                        InputMode::VrChatOsc => {
                            self.status = format!("{last}→{cycled}");
                        }
                    }
                }
            }
            "send" => {
                self.flush_romaji();
                self.send_osc_chatbox();
            }
            other => {
                // Check if target is a special TKL key (F1-F12, arrows, nav cluster, Esc, Tab, Caps).
                if let Some((vk, label)) = map_special_tkl_vk(other) {
                    if win32_input::send_vk_with_mods(vk, false, false, false, false) {
                        self.status = label.to_string();
                    } else {
                        self.status = "Blocked (Admin app?)".to_string();
                    }
                    if other != "caps" {
                        self.clear_modifiers();
                    }
                    return;
                }

                // Check if target is a dynamic external layout slot (r1_0, r2_10, mod_l1, etc.).
                let layout_key = self
                    .active_layout()
                    .and_then(|l| l.keys.get(other))
                    .cloned();
                if let Some(def) = layout_key {
                    if let Some(m) = def.modifier.as_deref() {
                        self.toggle_modifier(m);
                        return;
                    }
                    match self.mode {
                        InputMode::PcKeys => {
                            if def.vk != 0 {
                                let ok = win32_input::send_vk_with_mods(
                                    def.vk,
                                    false,
                                    false,
                                    false,
                                    false,
                                );
                                if ok {
                                    if let Some(c) = if self.shift { def.shift_ch } else { def.ch } {
                                        if !self.ctrl && !self.alt && !self.win {
                                            self.buffer.push(c);
                                            self.trim_preview();
                                        }
                                    }
                                    self.status = def.label;
                                } else {
                                    self.status = "Blocked (Admin app?)".to_string();
                                }
                                self.clear_modifiers();
                            }
                        }
                        InputMode::VrChatOsc => {
                            if let Some(ch) = if self.shift { def.shift_ch } else { def.ch } {
                                if self.lang == LanguageMode::JaRomaji && !self.shift {
                                    self.push_ja_char(ch);
                                } else {
                                    self.flush_romaji();
                                    self.emit_osc_buffer(&ch.to_string());
                                }
                            }
                            self.clear_modifiers();
                        }
                    }
                    return;
                }

                match self.mode {
                    InputMode::PcKeys => {
                        // Send physical virtual key so Windows' OS IME processes romaji & kanji natively.
                        if let Some((vk, need_shift, display_ch)) =
                            map_key_to_vk(other, self.shift)
                        {
                            let ok = win32_input::send_vk_with_mods(
                                vk,
                                need_shift && !self.shift,
                                false,
                                false,
                                false,
                            );
                            if ok {
                                if !self.ctrl && !self.alt && !self.win {
                                    self.buffer.push(display_ch);
                                    self.trim_preview();
                                }
                                self.status = "Sent key".to_string();
                            } else {
                                self.status = "Blocked (Admin app?)".to_string();
                            }
                            self.clear_modifiers();
                        }
                    }
                    InputMode::VrChatOsc => {
                        if let Some(ch) = map_key_target(other, self.shift) {
                            if self.lang == LanguageMode::JaRomaji && !self.shift {
                                self.push_ja_char(ch);
                            } else {
                                self.flush_romaji();
                                self.emit_osc_buffer(&ch.to_string());
                            }
                            self.clear_modifiers();
                        }
                    }
                }
            }
        }
    }

    fn handle_flick(&mut self, target: &str, dir: &str) {
        let Some(ch) = map_flick_kana(target, dir) else {
            return;
        };
        self.play_press_sound(target);
        self.flush_romaji();
        match self.mode {
            InputMode::PcKeys => {
                if win32_input::send_unicode_char(ch) {
                    self.buffer.push(ch);
                    self.trim_preview();
                    self.status = format!("フリック: {ch}");
                } else {
                    self.status = "Blocked (Admin app?)".to_string();
                }
            }
            InputMode::VrChatOsc => {
                self.emit_osc_buffer(&ch.to_string());
                self.status = format!("フリック: {ch}");
            }
        }
    }

    fn trim_preview(&mut self) {
        while self.buffer.chars().count() > 40 {
            self.buffer.remove(0);
        }
    }

    fn push_ja_char(&mut self, ch: char) {
        let lower = ch.to_ascii_lowercase();
        match lower {
            '-' => {
                self.flush_romaji();
                self.emit_osc_buffer("ー");
            }
            ',' => {
                self.flush_romaji();
                self.emit_osc_buffer("、");
            }
            '.' => {
                self.flush_romaji();
                self.emit_osc_buffer("。");
            }
            'a'..='z' => {
                self.romaji.push(lower);
                self.resolve_romaji();
            }
            _ => {
                self.flush_romaji();
                self.emit_osc_buffer(&ch.to_string());
            }
        }
    }

    fn resolve_romaji(&mut self) {
        loop {
            if self.romaji.is_empty() {
                break;
            }
            if self.romaji.starts_with("nn") {
                self.romaji.drain(..2);
                self.emit_osc_buffer("ん");
                continue;
            }
            if self.romaji.len() >= 2 && self.romaji.starts_with('n') {
                let second = self.romaji.as_bytes()[1] as char;
                if !matches!(second, 'a' | 'i' | 'u' | 'e' | 'o' | 'y' | 'n') {
                    self.romaji.remove(0);
                    self.emit_osc_buffer("ん");
                    continue;
                }
            }
            if self.romaji.len() >= 2 {
                let b = self.romaji.as_bytes();
                if b[0] == b[1] && !matches!(b[0] as char, 'a' | 'i' | 'u' | 'e' | 'o' | 'n') {
                    self.romaji.remove(0);
                    self.emit_osc_buffer("っ");
                    continue;
                }
            }
            if let Some(kana) = lookup_romaji(&self.romaji) {
                self.romaji.clear();
                self.emit_osc_buffer(kana);
                break;
            }
            if is_romaji_prefix(&self.romaji) {
                break;
            }
            let first = self.romaji.remove(0);
            self.emit_osc_buffer(&first.to_string());
        }
    }

    fn flush_romaji(&mut self) {
        if self.romaji == "n" {
            self.romaji.clear();
            self.emit_osc_buffer("ん");
        } else if !self.romaji.is_empty() {
            let rem = std::mem::take(&mut self.romaji);
            self.emit_osc_buffer(&rem);
        }
    }

    fn emit_osc_buffer(&mut self, text: &str) {
        let max = if self.field.is_some() { FIELD_MAX_CHARS } else { 144 };
        if self.buffer.chars().count() + text.chars().count() <= max {
            self.buffer.push_str(text);
            self.send_osc_typing(true);
            self.status = format!("{}/{max}", self.buffer.chars().count());
        } else {
            self.status = format!("Max {max} chars");
        }
    }

    /// Start typing into a field of another app, beginning with the text it holds.
    fn begin_field(&mut self, widget: &str, target: &str, text: &str) {
        self.flush_romaji();
        let restore = self.field.take().map_or(self.mode, |f| f.restore);
        self.mode = InputMode::VrChatOsc;
        self.buffer = text.chars().take(FIELD_MAX_CHARS).collect();
        self.romaji.clear();
        self.status = "Typing into the field".to_string();
        self.field = Some(FieldTarget {
            widget: widget.to_string(),
            target: target.to_string(),
            restore,
            sent: Some(self.buffer.clone()),
            done: false,
        });
    }

    /// Leave the field without sending anything more (the keyboard window was closed).
    fn cancel_field(&mut self) {
        if let Some(field) = self.field.take() {
            self.mode = field.restore;
            self.buffer.clear();
            self.romaji.clear();
            self.status = "Ready".to_string();
        }
    }

    /// The message for WristRig to pass to the field's app, if the text changed or Enter
    /// was pressed. Finishing the field returns the keyboard to its previous mode.
    fn take_field_message(&mut self) -> Option<Value> {
        let field = self.field.as_mut()?;
        let text = if field.done { field.sent.clone().unwrap_or_default() } else { self.buffer.clone() };
        if !field.done && field.sent.as_deref() == Some(text.as_str()) {
            return None;
        }
        field.sent = Some(text.clone());
        let message = json!({
            "type": "text_input",
            "to": field.widget,
            "target": field.target,
            "text": text,
            "done": field.done,
        });
        if field.done {
            let restore = field.restore;
            self.field = None;
            self.mode = restore;
        }
        Some(message)
    }

    fn send_osc_typing(&self, typing: bool) {
        if self.field.is_some() {
            return;
        }
        let Some(sock) = &self.osc_sock else {
            return;
        };
        let packet = OscPacket::Message(OscMessage {
            addr: "/chatbox/typing".to_string(),
            args: vec![OscType::Bool(typing)],
        });
        if let Ok(bytes) = rosc::encoder::encode(&packet) {
            let _ = sock.send_to(&bytes, &self.osc_target);
        }
    }

    fn send_osc_chatbox(&mut self) {
        if let Some(field) = self.field.as_mut() {
            // Enter in a field: hand over the text and finish.
            field.sent = Some(self.buffer.clone());
            field.done = true;
            self.buffer.clear();
            self.status = "Entered".to_string();
            return;
        }
        let text = self.buffer.trim().to_string();
        if text.is_empty() {
            self.status = "Nothing to send".to_string();
            return;
        }
        let Some(sock) = &self.osc_sock else {
            self.status = "OSC socket err".to_string();
            return;
        };
        let packet = OscPacket::Message(OscMessage {
            addr: "/chatbox/input".to_string(),
            args: vec![
                OscType::String(text),
                OscType::Bool(true),
                OscType::Bool(true),
            ],
        });
        match rosc::encoder::encode(&packet) {
            Ok(bytes) => {
                if sock.send_to(&bytes, &self.osc_target).is_ok() {
                    self.buffer.clear();
                    self.send_osc_typing(false);
                    self.status = "Sent to VRChat!".to_string();
                } else {
                    self.status = "OSC send failed".to_string();
                }
            }
            Err(_) => {
                self.status = "OSC encode failed".to_string();
            }
        }
    }

    fn state_payload(&self) -> Value {
        let mode_label = match self.mode {
            _ if self.field.is_some() => "FIELD",
            InputMode::PcKeys => "PC KEYS",
            InputMode::VrChatOsc => "VRCHAT OSC",
        };
        let lang_label = match self.mode {
            InputMode::PcKeys => "OS IME",
            InputMode::VrChatOsc => match self.lang {
                LanguageMode::En => "EN",
                LanguageMode::JaRomaji => "日本語",
            },
        };
        let enter_label = match self.mode {
            _ if self.field.is_some() => "ENTER",
            InputMode::PcKeys => "ENTER",
            InputMode::VrChatOsc => "SEND",
        };
        let shift_label = if self.shift { "SHIFT*" } else { "Shift" };
        let ctrl_label = if self.ctrl { "CTRL*" } else { "Ctrl" };
        let alt_label = if self.alt { "ALT*" } else { "Alt" };
        let win_label = if self.win { "WIN*" } else { "Win" };
        let layout_label = self
            .active_layout()
            .map(|l| l.name.as_str())
            .unwrap_or("US TKL");
        let preview = if self.buffer.is_empty() && self.romaji.is_empty() {
            match (self.mode, self.lang) {
                _ if self.field.is_some() => "Type, then ENTER".to_string(),
                (InputMode::PcKeys, _) => "物理キー送信 (OSのIME対応)".to_string(),
                (InputMode::VrChatOsc, LanguageMode::En) => "Type & SEND to VRChat...".to_string(),
                (InputMode::VrChatOsc, LanguageMode::JaRomaji) => {
                    "ローマ字入力 → 変換(MS-IME) → SEND".to_string()
                }
            }
        } else {
            format!("{}{}_", self.buffer, self.romaji)
        };

        let mut data = serde_json::Map::new();
        data.insert("mode_label".into(), Value::String(mode_label.into()));
        data.insert("is_osc".into(), Value::Bool(self.mode == InputMode::VrChatOsc));
        data.insert("layout_label".into(), Value::String(layout_label.into()));
        data.insert("lang_label".into(), Value::String(lang_label.into()));
        data.insert("enter_label".into(), Value::String(enter_label.into()));
        data.insert("shift_label".into(), Value::String(shift_label.into()));
        data.insert("ctrl_label".into(), Value::String(ctrl_label.into()));
        data.insert("alt_label".into(), Value::String(alt_label.into()));
        data.insert("win_label".into(), Value::String(win_label.into()));
        data.insert("shift_on".into(), Value::Bool(self.shift));
        data.insert("ctrl_on".into(), Value::Bool(self.ctrl));
        data.insert("alt_on".into(), Value::Bool(self.alt));
        data.insert("win_on".into(), Value::Bool(self.win));
        data.insert("preview".into(), Value::String(preview.clone()));
        data.insert("buffer".into(), Value::String(preview));
        data.insert("status".into(), Value::String(self.status.clone()));

        if let Some(layout) = self.active_layout() {
            for (slot, def) in &layout.keys {
                let txt = if self.shift {
                    &def.shift_label
                } else {
                    &def.label
                };
                data.insert(format!("k_{slot}"), Value::String(txt.clone()));
            }
        }

        // Dynamic shifted symbols for number row 1-0 (US vs JIS aware)
        let is_jis = self
            .active_layout()
            .map(|l| l.id.to_ascii_lowercase().contains("jis"))
            .unwrap_or(false);
        let digits = ['1', '2', '3', '4', '5', '6', '7', '8', '9', '0'];
        let shifted_us = ["!", "@", "#", "$", "%", "^", "&", "*", "(", ")"];
        let shifted_jis = ["!", "\"", "#", "$", "%", "&", "'", "(", ")", "0"];
        for (i, d) in digits.iter().enumerate() {
            let lbl = if self.shift {
                if is_jis { shifted_jis[i] } else { shifted_us[i] }
            } else {
                &d.to_string()
            };
            data.insert(format!("k_{d}"), Value::String(lbl.to_string()));
        }

        json!({
            "type": "state_update",
            "widget": "keyboard",
            "data": Value::Object(data),
        })
    }
}

fn map_flick_kana(target: &str, dir: &str) -> Option<char> {
    let idx = match dir {
        "left" => 1,
        "up" => 2,
        "right" => 3,
        "down" => 4,
        _ => 0,
    };
    let table: [char; 5] = match target {
        "f_a" => ['あ', 'い', 'う', 'え', 'お'],
        "f_ka" => ['か', 'き', 'く', 'け', 'こ'],
        "f_sa" => ['さ', 'し', 'す', 'せ', 'そ'],
        "f_ta" => ['た', 'ち', 'つ', 'て', 'と'],
        "f_na" => ['な', 'に', 'ぬ', 'ね', 'の'],
        "f_ha" => ['は', 'ひ', 'ふ', 'へ', 'ほ'],
        "f_ma" => ['ま', 'み', 'む', 'め', 'も'],
        "f_ya" => ['や', '（', 'ゆ', '）', 'よ'],
        "f_ra" => ['ら', 'り', 'る', 'れ', 'ろ'],
        "f_wa" => ['わ', 'を', 'ん', 'ー', '〜'],
        "f_punc" => ['、', '。', '？', '！', '…'],
        _ => return None,
    };
    Some(table[idx])
}

fn cycle_kana_modifier(ch: char) -> char {
    match ch {
        'あ' => 'ぁ', 'ぁ' => 'あ',
        'い' => 'ぃ', 'ぃ' => 'い',
        'う' => 'ぅ', 'ぅ' => 'ゔ', 'ゔ' => 'う',
        'え' => 'ぇ', 'ぇ' => 'え',
        'お' => 'ぉ', 'ぉ' => 'お',
        'か' => 'が', 'が' => 'か',
        'き' => 'ぎ', 'ぎ' => 'き',
        'く' => 'ぐ', 'ぐ' => 'く',
        'け' => 'げ', 'げ' => 'け',
        'こ' => 'ご', 'ご' => 'こ',
        'さ' => 'ざ', 'ざ' => 'さ',
        'し' => 'じ', 'じ' => 'し',
        'す' => 'ず', 'ず' => 'す',
        'せ' => 'ぜ', 'ぜ' => 'せ',
        'そ' => 'ぞ', 'ぞ' => 'そ',
        'た' => 'だ', 'だ' => 'た',
        'ち' => 'ぢ', 'ぢ' => 'ち',
        'つ' => 'っ', 'っ' => 'づ', 'づ' => 'つ',
        'て' => 'で', 'で' => 'て',
        'と' => 'ど', 'ど' => 'と',
        'は' => 'ば', 'ば' => 'ぱ', 'ぱ' => 'は',
        'ひ' => 'び', 'び' => 'ぴ', 'ぴ' => 'ひ',
        'ふ' => 'ぶ', 'ぶ' => 'ぷ', 'ぷ' => 'ふ',
        'へ' => 'べ', 'べ' => 'ぺ', 'ぺ' => 'へ',
        'ほ' => 'ぼ', 'ぼ' => 'ぽ', 'ぽ' => 'ほ',
        'や' => 'ゃ', 'ゃ' => 'や',
        'ゆ' => 'ゅ', 'ゅ' => 'ゆ',
        'よ' => 'ょ', 'ょ' => 'よ',
        'わ' => 'ゎ', 'ゎ' => 'わ',
        other => other,
    }
}

fn map_special_tkl_vk(key: &str) -> Option<(u16, &'static str)> {
    Some(match key {
        "esc" => (0x1B, "Esc"),
        "f1" => (0x70, "F1"),
        "f2" => (0x71, "F2"),
        "f3" => (0x72, "F3"),
        "f4" => (0x73, "F4"),
        "f5" => (0x74, "F5"),
        "f6" => (0x75, "F6"),
        "f7" => (0x76, "F7"),
        "f8" => (0x77, "F8"),
        "f9" => (0x78, "F9"),
        "f10" => (0x79, "F10"),
        "f11" => (0x7A, "F11"),
        "f12" => (0x7B, "F12"),
        "tab" => (0x09, "Tab"),
        "caps" => (0x14, "CapsLock"),
        "prtsc" => (0x2C, "PrintScreen"),
        "scrlk" => (0x91, "ScrollLock"),
        "pause" => (0x13, "Pause"),
        "ins" => (0x2D, "Insert"),
        "home" => (0x24, "Home"),
        "pgup" => (0x21, "PageUp"),
        "del" => (0x2E, "Delete"),
        "end" => (0x23, "End"),
        "pgdn" => (0x22, "PageDown"),
        "up" => (0x26, "Up"),
        "down" => (0x28, "Down"),
        "left" => (0x25, "Left"),
        "right" => (0x27, "Right"),
        _ => return None,
    })
}

#[cfg(windows)]
mod win32_input {
    use windows::Win32::Foundation::{HANDLE, HGLOBAL};
    use windows::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, GetClipboardData, OpenClipboard, SetClipboardData,
    };
    use windows::Win32::System::Memory::{
        GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock,
    };
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
        KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, MAPVK_VK_TO_VSC, MapVirtualKeyW, SendInput,
        VIRTUAL_KEY, VK_SHIFT,
    };

    const CF_UNICODETEXT: u32 = 13;

    pub const VK_BACK: u16 = 0x08;
    pub const VK_RETURN: u16 = 0x0D;
    pub const VK_SPACE: u16 = 0x20;
    pub const VK_HANKAKU_ZENKAKU: u16 = 0xF3;

    fn is_extended_vk(vk: u16) -> bool {
        matches!(
            vk,
            0x21..=0x28 | 0x2D | 0x2E | 0x5B | 0x5C | 0x5D | 0xA3 | 0xA5
        )
    }

    fn make_key(vk: u16, up: bool) -> INPUT {
        let scan = unsafe { MapVirtualKeyW(vk as u32, MAPVK_VK_TO_VSC) as u16 };
        let mut flags = KEYBD_EVENT_FLAGS(0);
        if is_extended_vk(vk) {
            flags |= KEYEVENTF_EXTENDEDKEY;
        }
        if up {
            flags |= KEYEVENTF_KEYUP;
        }
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(vk),
                    wScan: scan,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        }
    }

    pub fn send_vk_click(vk: u16, shift: bool) -> bool {
        send_vk_with_mods(vk, shift, false, false, false)
    }

    pub fn set_key_state(vk: u16, down: bool) {
        let input = [make_key(vk, !down)];
        unsafe {
            let _ = SendInput(&input, std::mem::size_of::<INPUT>() as i32);
        }
    }

    pub fn send_vk_with_mods(vk: u16, shift: bool, ctrl: bool, alt: bool, win: bool) -> bool {
        let mut inputs = Vec::with_capacity(10);
        if ctrl {
            inputs.push(make_key(0x11, false));
        }
        if alt {
            inputs.push(make_key(0x12, false));
        }
        if win {
            inputs.push(make_key(0x5B, false));
        }
        if shift {
            inputs.push(make_key(VK_SHIFT.0, false));
        }
        inputs.push(make_key(vk, false));
        inputs.push(make_key(vk, true));
        if shift {
            inputs.push(make_key(VK_SHIFT.0, true));
        }
        if win {
            inputs.push(make_key(0x5B, true));
        }
        if alt {
            inputs.push(make_key(0x12, true));
        }
        if ctrl {
            inputs.push(make_key(0x11, true));
        }
        let sent = unsafe { SendInput(&inputs, std::mem::size_of::<INPUT>() as i32) };
        sent as usize == inputs.len()
    }

    pub fn send_unicode_char(ch: char) -> bool {
        let mut buf = [0u16; 2];
        let encoded = ch.encode_utf16(&mut buf);
        let mut inputs = Vec::with_capacity(encoded.len() * 2);
        for &code in encoded.iter() {
            inputs.push(INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: VIRTUAL_KEY(0),
                        wScan: code,
                        dwFlags: KEYEVENTF_UNICODE,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            });
            inputs.push(INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: VIRTUAL_KEY(0),
                        wScan: code,
                        dwFlags: KEYEVENTF_UNICODE | KEYEVENTF_KEYUP,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            });
        }
        let sent = unsafe { SendInput(&inputs, std::mem::size_of::<INPUT>() as i32) };
        sent as usize == inputs.len()
    }

    pub fn read_clipboard_text() -> Option<String> {
        unsafe {
            if OpenClipboard(None).is_err() {
                return None;
            }
            let result = (|| {
                let handle = GetClipboardData(CF_UNICODETEXT).ok()?;
                let ptr = GlobalLock(HGLOBAL(handle.0)) as *const u16;
                if ptr.is_null() {
                    return None;
                }
                let mut len = 0usize;
                while *ptr.add(len) != 0 && len < 4096 {
                    len += 1;
                }
                let text = String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len));
                let _ = GlobalUnlock(HGLOBAL(handle.0));
                Some(text)
            })();
            let _ = CloseClipboard();
            result
        }
    }

    pub fn write_clipboard_text(text: &str) -> bool {
        let wide: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
        let bytes = wide.len() * 2;
        unsafe {
            if OpenClipboard(None).is_err() {
                return false;
            }
            let _ = EmptyClipboard();
            let ok = (|| {
                let hmem = GlobalAlloc(GMEM_MOVEABLE, bytes).ok()?;
                let ptr = GlobalLock(hmem) as *mut u16;
                if ptr.is_null() {
                    return None;
                }
                std::ptr::copy_nonoverlapping(wide.as_ptr(), ptr, wide.len());
                let _ = GlobalUnlock(hmem);
                SetClipboardData(CF_UNICODETEXT, Some(HANDLE(hmem.0))).ok()?;
                Some(())
            })()
            .is_some();
            let _ = CloseClipboard();
            ok
        }
    }
}

#[cfg(windows)]
mod win32_ime {
    use std::ffi::c_void;
    use std::ptr;

    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, CLSIDFromProgID, COINIT_APARTMENTTHREADED, CoCreateInstance,
        CoInitializeEx, CoUninitialize,
    };
    use windows::core::{BSTR, GUID, HRESULT, PCWSTR};

    // IID_IFELanguage = {019F7152-E6DB-11D0-83C3-00C04FDDB82E}
    const IID_IFELANGUAGE: GUID = GUID::from_values(
        0x019F7152,
        0xE6DB,
        0x11D0,
        [0x83, 0xC3, 0x00, 0xC0, 0x4F, 0xDD, 0xB8, 0x2E],
    );

    #[repr(C)]
    struct IFeLanguageVtbl {
        query_interface: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
        add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
        release: unsafe extern "system" fn(*mut c_void) -> u32,
        open: unsafe extern "system" fn(*mut c_void) -> HRESULT,
        close: unsafe extern "system" fn(*mut c_void) -> HRESULT,
        get_jmorph_result: unsafe extern "system" fn(
            *mut c_void,
            u32,
            u32,
            i32,
            *const u16,
            *const u32,
            *mut *mut c_void,
        ) -> HRESULT,
        get_conversion_mode_caps: unsafe extern "system" fn(*mut c_void, *mut u32) -> HRESULT,
        get_phonetic: unsafe extern "system" fn(
            *mut c_void,
            *mut u16,
            i32,
            i32,
            *mut *mut u16,
        ) -> HRESULT,
        get_conversion: unsafe extern "system" fn(
            *mut c_void,
            *mut u16,
            i32,
            i32,
            *mut *mut u16,
        ) -> HRESULT,
    }

    #[repr(C)]
    struct IFeLanguageObj {
        vtbl: *const IFeLanguageVtbl,
    }

    /// Convert Japanese hiragana to Kanji using Windows' built-in `MSIME.Japan` (`IFELanguage`).
    pub fn convert_hiragana_to_kanji(hiragana: &str) -> Option<String> {
        unsafe {
            let hr_init = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let need_uninit = hr_init.is_ok();

            let result = (|| -> Option<String> {
                let prog_id: Vec<u16> = "MSIME.Japan\0".encode_utf16().collect();
                let clsid = CLSIDFromProgID(PCWSTR(prog_id.as_ptr())).ok()?;

                let mut raw_obj: *mut c_void = ptr::null_mut();
                let unk: windows::core::IUnknown =
                    CoCreateInstance(&clsid, None, CLSCTX_INPROC_SERVER).ok()?;
                let unk_ptr = windows::core::Interface::as_raw(&unk);
                let unk_vtbl = *(unk_ptr as *const *const IFeLanguageVtbl);
                let qi = ((*unk_vtbl).query_interface)(unk_ptr, &IID_IFELANGUAGE, &mut raw_obj);
                if qi.is_err() || raw_obj.is_null() {
                    return None;
                }

                let obj = raw_obj as *mut IFeLanguageObj;
                let vtbl = &*(*obj).vtbl;

                if (vtbl.open)(raw_obj).is_err() {
                    (vtbl.release)(raw_obj);
                    return None;
                }

                let in_bstr = BSTR::from(hiragana);
                let mut out_bstr_ptr: *mut u16 = ptr::null_mut();

                let hr = (vtbl.get_conversion)(
                    raw_obj,
                    in_bstr.as_ptr() as *mut u16,
                    1,
                    -1,
                    &mut out_bstr_ptr,
                );

                drop(in_bstr);
                let _ = (vtbl.close)(raw_obj);
                (vtbl.release)(raw_obj);

                if hr.is_err() || out_bstr_ptr.is_null() {
                    return None;
                }

                let out_bstr = BSTR::from_raw(out_bstr_ptr as *const u16);
                let converted = out_bstr.to_string();
                Some(converted)
            })();

            if need_uninit {
                CoUninitialize();
            }
            result
        }
    }
}

fn map_key_to_vk(target: &str, shift: bool) -> Option<(u16, bool, char)> {
    let key = target.strip_prefix("key_").unwrap_or(target);
    if key.len() == 1 {
        let ch = key.chars().next()?;
        if ch.is_ascii_alphabetic() {
            let up = ch.to_ascii_uppercase();
            let disp = if shift { up } else { ch.to_ascii_lowercase() };
            return Some((up as u16, shift, disp));
        }
        if ch.is_ascii_digit() {
            let disp = map_key_target(target, shift).unwrap_or(ch);
            return Some((ch as u16, shift, disp));
        }
    }
    Some(match (key, shift) {
        ("minus", s) => (0xBD, s, if s { '_' } else { '-' }),
        ("dot", s) => (0xBE, s, if s { '>' } else { '.' }),
        ("comma", s) => (0xBC, s, if s { '<' } else { ',' }),
        ("slash", s) => (0xBF, s, if s { '?' } else { '/' }),
        ("colon", s) => (0xBA, s, if s { ';' } else { ':' }),
        ("qmark", _) => (0xBF, true, '?'),
        ("excl", _) => (0x31, true, '!'),
        ("at", _) => (0xC0, false, '@'),
        _ => return None,
    })
}

const ROMAJI_TABLE: &[(&str, &str)] = &[
    ("a", "あ"), ("i", "い"), ("u", "う"), ("e", "え"), ("o", "お"),
    ("ka", "か"), ("ki", "き"), ("ku", "く"), ("ke", "け"), ("ko", "こ"),
    ("ga", "が"), ("gi", "ぎ"), ("gu", "ぐ"), ("ge", "げ"), ("go", "ご"),
    ("kya", "きゃ"), ("kyu", "きゅ"), ("kyo", "きょ"),
    ("gya", "ぎゃ"), ("gyu", "ぎゅ"), ("gyo", "ぎょ"),
    ("sa", "さ"), ("si", "し"), ("shi", "し"), ("su", "す"), ("se", "せ"), ("so", "そ"),
    ("za", "ざ"), ("zi", "じ"), ("ji", "じ"), ("zu", "ず"), ("ze", "ぜ"), ("zo", "ぞ"),
    ("sha", "しゃ"), ("shu", "しゅ"), ("sho", "しょ"),
    ("sya", "しゃ"), ("syu", "しゅ"), ("syo", "しょ"),
    ("ja", "じゃ"), ("ju", "じゅ"), ("jo", "じょ"),
    ("jya", "じゃ"), ("jyu", "じゅ"), ("jyo", "じょ"),
    ("zya", "じゃ"), ("zyu", "じゅ"), ("zyo", "じょ"),
    ("ta", "た"), ("ti", "ち"), ("chi", "ち"), ("tu", "つ"), ("tsu", "つ"), ("te", "て"), ("to", "と"),
    ("da", "だ"), ("di", "ぢ"), ("du", "づ"), ("de", "で"), ("do", "ど"),
    ("cha", "ちゃ"), ("chu", "ちゅ"), ("cho", "ちょ"),
    ("tya", "ちゃ"), ("tyu", "ちゅ"), ("tyo", "ちょ"),
    ("na", "な"), ("ni", "に"), ("nu", "ぬ"), ("ne", "ね"), ("no", "の"),
    ("nya", "にゃ"), ("nyu", "にゅ"), ("nyo", "にょ"),
    ("ha", "は"), ("hi", "ひ"), ("hu", "ふ"), ("fu", "ふ"), ("he", "へ"), ("ho", "ほ"),
    ("ba", "ば"), ("bi", "び"), ("bu", "ぶ"), ("be", "べ"), ("bo", "ぼ"),
    ("pa", "ぱ"), ("pi", "ぴ"), ("pu", "ぷ"), ("pe", "ぺ"), ("po", "ぽ"),
    ("hya", "ひゃ"), ("hyu", "ひゅ"), ("hyo", "ひょ"),
    ("bya", "びゃ"), ("byu", "びゅ"), ("byo", "びょ"),
    ("pya", "ぴゃ"), ("pyu", "ぴゅ"), ("pyo", "ぴょ"),
    ("fa", "ふぁ"), ("fi", "ふぃ"), ("fe", "ふぇ"), ("fo", "ふぉ"),
    ("ma", "ま"), ("mi", "み"), ("mu", "む"), ("me", "め"), ("mo", "も"),
    ("mya", "みゃ"), ("myu", "みゅ"), ("myo", "みょ"),
    ("ya", "や"), ("yu", "ゆ"), ("yo", "よ"),
    ("ra", "ら"), ("ri", "り"), ("ru", "る"), ("re", "れ"), ("ro", "ろ"),
    ("rya", "りゃ"), ("ryu", "りゅ"), ("ryo", "りょ"),
    ("wa", "わ"), ("wo", "を"),
    ("xa", "ぁ"), ("xi", "ぃ"), ("xu", "ぅ"), ("xe", "ぇ"), ("xo", "ぉ"),
    ("la", "ぁ"), ("li", "ぃ"), ("lu", "ぅ"), ("le", "ぇ"), ("lo", "ぉ"),
    ("xtu", "っ"), ("xtsu", "っ"), ("ltu", "っ"), ("ltsu", "っ"),
    ("xya", "ゃ"), ("xyu", "ゅ"), ("xyo", "ょ"),
    ("lya", "ゃ"), ("lyu", "ゅ"), ("lyo", "ょ"),
];

fn lookup_romaji(s: &str) -> Option<&'static str> {
    ROMAJI_TABLE.iter().find(|(k, _)| *k == s).map(|(_, v)| *v)
}

fn is_romaji_prefix(s: &str) -> bool {
    if s == "n" {
        return true;
    }
    ROMAJI_TABLE.iter().any(|(k, _)| k.starts_with(s))
}

fn map_key_target(target: &str, shift: bool) -> Option<char> {
    let key = target.strip_prefix("key_").unwrap_or(target);
    if key.len() == 1 {
        let ch = key.chars().next()?;
        if ch.is_ascii_alphabetic() {
            return Some(if shift {
                ch.to_ascii_uppercase()
            } else {
                ch.to_ascii_lowercase()
            });
        }
        if ch.is_ascii_digit() {
            if !shift {
                return Some(ch);
            }
            return Some(match ch {
                '1' => '!',
                '2' => '@',
                '3' => '#',
                '4' => '$',
                '5' => '%',
                '6' => '^',
                '7' => '&',
                '8' => '*',
                '9' => '(',
                '0' => ')',
                _ => ch,
            });
        }
    }

    Some(match (key, shift) {
        ("minus", false) => '-',
        ("minus", true) => '_',
        ("dot", false) => '.',
        ("dot", true) => '>',
        ("comma", false) => ',',
        ("comma", true) => '<',
        ("slash", false) => '/',
        ("slash", true) => '?',
        ("colon", false) => ':',
        ("colon", true) => ';',
        ("excl", _) => '!',
        ("qmark", _) => '?',
        ("at", _) => '@',
        _ => return None,
    })
}

/// `wristrig-keyboard.exe --sound-test [volume%]`: audition every key sound preset on the default
/// output device without WristRig running, then exit (non-zero if no audio device could be used).
#[cfg(windows)]
fn run_sound_test(volume_pct: f32) -> i32 {
    let gain = volume_pct.clamp(0.0, 100.0) / 100.0;
    let engine = sfx::KeySfx::new();
    engine.warm_up();
    for name in sfx::PRESET_NAMES {
        let Some(preset) = sfx::preset_by_name(name) else {
            continue;
        };
        println!("{name}");
        for target in ["key_a", "key_s", "key_d", "key_f", "space"] {
            engine.slide(sfx::key_pitch(target), gain);
            std::thread::sleep(Duration::from_millis(70));
            let large = target == "space";
            let pitch = sfx::key_pitch(target) * if large { LARGE_KEY_PITCH } else { 1.0 };
            engine.press(preset, pitch, gain);
            std::thread::sleep(Duration::from_millis(150));
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    match engine.drain() {
        Ok(device) => {
            println!("OK: played on {device}");
            0
        }
        Err(reason) => {
            eprintln!("FAILED: {reason}");
            1
        }
    }
}

#[tokio::main]
async fn main() {
    #[cfg(windows)]
    {
        let mut args = std::env::args().skip(1);
        if args.next().as_deref() == Some("--sound-test") {
            let volume = args
                .next()
                .and_then(|v| v.parse::<f32>().ok())
                .unwrap_or(DEFAULT_SOUND_VOLUME);
            std::process::exit(run_sound_test(volume));
        }
    }

    let ws_port = std::env::var("WRISTRIG_WS_PORT").unwrap_or_else(|_| "42100".to_string());
    let ws_url = format!("ws://127.0.0.1:{ws_port}");
    let mut state = KeyboardState::new();

    loop {
        match connect_async(&ws_url).await {
            Ok((ws_stream, _)) => {
                let (mut write, mut read) = ws_stream.split();

                let register = json!({
                    "type": "register",
                    "protocol_version": 1,
                    "widget": "keyboard",
                    "version": env!("CARGO_PKG_VERSION")
                });
                if write.send(Message::Text(register.to_string().into())).await.is_err() {
                    sleep(Duration::from_secs(2)).await;
                    continue;
                }
                let _ = write
                    .send(Message::Text(state.state_payload().to_string().into()))
                    .await;

                while let Some(msg) = read.next().await {
                    let Ok(msg) = msg else {
                        break;
                    };
                    if let Message::Text(text) = msg {
                        if let Ok(val) = serde_json::from_str::<Value>(&text) {
                            if val.get("type").and_then(|v| v.as_str()) == Some("ui_event") {
                                let ev = val.get("event").and_then(|v| v.as_str()).unwrap_or("click");
                                if let Some(target) = val.get("target").and_then(|v| v.as_str()) {
                                    if ev == "hover" {
                                        state.handle_hover(target);
                                        continue;
                                    } else if ev == "setting_changed" {
                                        state.handle_setting_changed(target, val.get("value"));
                                    } else if ev == "flick" {
                                        let dir = val
                                            .get("value")
                                            .and_then(|v| v.get("dir"))
                                            .and_then(Value::as_str)
                                            .unwrap_or("center");
                                        state.handle_flick(target, dir);
                                    } else if ev == "click" {
                                        state.handle_target(target);
                                    } else if ev == "text_target" {
                                        // Another app's text field was pressed.
                                        let v = val.get("value");
                                        let part = |k: &str| v.and_then(|v| v.get(k)).and_then(Value::as_str).unwrap_or("");
                                        if !part("widget").is_empty() && !part("target").is_empty() {
                                            state.begin_field(part("widget"), part("target"), part("text"));
                                        }
                                    } else if ev == "slot_hidden" || ev == "slot_closed" {
                                        state.cancel_field();
                                    }
                                    if let Some(message) = state.take_field_message() {
                                        if write.send(Message::Text(message.to_string().into())).await.is_err() {
                                            break;
                                        }
                                    }
                                    // Any other event is a host lifecycle notification
                                    // (`theme_changed` replayed on register, `slot_opened`,
                                    // `slot_shown`, ...), not a key: never treat it as a press.
                                    if write
                                        .send(Message::Text(state.state_payload().to_string().into()))
                                        .await
                                        .is_err()
                                    {
                                        break;
                                    }
                                }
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
mod field_tests {
    use super::*;

    #[test]
    fn typing_into_a_field_sends_each_change_and_enter_finishes() {
        let mut kb = KeyboardState::new();
        assert_eq!(kb.mode, InputMode::PcKeys);
        kb.begin_field("desktop", "pwa_url", "https://");
        assert!(kb.take_field_message().is_none(), "the field already holds its own text");

        kb.emit_osc_buffer("a");
        let m = kb.take_field_message().expect("a change is sent");
        assert_eq!((m["type"].as_str(), m["to"].as_str(), m["target"].as_str()), (Some("text_input"), Some("desktop"), Some("pwa_url")));
        assert_eq!((m["text"].as_str(), m["done"].as_bool()), (Some("https://a"), Some(false)));
        assert!(kb.take_field_message().is_none(), "nothing new, nothing sent");

        kb.handle_target("bs");
        assert_eq!(kb.take_field_message().unwrap()["text"], "https://");

        kb.emit_osc_buffer("x.com");
        kb.send_osc_chatbox();
        let m = kb.take_field_message().expect("enter is sent");
        assert_eq!((m["text"].as_str(), m["done"].as_bool()), (Some("https://x.com"), Some(true)));
        assert!(kb.field.is_none());
        assert_eq!(kb.mode, InputMode::PcKeys, "back to the mode the user had");
        assert!(kb.take_field_message().is_none());
    }

    #[test]
    fn a_field_takes_long_text_and_closing_the_keyboard_lets_go_of_it() {
        let mut kb = KeyboardState::new();
        kb.begin_field("desktop", "pwa_url", "");
        kb.emit_osc_buffer(&"a".repeat(300));
        assert_eq!(kb.buffer.len(), 300, "not limited to VRChat's 144 characters");
        kb.cancel_field();
        assert!(kb.field.is_none() && kb.buffer.is_empty());
        assert_eq!(kb.mode, InputMode::PcKeys);
        assert!(kb.take_field_message().is_none());

        kb.emit_osc_buffer(&"a".repeat(145));
        assert!(kb.buffer.is_empty(), "VRChat's limit applies again");
    }

    #[test]
    fn a_second_field_remembers_the_original_mode() {
        let mut kb = KeyboardState::new();
        kb.begin_field("desktop", "pwa_url", "");
        kb.begin_field("alarm", "label", "wake");
        assert_eq!(kb.buffer, "wake");
        kb.cancel_field();
        assert_eq!(kb.mode, InputMode::PcKeys);
    }
}
