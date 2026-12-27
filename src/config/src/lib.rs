//! Settings store. Owns the in-memory state, JSON persistence, and the
//! singleton accessor that the rest of the workspace calls into.
//!
//! On-disk schema is a JSON object with the field names used by
//! [`SettingsData::to_json`]. Missing keys keep their defaults on load; save
//! suppresses fields that are at their default (empty strings, sentinel
//! values, zero geometry) so existing config files round-trip unchanged.

mod instance_id;
pub use instance_id::instance_id;

use jfn_platform_abi::WindowDecorations;
use parking_lot::{Condvar, Mutex};
use serde_json::{Map, Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::thread::{self, JoinHandle};
use url::Url;

const DEVICE_NAME_MAX: usize = 64;
const FRAME_INTERPOLATION_MODEL_DEFAULT: &str = "rife-v4.26";
pub const DEFAULT_UPDATE_DOWNLOAD_SOURCES: &str = "https://gh-proxy.com/\nhttps://ghfast.top/\nhttps://gh.ddlc.top/\nhttps://gh.xmly.dev/\nhttps://proxy.vvvv.ee/\nhttps://cors.isteed.cc/\nhttps://ghproxy.imciel.com/\nhttps://ghproxy.cxkpro.top/";
const MAX_UPDATE_DOWNLOAD_SOURCES: usize = 8;
#[cfg(target_os = "windows")]
const HWDEC_DEFAULT: &str = "auto";
#[cfg(not(target_os = "windows"))]
const HWDEC_DEFAULT: &str = "no";

#[derive(Clone, Copy, Debug)]
pub struct JfnWindowGeometry {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub logical_width: i32,
    pub logical_height: i32,
    pub scale: f32,
    pub maximized: bool,
}

impl Default for JfnWindowGeometry {
    fn default() -> Self {
        Self {
            x: -1,
            y: -1,
            width: 0,
            height: 0,
            logical_width: 0,
            logical_height: 0,
            scale: 0.0,
            maximized: false,
        }
    }
}

#[derive(Clone, Debug)]
struct SettingsData {
    server_url: String,
    hwdec: String,
    audio_passthrough: String,
    audio_channels: String,
    log_level: String,
    device_name: String,
    window: JfnWindowGeometry,
    audio_exclusive: bool,
    disable_gpu_compositing: bool,
    transparent_titlebar: bool,
    force_transcoding: bool,
    window_decorations: Option<WindowDecorations>,
    hide_scrollbar: bool,
    frame_interpolation_model: String,
    auto_update_check: bool,
    media_station_proxy_mode: String,
    update_download_source_mode: String,
    update_download_sources: String,
    cached_update_download_sources: String,
    cached_update_download_sources_expires_at: u64,
}

impl Default for SettingsData {
    fn default() -> Self {
        Self {
            server_url: String::new(),
            hwdec: String::new(),
            audio_passthrough: String::new(),
            audio_channels: String::new(),
            log_level: String::new(),
            device_name: String::new(),
            window: JfnWindowGeometry::default(),
            audio_exclusive: false,
            disable_gpu_compositing: false,
            transparent_titlebar: true,
            force_transcoding: false,
            window_decorations: None,
            hide_scrollbar: true,
            frame_interpolation_model: String::new(),
            auto_update_check: true,
            media_station_proxy_mode: String::new(),
            update_download_source_mode: String::new(),
            update_download_sources: String::new(),
            cached_update_download_sources: String::new(),
            cached_update_download_sources_expires_at: 0,
        }
    }
}

impl SettingsData {
    fn overlay_json(&mut self, v: &Value) {
        let Some(_) = v.as_object() else {
            return;
        };
        if let Some(s) = v.get("serverUrl").and_then(Value::as_str) {
            self.server_url = s.into();
        }
        if let Some(s) = v.get("hwdec").and_then(Value::as_str) {
            self.hwdec = s.into();
        }
        if let Some(s) = v.get("audioPassthrough").and_then(Value::as_str) {
            self.audio_passthrough = s.into();
        }
        if let Some(s) = v.get("audioChannels").and_then(Value::as_str) {
            self.audio_channels = s.into();
        }
        if let Some(s) = v.get("logLevel").and_then(Value::as_str) {
            self.log_level = s.into();
        }
        if let Some(s) = v.get("deviceName").and_then(Value::as_str) {
            let mut s = s.to_string();
            if s.len() > DEVICE_NAME_MAX {
                s.truncate(DEVICE_NAME_MAX);
            }
            self.device_name = s;
        }
        if let Some(n) = v.get("windowWidth").and_then(Value::as_i64) {
            self.window.width = n as i32;
        }
        if let Some(n) = v.get("windowHeight").and_then(Value::as_i64) {
            self.window.height = n as i32;
        }
        if let Some(n) = v.get("windowLogicalWidth").and_then(Value::as_i64) {
            self.window.logical_width = n as i32;
        }
        if let Some(n) = v.get("windowLogicalHeight").and_then(Value::as_i64) {
            self.window.logical_height = n as i32;
        }
        if let Some(n) = v.get("windowScale").and_then(Value::as_f64) {
            self.window.scale = n as f32;
        }
        if let Some(n) = v.get("windowX").and_then(Value::as_i64) {
            self.window.x = n as i32;
        }
        if let Some(n) = v.get("windowY").and_then(Value::as_i64) {
            self.window.y = n as i32;
        }
        if let Some(b) = v.get("windowMaximized").and_then(Value::as_bool) {
            self.window.maximized = b;
        }
        if let Some(b) = v.get("audioExclusive").and_then(Value::as_bool) {
            self.audio_exclusive = b;
        }
        if let Some(b) = v.get("disableGpuCompositing").and_then(Value::as_bool) {
            self.disable_gpu_compositing = b;
        }
        if let Some(b) = v.get("transparentTitlebar").and_then(Value::as_bool) {
            self.transparent_titlebar = b;
        }
        if let Some(b) = v.get("forceTranscoding").and_then(Value::as_bool) {
            self.force_transcoding = b;
        }
        if let Some(d) = v
            .get("windowDecorations")
            .and_then(Value::as_str)
            .and_then(WindowDecorations::parse)
        {
            self.window_decorations = Some(d);
        }
        if let Some(b) = v.get("hideScrollbar").and_then(Value::as_bool) {
            self.hide_scrollbar = b;
        }
        if let Some(model) = v.get("frameInterpolationModel").and_then(Value::as_str)
            && matches!(
                model,
                "rife-v4.26" | "rife-v4.26-scale0.5" | "rife-v4.25-lite"
            )
        {
            self.frame_interpolation_model = if model == FRAME_INTERPOLATION_MODEL_DEFAULT {
                String::new()
            } else {
                model.to_string()
            };
        }
        if let Some(b) = v.get("autoUpdateCheck").and_then(Value::as_bool) {
            self.auto_update_check = b;
        }
        if let Some(mode) = v.get("mediaStationProxyMode").and_then(Value::as_str)
            && matches!(mode, "direct" | "system")
        {
            self.media_station_proxy_mode = if mode == "system" {
                "system".to_string()
            } else {
                String::new()
            };
        }
        if let Some(sources) = v.get("updateDownloadSources").and_then(Value::as_str)
            && let Some(normalized) = normalize_update_download_sources(sources)
        {
            self.update_download_sources = normalized;
        }
        if let Some(mode) = v.get("updateDownloadSourceMode").and_then(Value::as_str)
            && matches!(mode, "server" | "custom" | "builtin")
        {
            self.update_download_source_mode = if mode == "server" {
                String::new()
            } else {
                mode.to_string()
            };
        }
        if let Some(sources) = v.get("cachedUpdateDownloadSources").and_then(Value::as_str)
            && let Some(normalized) = normalize_update_download_sources(sources)
        {
            self.cached_update_download_sources = normalized;
        }
        if let Some(expires_at) = v
            .get("cachedUpdateDownloadSourcesExpiresAt")
            .and_then(Value::as_u64)
        {
            self.cached_update_download_sources_expires_at = expires_at;
        }
    }

    fn to_json(&self) -> Value {
        let mut o = Map::new();
        o.insert("serverUrl".into(), Value::String(self.server_url.clone()));
        if self.window.width > 0 && self.window.height > 0 {
            o.insert("windowWidth".into(), json!(self.window.width));
            o.insert("windowHeight".into(), json!(self.window.height));
        }
        if self.window.logical_width > 0 && self.window.logical_height > 0 {
            o.insert(
                "windowLogicalWidth".into(),
                json!(self.window.logical_width),
            );
            o.insert(
                "windowLogicalHeight".into(),
                json!(self.window.logical_height),
            );
        }
        if self.window.scale > 0.0 {
            o.insert("windowScale".into(), json!(self.window.scale));
        }
        if self.window.x >= 0 && self.window.y >= 0 {
            o.insert("windowX".into(), json!(self.window.x));
            o.insert("windowY".into(), json!(self.window.y));
        }
        o.insert("windowMaximized".into(), Value::Bool(self.window.maximized));
        if !self.hwdec.is_empty() && self.hwdec != HWDEC_DEFAULT {
            o.insert("hwdec".into(), Value::String(self.hwdec.clone()));
        }
        if !self.audio_passthrough.is_empty() {
            o.insert(
                "audioPassthrough".into(),
                Value::String(self.audio_passthrough.clone()),
            );
        }
        if self.audio_exclusive {
            o.insert("audioExclusive".into(), Value::Bool(true));
        }
        if !self.audio_channels.is_empty() {
            o.insert(
                "audioChannels".into(),
                Value::String(self.audio_channels.clone()),
            );
        }
        if self.disable_gpu_compositing {
            o.insert("disableGpuCompositing".into(), Value::Bool(true));
        }
        if !self.transparent_titlebar {
            o.insert("transparentTitlebar".into(), Value::Bool(false));
        }
        if !self.log_level.is_empty() {
            o.insert("logLevel".into(), Value::String(self.log_level.clone()));
        }
        if self.force_transcoding {
            o.insert("forceTranscoding".into(), Value::Bool(true));
        }
        if let Some(d) = self.window_decorations {
            o.insert(
                "windowDecorations".into(),
                Value::String(d.as_str().to_string()),
            );
        }
        if !self.hide_scrollbar {
            o.insert("hideScrollbar".into(), Value::Bool(false));
        }
        if !self.device_name.is_empty() {
            o.insert("deviceName".into(), Value::String(self.device_name.clone()));
        }
        if !self.frame_interpolation_model.is_empty() {
            o.insert(
                "frameInterpolationModel".into(),
                Value::String(self.frame_interpolation_model.clone()),
            );
        }
        if !self.auto_update_check {
            o.insert("autoUpdateCheck".into(), Value::Bool(false));
        }
        if !self.media_station_proxy_mode.is_empty() {
            o.insert(
                "mediaStationProxyMode".into(),
                Value::String(self.media_station_proxy_mode.clone()),
            );
        }
        if !self.update_download_sources.is_empty() {
            o.insert(
                "updateDownloadSources".into(),
                Value::String(self.update_download_sources.clone()),
            );
        }
        if !self.update_download_source_mode.is_empty() {
            o.insert(
                "updateDownloadSourceMode".into(),
                Value::String(self.update_download_source_mode.clone()),
            );
        }
        if !self.cached_update_download_sources.is_empty()
            && self.cached_update_download_sources_expires_at > 0
        {
            o.insert(
                "cachedUpdateDownloadSources".into(),
                Value::String(self.cached_update_download_sources.clone()),
            );
            o.insert(
                "cachedUpdateDownloadSourcesExpiresAt".into(),
                Value::from(self.cached_update_download_sources_expires_at),
            );
        }
        Value::Object(o)
    }

    fn cli_json(&self, hwdec_opts: &[String]) -> String {
        let mut o = Map::new();
        if !self.hwdec.is_empty() {
            o.insert("hwdec".into(), Value::String(self.hwdec.clone()));
        }
        if !self.audio_passthrough.is_empty() {
            o.insert(
                "audioPassthrough".into(),
                Value::String(self.audio_passthrough.clone()),
            );
        }
        if self.audio_exclusive {
            o.insert("audioExclusive".into(), Value::Bool(true));
        }
        if !self.audio_channels.is_empty() {
            o.insert(
                "audioChannels".into(),
                Value::String(self.audio_channels.clone()),
            );
        }
        if self.disable_gpu_compositing {
            o.insert("disableGpuCompositing".into(), Value::Bool(true));
        }
        if !self.transparent_titlebar {
            o.insert("transparentTitlebar".into(), Value::Bool(false));
        }
        if !self.log_level.is_empty() {
            o.insert("logLevel".into(), Value::String(self.log_level.clone()));
        }
        o.insert(
            "forceTranscoding".into(),
            Value::Bool(self.force_transcoding),
        );
        // windowDecorations is absent: resolving its effective value needs the
        // Platform default, unavailable in the CEF renderer where cli_json runs.
        o.insert("hideScrollbar".into(), Value::Bool(self.hide_scrollbar));
        if !self.device_name.is_empty() {
            o.insert("deviceName".into(), Value::String(self.device_name.clone()));
        }
        o.insert(
            "deviceNameDefault".into(),
            Value::String(default_device_name()),
        );
        o.insert(
            "autoUpdateCheck".into(),
            Value::Bool(self.auto_update_check),
        );
        o.insert(
            "mediaStationProxyMode".into(),
            Value::String(if self.media_station_proxy_mode.is_empty() {
                "direct".to_string()
            } else {
                self.media_station_proxy_mode.clone()
            }),
        );
        o.insert(
            "updateDownloadSourceMode".into(),
            Value::String(if self.update_download_source_mode.is_empty() {
                "server".to_string()
            } else {
                self.update_download_source_mode.clone()
            }),
        );
        o.insert(
            "updateDownloadSources".into(),
            Value::String(self.update_download_sources.clone()),
        );
        let opts: Vec<Value> = hwdec_opts
            .iter()
            .map(|s| Value::String(s.clone()))
            .collect();
        o.insert("hwdecOptions".into(), Value::Array(opts));
        serde_json::to_string(&Value::Object(o)).unwrap_or_default()
    }
}

struct State {
    data: SettingsData,
    path: PathBuf,
}

fn state() -> &'static Mutex<State> {
    STATE.get_or_init(|| {
        Mutex::new(State {
            data: SettingsData::default(),
            path: PathBuf::new(),
        })
    })
}

static STATE: OnceLock<Mutex<State>> = OnceLock::new();
static SAVE_LOCK: Mutex<()> = Mutex::new(());

// Single persistent background save worker. save_async() coalesces into
// Pending::data (only the newest snapshot survives); the worker wakes on the
// condvar, writes the latest snapshot, then sleeps. Shutdown drains any queued
// write and joins the thread so nothing is lost at exit.
struct Pending {
    data: Option<SettingsData>,
    path: PathBuf,
    stop: bool,
    started: bool,
}

struct SaveWorker {
    pending: Mutex<Pending>,
    cv: Condvar,
    handle: Mutex<Option<JoinHandle<()>>>,
}

static SAVE_WORKER: OnceLock<SaveWorker> = OnceLock::new();

fn save_worker() -> &'static SaveWorker {
    SAVE_WORKER.get_or_init(|| SaveWorker {
        pending: Mutex::new(Pending {
            data: None,
            path: PathBuf::new(),
            stop: false,
            started: false,
        }),
        cv: Condvar::new(),
        handle: Mutex::new(None),
    })
}

fn save_worker_loop(w: &'static SaveWorker) {
    loop {
        let (data, path) = {
            let mut p = w.pending.lock();
            while p.data.is_none() && !p.stop {
                w.cv.wait(&mut p);
            }
            match p.data.take() {
                Some(d) => (d, p.path.clone()),
                None => return, // stop with nothing pending — drained
            }
        };
        save_data(&path, &data);
    }
}

fn save_data(path: &Path, data: &SettingsData) -> bool {
    let v = data.to_json();
    let Ok(mut text) = serde_json::to_string_pretty(&v) else {
        return false;
    };
    text.push('\n');
    let _guard = SAVE_LOCK.lock();
    jfn_paths::write_atomic(path, text.as_bytes()).is_ok()
}

// =====================================================================
// Public Rust API
// =====================================================================

/// Initialize the settings store with the on-disk path. Idempotent: only the
/// first call sets the path; subsequent calls are ignored.
pub fn settings_init(path: &Path) {
    let mut st = state().lock();
    if st.path.as_os_str().is_empty() {
        st.path = path.to_path_buf();
    }
}

/// Load settings from the configured path. Missing keys keep their defaults.
/// Returns false if the file is missing or contains invalid JSON.
pub fn settings_load() -> bool {
    let mut st = state().lock();
    let path = st.path.clone();
    let Ok(contents) = fs::read_to_string(&path) else {
        return false;
    };
    let Ok(v) = serde_json::from_str::<Value>(&contents) else {
        return false;
    };
    if !v.is_object() {
        return false;
    }
    st.data.overlay_json(&v);
    true
}

/// Serialize current state and atomically write to the configured path.
pub fn settings_save() -> bool {
    let (path, snap) = {
        let st = state().lock();
        (st.path.clone(), st.data.clone())
    };
    save_data(&path, &snap)
}

/// Snapshot current state and hand it to the background save worker. Repeated
/// calls coalesce: only the most recent snapshot is written. The worker is
/// started lazily on the first call. After [`settings_shutdown_save_worker`]
/// this becomes a no-op.
pub fn settings_save_async() {
    let (path, snap) = {
        let st = state().lock();
        (st.path.clone(), st.data.clone())
    };
    let w = save_worker();
    // Hold `handle` across the spawn so a second caller racing in between
    // `started = true` and the JoinHandle store can't observe a "started"
    // worker before the thread actually exists.
    let mut handle_guard = w.handle.lock();
    let need_spawn = {
        let mut p = w.pending.lock();
        if p.stop {
            return;
        }
        p.data = Some(snap);
        p.path = path;
        if p.started {
            false
        } else {
            p.started = true;
            true
        }
    };
    if need_spawn {
        *handle_guard = Some(thread::spawn(|| save_worker_loop(save_worker())));
    }
    drop(handle_guard);
    w.cv.notify_one();
}

/// Stop the background save worker after draining any pending write. Safe to
/// call if the worker was never started; safe to call multiple times.
pub fn settings_shutdown_save_worker() {
    let Some(w) = SAVE_WORKER.get() else {
        return;
    };
    {
        let mut p = w.pending.lock();
        if p.stop {
            return;
        }
        p.stop = true;
    }
    w.cv.notify_one();
    let handle = w.handle.lock().take();
    if let Some(h) = handle
        && let Err(e) = h.join()
    {
        eprintln!("[config] save worker panicked: {e:?}");
    }
}

macro_rules! string_accessors {
    ($getter:ident, $setter:ident, $field:ident) => {
        pub fn $getter() -> String {
            state().lock().data.$field.clone()
        }
        pub fn $setter(v: &str) {
            state().lock().data.$field = v.to_string();
        }
    };
}

macro_rules! bool_accessors {
    ($getter:ident, $setter:ident, $field:ident) => {
        pub fn $getter() -> bool {
            state().lock().data.$field
        }
        pub fn $setter(v: bool) {
            state().lock().data.$field = v;
        }
    };
}

string_accessors!(server_url, set_server_url, server_url);
string_accessors!(hwdec, set_hwdec, hwdec);
string_accessors!(audio_passthrough, set_audio_passthrough, audio_passthrough);
string_accessors!(audio_channels, set_audio_channels, audio_channels);
string_accessors!(log_level, set_log_level, log_level);

pub fn frame_interpolation_model() -> String {
    let configured = state().lock().data.frame_interpolation_model.clone();
    if configured.is_empty() {
        FRAME_INTERPOLATION_MODEL_DEFAULT.to_string()
    } else {
        configured
    }
}

pub fn set_frame_interpolation_model(model: &str) {
    if matches!(
        model,
        "rife-v4.26" | "rife-v4.26-scale0.5" | "rife-v4.25-lite"
    ) {
        state().lock().data.frame_interpolation_model =
            if model == FRAME_INTERPOLATION_MODEL_DEFAULT {
                String::new()
            } else {
                model.to_string()
            };
    }
}

pub fn device_name() -> String {
    state().lock().data.device_name.clone()
}

#[cfg(unix)]
pub fn default_device_name() -> String {
    let mut s = gethostname::gethostname().to_string_lossy().into_owned();
    s.truncate(DEVICE_NAME_MAX);
    s
}

#[cfg(windows)]
pub fn default_device_name() -> String {
    let mut s = std::env::var("COMPUTERNAME").unwrap_or_default();
    s.truncate(DEVICE_NAME_MAX);
    s
}

/// Setter for device_name. Trims and collapses whitespace, truncates to the
/// server's 64-char DeviceName column limit, and clears the override when the
/// result matches `platform_default` (so hostname changes propagate
/// automatically on the next launch).
pub fn set_device_name(raw: &str, platform_default: &str) {
    let cleaned = normalize_device_name(raw, platform_default);
    state().lock().data.device_name = cleaned;
}

bool_accessors!(audio_exclusive, set_audio_exclusive, audio_exclusive);
bool_accessors!(
    disable_gpu_compositing,
    set_disable_gpu_compositing,
    disable_gpu_compositing
);
bool_accessors!(
    transparent_titlebar,
    set_transparent_titlebar,
    transparent_titlebar
);
bool_accessors!(force_transcoding, set_force_transcoding, force_transcoding);
/// The user's explicit decoration choice, unresolved; `None` when unset.
pub fn configured_window_decorations() -> Option<WindowDecorations> {
    state().lock().data.window_decorations
}

/// Browser-process only: falls back to the installed `Platform`, which panics
/// if absent.
pub fn window_decorations_mode() -> WindowDecorations {
    let configured = state().lock().data.window_decorations;
    jfn_platform_abi::get().resolve_window_decorations(configured)
}

pub fn window_decorations() -> String {
    window_decorations_mode().as_str().to_string()
}
pub fn set_window_decorations(v: Option<&str>) {
    state().lock().data.window_decorations = v.and_then(WindowDecorations::parse);
}

/// True when the app draws its own (client-side) titlebar.
pub fn client_side_decorations() -> bool {
    window_decorations_mode() == WindowDecorations::Csd
}
pub fn titlebar_theme_color() -> bool {
    window_decorations_mode() == WindowDecorations::ServerThemed
}
bool_accessors!(hide_scrollbar, set_hide_scrollbar, hide_scrollbar);
bool_accessors!(auto_update_check, set_auto_update_check, auto_update_check);

pub fn media_station_proxy_mode() -> String {
    let configured = state().lock().data.media_station_proxy_mode.clone();
    if configured.is_empty() {
        "direct".to_string()
    } else {
        configured
    }
}

pub fn update_download_source_mode() -> String {
    let configured = state().lock().data.update_download_source_mode.clone();
    if configured.is_empty() {
        "server".to_string()
    } else {
        configured
    }
}

pub fn set_update_download_source_mode(mode: &str) -> bool {
    let value = match mode {
        "server" => String::new(),
        "custom" | "builtin" => mode.to_string(),
        _ => return false,
    };
    state().lock().data.update_download_source_mode = value;
    true
}

pub fn update_download_sources() -> String {
    state().lock().data.update_download_sources.clone()
}

pub fn cached_update_download_sources() -> (String, u64) {
    let state = state().lock();
    let data = &state.data;
    (
        data.cached_update_download_sources.clone(),
        data.cached_update_download_sources_expires_at,
    )
}

pub fn set_cached_update_download_sources(raw: &str, expires_at: u64) -> bool {
    let Some(normalized) = normalize_update_download_sources(raw) else {
        return false;
    };
    if normalized.is_empty() || expires_at == 0 {
        return false;
    }
    let mut state = state().lock();
    state.data.cached_update_download_sources = normalized;
    state.data.cached_update_download_sources_expires_at = expires_at;
    true
}

pub fn clear_cached_update_download_sources() -> bool {
    let mut state = state().lock();
    if state.data.cached_update_download_sources.is_empty()
        && state.data.cached_update_download_sources_expires_at == 0
    {
        return false;
    }
    state.data.cached_update_download_sources.clear();
    state.data.cached_update_download_sources_expires_at = 0;
    true
}

/// Stores one source per line. `direct` is a valid explicit source and means
/// GitHub without a download proxy. Empty lines are ignored and duplicate
/// entries are collapsed.
pub fn set_update_download_sources(raw: &str) -> bool {
    let Some(normalized) = normalize_update_download_sources(raw) else {
        return false;
    };
    if normalized.is_empty() {
        return false;
    }
    state().lock().data.update_download_sources = normalized;
    true
}

fn normalize_update_download_sources(raw: &str) -> Option<String> {
    let mut values = Vec::new();
    for value in raw.lines().map(str::trim).filter(|value| !value.is_empty()) {
        if value != "direct" && !valid_update_download_source(value) {
            return None;
        }
        if !values.iter().any(|existing| existing == value) {
            values.push(value.to_string());
        }
    }
    if values.len() > MAX_UPDATE_DOWNLOAD_SOURCES {
        return None;
    }
    Some(values.join("\n"))
}

fn valid_update_download_source(value: &str) -> bool {
    if !value.ends_with('/') {
        return false;
    }
    let Ok(url) = Url::parse(value) else {
        return false;
    };
    url.scheme() == "https"
        && url.host_str().is_some()
        && url.username().is_empty()
        && url.password().is_none()
        && url.port().is_none()
        && url.query().is_none()
        && url.fragment().is_none()
}

/// Returns false without changing state when the caller supplies a mode outside
/// the two explicit connection modes accepted by the MediaStation runtime.
pub fn set_media_station_proxy_mode(mode: &str) -> bool {
    let value = match mode {
        "direct" => String::new(),
        "system" => "system".to_string(),
        _ => return false,
    };
    state().lock().data.media_station_proxy_mode = value;
    true
}

pub fn window_geometry() -> JfnWindowGeometry {
    state().lock().data.window
}

pub fn set_window_geometry(g: JfnWindowGeometry) {
    state().lock().data.window = g;
}

pub fn cli_json(hwdec_opts: &[&str]) -> String {
    let snap = state().lock().data.clone();
    let opts: Vec<String> = hwdec_opts.iter().map(|s| (*s).to_string()).collect();
    snap.cli_json(&opts)
}

fn normalize_device_name(raw: &str, platform_default: &str) -> String {
    // Server's auth header parser preserves whitespace verbatim, so " foo "
    // would round-trip into the Devices table.
    let mut trimmed = String::with_capacity(raw.len());
    let mut in_space = true;
    for c in raw.chars() {
        let ws = matches!(c, ' ' | '\t' | '\r' | '\n' | '\u{0b}' | '\u{0c}');
        if ws {
            if !in_space {
                trimmed.push(' ');
            }
            in_space = true;
        } else {
            trimmed.push(c);
            in_space = false;
        }
    }
    if trimmed.ends_with(' ') {
        trimmed.pop();
    }
    if trimmed.len() > DEVICE_NAME_MAX {
        trimmed.truncate(DEVICE_NAME_MAX);
    }
    if trimmed == platform_default {
        trimmed.clear();
    }
    trimmed
}

#[cfg(test)]
mod tests {
    use super::{
        HWDEC_DEFAULT, SettingsData, normalize_device_name, normalize_update_download_sources,
    };
    use serde_json::{Value, json};

    const PLATFORM: &str = "platform-host";

    #[test]
    fn trims_leading_and_trailing_whitespace() {
        assert_eq!(normalize_device_name("  foo  ", PLATFORM), "foo");
        assert_eq!(normalize_device_name("\t\nfoo\r\n", PLATFORM), "foo");
    }

    #[test]
    fn collapses_internal_whitespace_runs() {
        assert_eq!(normalize_device_name("foo  bar", PLATFORM), "foo bar");
        assert_eq!(normalize_device_name("foo\t\tbar", PLATFORM), "foo bar");
        assert_eq!(
            normalize_device_name("foo \t\nbar   baz", PLATFORM),
            "foo bar baz"
        );
    }

    #[test]
    fn whitespace_only_is_empty() {
        assert_eq!(normalize_device_name("   \t\n  ", PLATFORM), "");
    }

    #[test]
    fn preserves_single_internal_spaces() {
        assert_eq!(
            normalize_device_name("Andrew's MacBook Pro", PLATFORM),
            "Andrew's MacBook Pro"
        );
    }

    #[test]
    fn clamps_to_64_chars() {
        let long_name = "x".repeat(100);
        assert_eq!(normalize_device_name(&long_name, PLATFORM), "x".repeat(64));
    }

    #[test]
    fn clamps_after_whitespace_normalization() {
        let padded = format!("  {}  ", "x".repeat(70));
        assert_eq!(normalize_device_name(&padded, PLATFORM).len(), 64);
    }

    #[test]
    fn clears_override_when_value_equals_platform_default() {
        assert_eq!(normalize_device_name(PLATFORM, PLATFORM), "");
    }

    #[test]
    fn clears_override_when_whitespace_padded_default() {
        let padded = format!("  {}  ", PLATFORM);
        assert_eq!(normalize_device_name(&padded, PLATFORM), "");
    }

    #[test]
    fn omits_platform_default_hwdec_from_settings() {
        let settings = SettingsData {
            hwdec: HWDEC_DEFAULT.to_string(),
            ..SettingsData::default()
        };

        assert!(settings.to_json().get("hwdec").is_none());
    }

    #[test]
    fn persists_explicit_non_default_hwdec() {
        let explicit = if HWDEC_DEFAULT == "no" { "auto" } else { "no" };
        let settings = SettingsData {
            hwdec: explicit.to_string(),
            ..SettingsData::default()
        };

        assert_eq!(
            settings.to_json().get("hwdec").and_then(|v| v.as_str()),
            Some(explicit)
        );
    }

    #[test]
    fn legacy_frame_interpolation_settings_are_not_persisted() {
        let mut settings = SettingsData::default();
        settings.overlay_json(&json!({
            "frameInterpolationMode": "2x",
            "frameInterpolationMediaModes": { "movie-a": "2x" }
        }));

        let saved = settings.to_json();
        assert!(saved.get("frameInterpolationMode").is_none());
        assert!(saved.get("frameInterpolationMediaModes").is_none());
    }

    #[test]
    fn frame_interpolation_model_persists_only_an_explicit_supported_choice() {
        let mut settings = SettingsData::default();
        settings.overlay_json(&json!({
            "frameInterpolationModel": "rife-v4.25-lite"
        }));
        assert_eq!(
            settings
                .to_json()
                .get("frameInterpolationModel")
                .and_then(|value| value.as_str()),
            Some("rife-v4.25-lite")
        );

        settings.overlay_json(&json!({
            "frameInterpolationModel": "rife-v4.26-scale0.5"
        }));
        assert_eq!(
            settings
                .to_json()
                .get("frameInterpolationModel")
                .and_then(|value| value.as_str()),
            Some("rife-v4.26-scale0.5")
        );

        settings.overlay_json(&json!({
            "frameInterpolationModel": "rife-v4.26"
        }));
        assert!(settings.to_json().get("frameInterpolationModel").is_none());

        settings.overlay_json(&json!({
            "frameInterpolationModel": "rife-auto"
        }));
        assert!(settings.to_json().get("frameInterpolationModel").is_none());
    }

    #[test]
    fn automatic_update_check_defaults_on_and_persists_only_when_disabled() {
        let mut settings = SettingsData::default();
        assert_eq!(settings.to_json().get("autoUpdateCheck"), None);

        settings.overlay_json(&json!({ "autoUpdateCheck": false }));
        assert_eq!(
            settings.to_json().get("autoUpdateCheck"),
            Some(&json!(false))
        );

        settings.overlay_json(&json!({ "autoUpdateCheck": true }));
        assert_eq!(settings.to_json().get("autoUpdateCheck"), None);
    }

    #[test]
    fn media_station_proxy_mode_defaults_to_direct_and_persists_only_for_system() {
        let mut settings = SettingsData::default();
        assert!(settings.to_json().get("mediaStationProxyMode").is_none());

        settings.overlay_json(&json!({ "mediaStationProxyMode": "system" }));
        assert_eq!(
            settings
                .to_json()
                .get("mediaStationProxyMode")
                .and_then(|value| value.as_str()),
            Some("system")
        );

        settings.overlay_json(&json!({ "mediaStationProxyMode": "direct" }));
        assert!(settings.to_json().get("mediaStationProxyMode").is_none());

        settings.overlay_json(&json!({ "mediaStationProxyMode": "invalid" }));
        assert!(settings.to_json().get("mediaStationProxyMode").is_none());
    }

    #[test]
    fn update_download_sources_normalize_and_limit_entries() {
        assert_eq!(
            normalize_update_download_sources(
                " https://one.example/\nhttps://one.example/\ndirect\n"
            ),
            Some("https://one.example/\ndirect".to_string())
        );
        assert!(normalize_update_download_sources("http://one.example/").is_none());
        assert!(normalize_update_download_sources("https://one.example").is_none());
        assert!(normalize_update_download_sources("https://one.example/path").is_none());
        assert!(
            normalize_update_download_sources(
                &(0..9)
                    .map(|index| format!("https://{index}.example/"))
                    .collect::<Vec<_>>()
                    .join("\n")
            )
            .is_none()
        );
    }

    #[test]
    fn update_download_sources_default_is_not_persisted_as_custom() {
        let settings = SettingsData::default();
        let cli: Value = serde_json::from_str(&settings.cli_json(&[])).unwrap();
        assert_eq!(cli["updateDownloadSourceMode"], "server");
        assert_eq!(cli["updateDownloadSources"], "");
        assert!(settings.to_json().get("updateDownloadSources").is_none());
    }
}
