//! Mechanical-keyboard style key sounds, synthesized in real time (no audio assets).
//!
//! Sound design (ported from the Web Audio prototype the sounds were tuned on):
//!   press = (1) a very short high-passed noise click (the moment of contact)
//!         + (2) white noise struck through a resonant band-pass (the woody "body")
//!         + (3) a short fixed-pitch low sine (weight)
//!   There is deliberately no pitch glide anywhere: a gliding oscillator makes the key sound
//!   "bend" and feel rubbery instead of crisp.
//!
//! The synth half of this module is dependency-free and platform independent; the playback half
//! (`KeySfx`) mixes voices into a shared-mode WASAPI stream so rapid typing overlaps naturally
//! instead of cutting the previous key off.

use std::f32::consts::PI;

/// Timbre parameters for one key-press sound.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Preset {
    /// Fundamental of the body resonance (Hz).
    pub body_freq: f32,
    /// Sharpness of the body resonance (higher rings more).
    pub body_q: f32,
    /// Body decay time (seconds).
    pub body_decay: f32,
    /// High-pass cutoff of the contact click (Hz).
    pub click_hp: f32,
    /// Level of the contact click.
    pub click_vol: f32,
    /// Level of the body + low sine.
    pub body_vol: f32,
}

/// Deep, muted, lubed-switch sound.
pub const THOCK: Preset = Preset {
    body_freq: 175.0,
    body_q: 6.0,
    body_decay: 0.12,
    click_hp: 1300.0,
    click_vol: 0.16,
    body_vol: 1.00,
};

/// Bright and crisp with a pronounced click.
pub const CLACK: Preset = Preset {
    body_freq: 320.0,
    body_q: 9.0,
    body_decay: 0.06,
    click_hp: 2600.0,
    click_vol: 0.42,
    body_vol: 0.60,
};

/// Quiet and rounded.
pub const SOFT: Preset = Preset {
    body_freq: 140.0,
    body_q: 4.0,
    body_decay: 0.09,
    click_hp: 800.0,
    click_vol: 0.08,
    body_vol: 0.85,
};

/// Display names of the selectable presets, in the order shown in the settings UI.
/// Must stay in sync with the `sound_type` options in `app.json`.
pub const PRESET_NAMES: [&str; 3] = ["Thock", "Clack", "Soft"];

/// Resolve a preset from its settings display name (case-insensitive).
pub fn preset_by_name(name: &str) -> Option<Preset> {
    match name.trim().to_ascii_lowercase().as_str() {
        "thock" => Some(THOCK),
        "clack" => Some(CLACK),
        "soft" => Some(SOFT),
        _ => None,
    }
}

/// Output level at 100% volume, leaving headroom for overlapping keys.
const MASTER: f32 = 0.85;

/// Stable per-key pitch offset in `0.96..=1.04`, so sliding across or typing on different keys
/// never sounds monotonous but also never forms a recognizable musical scale.
pub fn key_pitch(target: &str) -> f32 {
    // FNV-1a over the target id.
    let mut h: u32 = 0x811C_9DC5;
    for b in target.bytes() {
        h ^= b as u32;
        h = h.wrapping_mul(0x0100_0193);
    }
    0.96 + (h % 101) as f32 / 100.0 * 0.08
}

/// xorshift32 white noise source.
struct Rng(u32);

impl Rng {
    fn new(seed: u32) -> Self {
        // xorshift must never be seeded with zero.
        Self(seed | 1)
    }

    #[inline]
    fn next_u32(&mut self) -> u32 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        self.0 = x;
        x
    }

    /// White noise in `-1.0..=1.0`.
    #[inline]
    fn noise(&mut self) -> f32 {
        (self.next_u32() as f32 / u32::MAX as f32) * 2.0 - 1.0
    }
}

/// RBJ cookbook biquad (same family as the Web Audio `BiquadFilterNode`).
#[derive(Clone, Copy)]
struct Biquad {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
    x1: f32,
    x2: f32,
    y1: f32,
    y2: f32,
}

impl Biquad {
    fn from_coeffs(b0: f32, b1: f32, b2: f32, a0: f32, a1: f32, a2: f32) -> Self {
        Self {
            b0: b0 / a0,
            b1: b1 / a0,
            b2: b2 / a0,
            a1: a1 / a0,
            a2: a2 / a0,
            x1: 0.0,
            x2: 0.0,
            y1: 0.0,
            y2: 0.0,
        }
    }

    /// `(sin w0, cos w0, alpha)` with the cutoff kept safely below Nyquist.
    fn prewarp(freq: f32, q: f32, sr: f32) -> (f32, f32, f32) {
        let w0 = 2.0 * PI * freq.clamp(10.0, sr * 0.45) / sr;
        let (sw, cw) = w0.sin_cos();
        (sw, cw, sw / (2.0 * q))
    }

    fn lowpass(freq: f32, q: f32, sr: f32) -> Self {
        let (_, cw, alpha) = Self::prewarp(freq, q, sr);
        Self::from_coeffs(
            (1.0 - cw) / 2.0,
            1.0 - cw,
            (1.0 - cw) / 2.0,
            1.0 + alpha,
            -2.0 * cw,
            1.0 - alpha,
        )
    }

    fn highpass(freq: f32, q: f32, sr: f32) -> Self {
        let (_, cw, alpha) = Self::prewarp(freq, q, sr);
        Self::from_coeffs(
            (1.0 + cw) / 2.0,
            -(1.0 + cw),
            (1.0 + cw) / 2.0,
            1.0 + alpha,
            -2.0 * cw,
            1.0 - alpha,
        )
    }

    /// Constant 0 dB peak gain band-pass.
    fn bandpass(freq: f32, q: f32, sr: f32) -> Self {
        let (_, cw, alpha) = Self::prewarp(freq, q, sr);
        Self::from_coeffs(alpha, 0.0, -alpha, 1.0 + alpha, -2.0 * cw, 1.0 - alpha)
    }

    #[inline]
    fn process(&mut self, x: f32) -> f32 {
        let y = self.b0 * x + self.b1 * self.x1 + self.b2 * self.x2
            - self.a1 * self.y1
            - self.a2 * self.y2;
        self.x2 = self.x1;
        self.x1 = x;
        self.y2 = self.y1;
        self.y1 = y;
        y
    }
}

/// Exponential decay from `start` down to 0.0001 over `dur` seconds, then held (near silence).
#[inline]
fn exp_env(start: f32, t: f32, dur: f32) -> f32 {
    if start <= 0.0 {
        return 0.0;
    }
    let k = (t / dur).clamp(0.0, 1.0);
    start * (0.0001 / start).powf(k)
}

#[inline]
fn secs_to_samples(secs: f32, sr: f32) -> usize {
    (sr * secs) as usize
}

/// Apply the output gain and fade the last millisecond so a voice never ends on a step.
fn finalize(mut out: Vec<f32>, gain: f32, sr: f32) -> Vec<f32> {
    let fade = secs_to_samples(0.001, sr).clamp(1, out.len().max(1));
    let len = out.len();
    for (i, s) in out.iter_mut().enumerate() {
        let tail = (len - i).min(fade) as f32 / fade as f32;
        *s = (*s * MASTER * gain * tail).clamp(-1.0, 1.0);
    }
    out
}

/// Key press ("thock"). Mono samples in `-1.0..=1.0` at `sr` Hz.
///
/// * `pitch`: per-key multiplier (see [`key_pitch`]); below 1.0 sounds like a larger key.
/// * `seed`: change it every call for natural variation between consecutive presses.
/// * `gain`: linear output volume (`1.0` = 100%).
pub fn press(p: &Preset, pitch: f32, seed: u32, gain: f32, sr: f32) -> Vec<f32> {
    let mut rng = Rng::new(seed);
    // 0.96..1.04 random drift so repeated presses of one key are not identical.
    let v = 0.96 + rng.noise().abs() * 0.08;
    let body_f = p.body_freq * pitch * v;

    let total = secs_to_samples(p.body_decay + 0.03, sr);
    let mut out = vec![0.0f32; total];

    // (1) Contact click: high-passed noise, gone within ~9 ms.
    {
        let mut hp = Biquad::highpass(p.click_hp * v, 1.0, sr);
        let len = secs_to_samples(0.02, sr).min(total);
        for (i, s) in out.iter_mut().enumerate().take(len) {
            let t = i as f32 / sr;
            *s += hp.process(rng.noise()) * exp_env(p.click_vol, t, 0.009);
        }
    }

    // (2) Body: noise through a resonant band-pass, then a low-pass to shave the harsh top.
    {
        let mut bp = Biquad::bandpass(body_f, p.body_q, sr);
        let mut lp = Biquad::lowpass(body_f * 5.0, 0.707, sr);
        let level = p.body_vol * 0.9;
        for (i, s) in out.iter_mut().enumerate() {
            let t = i as f32 / sr;
            *s += lp.process(bp.process(rng.noise())) * exp_env(level, t, p.body_decay);
        }
    }

    // (3) Weight: a short fixed-pitch sine (no glide).
    {
        let level = p.body_vol * 0.9 * 0.6;
        let dur = (p.body_decay * 0.6).min(0.07);
        let w = 2.0 * PI * (body_f * 0.6) / sr;
        for (i, s) in out.iter_mut().enumerate() {
            let t = i as f32 / sr;
            *s += (w * i as f32).sin() * exp_env(level, t, dur);
        }
    }

    finalize(out, gain, sr)
}

/// Slide tick played when the pointer crosses onto another key: a tiny band-limited noise burst.
pub fn slide(pitch: f32, seed: u32, gain: f32, sr: f32) -> Vec<f32> {
    let mut rng = Rng::new(seed);
    let total = secs_to_samples(0.04, sr);
    let mut out = vec![0.0f32; total];
    let mut bp = Biquad::bandpass(2600.0 * pitch, 1.3, sr);
    let attack = 0.003;
    for (i, s) in out.iter_mut().enumerate() {
        let t = i as f32 / sr;
        // 3 ms rise then decay by 28 ms, matching the prototype's gain ramps.
        let env = if t < attack {
            0.07 * (t / attack)
        } else {
            exp_env(0.07, t - attack, 0.025)
        };
        *s = bp.process(rng.noise()) * env;
    }
    finalize(out, gain, sr)
}

#[cfg(windows)]
pub use engine::KeySfx;

/// Polyphonic playback through the default output device (WASAPI shared mode via cpal).
#[cfg(windows)]
mod engine {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::{self, RecvTimeoutError};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
    use cpal::{ErrorKind, FromSample, SampleFormat, SizedSample};

    use super::Preset;

    /// Hard cap on simultaneously ringing voices (oldest is dropped first).
    const MAX_VOICES: usize = 16;
    /// Release the audio device after this long without any sound or pointer activity.
    const IDLE_CLOSE: Duration = Duration::from_secs(45);
    /// Minimum delay between attempts to open a device after a failure.
    const REOPEN_BACKOFF: Duration = Duration::from_secs(2);

    enum Cmd {
        /// Open the output stream ahead of the first key press.
        Warm,
        Press { preset: Preset, pitch: f32, gain: f32 },
        Slide { pitch: f32, gain: f32 },
        /// Reply once every queued voice has finished playing (used by `--sound-test`).
        Drain(mpsc::Sender<Result<String, String>>),
    }

    struct Voice {
        data: Vec<f32>,
        pos: usize,
    }

    type Voices = Arc<Mutex<Vec<Voice>>>;

    struct Output {
        _stream: cpal::Stream,
        voices: Voices,
        /// Set by the stream error callback when the stream can no longer play.
        broken: Arc<AtomicBool>,
        sample_rate: f32,
        description: String,
    }

    /// Handle to the key sound engine. Cheap to keep around; all work happens on its own thread.
    pub struct KeySfx {
        tx: mpsc::Sender<Cmd>,
    }

    impl KeySfx {
        pub fn new() -> Self {
            let (tx, rx) = mpsc::channel();
            // If the thread cannot be spawned the channel simply has no receiver and every
            // send becomes a silent no-op: key sounds are never worth failing the keyboard for.
            let _ = std::thread::Builder::new()
                .name("key-sfx".into())
                .spawn(move || run(rx));
            Self { tx }
        }

        /// Open the audio device now so the first key press is not delayed by device start-up.
        pub fn warm_up(&self) {
            let _ = self.tx.send(Cmd::Warm);
        }

        pub fn press(&self, preset: Preset, pitch: f32, gain: f32) {
            let _ = self.tx.send(Cmd::Press { preset, pitch, gain });
        }

        pub fn slide(&self, pitch: f32, gain: f32) {
            let _ = self.tx.send(Cmd::Slide { pitch, gain });
        }

        /// Block until everything queued so far has been played. Returns a description of the
        /// output device, or the reason no device could be opened.
        pub fn drain(&self) -> Result<String, String> {
            let (reply_tx, reply_rx) = mpsc::channel();
            self.tx
                .send(Cmd::Drain(reply_tx))
                .map_err(|_| "key sound thread is not running".to_string())?;
            reply_rx
                .recv_timeout(Duration::from_secs(10))
                .map_err(|_| "timed out waiting for playback".to_string())?
        }
    }

    fn run(rx: mpsc::Receiver<Cmd>) {
        let mut output: Option<Output> = None;
        let mut last_open_error: Option<(Instant, String)> = None;
        let mut seed: u32 = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0x1234_5678);

        loop {
            let cmd = match rx.recv_timeout(IDLE_CLOSE) {
                Ok(cmd) => cmd,
                Err(RecvTimeoutError::Timeout) => {
                    // Idle: give the device back so no audio session lingers while not typing.
                    output = None;
                    continue;
                }
                Err(RecvTimeoutError::Disconnected) => return,
            };

            if output.as_ref().is_some_and(|o| o.broken.load(Ordering::Relaxed)) {
                output = None;
            }
            if output.is_none() {
                let backing_off = last_open_error
                    .as_ref()
                    .is_some_and(|(at, _)| at.elapsed() < REOPEN_BACKOFF);
                if !backing_off {
                    match open_output() {
                        Ok(o) => {
                            output = Some(o);
                            last_open_error = None;
                        }
                        Err(e) => last_open_error = Some((Instant::now(), e)),
                    }
                }
            }

            let Some(out) = output.as_ref() else {
                if let Cmd::Drain(reply) = cmd {
                    let reason = last_open_error
                        .as_ref()
                        .map(|(_, e)| e.clone())
                        .unwrap_or_else(|| "no output device".to_string());
                    let _ = reply.send(Err(reason));
                }
                continue;
            };

            seed = seed.wrapping_add(0x9E37_79B9);
            let data = match cmd {
                Cmd::Warm => continue,
                Cmd::Press { preset, pitch, gain } => {
                    super::press(&preset, pitch, seed, gain, out.sample_rate)
                }
                Cmd::Slide { pitch, gain } => super::slide(pitch, seed, gain, out.sample_rate),
                Cmd::Drain(reply) => {
                    let deadline = Instant::now() + Duration::from_secs(5);
                    let finished = loop {
                        let empty = out.voices.lock().map(|v| v.is_empty()).unwrap_or(true);
                        if empty {
                            break true;
                        }
                        if out.broken.load(Ordering::Relaxed) || Instant::now() > deadline {
                            break false;
                        }
                        std::thread::sleep(Duration::from_millis(5));
                    };
                    let _ = reply.send(if finished {
                        Ok(out.description.clone())
                    } else {
                        Err(format!("playback stalled on {}", out.description))
                    });
                    continue;
                }
            };

            if let Ok(mut voices) = out.voices.lock() {
                if voices.len() >= MAX_VOICES {
                    voices.remove(0);
                }
                voices.push(Voice { data, pos: 0 });
            }
        }
    }

    fn open_output() -> Result<Output, String> {
        let host = cpal::default_host();
        let device = host
            .default_output_device()
            .ok_or_else(|| "no default output device".to_string())?;
        let supported = device.default_output_config().map_err(|e| e.to_string())?;
        let format = supported.sample_format();
        let config = supported.config();
        let description = format!(
            "{} ({} Hz, {} ch, {format})",
            device
                .description()
                .map(|d| d.to_string())
                .unwrap_or_else(|_| "default output".to_string()),
            config.sample_rate,
            config.channels,
        );

        let voices: Voices = Arc::new(Mutex::new(Vec::with_capacity(MAX_VOICES)));
        let broken = Arc::new(AtomicBool::new(false));

        let stream = match format {
            SampleFormat::F32 => build::<f32>(&device, config, &voices, &broken),
            SampleFormat::I16 => build::<i16>(&device, config, &voices, &broken),
            SampleFormat::U16 => build::<u16>(&device, config, &voices, &broken),
            SampleFormat::I32 => build::<i32>(&device, config, &voices, &broken),
            other => return Err(format!("unsupported output sample format: {other}")),
        }
        .map_err(|e| e.to_string())?;
        stream.play().map_err(|e| e.to_string())?;

        Ok(Output {
            _stream: stream,
            voices,
            broken,
            sample_rate: config.sample_rate as f32,
            description,
        })
    }

    fn build<T>(
        device: &cpal::Device,
        config: cpal::StreamConfig,
        voices: &Voices,
        broken: &Arc<AtomicBool>,
    ) -> Result<cpal::Stream, cpal::Error>
    where
        T: SizedSample + FromSample<f32>,
    {
        let channels = (config.channels as usize).max(1);
        let voices = Arc::clone(voices);
        let broken = Arc::clone(broken);
        let mut mono: Vec<f32> = Vec::new();

        device.build_output_stream(
            config,
            move |data: &mut [T], _: &cpal::OutputCallbackInfo| {
                let frames = data.len() / channels;
                mono.clear();
                mono.resize(frames, 0.0);
                if let Ok(mut voices) = voices.lock() {
                    for voice in voices.iter_mut() {
                        let n = frames.min(voice.data.len() - voice.pos);
                        let src = &voice.data[voice.pos..voice.pos + n];
                        for (dst, s) in mono.iter_mut().zip(src) {
                            *dst += *s;
                        }
                        voice.pos += n;
                    }
                    voices.retain(|v| v.pos < v.data.len());
                }
                for (frame, m) in data.chunks_mut(channels).zip(&mono) {
                    let sample = T::from_sample(soft_limit(*m));
                    for (ch, slot) in frame.iter_mut().enumerate() {
                        // Front left/right only; leave surround channels silent.
                        *slot = if ch < 2 { sample } else { T::EQUILIBRIUM };
                    }
                }
            },
            move |err: cpal::Error| match err.kind() {
                // Informational: the stream keeps playing (cpal reroutes default-device streams).
                ErrorKind::DeviceChanged | ErrorKind::Xrun | ErrorKind::RealtimeDenied => {}
                _ => broken.store(true, Ordering::Relaxed),
            },
            None,
        )
    }

    /// Transparent below 0.7, then a smooth knee that approaches (never exceeds) full scale when
    /// many keys overlap.
    #[inline]
    fn soft_limit(x: f32) -> f32 {
        const KNEE: f32 = 0.7;
        let a = x.abs();
        if a <= KNEE {
            x
        } else {
            let over = (a - KNEE) / (1.0 - KNEE);
            x.signum() * (KNEE + (1.0 - KNEE) * over.tanh())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SR: f32 = 48_000.0;

    fn peak(buf: &[f32]) -> f32 {
        buf.iter().fold(0.0f32, |m, s| m.max(s.abs()))
    }

    fn rms(buf: &[f32]) -> f32 {
        (buf.iter().map(|s| s * s).sum::<f32>() / buf.len().max(1) as f32).sqrt()
    }

    #[test]
    fn press_is_audible_bounded_and_decays() {
        for preset in [THOCK, CLACK, SOFT] {
            let buf = press(&preset, 1.0, 12345, 1.0, SR);
            assert_eq!(buf.len(), ((preset.body_decay + 0.03) * SR) as usize);
            assert!(buf.iter().all(|s| s.is_finite()));
            let p = peak(&buf);
            assert!(p > 0.05 && p <= 1.0, "peak {p} out of range for {preset:?}");
            // Energy is front-loaded: the last quarter is far quieter than the first quarter.
            let q = buf.len() / 4;
            assert!(rms(&buf[buf.len() - q..]) < rms(&buf[..q]) * 0.1);
            // Ends at (near) zero so stopping the voice cannot click.
            assert!(buf.last().copied().unwrap_or(1.0).abs() < 0.01);
        }
    }

    #[test]
    fn slide_is_quiet_and_short() {
        let buf = slide(1.0, 777, 1.0, SR);
        assert_eq!(buf.len(), (0.04 * SR) as usize);
        assert!(buf.iter().all(|s| s.is_finite()));
        let p = peak(&buf);
        assert!(p > 0.001 && p < 0.2, "slide peak {p}");
        // Much quieter than a key press.
        assert!(p < peak(&press(&THOCK, 1.0, 777, 1.0, SR)) * 0.5);
    }

    #[test]
    fn gain_scales_and_zero_is_silent() {
        let full = press(&THOCK, 1.0, 42, 1.0, SR);
        let half = press(&THOCK, 1.0, 42, 0.5, SR);
        assert!((peak(&half) - peak(&full) * 0.5).abs() < 1e-4);
        assert_eq!(peak(&press(&THOCK, 1.0, 42, 0.0, SR)), 0.0);
    }

    #[test]
    fn seed_varies_the_sound_but_is_deterministic() {
        assert_eq!(press(&THOCK, 1.0, 7, 1.0, SR), press(&THOCK, 1.0, 7, 1.0, SR));
        assert_ne!(press(&THOCK, 1.0, 7, 1.0, SR), press(&THOCK, 1.0, 8, 1.0, SR));
    }

    #[test]
    fn works_across_device_sample_rates() {
        for sr in [44_100.0, 48_000.0, 96_000.0, 192_000.0] {
            let buf = press(&CLACK, 1.04, 99, 1.0, sr);
            assert!(buf.iter().all(|s| s.is_finite()), "non-finite at {sr} Hz");
            assert!(peak(&buf) > 0.05, "silent at {sr} Hz");
        }
    }

    #[test]
    fn key_pitch_is_stable_and_within_range() {
        for target in ["key_a", "key_z", "space", "enter", "k_r1_0", ""] {
            let p = key_pitch(target);
            assert!((0.96..=1.04).contains(&p), "{target}: {p}");
            assert_eq!(p, key_pitch(target));
        }
        assert_ne!(key_pitch("key_a"), key_pitch("key_s"));
    }

    #[test]
    fn preset_names_resolve() {
        for name in PRESET_NAMES {
            assert!(preset_by_name(name).is_some(), "{name}");
        }
        assert_eq!(preset_by_name("  clack "), Some(CLACK));
        assert_eq!(preset_by_name("nope"), None);
    }
}
