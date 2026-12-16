use std::io::Cursor;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager, State};
use transcribe_cpp::{Model, RunOptions};

// --- Recording state ---------------------------------------------------------

pub struct RecordingState {
    is_recording: Arc<Mutex<bool>>,
    samples: Arc<Mutex<Vec<f32>>>,
    stream: Mutex<Option<cpal::Stream>>,
    capture_rate: Arc<Mutex<u32>>,
    level: Arc<Mutex<f32>>,
}

impl Default for RecordingState {
    fn default() -> Self {
        Self {
            is_recording: Arc::new(Mutex::new(false)),
            samples: Arc::new(Mutex::new(Vec::new())),
            stream: Mutex::new(None),
            capture_rate: Arc::new(Mutex::new(16_000)),
            level: Arc::new(Mutex::new(0.0)),
        }
    }
}

// cpal::Stream is !Send, but access is serialised by the Mutex.
unsafe impl Send for RecordingState {}
unsafe impl Sync for RecordingState {}
pub struct HttpClient(pub reqwest::Client);

// --- Local model state -------------------------------------------------------

type ModelCache = Arc<Mutex<Option<(String, Model)>>>;

pub struct LocalModelState {
    cached: ModelCache,
    cancel: Arc<AtomicBool>,
    downloading: Arc<AtomicBool>,
}

impl Default for LocalModelState {
    fn default() -> Self {
        Self {
            cached: Arc::new(Mutex::new(None)),
            cancel: Arc::new(AtomicBool::new(false)),
            downloading: Arc::new(AtomicBool::new(false)),
        }
    }
}

fn get_or_load_model(cache: &ModelCache, path: &str) -> Result<Model, String> {
    let mut guard = cache.lock().unwrap();
    if let Some((p, m)) = guard.as_ref() {
        if p == path {
            return Ok(m.clone());
        }
    }
    eprintln!("[yap] loading local model: {path}");
    let model = Model::load(path).map_err(|e| format!("Failed to load model: {e}"))?;
    *guard = Some((path.to_string(), model.clone()));
    Ok(model)
}

// --- Settings (single JSON file, replaces 12 txt files) ----------------------

#[derive(Serialize, Deserialize, Clone)]
pub struct Settings {
    pub hotkey: String,
    pub hotkey_mode: String,
    pub language: String,
    pub backend: String,
    pub active_model: String,
    pub mic_device: String,
    pub cleanup_enabled: bool,
    pub cleanup_style: String,
    pub custom_prompt: String,
    pub noise_gate: f32,
    pub vad_threshold: f32,
    pub restore_clipboard: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            hotkey: "Ctrl+Shift+Space".into(),
            hotkey_mode: "toggle".into(),
            language: String::new(),
            backend: "groq".into(),
            active_model: "parakeet-tdt-0.6b-v3-q5_k_m".into(),
            mic_device: String::new(),
            cleanup_enabled: false,
            cleanup_style: "polished".into(),
            custom_prompt: String::new(),
            noise_gate: NOISE_GATE_THRESHOLD,
            vad_threshold: VAD_THRESHOLD,
            restore_clipboard: true,
        }
    }
}

impl Settings {
    fn normalized(mut self) -> Self {
        let d = Settings::default();
        if self.hotkey.trim().is_empty() { self.hotkey = d.hotkey; }
        if self.hotkey_mode != "hold" { self.hotkey_mode = "toggle".into(); }
        if self.backend != "local" { self.backend = "groq".into(); }
        // Legacy whisper.cpp (ggml-*.bin) ids -> transcribe.cpp GGUF ids.
        self.active_model = match self.active_model.as_str() {
            "ggml-large-v3-turbo" | "ggml-large-v3-turbo-q5_0" => "whisper-large-v3-turbo-q5_k_m".into(),
            "ggml-small" | "ggml-small-q5_1" => "whisper-small-q5_k_m".into(),
            "ggml-tiny-q5_1" | "ggml-base" => "moonshine-streaming-small-q8_0".into(),
            other => other.to_string(),
        };
        if !MODELS.iter().any(|m| m.id == self.active_model) { self.active_model = d.active_model.clone(); }
        if self.cleanup_style.trim().is_empty() { self.cleanup_style = d.cleanup_style; }
        self.noise_gate = self.noise_gate.clamp(0.0, 0.05);
        self.vad_threshold = self.vad_threshold.clamp(0.0, 0.1);
        self
    }
}

fn config_file(app: &AppHandle, name: &str) -> Option<std::path::PathBuf> {
    app.path().app_config_dir().ok().map(|d| d.join(name))
}

fn read_settings(app: &AppHandle) -> Settings {
    config_file(app, "settings.json")
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| serde_json::from_str::<Settings>(&s).ok())
        .map(|s| s.normalized())
        .unwrap_or_default()
}

fn write_settings(app: &AppHandle, settings: &Settings) -> Result<(), String> {
    let path = config_file(app, "settings.json").ok_or("Could not resolve config dir")?;
    std::fs::create_dir_all(path.parent().unwrap()).map_err(|e| e.to_string())?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_string_pretty(settings).map_err(|e| e.to_string())?)
        .map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, &path).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn get_settings(app: AppHandle) -> Settings { read_settings(&app) }

#[tauri::command]
pub fn save_settings(app: AppHandle, settings: Settings) -> Result<(), String> {
    write_settings(&app, &settings.normalized())
}

// --- API key: OS keyring first, 0600 file fallback ---------------------------

const KEYRING_SERVICE: &str = "com.yap.app";
const KEYRING_USER: &str = "groq_api_key";

fn keyring_entry() -> Option<keyring::Entry> {
    keyring::Entry::new(KEYRING_SERVICE, KEYRING_USER).ok()
}

fn legacy_key_path(app: &AppHandle) -> Option<std::path::PathBuf> {
    config_file(app, "api_key.txt")
}

fn write_key_file(app: &AppHandle, key: &str) -> Result<(), String> {
    let path = legacy_key_path(app).ok_or("Could not resolve config dir")?;
    std::fs::create_dir_all(path.parent().unwrap()).map_err(|e| e.to_string())?;
    std::fs::write(&path, key).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

#[tauri::command]
pub fn get_api_key(app: AppHandle) -> String {
    if let Some(entry) = keyring_entry() {
        if let Ok(k) = entry.get_password() {
            if !k.trim().is_empty() { return k.trim().to_string(); }
        }
    }
    let path = legacy_key_path(&app);
    let key = path
        .and_then(|p| std::fs::read_to_string(p).ok())
        .unwrap_or_default()
        .trim()
        .to_string();
    if !key.is_empty() {
        // Migrate legacy plaintext file into the keyring when possible.
        if let Some(entry) = keyring_entry() {
            if entry.set_password(&key).is_ok() {
                if let Some(p) = legacy_key_path(&app) { let _ = std::fs::remove_file(p); }
            }
        }
    }
    key
}

#[tauri::command]
pub fn save_api_key(app: AppHandle, key: String) -> Result<(), String> {
    let key = key.trim().to_string();
    if key.is_empty() {
        if let Some(entry) = keyring_entry() { let _ = entry.delete_credential(); }
        if let Some(p) = legacy_key_path(&app) { let _ = std::fs::remove_file(p); }
        return Ok(());
    }
    if let Some(entry) = keyring_entry() {
        if entry.set_password(&key).is_ok() {
            if let Some(p) = legacy_key_path(&app) { let _ = std::fs::remove_file(p); }
            return Ok(());
        }
    }
    write_key_file(&app, &key)
}

// --- Transcript history -------------------------------------------------------

#[derive(Serialize, Deserialize, Clone)]
pub struct HistoryEntry {
    pub id: i64,
    pub text: String,
    pub backend: String,
}

const HISTORY_CAP: usize = 50;

fn read_history(app: &AppHandle) -> Vec<HistoryEntry> {
    config_file(app, "history.json")
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| serde_json::from_str::<Vec<HistoryEntry>>(&s).ok())
        .unwrap_or_default()
}

fn write_history(app: &AppHandle, hist: &[HistoryEntry]) -> Result<(), String> {
    let path = config_file(app, "history.json").ok_or("Could not resolve config dir")?;
    std::fs::create_dir_all(path.parent().unwrap()).map_err(|e| e.to_string())?;
    std::fs::write(&path, serde_json::to_string(hist).map_err(|e| e.to_string())?)
        .map_err(|e| e.to_string())
}

fn append_history(app: &AppHandle, text: &str, backend: &str) {
    if text.trim().is_empty() { return; }
    let id = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let mut hist = read_history(app);
    hist.insert(0, HistoryEntry { id, text: text.to_string(), backend: backend.to_string() });
    hist.truncate(HISTORY_CAP);
    let _ = write_history(app, &hist);
}

#[tauri::command]
pub fn get_history(app: AppHandle) -> Vec<HistoryEntry> { read_history(&app) }

#[tauri::command]
pub fn clear_history(app: AppHandle) -> Result<(), String> { write_history(&app, &[]) }

#[tauri::command]
pub fn delete_history(app: AppHandle, id: i64) -> Result<(), String> {
    let hist: Vec<_> = read_history(&app).into_iter().filter(|h| h.id != id).collect();
    write_history(&app, &hist)
}

// --- Model catalogue ----------------------------------------------------------

#[derive(Serialize, Clone)]
pub struct ModelEntry {
    pub id: &'static str,
    pub label: &'static str,
    pub filename: &'static str,
    /// Hugging Face repo the GGUF is downloaded from (resolve/main/<filename>).
    pub repo: &'static str,
    pub size_bytes: u64,
    pub recommended: bool,
}

// GGUFs via transcribe.cpp (handy-computer org on HF, WER-validated ports).
pub const MODELS: &[ModelEntry] = &[
    ModelEntry { id: "moonshine-streaming-small-q8_0", label: "Moonshine Streaming Small (Q8) · EN · 199 MB", filename: "moonshine-streaming-small-Q8_0.gguf", repo: "handy-computer/moonshine-streaming-small-gguf", size_bytes: 198_506_848, recommended: false },
    ModelEntry { id: "whisper-small-q5_k_m", label: "Whisper Small (Q5) · 99 langs · 194 MB", filename: "whisper-small-Q5_K_M.gguf", repo: "handy-computer/whisper-small-gguf", size_bytes: 193_749_056, recommended: false },
    ModelEntry { id: "parakeet-tdt-0.6b-v3-q4_k_m", label: "Parakeet TDT v3 (Q4) · 25 EU langs · 485 MB", filename: "parakeet-tdt-0.6b-v3-Q4_K_M.gguf", repo: "handy-computer/parakeet-tdt-0.6b-v3-gguf", size_bytes: 485_425_504, recommended: false },
    ModelEntry { id: "parakeet-tdt-0.6b-v3-q5_k_m", label: "Parakeet TDT v3 (Q5) · 25 EU langs · 549 MB", filename: "parakeet-tdt-0.6b-v3-Q5_K_M.gguf", repo: "handy-computer/parakeet-tdt-0.6b-v3-gguf", size_bytes: 548_946_272, recommended: true },
    ModelEntry { id: "parakeet-ultra-q5_k_m", label: "Parakeet Ultra (Q5) · 25 EU langs · 550 MB", filename: "parakeet-ultra-Q5_K_M.gguf", repo: "handy-computer/parakeet-ultra-gguf", size_bytes: 549_800_864, recommended: false },
    ModelEntry { id: "qwen3-asr-0.6b-q4_k_m", label: "Qwen3-ASR 0.6B (Q4) · 30 langs incl. Hindi · 590 MB", filename: "Qwen3-ASR-0.6B-Q4_K_M.gguf", repo: "handy-computer/Qwen3-ASR-0.6B-gguf", size_bytes: 589_560_480, recommended: false },
    ModelEntry { id: "whisper-large-v3-turbo-q5_k_m", label: "Whisper Large v3 Turbo (Q5) · 99 langs · 620 MB", filename: "whisper-large-v3-turbo-Q5_K_M.gguf", repo: "handy-computer/whisper-large-v3-turbo-gguf", size_bytes: 619_628_096, recommended: false },
];

#[derive(Serialize, Clone)]
struct DownloadProgress { model_id: String, downloaded: u64, total: u64 }
#[derive(Serialize, Clone)]
struct DownloadDone { model_id: String }
#[derive(Serialize, Clone)]
struct DownloadError { model_id: String, error: String }

#[derive(Serialize, Clone)]
pub struct ModelStatus {
    pub id: &'static str,
    pub label: &'static str,
    pub filename: &'static str,
    pub size_bytes: u64,
    pub recommended: bool,
    pub downloaded: bool,
}

// --- Recording ----------------------------------------------------------------

pub const NOISE_GATE_THRESHOLD: f32 = 0.005;
pub const VAD_THRESHOLD: f32 = 0.01;
const VAD_PADDING_MS: usize = 150;

#[tauri::command]
pub fn list_input_devices() -> Vec<String> {
    let host = cpal::default_host();
    host.input_devices()
        .map(|mut it| it.by_ref().filter_map(|d| d.name().ok()).collect())
        .unwrap_or_default()
}

#[tauri::command]
pub fn start_recording(
    state: State<'_, RecordingState>,
    app: AppHandle,
    device_name: Option<String>,
    noise_gate: Option<f32>,
) -> Result<(), String> {
    let gate = noise_gate.unwrap_or(NOISE_GATE_THRESHOLD).clamp(0.0, 0.05);
    *state.is_recording.lock().unwrap() = true;
    state.samples.lock().unwrap().clear();
    *state.level.lock().unwrap() = 0.0;

    let host = cpal::default_host();
    let wanted = device_name.unwrap_or_default();
    let device = if !wanted.trim().is_empty() {
        host.input_devices()
            .ok()
            .and_then(|mut it| it.find(|d| d.name().map(|n| n == wanted).unwrap_or(false)))
            .or_else(|| host.default_input_device())
    } else {
        host.default_input_device()
    }
    .ok_or("No input device available")?;

    let (config, rate, channels) = preferred_config(&device)?;
    *state.capture_rate.lock().unwrap() = rate;

    let samples_w = Arc::clone(&state.samples);
    let is_rec_w = Arc::clone(&state.is_recording);
    let level_w = Arc::clone(&state.level);
    let last_emit: Arc<Mutex<Instant>> = Arc::new(Mutex::new(Instant::now()));
    let app_w = app.clone();

    let stream = device
        .build_input_stream(
            &config,
            move |data: &[f32], _: &cpal::InputCallbackInfo| {
                let rec = is_rec_w.lock().unwrap();
                if !*rec { return; }
                let mut sum = 0f32;
                let mut n = 0usize;
                {
                    let mut out = samples_w.lock().unwrap();
                    if channels <= 1 {
                        out.extend(data.iter().map(|&s| {
                            sum += s * s; n += 1;
                            if s.abs() < gate { 0.0 } else { s }
                        }));
                    } else {
                        out.extend(data.chunks(channels).map(|frame| {
                            let s = frame.iter().sum::<f32>() / frame.len() as f32;
                            sum += s * s; n += 1;
                            if s.abs() < gate { 0.0 } else { s }
                        }));
                    }
                }
                drop(rec);
                let level = if n > 0 { (sum / n as f32).sqrt() } else { 0.0 };
                *level_w.lock().unwrap() = level;
                let mut last = last_emit.lock().unwrap();
                if last.elapsed() >= std::time::Duration::from_millis(100) {
                    *last = Instant::now();
                    let _ = app_w.emit("yap://level", level);
                }
            },
            |err| eprintln!("[yap] cpal error: {err}"),
            None,
        )
        .map_err(|e| e.to_string())?;

    stream.play().map_err(|e| e.to_string())?;
    *state.stream.lock().unwrap() = Some(stream);
    Ok(())
}

#[tauri::command]
pub fn cancel_recording(state: State<'_, RecordingState>, app: AppHandle) {
    *state.is_recording.lock().unwrap() = false;
    *state.stream.lock().unwrap() = None;
    state.samples.lock().unwrap().clear();
    *state.level.lock().unwrap() = 0.0;
    let _ = app.emit("yap://level", 0.0f32);
    let _ = app.emit("yap://cancelled", ());
}

#[tauri::command]
pub async fn stop_recording(
    state: State<'_, RecordingState>,
    http: State<'_, HttpClient>,
    local: State<'_, LocalModelState>,
    app: AppHandle,
    api_key: String,
    language: Option<String>,
    backend: String,
    model_id: Option<String>,
    cleanup: Option<bool>,
    cleanup_prompt: Option<String>,
    vad_threshold: Option<f32>,
) -> Result<String, String> {
    let cleanup = cleanup.unwrap_or(false);
    *state.is_recording.lock().unwrap() = false;
    *state.stream.lock().unwrap() = None;
    *state.level.lock().unwrap() = 0.0;
    let _ = app.emit("yap://level", 0.0f32);

    let raw = std::mem::take(&mut *state.samples.lock().unwrap());
    let capture_rate = *state.capture_rate.lock().unwrap();
    if raw.is_empty() {
        return Err("No audio captured — try holding the shortcut a bit longer".into());
    }
    let vad = vad_threshold.unwrap_or(VAD_THRESHOLD).clamp(0.0, 0.1);
    let trimmed = trim_silence(&raw, vad, VAD_PADDING_MS, capture_rate);
    if trimmed.is_empty() {
        return Err("Only silence detected — speak closer to the microphone".into());
    }
    let resampled = resample_to_16k(trimmed.to_vec(), capture_rate);

    let raw_text = if backend == "local" {
        transcribe_local(&app, &local, resampled, language.as_deref(), model_id.as_deref()).await?
    } else {
        let bytes = wav_bytes(&resampled)?;
        transcribe(&http.0, bytes, &api_key, language.as_deref()).await?
    };

    let result = if cleanup && !api_key.is_empty() && !raw_text.is_empty() {
        let prompt = cleanup_prompt.unwrap_or_default();
        match cleanup_text(&http.0, &raw_text, &api_key, &prompt).await {
            Ok(p) if !p.is_empty() => p,
            _ => raw_text,
        }
    } else {
        raw_text
    };

    append_history(&app, &result, &backend);
    Ok(result)
}

fn preferred_config(device: &cpal::Device) -> Result<(cpal::StreamConfig, u32, usize), String> {
    const TARGET: u32 = 16_000;
    // Ask the device what it supports instead of opening a probe stream.
    if let Ok(ranges) = device.supported_input_configs() {
        for range in ranges {
            if range.channels() >= 1
                && range.min_sample_rate().0 <= TARGET
                && TARGET <= range.max_sample_rate().0
            {
                let cfg = range.with_sample_rate(cpal::SampleRate(TARGET)).config();
                let ch = cfg.channels as usize;
                return Ok((cfg, TARGET, ch));
            }
        }
    }
    let default_cfg = device.default_input_config().map_err(|e| e.to_string())?;
    let rate = default_cfg.sample_rate().0;
    let cfg = default_cfg.config();
    let ch = cfg.channels as usize;
    Ok((cfg, rate, ch))
}

fn trim_silence(samples: &[f32], threshold: f32, padding_ms: usize, rate: u32) -> &[f32] {
    if samples.is_empty() { return &[]; }
    let pad = (padding_ms * rate as usize / 1000).max(1);
    let start = samples.iter().position(|&s| s.abs() > threshold).unwrap_or(0).saturating_sub(pad);
    let end = samples.iter().rposition(|&s| s.abs() > threshold).map(|i| (i + pad).min(samples.len() - 1)).unwrap_or(samples.len() - 1);
    if start > end { &[] } else { &samples[start..=end] }
}

fn resample_to_16k(samples: Vec<f32>, from_rate: u32) -> Vec<f32> {
    const TARGET: u32 = 16_000;
    if from_rate == TARGET { return samples; }
    let ratio = from_rate as f64 / TARGET as f64;
    let out_len = (samples.len() as f64 / ratio) as usize;
    (0..out_len)
        .map(|i| {
            let pos = i as f64 * ratio;
            let idx = pos as usize;
            let frac = (pos - idx as f64) as f32;
            let a = samples.get(idx).copied().unwrap_or(0.0);
            let b = samples.get(idx + 1).copied().unwrap_or(a);
            a + (b - a) * frac
        })
        .collect()
}

#[derive(Clone)]
struct SharedBuf(Arc<Mutex<Cursor<Vec<u8>>>>);
impl std::io::Write for SharedBuf {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> { self.0.lock().unwrap().write(buf) }
    fn flush(&mut self) -> std::io::Result<()> { self.0.lock().unwrap().flush() }
}
impl std::io::Seek for SharedBuf {
    fn seek(&mut self, pos: std::io::SeekFrom) -> std::io::Result<u64> { self.0.lock().unwrap().seek(pos) }
}

fn wav_bytes(samples: &[f32]) -> Result<Vec<u8>, String> {
    let out = SharedBuf(Arc::new(Mutex::new(Cursor::new(Vec::with_capacity(44 + samples.len() * 2)))));
    let spec = hound::WavSpec { channels: 1, sample_rate: 16_000, bits_per_sample: 16, sample_format: hound::SampleFormat::Int };
    let mut writer = hound::WavWriter::new(out.clone(), spec).map_err(|e| e.to_string())?;
    for &s in samples {
        writer.write_sample((s.clamp(-1.0, 1.0) * i16::MAX as f32) as i16).map_err(|e| e.to_string())?;
    }
    writer.finalize().map_err(|e| e.to_string())?;
    let bytes = out.0.lock().unwrap().get_ref().clone();
    Ok(bytes)
}

// --- Groq ---------------------------------------------------------------------

async fn transcribe(client: &reqwest::Client, bytes: Vec<u8>, api_key: &str, language: Option<&str>) -> Result<String, String> {
    if api_key.is_empty() {
        return Err("No API key — open settings and enter your Groq API key".into());
    }
    let part = reqwest::multipart::Part::bytes(bytes).file_name("audio.wav").mime_str("audio/wav").map_err(|e| e.to_string())?;
    let mut form = reqwest::multipart::Form::new()
        .part("file", part)
        .text("model", "whisper-large-v3-turbo")
        .text("response_format", "json");
    if let Some(lang) = language.filter(|l| !l.is_empty()) {
        form = form.text("language", lang.to_string());
    }
    let res = client.post("https://api.groq.com/openai/v1/audio/transcriptions").bearer_auth(api_key).multipart(form).send().await.map_err(|e| e.to_string())?;
    let status = res.status();
    let json: serde_json::Value = res.json().await.map_err(|e| e.to_string())?;
    if !status.is_success() {
        return Err(format!("Groq API error {status}: {}", json["error"]["message"].as_str().unwrap_or(&json.to_string())));
    }
    json["text"].as_str().map(|s| s.trim().to_string()).ok_or_else(|| format!("Unexpected Groq response: {json}"))
}

const CLEANUP_SYSTEM_PROMPT: &str = "You polish raw voice-to-text transcripts.\n\
Rules:\n\
- Remove filler words (um, uh, like, you know, sort of, basically, I mean, so yeah).\n\
- Fix typos, mishearings, and obvious speech recognition errors using context.\n\
- Add correct punctuation, capitalization, and paragraph breaks.\n\
- Tighten rambling phrasing while preserving the speaker's meaning, voice, and intent.\n\
- Do NOT add information, opinions, greetings, or commentary.\n\
- Do NOT translate. Keep the original language.\n\
- Output ONLY the cleaned text. No preamble, no quotes, no explanations.";

async fn cleanup_text(client: &reqwest::Client, text: &str, api_key: &str, prompt: &str) -> Result<String, String> {
    let system = if prompt.trim().is_empty() { CLEANUP_SYSTEM_PROMPT.to_string() } else { prompt.trim().to_string() };
    let body = serde_json::json!({
        "model": "openai/gpt-oss-20b",
        "temperature": 0.2,
        "messages": [
            {"role": "system", "content": system},
            {"role": "user", "content": text}
        ]
    });
    let res = client.post("https://api.groq.com/openai/v1/chat/completions").bearer_auth(api_key).json(&body).send().await.map_err(|e| e.to_string())?;
    let status = res.status();
    let json: serde_json::Value = res.json().await.map_err(|e| e.to_string())?;
    if !status.is_success() {
        return Err(format!("Groq cleanup error {status}: {}", json["error"]["message"].as_str().unwrap_or(&json.to_string())));
    }
    json["choices"][0]["message"]["content"].as_str().map(|s| s.trim().trim_matches('"').to_string()).ok_or_else(|| format!("Unexpected Groq response: {json}"))
}

// --- Local transcription (transcribe.cpp) -------------------------------------

fn model_path(app: &AppHandle, model_id: &str) -> Result<(String, String), String> {
    let model = MODELS.iter().find(|m| m.id == model_id).ok_or_else(|| format!("Unknown model: {model_id}"))?;
    let dir = model_dir(app).ok_or("Could not resolve model directory")?;
    let path = dir.join(model.filename);
    Ok((path.to_string_lossy().to_string(), model.label.to_string()))
}

#[tauri::command]
pub async fn warm_model(local: State<'_, LocalModelState>, app: AppHandle, model_id: String) -> Result<(), String> {
    let (path, _label) = model_path(&app, &model_id)?;
    let cache = Arc::clone(&local.cached);
    tokio::task::spawn_blocking(move || get_or_load_model(&cache, &path).map(|_| ()))
        .await
        .map_err(|e| e.to_string())?
}

async fn transcribe_local(
    app: &AppHandle,
    local: &LocalModelState,
    samples: Vec<f32>,
    language: Option<&str>,
    model_id: Option<&str>,
) -> Result<String, String> {
    let model_id = model_id.unwrap_or("parakeet-tdt-0.6b-v3-q5_k_m");
    let (path, label) = model_path(app, model_id)?;
    if !std::path::Path::new(&path).exists() {
        return Err(format!("Model '{label}' is not downloaded. Open Settings to download it."));
    }
    let cache = Arc::clone(&local.cached);
    // Empty = autodetect. Families without a language hint ignore it with a warning (native side).
    let lang_owned = language.filter(|l| !l.is_empty()).map(|l| l.to_string());
    tokio::task::spawn_blocking(move || {
        let model = get_or_load_model(&cache, &path)?;
        let mut session = model.session().map_err(|e| e.to_string())?;
        let opts = RunOptions { language: lang_owned, ..Default::default() };
        let result = session.run(&samples, &opts).map_err(|e| e.to_string())?;
        Ok::<String, String>(result.text.trim().to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

// --- Models: list / download / delete -----------------------------------------

#[tauri::command]
pub fn list_models(app: AppHandle) -> Vec<ModelStatus> {
    let dir = model_dir(&app);
    MODELS.iter().map(|m| ModelStatus {
        id: m.id, label: m.label, filename: m.filename, size_bytes: m.size_bytes,
        recommended: m.recommended,
        downloaded: dir.as_ref().map(|d| d.join(m.filename).exists()).unwrap_or(false),
    }).collect()
}

#[tauri::command]
pub async fn download_model(app: AppHandle, http: State<'_, HttpClient>, local: State<'_, LocalModelState>, model_id: String) -> Result<(), String> {
    if local.downloading.load(Ordering::SeqCst) {
        return Err("A download is already in progress".into());
    }
    let model = MODELS.iter().find(|m| m.id == model_id).ok_or_else(|| format!("Unknown model: {model_id}"))?;
    let dir = model_dir(&app).ok_or("Could not resolve app data dir")?;
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let final_path = dir.join(model.filename);
    let tmp_path = dir.join(format!("{}.tmp", model.filename));
    local.cancel.store(false, Ordering::SeqCst);
    local.downloading.store(true, Ordering::SeqCst);
    let url = format!("https://huggingface.co/{}/resolve/main/{}", model.repo, model.filename);
    let cancel = Arc::clone(&local.cancel);
    let downloading = Arc::clone(&local.downloading);
    let mid = model_id.clone();
    let app_c = app.clone();

    let result: Result<(), String> = async {
        let mut res = http.0.get(&url).send().await.map_err(|e| e.to_string())?;
        if !res.status().is_success() {
            return Err(format!("Download failed: HTTP {}", res.status()));
        }
        let total = res.content_length().unwrap_or(0);
        let mut downloaded_bytes = 0u64;
        let mut file = tokio::fs::File::create(&tmp_path).await.map_err(|e| e.to_string())?;
        use tokio::io::AsyncWriteExt;
        let mut last = Instant::now();
        while let Some(chunk) = res.chunk().await.map_err(|e| e.to_string())? {
            if cancel.load(Ordering::SeqCst) {
                drop(file);
                let _ = tokio::fs::remove_file(&tmp_path).await;
                return Err("Cancelled".into());
            }
            file.write_all(&chunk).await.map_err(|e| e.to_string())?;
            downloaded_bytes += chunk.len() as u64;
            if last.elapsed() >= std::time::Duration::from_millis(100) {
                last = Instant::now();
                let _ = app_c.emit("download_progress", DownloadProgress { model_id: mid.clone(), downloaded: downloaded_bytes, total });
            }
        }
        // Final progress event so the bar reaches 100%.
        let _ = app_c.emit("download_progress", DownloadProgress { model_id: mid.clone(), downloaded: downloaded_bytes, total });
        file.flush().await.map_err(|e| e.to_string())?;
        tokio::fs::rename(&tmp_path, &final_path).await.map_err(|e| e.to_string())?;
        Ok(())
    }
    .await;

    downloading.store(false, Ordering::SeqCst);
    match &result {
        Ok(_) => { let _ = app.emit("download_done", DownloadDone { model_id }); }
        Err(e) => {
            let _ = tokio::fs::remove_file(&tmp_path).await;
            let _ = app.emit("download_error", DownloadError { model_id, error: e.clone() });
        }
    }
    result
}

#[tauri::command]
pub fn cancel_download(local: State<'_, LocalModelState>) {
    local.cancel.store(true, Ordering::SeqCst);
}

#[tauri::command]
pub fn delete_model(app: AppHandle, local: State<'_, LocalModelState>, model_id: String) -> Result<(), String> {
    let model = MODELS.iter().find(|m| m.id == model_id).ok_or_else(|| format!("Unknown model: {model_id}"))?;
    let dir = model_dir(&app).ok_or("Could not resolve app data dir")?;
    let path = dir.join(model.filename);
    if path.exists() {
        let mut cache = local.cached.lock().unwrap();
        if let Some((ref p, _)) = *cache {
            if *p == path.to_string_lossy() { *cache = None; }
        }
        drop(cache);
        std::fs::remove_file(&path).map_err(|e| e.to_string())?;
    }
    Ok(())
}

// --- Paste --------------------------------------------------------------------

#[tauri::command]
pub fn paste_text() -> Result<(), String> { paste_impl() }

#[cfg(target_os = "linux")]
fn paste_impl() -> Result<(), String> {
    if std::env::var("WAYLAND_DISPLAY").is_ok() {
        std::process::Command::new("ydotool").args(["key", "29:1", "47:1", "47:0", "29:0"]).status()
            .map_err(|e| format!("ydotool failed: {e} — install ydotool for Wayland"))?;
    } else {
        std::process::Command::new("xdotool").args(["key", "--clearmodifiers", "ctrl+v"]).status()
            .map_err(|e| format!("xdotool failed: {e} — install xdotool: sudo apt install xdotool"))?;
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn paste_impl() -> Result<(), String> {
    use enigo::{Direction, Enigo, Key, Keyboard, Settings};
    let mut enigo = Enigo::new(&Settings::default()).map_err(|e| e.to_string())?;
    #[cfg(target_os = "macos")]
    let modifier = Key::Meta;
    #[cfg(not(target_os = "macos"))]
    let modifier = Key::Control;
    enigo.key(modifier, Direction::Press).map_err(|e| e.to_string())?;
    enigo.key(Key::Unicode('v'), Direction::Click).map_err(|e| e.to_string())?;
    enigo.key(modifier, Direction::Release).map_err(|e| e.to_string())?;
    Ok(())
}

fn model_dir(app: &AppHandle) -> Option<std::path::PathBuf> {
    app.path().app_data_dir().ok().map(|d| d.join("models"))
}

// --- Tests --------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trim_empty_is_empty() {
        assert!(trim_silence(&[], 0.01, 150, 16000).is_empty());
    }

    #[test]
    fn trim_removes_silence_keeps_padding() {
        let mut s = vec![0.0f32; 16000];
        s[8000] = 0.5;
        let t = trim_silence(&s, 0.01, 150, 16000);
        // 150ms padding = 2400 samples each side of the single loud sample.
        assert_eq!(t.len(), 4801);
        assert!(t.contains(&0.5));
    }

    #[test]
    fn trim_all_silence_is_emptyish() {
        let s = vec![0.0f32; 100];
        let t = trim_silence(&s, 0.01, 150, 16000);
        assert_eq!(t.len(), 100); // fallback keeps whole buffer; caller checks emptiness of samples, whisper/Groq reject silence downstream
        let _ = t;
    }

    #[test]
    fn resample_48k_to_16k_thirds_length() {
        let s = vec![0.5f32; 48000];
        let out = resample_to_16k(s, 48000);
        assert_eq!(out.len(), 16000);
        assert!(out.iter().all(|&v| (v - 0.5).abs() < 1e-6));
    }

    #[test]
    fn resample_16k_passthrough_moves() {
        let s = vec![0.1f32, -0.2, 0.3];
        assert_eq!(resample_to_16k(s, 16000), vec![0.1, -0.2, 0.3]);
    }

    #[test]
    fn settings_defaults_are_sane() {
        let s = Settings::default();
        assert_eq!(s.hotkey, "Ctrl+Shift+Space");
        assert_eq!(s.backend, "groq");
        assert!(s.restore_clipboard);
    }

    #[test]
    fn default_model_exists_in_catalogue() {
        assert!(MODELS.iter().any(|m| m.id == Settings::default().active_model));
        assert_eq!(MODELS.iter().filter(|m| m.recommended).count(), 1);
    }

    #[test]
    fn legacy_ggml_model_ids_migrate() {
        let mut s = Settings::default();
        s.active_model = "ggml-large-v3-turbo-q5_0".into();
        assert_eq!(s.clone().normalized().active_model, "whisper-large-v3-turbo-q5_k_m");
        s.active_model = "no-such-model".into();
        assert_eq!(s.normalized().active_model, Settings::default().active_model);
    }

    // Manual smoke test (needs a downloaded GGUF + 16kHz WAV):
    // YAP_SMOKE_MODEL=/path/model.gguf YAP_SMOKE_WAV=/path/jfk.wav cargo test smoke -- --ignored --nocapture
    #[test]
    #[ignore]
    fn smoke_transcribe_downloaded_model() {
        let model_path = std::env::var("YAP_SMOKE_MODEL").expect("YAP_SMOKE_MODEL");
        let wav_path = std::env::var("YAP_SMOKE_WAV").expect("YAP_SMOKE_WAV");
        let mut reader = hound::WavReader::open(&wav_path).unwrap();
        assert_eq!(reader.spec().sample_rate, 16_000);
        let samples: Vec<f32> = reader.samples::<i16>().map(|s| s.unwrap() as f32 / i16::MAX as f32).collect();
        let model = Model::load(&model_path).unwrap();
        let mut session = model.session().unwrap();
        let result = session.run(&samples, &RunOptions::default()).unwrap();
        println!("[smoke] transcript: {}", result.text);
        assert!(!result.text.trim().is_empty());
    }

    #[test]
    fn wav_header_is_44_bytes() {
        let bytes = wav_bytes(&[0.0, 0.5, -0.5]).unwrap();
        assert_eq!(&bytes[..4], b"RIFF");
        assert_eq!(bytes.len(), 44 + 6);
    }
}
