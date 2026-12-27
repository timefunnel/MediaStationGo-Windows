use base64::Engine as _;
use cef::{ImplListValue, ListValue, sys};
use jfn_danmaku::DanmakuStyle;
use jfn_frame_interpolation::{
    InterpolationMode, InterpolationModel, InterpolationPlan, PlanRequest, prepare_plan,
};
use jfn_mediastation::{
    ApiError, DeliveryMode, ExternalSubtitleDownload, HeaderEncodingError, MediaCard, MediaDetail,
    MediaHome, MediaImageRef, MediaImageType, MediaPage, MediaSourceOption, MediaStationApiClient,
    MediaStationClientProfile, MediaStationConnectionProfile, MediaStationProxyMode,
    MediaStationSession, PlaybackPreferencePersistence, PlaybackSession, PlaybackSessionError,
    PlaybackSessionResolver, PlaybackSource, PlaybackTrackPlan, PlaybackTrackPreference,
    PlaybackTrackPreferenceState, PlaybackTrackPreferenceUpdate, SessionExpirySource,
    SubtitleTrack, UreqTransport, VideoStream, build_playback_track_plan,
    chinese_subtitle_preference_rank, fetch_local_danmaku,
};
use jfn_mpv::api::{
    JfnMpvLoadOptions, LoadError, jfn_mpv_free_string, jfn_mpv_get_property_double,
    jfn_mpv_get_property_int, jfn_mpv_get_property_node, jfn_mpv_get_property_string,
    jfn_mpv_set_audio_track_checked, jfn_mpv_set_pending_embedded_subtitle,
    jfn_mpv_set_subtitle_track_checked, jfn_mpv_stop, jfn_mpv_sub_add_checked,
    jfn_mpv_sub_remove_current_checked,
};
use jfn_mpv::boot::jfn_mpv_handle_get;
use jfn_playback::{
    EndReason, Input as PbInput, MediaType as PbMediaType, PlaybackEvent, PlaybackEventKind,
    post as pb_post,
};
use parking_lot::{Condvar, Mutex};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::ffi::{CStr, CString};
use std::fs;
use std::io::Write as _;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::thread;
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tempfile::NamedTempFile;
use url::Url;

use crate::APP_VERSION;
use crate::client::{Inner, RendererValue, post_renderer_message};
use crate::ipc::list_string;
use crate::mediastation_cache::{
    HOME_RECOMMENDATION_TTL_MS, HomeRecommendationCache, HomeSnapshotCache, ImageDiskCache,
    SeriesDetailSnapshotCache, image_cache_key,
};
use crate::mediastation_credentials::{
    CredentialError, SavedAccount, StoredSession, WindowsCredentialStore, account_credential_id,
};

const OPERATION_LOAD: &str = "load";
const OPERATION_AUTHENTICATE: &str = "authenticate";
const OPERATION_SESSION_STATUS: &str = "session_status";
const OPERATION_LOGOUT: &str = "logout";
const OPERATION_LIST_ACCOUNTS: &str = "list_accounts";
const OPERATION_SWITCH_ACCOUNT: &str = "switch_account";
const OPERATION_DELETE_ACCOUNT: &str = "delete_account";
const OPERATION_UPDATE_ACCOUNT: &str = "update_account";
const OPERATION_SET_PROXY_MODE: &str = "set_proxy_mode";
const OPERATION_IMAGE: &str = "image";
const OPERATION_TRACKS: &str = "tracks";
const OPERATION_TRACK_SELECTION: &str = "track_selection";
const OPERATION_DANMAKU_EVENT: &str = "danmaku_event";
const MAX_REQUEST_ID_LEN: usize = 128;
const ACCOUNT_ID_LEN: usize = 64;
const MAX_MEDIA_ID_LEN: usize = 256;
const MAX_SERVER_URL_LEN: usize = 2_048;
const MAX_USERNAME_LEN: usize = 256;
const MAX_PASSWORD_LEN: usize = 4_096;
const MAX_TRACK_KEY_LEN: usize = 512;
const MAX_ACTIVE_LOAD_REQUESTS: usize = 1;
const MAX_ACTIVE_AUTH_REQUESTS: usize = 1;
const MAX_ACTIVE_CATALOG_REQUESTS: usize = 3;
const MAX_ACTIVE_IMAGE_REQUESTS: usize = 2;
const MAX_IMAGE_BYTES: usize = 4 * 1024 * 1024;
const MAX_EXTERNAL_SUBTITLE_BYTES: usize = 16 * 1024 * 1024;
const MIN_SUBTITLE_FONT_SIZE: f64 = 24.0;
const MAX_SUBTITLE_FONT_SIZE: f64 = 64.0;
const MIN_SUBTITLE_POSITION: f64 = 70.0;
const MAX_SUBTITLE_POSITION: f64 = 100.0;
const MIN_DANMAKU_FONT_SIZE: f64 = 20.0;
const MAX_DANMAKU_FONT_SIZE: f64 = 40.0;
const MIN_DANMAKU_OPACITY: f64 = 35.0;
const MAX_DANMAKU_OPACITY: f64 = 100.0;
const MIN_DANMAKU_SCROLL_SECONDS: f64 = 6.0;
const MAX_DANMAKU_SCROLL_SECONDS: f64 = 20.0;
const MIN_DANMAKU_FIXED_SECONDS: f64 = 3.0;
const MAX_DANMAKU_FIXED_SECONDS: f64 = 8.0;
const MIN_DANMAKU_DISPLAY_AREA: f64 = 30.0;
const MAX_DANMAKU_DISPLAY_AREA: f64 = 100.0;
const SUBTITLE_CACHE_DIRECTORY: &str = "mediastation-subtitles";
const HOME_CACHE_DIRECTORY: &str = "mediastation-home-v1";
const SERIES_DETAIL_CACHE_DIRECTORY: &str = "mediastation-series-details-v1";
const IMAGE_CACHE_DIRECTORY: &str = "mediastation-images-v1";
const MAX_IMAGE_CACHE_BYTES: u64 = 512 * 1024 * 1024;
const SUBTITLE_FILE_PREFIX: &str = "subtitle-";
const PROGRESS_REPORT_INTERVAL: Duration = Duration::from_secs(10);
const MAX_PENDING_REPORTS: usize = 32;

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReportKind {
    Playing,
    Progress { paused: bool },
    Stopped,
}

struct ReportJob {
    generation: u64,
    session: MediaStationSession,
    source: PlaybackSource,
    kind: ReportKind,
    position_ms: u64,
}

struct ReporterQueue {
    jobs: VecDeque<ReportJob>,
    shutting_down: bool,
}

struct ReporterShared {
    queue: Mutex<ReporterQueue>,
    wake: Condvar,
}

struct PlaybackReportDispatcher {
    shared: Arc<ReporterShared>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

#[derive(Clone, Copy, Debug)]
enum ReportQueueError {
    WorkerUnavailable,
    ShuttingDown,
    QueueFull,
}

impl ReportQueueError {
    const fn code(self) -> &'static str {
        match self {
            Self::WorkerUnavailable => "worker_unavailable",
            Self::ShuttingDown => "shutting_down",
            Self::QueueFull => "queue_full",
        }
    }
}

impl PlaybackReportDispatcher {
    fn new(api: MediaStationApiClient) -> Self {
        let shared = Arc::new(ReporterShared {
            queue: Mutex::new(ReporterQueue {
                jobs: VecDeque::new(),
                shutting_down: false,
            }),
            wake: Condvar::new(),
        });
        let worker_shared = Arc::clone(&shared);
        let worker = match thread::Builder::new()
            .name("mediastation-reporting".to_string())
            .spawn(move || playback_report_worker(api, worker_shared))
        {
            Ok(worker) => Some(worker),
            Err(error) => {
                log_error(&format!(
                    "MediaStation playback reporting worker failed to start: kind={}",
                    error.kind()
                ));
                None
            }
        };
        Self {
            shared,
            worker: Mutex::new(worker),
        }
    }

    fn is_available(&self) -> bool {
        self.worker
            .lock()
            .as_ref()
            .is_some_and(|worker| !worker.is_finished())
    }

    fn enqueue(&self, job: ReportJob) -> Result<(), ReportQueueError> {
        if !self.is_available() {
            return Err(ReportQueueError::WorkerUnavailable);
        }
        let mut queue = self.shared.queue.lock();
        if queue.shutting_down {
            return Err(ReportQueueError::ShuttingDown);
        }
        if matches!(job.kind, ReportKind::Progress { .. })
            && let Some(pending) = queue.jobs.iter_mut().find(|pending| {
                pending.generation == job.generation
                    && matches!(pending.kind, ReportKind::Progress { .. })
            })
        {
            *pending = job;
            self.shared.wake.notify_one();
            return Ok(());
        }
        if queue.jobs.len() >= MAX_PENDING_REPORTS {
            if matches!(job.kind, ReportKind::Playing | ReportKind::Stopped)
                && let Some(index) = queue
                    .jobs
                    .iter()
                    .position(|pending| matches!(pending.kind, ReportKind::Progress { .. }))
            {
                queue.jobs.remove(index);
            } else {
                return Err(ReportQueueError::QueueFull);
            }
        }
        if queue.jobs.len() >= MAX_PENDING_REPORTS {
            return Err(ReportQueueError::QueueFull);
        }
        queue.jobs.push_back(job);
        self.shared.wake.notify_one();
        Ok(())
    }

    fn shutdown(&self) {
        {
            let mut queue = self.shared.queue.lock();
            queue.shutting_down = true;
            self.shared.wake.notify_all();
        }
        let worker = self.worker.lock().take();
        if let Some(worker) = worker
            && worker.join().is_err()
        {
            log_error("MediaStation playback reporting worker terminated unexpectedly");
        }
    }
}

impl Drop for PlaybackReportDispatcher {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn playback_report_worker(api: MediaStationApiClient, shared: Arc<ReporterShared>) {
    loop {
        let job = {
            let mut queue = shared.queue.lock();
            while queue.jobs.is_empty() && !queue.shutting_down {
                shared.wake.wait(&mut queue);
            }
            if let Some(job) = queue.jobs.pop_front() {
                job
            } else if queue.shutting_down {
                return;
            } else {
                continue;
            }
        };
        let result = match job.kind {
            ReportKind::Playing => {
                api.report_playing(&job.session, &job.source, job.position_ms, false)
            }
            ReportKind::Progress { paused } => {
                api.report_progress(&job.session, &job.source, job.position_ms, paused)
            }
            ReportKind::Stopped => api.report_stopped(&job.session, &job.source, job.position_ms),
        };
        if let Err(error) = result {
            log_error(&format!(
                "MediaStation playback report failed: kind={} generation={} code={}",
                report_kind_label(job.kind),
                job.generation,
                api_error_code(&error)
            ));
        } else if matches!(job.kind, ReportKind::Stopped) {
            // The stopped position is now persisted server-side; tell the
            // renderer so it can refresh Continue Watching without guessing
            // when the async report landed.
            notify_home_stale();
        }
    }
}

fn notify_home_stale() {
    log_debug("MediaStation notifying renderer that the home catalog is stale");
    let Some(layer) = crate::business_web::active_web_layer() else {
        log_error("MediaStation home_stale notify skipped: no active web layer");
        return;
    };
    dispatch_response(
        &layer,
        "",
        "playback_event",
        true,
        json!({ "kind": "home_stale" }),
    );
}

const fn report_kind_label(kind: ReportKind) -> &'static str {
    match kind {
        ReportKind::Playing => "playing",
        ReportKind::Progress { paused: true } => "progress_paused",
        ReportKind::Progress { paused: false } => "progress_playing",
        ReportKind::Stopped => "stopped",
    }
}

fn dispatch_playback_event(event: &PlaybackEvent) {
    let Some(layer) = crate::business_web::active_web_layer() else {
        return;
    };
    dispatch_response(
        &layer,
        "",
        "playback_event",
        true,
        playback_event_payload(event),
    );
}

fn playback_event_payload(event: &PlaybackEvent) -> Value {
    let kind = playback_event_kind_label(event.kind);
    let error_code = (event.kind == PlaybackEventKind::Error
        && matches!(
            event.error_message.as_str(),
            RIFE_FILTER_INACTIVE | VIDEO_FILTER_INACTIVE
        ))
    .then_some(event.error_message.as_str());
    json!({
        "kind": kind,
        "mediaId": event.item_id,
        "errorCode": if event.stream_failure.is_some() { Some("media_stream_failed") } else { error_code },
        "httpStatus": event.stream_failure.as_ref().and_then(|failure| failure.http_status()),
        "errorMessage": event.stream_failure.as_ref().map(|failure| failure.user_message()),
        "positionMs": event.snapshot.position_us.max(0) / 1_000,
        "durationMs": event.snapshot.duration_us.max(0) / 1_000,
        "buffering": event.snapshot.buffering,
        "seeking": event.snapshot.seeking,
        "rate": event.snapshot.rate,
    })
}

const fn playback_event_kind_label(kind: PlaybackEventKind) -> &'static str {
    match kind {
        PlaybackEventKind::Started => "started",
        PlaybackEventKind::Paused => "paused",
        PlaybackEventKind::Finished => "finished",
        PlaybackEventKind::Canceled => "canceled",
        PlaybackEventKind::Error => "error",
        PlaybackEventKind::SeekingChanged => "seeking",
        PlaybackEventKind::BufferingChanged => "buffering",
        PlaybackEventKind::MediaTypeChanged => "media_type",
        PlaybackEventKind::TrackLoaded => "track_loaded",
        PlaybackEventKind::PositionChanged => "position",
        PlaybackEventKind::DurationChanged => "duration",
        PlaybackEventKind::RateChanged => "rate",
        PlaybackEventKind::FullscreenChanged => "fullscreen",
        PlaybackEventKind::BufferedRangesChanged => "buffered",
        PlaybackEventKind::DisplayHzChanged => "display_hz",
        PlaybackEventKind::MetadataChanged => "metadata",
        PlaybackEventKind::ArtworkChanged => "artwork",
        PlaybackEventKind::QueueCapsChanged => "queue",
        PlaybackEventKind::Seeked => "seeked",
    }
}

fn interpolation_filter_failed(
    filter_seen: &mut bool,
    missing_filter_samples: &mut u8,
    status: Option<&str>,
) -> bool {
    match status {
        Some("initializing" | "active") => {
            *filter_seen = true;
            *missing_filter_samples = 0;
            false
        }
        Some(_) => true,
        None if *filter_seen => true,
        None => {
            *missing_filter_samples = (*missing_filter_samples).saturating_add(1);
            *missing_filter_samples >= RIFE_FILTER_MISSING_SAMPLE_LIMIT
        }
    }
}

struct ActivePlaybackReport {
    generation: u64,
    session: MediaStationSession,
    source: PlaybackSource,
    preference: PlaybackTrackPreference,
    preference_persistence: PlaybackPreferencePersistence,
    preference_scope_id: String,
    /// Incremented whenever the user explicitly saves a track preference, so
    /// the first-frame reconcile worker can tell whether the user changed the
    /// tracks after playback loaded and must not override that choice.
    preference_revision: u64,
    runtime_tracks_reconciled: bool,
    started: bool,
    paused: bool,
    last_position_ms: u64,
    last_report_at: Option<Instant>,
}

struct ActiveDanmaku {
    generation: u64,
    media_id: String,
    media_source_id: Option<String>,
    play_session_id: Option<String>,
    context: Value,
}

impl ActiveDanmaku {
    fn matches(&self, snapshot: &SessionSnapshot, source: &PlaybackSource) -> bool {
        self.generation == snapshot.generation
            && self.media_id == source.media_id
            && self.media_source_id == source.media_source_id
            && self.play_session_id == source.play_session_id
    }

    fn new(snapshot: &SessionSnapshot, source: &PlaybackSource, context: Value) -> Self {
        Self {
            generation: snapshot.generation,
            media_id: source.media_id.clone(),
            media_source_id: source.media_source_id.clone(),
            play_session_id: source.play_session_id.clone(),
            context,
        }
    }
}

struct RuntimeTrackReconcile {
    snapshot: SessionSnapshot,
    source: PlaybackSource,
    preference: PlaybackTrackPreference,
    preference_persistence: PlaybackPreferencePersistence,
    preference_scope_id: String,
    /// Track preference revision captured when the session started. The
    /// reconcile worker skips overriding the runtime tracks if this is stale,
    /// meaning the user changed the selection after playback loaded.
    preference_revision: u64,
}

struct PreparedExternalSubtitle {
    _file: NamedTempFile,
    path: CString,
    byte_count: usize,
    redirect_count: usize,
    target_host: String,
}

struct RuntimeState {
    session: Option<MediaStationSession>,
    session_profile: Option<SessionProfile>,
    generation: u64,
    active_request_ids: HashSet<String>,
    active_auth_request_ids: HashSet<String>,
    active_catalog_request_ids: HashSet<String>,
    active_image_request_ids: HashSet<String>,
    active_subtitle: Option<PreparedExternalSubtitle>,
    active_interpolation: Option<ActiveInterpolation>,
    active_enhancements: Vec<ActiveEnhancement>,
    active_report: Option<ActivePlaybackReport>,
    active_danmaku: Option<ActiveDanmaku>,
    active_stream_session: Option<u64>,
    startup_timing: Option<PlaybackStartupTiming>,
}

struct PlaybackStartupTiming {
    load_started: Instant,
    native_started: Instant,
    preloaded: Option<Instant>,
    file_loaded: Option<Instant>,
}

struct ActiveInterpolation {
    media_id: String,
    plan: InterpolationPlan,
    filter_seen: bool,
    missing_filter_samples: u8,
}

struct ActiveEnhancement {
    label: &'static str,
    seen: bool,
    missing: u8,
}
const VIDEO_FILTER_PROPERTIES: [(&str, &CStr); 3] = [
    ("enhance_nr", c"vf-metadata/enhance_nr/status"),
    ("enhance_vfg", c"vf-metadata/enhance_vfg/status"),
    ("enhance_vsr", c"vf-metadata/enhance_vsr/status"),
];
fn query_enhancement_status(
    query: impl Fn(&CStr) -> Option<String>,
) -> [(&'static str, Option<String>); 3] {
    VIDEO_FILTER_PROPERTIES.map(|(label, property)| (label, query(property)))
}
const VIDEO_FILTER_INACTIVE: &str = "video_enhancement_filter_inactive";
const RIFE_FILTER_INACTIVE: &str = "frame_interpolation_filter_inactive";
const RIFE_FILTER_MISSING_SAMPLE_LIMIT: u8 = 3;

#[derive(Clone)]
struct SessionProfile {
    user_name: String,
    persisted: bool,
}

struct MediaStationRuntime {
    api: MediaStationApiClient,
    danmaku_generation: AtomicU64,
    resolver: PlaybackSessionResolver<UreqTransport>,
    user_agent: String,
    reporter: PlaybackReportDispatcher,
    home_cache: HomeSnapshotCache,
    recommendation_cache: Mutex<HomeRecommendationCache>,
    recommendation_refresh: Mutex<()>,
    // Serialize renewals and remember a rejected login for this session.
    login_refresh: Mutex<Option<(u64, LoadFailure)>>,
    series_detail_cache: Mutex<SeriesDetailSnapshotCache>,
    image_cache: Mutex<ImageDiskCache>,
    state: Mutex<RuntimeState>,
}

#[derive(Clone)]
struct SessionSnapshot {
    session: MediaStationSession,
    generation: u64,
}

struct NativeLoadRequest<'a> {
    load_started: Instant,
    snapshot: &'a SessionSnapshot,
    source: &'a PlaybackSource,
    preference: &'a PlaybackTrackPreference,
    preference_persistence: PlaybackPreferencePersistence,
    preference_scope_id: &'a str,
    media_id: &'a str,
    start_ms: u64,
    url: &'a CString,
    options: &'a JfnMpvLoadOptions,
    initial_head: Arc<[u8]>,
    http_stream: Option<jfn_mpv::stream_cb::PreparedHttpStream>,
    subtitle: Option<PreparedExternalSubtitle>,
    interpolation: Option<InterpolationPlan>,
    enhancement: jfn_frame_interpolation::enhancement::Selection,
}

enum TrackSelection {
    Audio {
        mpv_track: i64,
        key: String,
    },
    SubtitleOff,
    SubtitleEmbedded {
        mpv_track: i64,
        key: String,
    },
    SubtitleExternal {
        subtitle: PreparedExternalSubtitle,
        key: String,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RuntimeTrackKind {
    Audio,
    Subtitle,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct RuntimeTrack {
    kind: RuntimeTrackKind,
    key: String,
    /// Identity from the same mpv track, retained when server metadata supplies
    /// the public key so an earlier runtime-only preference still matches.
    runtime_key: Option<String>,
    mpv_id: Option<i64>,
    codec: Option<String>,
    language: Option<String>,
    label: Option<String>,
    channel_count: Option<u64>,
    selected: bool,
    external: bool,
    is_default: bool,
    is_forced: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct RuntimeTrackCatalog {
    audio: Vec<RuntimeTrack>,
    subtitles: Vec<RuntimeTrack>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct MpvRuntimeTrack {
    kind: RuntimeTrackKind,
    id: i64,
    source_id: Option<i64>,
    ff_index: Option<i64>,
    codec: Option<String>,
    language: Option<String>,
    title: Option<String>,
    channel_count: Option<u32>,
    sample_rate: Option<u32>,
    selected: bool,
    external: bool,
    is_default: bool,
    is_forced: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
struct RuntimeMediaMetadata {
    container: Option<String>,
    video: Option<VideoStream>,
}

struct RequestGuard {
    runtime: Arc<MediaStationRuntime>,
    request_id: String,
}

struct AuthRequestGuard {
    runtime: Arc<MediaStationRuntime>,
    request_id: String,
    generation: u64,
}

struct CatalogRequestGuard {
    runtime: Arc<MediaStationRuntime>,
    request_id: String,
}

struct ImageRequestGuard {
    runtime: Arc<MediaStationRuntime>,
    request_id: String,
}

impl Drop for RequestGuard {
    fn drop(&mut self) {
        self.runtime
            .state
            .lock()
            .active_request_ids
            .remove(&self.request_id);
    }
}

impl Drop for AuthRequestGuard {
    fn drop(&mut self) {
        self.runtime
            .state
            .lock()
            .active_auth_request_ids
            .remove(&self.request_id);
    }
}

impl Drop for CatalogRequestGuard {
    fn drop(&mut self) {
        self.runtime
            .state
            .lock()
            .active_catalog_request_ids
            .remove(&self.request_id);
    }
}

impl Drop for ImageRequestGuard {
    fn drop(&mut self) {
        self.runtime
            .state
            .lock()
            .active_image_request_ids
            .remove(&self.request_id);
    }
}

#[derive(Clone, Debug)]
struct LoadFailure {
    code: &'static str,
    message: std::borrow::Cow<'static, str>,
}

impl LoadFailure {
    const fn new(code: &'static str, message: &'static str) -> Self {
        Self {
            code,
            message: std::borrow::Cow::Borrowed(message),
        }
    }

    fn dynamic(code: &'static str, message: String) -> Self {
        Self {
            code,
            message: std::borrow::Cow::Owned(message),
        }
    }

    fn payload(&self) -> Value {
        json!({
            "code": self.code,
            "message": self.message,
        })
    }
}

impl MediaStationRuntime {
    fn new() -> Result<Self, ApiError> {
        let user_agent = format!("MediaStationGoWindows/{APP_VERSION}");
        let api = MediaStationApiClient::new(user_agent.clone())?;
        let reporter = PlaybackReportDispatcher::new(api.clone());
        let cache_root = jfn_paths::cache_dir();
        Ok(Self {
            api,
            danmaku_generation: AtomicU64::new(0),
            resolver: PlaybackSessionResolver::new(UreqTransport::new()),
            user_agent,
            reporter,
            home_cache: HomeSnapshotCache::new(cache_root.join(HOME_CACHE_DIRECTORY)),
            recommendation_cache: Mutex::new(HomeRecommendationCache::new(
                cache_root.join("mediastation-recommendations-v1"),
            )),
            recommendation_refresh: Mutex::new(()),
            login_refresh: Mutex::new(None),
            series_detail_cache: Mutex::new(SeriesDetailSnapshotCache::new(
                cache_root.join(SERIES_DETAIL_CACHE_DIRECTORY),
            )),
            image_cache: Mutex::new(ImageDiskCache::new(
                cache_root.join(IMAGE_CACHE_DIRECTORY),
                MAX_IMAGE_CACHE_BYTES,
            )),
            state: Mutex::new(RuntimeState {
                session: None,
                session_profile: None,
                generation: 0,
                active_request_ids: HashSet::new(),
                active_auth_request_ids: HashSet::new(),
                active_catalog_request_ids: HashSet::new(),
                active_image_request_ids: HashSet::new(),
                active_subtitle: None,
                active_interpolation: None,
                active_enhancements: Vec::new(),
                active_report: None,
                active_danmaku: None,
                active_stream_session: None,
                startup_timing: None,
            }),
        })
    }

    fn configure_session(&self, session: MediaStationSession) -> u64 {
        let user_name = session.user_id.clone();
        self.configure_session_profile(session, user_name, false)
    }

    fn configure_session_profile(
        &self,
        session: MediaStationSession,
        user_name: String,
        persisted: bool,
    ) -> u64 {
        let mut session = session;
        session.connection.proxy = configured_proxy_mode();
        let (generation, stopped) = {
            let mut state = self.state.lock();
            let stopped = if state.session.as_ref() != Some(&session) {
                let stopped = take_stopped_report(&mut state);
                state.generation = state.generation.wrapping_add(1);
                state.session = Some(session);
                state.active_subtitle = None;
                state.active_interpolation = None;
                state.active_enhancements.clear();
                stopped
            } else {
                None
            };
            state.session_profile = Some(SessionProfile {
                user_name,
                persisted,
            });
            (state.generation, stopped)
        };
        self.enqueue_report(stopped);
        generation
    }

    fn clear_session(&self) -> u64 {
        let (generation, stopped) = {
            let mut state = self.state.lock();
            let stopped = take_stopped_report(&mut state);
            state.generation = state.generation.wrapping_add(1);
            state.session = None;
            state.session_profile = None;
            state.active_subtitle = None;
            state.active_interpolation = None;
            state.active_enhancements.clear();
            (state.generation, stopped)
        };
        self.enqueue_report(stopped);
        generation
    }

    fn release_playback_resources(&self) {
        let mut state = self.state.lock();
        state.active_subtitle = None;
        state.active_interpolation = None;
        state.active_enhancements.clear();
    }

    fn handle_playback_event(self: &Arc<Self>, event: &PlaybackEvent) {
        if let Some(failure) = &event.stream_failure {
            // Serialize stop with load_if_current: an old failure must not stop
            // a newer load, including a replay of the same cached link.
            let mut state = self.state.lock();
            if state.active_stream_session != Some(failure.session_id) {
                return;
            }
            if let Err(error) = jfn_mpv::api::jfn_mpv_stop_checked() {
                log_error(&format!(
                    "MediaStation failed stream stop rejected: mpv_code={}",
                    error.code
                ));
            }
            state.active_stream_session = None;
        }
        if !matches!(
            event.kind,
            PlaybackEventKind::PositionChanged
                | PlaybackEventKind::DurationChanged
                | PlaybackEventKind::BufferedRangesChanged
                | PlaybackEventKind::RateChanged
        ) {
            log_debug(&format!(
                "MediaStation playback event: kind={} phase={:?} media={:?} buffering={} seeking={}",
                playback_event_kind_label(event.kind),
                event.snapshot.phase,
                event.snapshot.media_type,
                event.snapshot.buffering,
                event.snapshot.seeking
            ));
        }
        let filter_status = (event.kind == PlaybackEventKind::PositionChanged)
            .then(|| mpv_property_string(c"vf-metadata/rife/status"));
        let enhancement_status = (event.kind == PlaybackEventKind::PositionChanged
            && !event.snapshot.seeking)
            .then(|| query_enhancement_status(mpv_property_string));
        let mut dispatched_event = None;
        let (jobs, reconcile) = {
            let mut state = self.state.lock();
            // Old queued events must not update the new item's progress report
            // or filter health after the native load has switched items.
            if state
                .active_report
                .as_ref()
                .is_some_and(|active| active.source.media_id != event.item_id)
            {
                return;
            }
            let filter_failed = filter_status.as_ref().is_some_and(|status| {
                state.active_interpolation.as_mut().is_some_and(|active| {
                    interpolation_filter_failed(
                        &mut active.filter_seen,
                        &mut active.missing_filter_samples,
                        status.as_deref(),
                    )
                })
            });
            let enhancement_failed = enhancement_status.as_ref().is_some_and(|statuses| {
                state.active_enhancements.iter_mut().any(|active| {
                    let status = statuses
                        .iter()
                        .find(|(label, _)| *label == active.label)
                        .and_then(|(_, status)| status.as_deref());
                    interpolation_filter_failed(&mut active.seen, &mut active.missing, status)
                })
            });
            if filter_failed || enhancement_failed {
                let mut failure = event.clone();
                failure.kind = PlaybackEventKind::Error;
                failure.error_message = if enhancement_failed {
                    VIDEO_FILTER_INACTIVE
                } else {
                    RIFE_FILTER_INACTIVE
                }
                .to_string();
                dispatched_event = Some(failure);
            }
            let effective_event = dispatched_event.as_ref().unwrap_or(event);
            if effective_event.kind == PlaybackEventKind::Started
                && let Some(timing) = state.startup_timing.take()
            {
                log_info(&format!(
                    "mediastation playback startup ready: media_id={:?} session_id={:?} prepare_ms={} native_to_started_ms={} total_ms={} native_to_preloaded_ms={:?} preloaded_to_loaded_ms={:?} loaded_to_frame_ms={:?}",
                    state
                        .active_report
                        .as_ref()
                        .map(|active| active.source.media_id.as_str()),
                    state.active_stream_session,
                    timing
                        .native_started
                        .duration_since(timing.load_started)
                        .as_millis(),
                    timing.native_started.elapsed().as_millis(),
                    timing.load_started.elapsed().as_millis(),
                    timing
                        .preloaded
                        .map(|time| time.duration_since(timing.native_started).as_millis()),
                    timing
                        .preloaded
                        .zip(timing.file_loaded)
                        .map(|(preloaded, loaded)| loaded.duration_since(preloaded).as_millis()),
                    timing.file_loaded.map(|time| time.elapsed().as_millis()),
                ));
            }
            if matches!(
                effective_event.kind,
                PlaybackEventKind::Finished
                    | PlaybackEventKind::Canceled
                    | PlaybackEventKind::Error
            ) {
                state.startup_timing = None;
                state.active_subtitle = None;
                state.active_interpolation = None;
                state.active_enhancements.clear();
            } else if effective_event.kind == PlaybackEventKind::Started
                && let Some(active) = state.active_interpolation.as_ref()
            {
                log_debug(&format!(
                    "RIFE frame interpolation started: media_id={} target_fps={} backend={} runtime={} model={} engine_key={} hwdec={}",
                    active.media_id,
                    active.plan.target_fps,
                    active.plan.backend,
                    active.plan.runtime_version,
                    active.plan.model,
                    active.plan.engine_key,
                    active.plan.hwdec,
                ));
            }
            let reconcile = if effective_event.kind == PlaybackEventKind::Started {
                state.active_report.as_mut().and_then(|active| {
                    if active.runtime_tracks_reconciled {
                        return None;
                    }
                    active.runtime_tracks_reconciled = true;
                    Some(RuntimeTrackReconcile {
                        snapshot: SessionSnapshot {
                            session: active.session.clone(),
                            generation: active.generation,
                        },
                        source: active.source.clone(),
                        preference: active.preference.clone(),
                        preference_persistence: active.preference_persistence,
                        preference_scope_id: active.preference_scope_id.clone(),
                        preference_revision: active.preference_revision,
                    })
                })
            } else {
                None
            };
            (
                plan_playback_reports(&mut state, effective_event, Instant::now()),
                reconcile,
            )
        };
        for job in jobs {
            self.enqueue_report(Some(job));
        }
        if let Some(reconcile) = reconcile {
            let runtime = Arc::clone(self);
            if let Err(error) = thread::Builder::new()
                .name("mediastation-track-reconcile".to_string())
                .spawn(move || reconcile_runtime_track_preference(&runtime, reconcile))
            {
                log_error(&format!(
                    "MediaStation track reconciliation worker could not start: {error}"
                ));
            }
        }
        if let Some(failure) = dispatched_event.as_ref() {
            log_error("Requested native video filter is missing or inactive; stopping playback");
            dispatch_playback_event(failure);
            jfn_mpv_stop();
        } else {
            dispatch_playback_event(event);
        }
        if dispatched_event.is_some()
            || matches!(
                event.kind,
                PlaybackEventKind::Finished
                    | PlaybackEventKind::Canceled
                    | PlaybackEventKind::Error
            )
        {
            dispatch_danmaku_event(json!({ "kind": "clear" }));
        }
    }

    fn prepare_loaded_subtitle(&self) -> Result<(), LoadFailure> {
        // Runs on the coordinator worker in on_preloaded, before native track
        // selection and decoder init. Only read the local mpv catalog here:
        // network metadata and preference writes must never delay the first frame.
        let state = self.state.lock();
        let Some(active) = state.active_report.as_ref() else {
            return Ok(());
        };
        let started = Instant::now();
        let catalog = current_runtime_track_catalog(&active.source)?;
        let Some(track) = preferred_embedded_subtitle_track(&catalog, &active.preference) else {
            return Ok(());
        };
        let mpv_id = track.mpv_id.ok_or_else(|| {
            LoadFailure::new(
                "subtitle_track_unavailable",
                "The loaded subtitle has no player identifier",
            )
        })?;
        if !jfn_mpv_set_pending_embedded_subtitle(mpv_id) {
            return Err(LoadFailure::new(
                "subtitle_startup_restore_failed",
                "The loaded subtitle could not be added to the pending playback selection",
            ));
        }
        log_debug(&format!(
            "MediaStation subtitle prepared before playback: media_id={} elapsed_ms={}",
            active.source.media_id,
            started.elapsed().as_millis()
        ));
        Ok(())
    }

    fn enqueue_report(&self, job: Option<ReportJob>) {
        let Some(job) = job else { return };
        let kind = job.kind;
        let generation = job.generation;
        if let Err(error) = self.reporter.enqueue(job) {
            log_error(&format!(
                "MediaStation playback report could not be queued: kind={} generation={} code={}",
                report_kind_label(kind),
                generation,
                error.code()
            ));
        }
    }

    fn shutdown_resources(&self) {
        let stopped = {
            let mut state = self.state.lock();
            state.active_subtitle = None;
            state.active_interpolation = None;
            state.active_enhancements.clear();
            take_stopped_report(&mut state)
        };
        self.enqueue_report(stopped);
        self.reporter.shutdown();
    }

    fn begin_request(
        self: &Arc<Self>,
        request_id: &str,
    ) -> Result<(SessionSnapshot, RequestGuard), LoadFailure> {
        let mut state = self.state.lock();
        if state.active_request_ids.contains(request_id) {
            return Err(LoadFailure::new(
                "duplicate_request_id",
                "A request with this identifier is already active",
            ));
        }
        if state.active_request_ids.len() >= MAX_ACTIVE_LOAD_REQUESTS {
            return Err(LoadFailure::new(
                "load_request_in_progress",
                "Another native playback request is still resolving",
            ));
        }
        let session = state.session.clone().ok_or_else(|| {
            LoadFailure::new(
                "session_unavailable",
                "No native MediaStation session is configured",
            )
        })?;
        state.active_request_ids.insert(request_id.to_string());
        Ok((
            SessionSnapshot {
                session,
                generation: state.generation,
            },
            RequestGuard {
                runtime: Arc::clone(self),
                request_id: request_id.to_string(),
            },
        ))
    }

    fn begin_auth_request(
        self: &Arc<Self>,
        request_id: &str,
    ) -> Result<AuthRequestGuard, LoadFailure> {
        let mut state = self.state.lock();
        if state.active_auth_request_ids.contains(request_id) {
            return Err(LoadFailure::new(
                "duplicate_request_id",
                "A request with this identifier is already active",
            ));
        }
        if state.active_auth_request_ids.len() >= MAX_ACTIVE_AUTH_REQUESTS {
            return Err(LoadFailure::new(
                "authentication_in_progress",
                "Another native authentication request is still active",
            ));
        }
        state.active_auth_request_ids.insert(request_id.to_string());
        Ok(AuthRequestGuard {
            runtime: Arc::clone(self),
            request_id: request_id.to_string(),
            generation: state.generation,
        })
    }

    fn begin_catalog_request(
        self: &Arc<Self>,
        request_id: &str,
    ) -> Result<(SessionSnapshot, CatalogRequestGuard), LoadFailure> {
        let mut state = self.state.lock();
        if state.active_catalog_request_ids.contains(request_id) {
            return Err(LoadFailure::new(
                "duplicate_request_id",
                "A request with this identifier is already active",
            ));
        }
        if state.active_catalog_request_ids.len() >= MAX_ACTIVE_CATALOG_REQUESTS {
            return Err(LoadFailure::new(
                "catalog_request_limit",
                "Too many catalog requests are active",
            ));
        }
        let session = state.session.clone().ok_or_else(|| {
            LoadFailure::new(
                "session_unavailable",
                "No native MediaStation session is configured",
            )
        })?;
        state
            .active_catalog_request_ids
            .insert(request_id.to_string());
        Ok((
            SessionSnapshot {
                session,
                generation: state.generation,
            },
            CatalogRequestGuard {
                runtime: Arc::clone(self),
                request_id: request_id.to_string(),
            },
        ))
    }

    fn begin_image_request(
        self: &Arc<Self>,
        request_id: &str,
    ) -> Result<(SessionSnapshot, ImageRequestGuard), LoadFailure> {
        let mut state = self.state.lock();
        if state.active_image_request_ids.contains(request_id) {
            return Err(LoadFailure::new(
                "duplicate_request_id",
                "A request with this identifier is already active",
            ));
        }
        if state.active_image_request_ids.len() >= MAX_ACTIVE_IMAGE_REQUESTS {
            return Err(LoadFailure::new(
                "image_request_limit",
                "Too many image requests are active",
            ));
        }
        let session = state.session.clone().ok_or_else(|| {
            LoadFailure::new(
                "session_unavailable",
                "No native MediaStation session is configured",
            )
        })?;
        state
            .active_image_request_ids
            .insert(request_id.to_string());
        Ok((
            SessionSnapshot {
                session,
                generation: state.generation,
            },
            ImageRequestGuard {
                runtime: Arc::clone(self),
                request_id: request_id.to_string(),
            },
        ))
    }

    fn session_status_payload(&self) -> Value {
        let state = self.state.lock();
        session_status_payload(&state)
    }

    fn set_global_proxy_mode(&self, proxy: MediaStationProxyMode) -> Result<Value, LoadFailure> {
        let current_session = {
            let state = self.state.lock();
            state.session.as_ref().map(|session| {
                let mut updated = session.clone();
                updated.connection.proxy = proxy;
                updated
            })
        };
        if proxy == MediaStationProxyMode::System
            && let Some(session) = current_session.as_ref()
        {
            self.api.playback_proxy_url(session).map_err(|error| {
                log_error(&format!(
                    "MediaStation system proxy setting rejected: code={}",
                    api_error_code(&error)
                ));
                LoadFailure::new(
                    api_error_code(&error),
                    "The selected system proxy is unavailable",
                )
            })?;
        }

        let previous = jfn_config::media_station_proxy_mode();
        if !jfn_config::set_media_station_proxy_mode(proxy.as_str()) {
            return Err(LoadFailure::new(
                "invalid_proxy_mode",
                "The selected global proxy mode is invalid",
            ));
        }
        if !jfn_config::settings_save() {
            let _ = jfn_config::set_media_station_proxy_mode(&previous);
            return Err(LoadFailure::new(
                "settings_write_failed",
                "The global proxy setting could not be persisted",
            ));
        }

        let (payload, stopped) = {
            let mut state = self.state.lock();
            let changed = state
                .session
                .as_ref()
                .is_some_and(|session| session.connection.proxy != proxy);
            let stopped = if changed {
                state
                    .session
                    .as_mut()
                    .expect("a changed proxy mode requires an active session")
                    .connection
                    .proxy = proxy;
                let stopped = take_stopped_report(&mut state);
                state.generation = state.generation.wrapping_add(1);
                state.active_subtitle = None;
                state.active_interpolation = None;
                state.active_enhancements.clear();
                stopped
            } else {
                None
            };
            (session_status_payload(&state), stopped)
        };
        self.enqueue_report(stopped);
        Ok(payload)
    }

    fn commit_persisted_session(
        &self,
        expected_generation: u64,
        session: MediaStationSession,
        stored: &StoredSession,
        expected_account: Option<&StoredSession>,
    ) -> Result<Value, LoadFailure> {
        let (payload, stopped) = {
            let mut state = self.state.lock();
            if state.generation != expected_generation {
                return Err(session_changed());
            }
            persist_active_session(stored, expected_account)?;
            let stopped = take_stopped_report(&mut state);
            state.generation = state.generation.wrapping_add(1);
            state.session = Some(session);
            state.session_profile = Some(SessionProfile {
                user_name: stored.user_name.clone(),
                persisted: true,
            });
            state.active_subtitle = None;
            state.active_interpolation = None;
            state.active_enhancements.clear();
            (session_status_payload(&state), stopped)
        };
        self.enqueue_report(stopped);
        Ok(payload)
    }

    fn logout_persisted_session(&self) -> Result<bool, LoadFailure> {
        let (deleted, stopped, removed_session) = {
            let mut state = self.state.lock();
            let active_store = WindowsCredentialStore::active();
            let active_stored = active_store.load().map_err(|error| {
                log_error(&format!(
                    "MediaStation active credential read before logout failed: code={}",
                    error.code()
                ));
                LoadFailure::new(
                    error.code(),
                    "The persisted MediaStation session could not be read",
                )
            })?;
            if let (Some(active), Some(session)) = (active_stored.as_ref(), state.session.as_ref())
                && (active.base_url != session.base_url || active.user_id != session.user_id)
            {
                return Err(LoadFailure::new(
                    "credential_active_mismatch",
                    "The persisted account no longer matches the active session",
                ));
            }
            let active_deleted = active_store.delete().map_err(|error| {
                log_error(&format!(
                    "MediaStation credential deletion failed: code={}",
                    error.code()
                ));
                LoadFailure::new(
                    error.code(),
                    "The persisted MediaStation session could not be removed",
                )
            })?;
            let account_deleted = if let Some(session) = state.session.as_ref() {
                let account_store =
                    WindowsCredentialStore::account(&session.base_url, &session.user_id);
                match account_store.delete() {
                    Ok(deleted) => deleted,
                    Err(error) => {
                        if active_deleted
                            && let Some(stored) = active_stored.as_ref()
                            && let Err(rollback) = active_store.save(stored)
                        {
                            log_error(&format!(
                                "MediaStation logout rollback failed: delete_code={} rollback_code={}",
                                error.code(),
                                rollback.code()
                            ));
                            return Err(LoadFailure::new(
                                "credential_logout_rollback_failed",
                                "The account could not be removed and the active credential could not be restored",
                            ));
                        }
                        log_error(&format!(
                            "MediaStation saved account deletion failed: code={}",
                            error.code()
                        ));
                        return Err(LoadFailure::new(
                            error.code(),
                            "The saved MediaStation account could not be removed",
                        ));
                    }
                }
            } else {
                false
            };
            let removed_session = state.session.clone();
            let stopped = take_stopped_report(&mut state);
            state.generation = state.generation.wrapping_add(1);
            state.session = None;
            state.session_profile = None;
            state.active_subtitle = None;
            state.active_interpolation = None;
            state.active_enhancements.clear();
            (active_deleted || account_deleted, stopped, removed_session)
        };
        self.enqueue_report(stopped);
        if let Some(session) = removed_session
            && let Err(error) = self
                .series_detail_cache
                .lock()
                .remove_account(&session.base_url, &session.user_id)
        {
            log_error(&format!(
                "MediaStation series detail snapshot removal after logout failed: {error}"
            ));
        }
        Ok(deleted)
    }

    fn switch_to_saved_account(
        &self,
        expected_generation: u64,
        account_id: &str,
    ) -> Result<Value, LoadFailure> {
        let store = WindowsCredentialStore::account_by_id(account_id).map_err(|error| {
            LoadFailure::new(error.code(), "The selected account identifier is invalid")
        })?;
        let stored = store
            .load()
            .map_err(|error| {
                log_error(&format!(
                    "MediaStation saved account read during switch failed: code={}",
                    error.code()
                ));
                LoadFailure::new(error.code(), "The selected account could not be read")
            })?
            .ok_or_else(|| {
                LoadFailure::new(
                    "account_not_found",
                    "The selected account is no longer available",
                )
            })?;
        if stored.account_id() != account_id {
            return Err(LoadFailure::new(
                "credential_account_mismatch",
                "The selected credential does not match its account identifier",
            ));
        }
        let (updated, session) = connect_saved_account(&self.api, &stored)?;
        self.commit_persisted_session(expected_generation, session, &updated, Some(&stored))
    }

    fn delete_saved_account(&self, account_id: &str) -> Result<Value, LoadFailure> {
        let store = WindowsCredentialStore::account_by_id(account_id).map_err(|error| {
            LoadFailure::new(error.code(), "The selected account identifier is invalid")
        })?;
        let stored = store
            .load()
            .map_err(|error| {
                log_error(&format!(
                    "MediaStation saved account read before deletion failed: code={}",
                    error.code()
                ));
                LoadFailure::new(error.code(), "The selected account could not be read")
            })?
            .ok_or_else(|| {
                LoadFailure::new(
                    "account_not_found",
                    "The selected account is no longer available",
                )
            })?;
        if stored.account_id() != account_id {
            return Err(LoadFailure::new(
                "credential_account_mismatch",
                "The selected credential does not match its account identifier",
            ));
        }

        let (payload, stopped) = {
            let mut state = self.state.lock();
            let active = state.session.as_ref().is_some_and(|session| {
                session.base_url == stored.base_url && session.user_id == stored.user_id
            });
            let active_store = WindowsCredentialStore::active();
            // Restore can fail before an in-memory session exists. Deleting
            // that account must also remove its persisted startup snapshot.
            let active_stored = if active || state.session.is_none() {
                active_store.load().map_err(|error| {
                    log_error(&format!(
                        "MediaStation active credential read before account deletion failed: code={}",
                        error.code()
                    ));
                    LoadFailure::new(
                        error.code(),
                        "The active MediaStation session could not be read",
                    )
                })?
            } else {
                None
            };
            if active
                && let Some(active_session) = active_stored.as_ref()
                && (active_session.base_url != stored.base_url
                    || active_session.user_id != stored.user_id)
            {
                return Err(LoadFailure::new(
                    "credential_active_mismatch",
                    "The persisted account no longer matches the active session",
                ));
            }

            let account_deleted = store.delete().map_err(|error| {
                log_error(&format!(
                    "MediaStation saved account deletion failed: code={}",
                    error.code()
                ));
                LoadFailure::new(error.code(), "The selected account could not be removed")
            })?;
            if !account_deleted {
                return Err(LoadFailure::new(
                    "account_not_found",
                    "The selected account is no longer available",
                ));
            }
            let active_deleted = if active
                || active_stored
                    .as_ref()
                    .is_some_and(|saved| saved.account_id() == account_id)
            {
                match active_store.delete() {
                    Ok(deleted) => deleted,
                    Err(error) => {
                        if account_deleted && let Err(rollback) = store.save(&stored) {
                            log_error(&format!(
                                "MediaStation account deletion rollback failed: delete_code={} rollback_code={}",
                                error.code(),
                                rollback.code()
                            ));
                            return Err(LoadFailure::new(
                                "credential_delete_rollback_failed",
                                "The account could not be removed and its previous credential could not be restored",
                            ));
                        }
                        log_error(&format!(
                            "MediaStation active credential deletion failed: code={}",
                            error.code()
                        ));
                        return Err(LoadFailure::new(
                            error.code(),
                            "The active MediaStation session could not be removed",
                        ));
                    }
                }
            } else {
                false
            };

            let stopped = if active {
                let stopped = take_stopped_report(&mut state);
                state.generation = state.generation.wrapping_add(1);
                state.session = None;
                state.session_profile = None;
                state.active_subtitle = None;
                state.active_interpolation = None;
                state.active_enhancements.clear();
                stopped
            } else {
                None
            };
            (
                json!({
                    "deleted": true,
                    "activeDeleted": active_deleted,
                    "configured": state.session.is_some(),
                    "accountId": account_id,
                }),
                stopped,
            )
        };
        self.enqueue_report(stopped);
        if let Err(error) = self
            .series_detail_cache
            .lock()
            .remove_account(&stored.base_url, &stored.user_id)
        {
            log_error(&format!(
                "MediaStation series detail snapshot removal after account deletion failed: {error}"
            ));
        }
        Ok(payload)
    }

    fn update_saved_account(
        &self,
        expected_generation: u64,
        account_id: &str,
        stored: &StoredSession,
    ) -> Result<Value, LoadFailure> {
        if stored.account_id() != account_id {
            return Err(LoadFailure::new(
                "account_identity_changed",
                "The authenticated user does not match the account being modified",
            ));
        }
        let store = WindowsCredentialStore::account_by_id(account_id).map_err(|error| {
            LoadFailure::new(error.code(), "The selected account identifier is invalid")
        })?;
        let updated_session = validated_session(&self.api, stored)?;
        let (payload, stopped) = {
            let mut state = self.state.lock();
            if state.generation != expected_generation {
                return Err(session_changed());
            }
            let previous = store.load().map_err(|error| {
                log_error(&format!(
                    "MediaStation saved account snapshot before update failed: code={}",
                    error.code()
                ));
                LoadFailure::new(error.code(), "The selected account could not be read")
            })?;
            let previous = previous.ok_or_else(|| {
                LoadFailure::new(
                    "account_not_found",
                    "The selected account is no longer available",
                )
            })?;
            if previous.account_id() != account_id {
                return Err(LoadFailure::new(
                    "credential_account_mismatch",
                    "The selected credential does not match its account identifier",
                ));
            }
            let active = state.session.as_ref().is_some_and(|session| {
                session.base_url == previous.base_url && session.user_id == previous.user_id
            });
            let active_store = WindowsCredentialStore::active();
            if active {
                let active_previous = active_store.load().map_err(|error| {
                    log_error(&format!(
                        "MediaStation active credential snapshot before account update failed: code={}",
                        error.code()
                    ));
                    LoadFailure::new(
                        error.code(),
                        "The active MediaStation session could not be read",
                    )
                })?;
                if let Some(active_previous) = active_previous.as_ref()
                    && (active_previous.base_url != previous.base_url
                        || active_previous.user_id != previous.user_id)
                {
                    return Err(LoadFailure::new(
                        "credential_active_mismatch",
                        "The persisted account no longer matches the active session",
                    ));
                }
            }

            store.save(stored).map_err(|error| {
                log_error(&format!(
                    "MediaStation saved account update failed: code={}",
                    error.code()
                ));
                LoadFailure::new(error.code(), "The selected account could not be updated")
            })?;
            if active && let Err(error) = active_store.save(&stored.session_only()) {
                if let Err(rollback) = store.save(&previous) {
                    log_error(&format!(
                        "MediaStation account update rollback failed: update_code={} rollback_code={}",
                        error.code(),
                        rollback.code()
                    ));
                    return Err(persistence_rollback_failure());
                }
                log_error(&format!(
                    "MediaStation active credential update failed: code={}",
                    error.code()
                ));
                return Err(LoadFailure::new(
                    error.code(),
                    "The active MediaStation session could not be updated",
                ));
            }

            if active {
                let stopped = take_stopped_report(&mut state);
                state.generation = state.generation.wrapping_add(1);
                state.session = Some(updated_session);
                state.session_profile = Some(SessionProfile {
                    user_name: stored.user_name.clone(),
                    persisted: true,
                });
                state.active_subtitle = None;
                state.active_interpolation = None;
                state.active_enhancements.clear();
                (session_status_payload(&state), stopped)
            } else {
                (
                    account_public_payload(account_id, stored, state.session.is_some()),
                    None,
                )
            }
        };
        self.enqueue_report(stopped);
        Ok(payload)
    }

    fn with_session_retry<T>(
        &self,
        snapshot: &SessionSnapshot,
        request: impl Fn(&SessionSnapshot) -> Result<T, LoadFailure>,
    ) -> Result<T, LoadFailure> {
        match request(snapshot) {
            Err(failure) if failure.code == "session_unauthorized" => {
                let updated = self.refresh_session(snapshot)?;
                request(&updated)
            }
            result => result,
        }
    }

    fn refresh_session(&self, snapshot: &SessionSnapshot) -> Result<SessionSnapshot, LoadFailure> {
        let mut rejected = self.login_refresh.lock();
        {
            let state = self.state.lock();
            if state.generation != snapshot.generation {
                return Err(session_changed());
            }
            if !state
                .session_profile
                .as_ref()
                .is_some_and(|profile| profile.persisted)
            {
                return Err(session_unauthorized());
            }
            let current = state.session.as_ref().ok_or_else(session_changed)?;
            if current.access_token_secret() != snapshot.session.access_token_secret() {
                // Another request has already renewed this account.
                return Ok(SessionSnapshot {
                    session: current.clone(),
                    generation: state.generation,
                });
            }
            if let Some((generation, failure)) = rejected.as_ref()
                && *generation == snapshot.generation
            {
                return Err(failure.clone());
            }
        }
        let current = &snapshot.session;
        let previous = WindowsCredentialStore::account(&current.base_url, &current.user_id)
            .load()
            .map_err(|error| LoadFailure::new(error.code(), "The saved account could not be read"))?
            .ok_or_else(session_changed)?;
        if previous.base_url != current.base_url
            || previous.user_id != current.user_id
            || previous.connection.client != current.connection.client
            || previous.access_token_secret() != current.access_token_secret()
        {
            return Err(session_changed());
        }
        let (stored, session) =
            reauthenticate_account(&self.api, &previous).inspect_err(|failure| {
                if matches!(
                    failure.code,
                    "saved_login_invalid"
                        | "saved_login_required"
                        | "session_unauthorized"
                        | "authentication_forbidden"
                        | "account_identity_changed"
                ) {
                    *rejected = Some((snapshot.generation, failure.clone()));
                }
            })?;
        let mut state = self.state.lock();
        if state.generation != snapshot.generation || state.session.as_ref() != Some(current) {
            return Err(session_changed());
        }
        persist_active_session(&stored, Some(&previous))?;
        // Renewing the same account must not stop playback or invalidate
        // other requests waiting on this renewal.
        state.session = Some(session.clone());
        state.session_profile = Some(SessionProfile {
            user_name: stored.user_name,
            persisted: true,
        });
        if let Some(report) = &mut state.active_report {
            report.session = session.clone();
        }
        *rejected = None;
        Ok(SessionSnapshot {
            session,
            generation: snapshot.generation,
        })
    }

    fn ensure_generation(&self, generation: u64) -> Result<(), LoadFailure> {
        let state = self.state.lock();
        if state.generation != generation || state.session.is_none() {
            return Err(session_changed());
        }
        Ok(())
    }

    fn load_if_current(&self, load: NativeLoadRequest<'_>) -> Result<(), LoadFailure> {
        let mut state = self.state.lock();
        if state.generation != load.snapshot.generation || state.session.is_none() {
            return Err(session_changed());
        }
        if jfn_mpv_handle_get().is_null() {
            return Err(LoadFailure::new(
                "player_unavailable",
                "The native player is not initialized",
            ));
        }

        let stream_session = load
            .url
            .to_str()
            .ok()
            .and_then(jfn_mpv::stream_cb::session_id);
        state.active_stream_session = stream_session;
        state.startup_timing = Some(PlaybackStartupTiming {
            load_started: load.load_started,
            native_started: Instant::now(),
            preloaded: None,
            file_loaded: None,
        });
        if let Some(session_id) = stream_session {
            pb_post(PbInput::StreamLoadStarting {
                item_id: load.media_id.to_string(),
                session_id,
            });
        } else {
            pb_post(PbInput::LoadStarting(load.media_id.to_string()));
        }
        pb_post(PbInput::MediaType(if load.source.video.is_some() {
            PbMediaType::Video
        } else {
            PbMediaType::Unknown
        }));
        pb_post(PbInput::Position(
            i64::try_from(load.start_ms.saturating_mul(1000)).unwrap_or(i64::MAX),
        ));
        if let Err(error) = unsafe {
            jfn_mpv::api::jfn_mpv_load_file_with_stream(
                load.url.as_ptr(),
                load.options,
                load.initial_head,
                load.http_stream,
            )
        } {
            log_mpv_error(&error);
            pb_post(PbInput::EndFile {
                reason: EndReason::Error,
                error_message: error.to_string(),
            });
            return Err(LoadFailure::new(
                "player_load_failed",
                "The native player rejected the load request",
            ));
        }
        state.active_subtitle = load.subtitle;
        state.active_enhancements = [
            load.enhancement.nr,
            load.enhancement.vfg,
            load.enhancement.vsr,
        ]
        .into_iter()
        .zip(VIDEO_FILTER_PROPERTIES)
        .filter(|(enabled, _)| *enabled)
        .map(|(_, (label, _))| ActiveEnhancement {
            label,
            seen: false,
            missing: 0,
        })
        .collect();
        state.active_interpolation = load.interpolation.map(|plan| ActiveInterpolation {
            media_id: load.media_id.to_string(),
            plan,
            filter_seen: false,
            missing_filter_samples: 0,
        });
        let stopped = activate_playback_report(
            &mut state,
            load.snapshot,
            load.source,
            load.preference,
            load.preference_persistence,
            load.preference_scope_id,
            load.start_ms,
        );
        drop(state);
        self.enqueue_report(stopped);
        self.start_active_danmaku(load.snapshot, load.source);
        Ok(())
    }

    /// Fetch danmaku for the item that just started and hand it to the CEF
    /// compositor. The web layer owns the animation timeline, so low source
    /// frame rates cannot quantize scrolling into video-frame-sized steps.
    fn start_active_danmaku(&self, snapshot: &SessionSnapshot, source: &PlaybackSource) {
        dispatch_danmaku_event(json!({ "kind": "clear" }));
        if !DANMAKU_ENABLED.load(Ordering::Relaxed) {
            return;
        }
        let runtime = match runtime() {
            Ok(runtime) => runtime,
            Err(error) => {
                log_warn(&format!(
                    "Cannot initialize local danmaku: {}",
                    error.message
                ));
                dispatch_danmaku_event(
                    json!({ "kind": "status", "mediaId": source.media_id, "message": error.message }),
                );
                return;
            }
        };
        let snapshot = snapshot.clone();
        let source = source.clone();
        let danmaku_generation = self
            .danmaku_generation
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_add(1);
        let spawn_failure_media_id = source.media_id.clone();
        let spawn = thread::Builder::new().name("mediastation-danmaku".to_string()).spawn(move || {
            let current = || {
                let state = runtime.state.lock();
                runtime.danmaku_generation.load(Ordering::Relaxed) == danmaku_generation && DANMAKU_ENABLED.load(Ordering::Relaxed) && danmaku_playback_matches(&state, &snapshot, &source)
            };
            let result = (|| -> Result<Value, String> {
                let previous = if !danmaku_sync_active(&snapshot) {
                    runtime.state.lock().active_danmaku.as_ref().filter(|active| active.matches(&snapshot, &source))
                        .filter(|active| active.context["persistence"] == "local_only")
                        .map(|active| active.context.clone())
                } else { None };
                let mut context = match previous {
                    Some(context) => context,
                    None => runtime.api.danmaku_context(&snapshot.session, &source.media_id, source.media_source_id.as_deref(), DANMAKU_SYNC_ENABLED.load(Ordering::Relaxed))
                        .map_err(|error| error.to_string())?,
                };
                if context["persistence"] == "local_only" && context["association"].is_null() {
                    if let Some(saved) = read_local_danmaku_preference(&local_danmaku_preference_path(&jfn_paths::config_dir(), &snapshot.session, &source))? {
                        context["association"] = saved["association"].clone();
                        context["revision"] = saved["revision"].clone();
                    }
                }
                if !current() { return Err("弹幕任务已取消".to_string()); }
                runtime.store_active_danmaku(&snapshot, &source, danmaku_generation, context.clone())?;
                dispatch_danmaku_context(&source, danmaku_generation, &context);
                let module = std::env::current_exe().map_err(|error| error.to_string())?
                    .parent().ok_or("播放器路径无效")?.join("danmaku");
                let mut payload = fetch_local_danmaku(&module, &jfn_paths::cache_dir().join("danmaku"), &context, current)?;
                if payload["status"] == "matched" { payload["association"]["revision"] = context["revision"].clone(); }
                if payload["status"] == "matched" && context["association"].is_null() && current()
                    && context["persistence"] == "server_extension" {
                    let mut association = payload["association"].clone();
                    association["expected_revision"] = context["revision"].clone();
                    match runtime.api.save_danmaku_association(&snapshot.session, &source.media_id,
                        source.media_source_id.as_deref(), &association) {
                        Ok(saved) => payload["association"] = saved["association"].clone(),
                        Err(error) => payload["sync_error"] = json!(format!("弹幕已加载，跨设备同步失败：{error}")),
                    }
                }
                if payload["status"] == "matched" && current() {
                    context["association"] = payload["association"].clone();
                    context["revision"] = payload["association"]["revision"].clone();
                    runtime.store_active_danmaku(&snapshot, &source, danmaku_generation, context.clone())?;
                }
                payload["persistence"] = context["persistence"].clone();
                payload["notice"] = context["notice"].clone();
                payload["target"] = context["target"].clone();
                Ok(payload)
            })();
            if !current() { return; }
            match result {
                Ok(payload) if payload["status"] == "matched" => {
                    dispatch_danmaku_loaded(&source, danmaku_generation, &payload);
                    if let Some(message) = payload["sync_error"].as_str() {
                        dispatch_danmaku_event(json!({ "kind": "status", "mediaId": source.media_id, "message": message }));
                    }
                },
                Ok(payload) => dispatch_danmaku_event(json!({ "kind": "status", "mediaId": source.media_id,
                    "message": payload["message"] })),
                Err(message) => {
                    log_warn(&format!("Local danmaku failed: {message}"));
                    dispatch_danmaku_event(json!({ "kind": "status", "mediaId": source.media_id, "message": message }));
                }
            }
        });
        if let Err(error) = spawn {
            log_warn(&format!("Cannot start local danmaku task: {error}"));
            dispatch_danmaku_event(
                json!({ "kind": "status", "mediaId": spawn_failure_media_id, "message": "无法启动本地弹幕任务" }),
            );
        }
    }

    fn store_active_danmaku(
        &self,
        snapshot: &SessionSnapshot,
        source: &PlaybackSource,
        task: u64,
        context: Value,
    ) -> Result<(), String> {
        let mut state = self.state.lock();
        if !DANMAKU_ENABLED.load(Ordering::Relaxed)
            || !danmaku_playback_matches(&state, snapshot, source)
            || self.danmaku_generation.load(Ordering::Relaxed) != task
        {
            return Err("弹幕任务已取消".to_string());
        }
        if !context["association"].is_null() {
            write_local_danmaku_preference(
                &local_danmaku_preference_path(&jfn_paths::config_dir(), &snapshot.session, source),
                &context,
            )?;
        }
        state.active_danmaku = Some(ActiveDanmaku::new(snapshot, source, context));
        Ok(())
    }

    fn active_playback_source(
        &self,
        snapshot: &SessionSnapshot,
        media_id: &str,
    ) -> Result<PlaybackSource, LoadFailure> {
        let state = self.state.lock();
        if state.generation != snapshot.generation || state.session.is_none() {
            return Err(session_changed());
        }
        let active = state.active_report.as_ref().ok_or_else(|| {
            LoadFailure::new(
                "playback_unavailable",
                "No active playback can change tracks",
            )
        })?;
        if active.source.media_id != media_id {
            return Err(LoadFailure::new(
                "playback_changed",
                "The active playback item has changed",
            ));
        }
        Ok(active.source.clone())
    }

    fn active_playback_media_id(
        &self,
        snapshot: &SessionSnapshot,
    ) -> Result<Option<String>, LoadFailure> {
        let state = self.state.lock();
        if state.generation != snapshot.generation || state.session.is_none() {
            return Err(session_changed());
        }
        Ok(state
            .active_report
            .as_ref()
            .map(|active| active.source.media_id.clone()))
    }

    fn merge_active_playback_metadata(
        &self,
        snapshot: &SessionSnapshot,
        media_id: &str,
        refreshed: &PlaybackSource,
    ) -> Result<PlaybackSource, LoadFailure> {
        let mut state = self.state.lock();
        if state.generation != snapshot.generation || state.session.is_none() {
            return Err(session_changed());
        }
        let active = state.active_report.as_mut().ok_or_else(|| {
            LoadFailure::new(
                "playback_unavailable",
                "No active playback can refresh metadata",
            )
        })?;
        if active.source.media_id != media_id || refreshed.media_id != media_id {
            return Err(LoadFailure::new(
                "playback_changed",
                "The active playback item changed during metadata refresh",
            ));
        }
        merge_playback_source_metadata(&mut active.source, refreshed);
        Ok(active.source.clone())
    }

    fn active_preference_revision(&self, snapshot: &SessionSnapshot) -> Result<u64, LoadFailure> {
        let state = self.state.lock();
        if state.generation != snapshot.generation || state.session.is_none() {
            return Err(session_changed());
        }
        let active = state.active_report.as_ref().ok_or_else(|| {
            LoadFailure::new(
                "playback_unavailable",
                "No active playback can change tracks",
            )
        })?;
        Ok(active.preference_revision)
    }

    fn active_playback_preference(
        &self,
        snapshot: &SessionSnapshot,
        media_id: &str,
    ) -> Result<PlaybackTrackPreference, LoadFailure> {
        let state = self.state.lock();
        if state.generation != snapshot.generation || state.session.is_none() {
            return Err(session_changed());
        }
        let active = state.active_report.as_ref().ok_or_else(|| {
            LoadFailure::new(
                "playback_unavailable",
                "No active playback has a track preference",
            )
        })?;
        if active.source.media_id != media_id {
            return Err(LoadFailure::new(
                "playback_changed",
                "The active playback item has changed",
            ));
        }
        Ok(active.preference.clone())
    }

    fn active_preference_scope_id(
        &self,
        snapshot: &SessionSnapshot,
        media_id: &str,
    ) -> Result<String, LoadFailure> {
        let state = self.state.lock();
        if state.generation != snapshot.generation || state.session.is_none() {
            return Err(session_changed());
        }
        let active = state.active_report.as_ref().ok_or_else(|| {
            LoadFailure::new(
                "playback_unavailable",
                "No active playback can change tracks",
            )
        })?;
        if active.source.media_id != media_id {
            return Err(LoadFailure::new(
                "playback_changed",
                "The active playback item has changed",
            ));
        }
        Ok(active.preference_scope_id.clone())
    }

    fn active_preference_persistence(
        &self,
        snapshot: &SessionSnapshot,
        media_id: &str,
    ) -> Result<PlaybackPreferencePersistence, LoadFailure> {
        let state = self.state.lock();
        if state.generation != snapshot.generation || state.session.is_none() {
            return Err(session_changed());
        }
        let active = state.active_report.as_ref().ok_or_else(|| {
            LoadFailure::new(
                "playback_unavailable",
                "No active playback can persist track preferences",
            )
        })?;
        if active.source.media_id != media_id {
            return Err(LoadFailure::new(
                "playback_changed",
                "The active playback item has changed",
            ));
        }
        Ok(active.preference_persistence)
    }

    fn bump_preference_revision(&self, snapshot: &SessionSnapshot) {
        let mut state = self.state.lock();
        if state.generation != snapshot.generation || state.session.is_none() {
            return;
        }
        if let Some(active) = state.active_report.as_mut() {
            active.preference_revision = active.preference_revision.wrapping_add(1);
        }
    }

    fn commit_active_preference_update(
        &self,
        snapshot: &SessionSnapshot,
        media_id: &str,
        update: &PlaybackTrackPreferenceUpdate,
    ) {
        let mut state = self.state.lock();
        if state.generation != snapshot.generation || state.session.is_none() {
            return;
        }
        let Some(active) = state.active_report.as_mut() else {
            return;
        };
        if active.source.media_id != media_id {
            return;
        }
        active.preference.configured = true;
        if let Some(enabled) = update.subtitle_enabled {
            active.preference.subtitle_enabled = enabled;
        }
        if let Some(key) = &update.subtitle_track_key {
            active.preference.subtitle_track_key = Some(key.clone());
        }
        if let Some(key) = &update.audio_track_key {
            active.preference.audio_track_key = Some(key.clone());
        }
    }

    fn apply_track_selection(
        &self,
        snapshot: &SessionSnapshot,
        media_id: &str,
        selection: TrackSelection,
    ) -> Result<Value, LoadFailure> {
        let mut state = self.state.lock();
        if state.generation != snapshot.generation || state.session.is_none() {
            return Err(session_changed());
        }
        let active = state.active_report.as_ref().ok_or_else(|| {
            LoadFailure::new(
                "playback_unavailable",
                "No active playback can change tracks",
            )
        })?;
        if active.source.media_id != media_id {
            return Err(LoadFailure::new(
                "playback_changed",
                "The active playback item has changed",
            ));
        }
        if jfn_mpv_handle_get().is_null() {
            return Err(LoadFailure::new(
                "player_unavailable",
                "The native player is not initialized",
            ));
        }

        let payload = match selection {
            TrackSelection::Audio { mpv_track, key } => {
                jfn_mpv_set_audio_track_checked(mpv_track)
                    .map_err(|error| player_track_selection_failure("audio", &error))?;
                json!({
                    "state": "requested",
                    "audioTrackKey": key,
                })
            }
            TrackSelection::SubtitleOff => {
                let previous = state
                    .active_subtitle
                    .as_ref()
                    .map(|subtitle| subtitle.path.clone());
                if previous.is_some() {
                    jfn_mpv_sub_remove_current_checked().map_err(|error| {
                        player_track_selection_failure("subtitle_remove", &error)
                    })?;
                }
                if let Err(error) = jfn_mpv_set_subtitle_track_checked(0) {
                    restore_external_subtitle(previous.as_deref());
                    return Err(player_track_selection_failure("subtitle_disable", &error));
                }
                state.active_subtitle = None;
                json!({
                    "state": "requested",
                    "subtitleEnabled": false,
                    "subtitleTrackKey": Value::Null,
                })
            }
            TrackSelection::SubtitleEmbedded { mpv_track, key } => {
                let previous = state
                    .active_subtitle
                    .as_ref()
                    .map(|subtitle| subtitle.path.clone());
                if previous.is_some() {
                    jfn_mpv_sub_remove_current_checked().map_err(|error| {
                        player_track_selection_failure("subtitle_remove", &error)
                    })?;
                }
                if let Err(error) = jfn_mpv_set_subtitle_track_checked(mpv_track) {
                    restore_external_subtitle(previous.as_deref());
                    return Err(player_track_selection_failure("subtitle_embedded", &error));
                }
                state.active_subtitle = None;
                json!({
                    "state": "requested",
                    "subtitleEnabled": true,
                    "subtitleTrackKey": key,
                })
            }
            TrackSelection::SubtitleExternal { subtitle, key } => {
                let previous = state
                    .active_subtitle
                    .as_ref()
                    .map(|active| active.path.clone());
                if previous.is_some() {
                    jfn_mpv_sub_remove_current_checked().map_err(|error| {
                        player_track_selection_failure("subtitle_remove", &error)
                    })?;
                }
                if let Err(error) = jfn_mpv_sub_add_checked(&subtitle.path) {
                    restore_external_subtitle(previous.as_deref());
                    return Err(player_track_selection_failure("subtitle_external", &error));
                }
                state.active_subtitle = Some(subtitle);
                json!({
                    "state": "requested",
                    "subtitleEnabled": true,
                    "subtitleTrackKey": key,
                })
            }
        };
        Ok(payload)
    }
}

fn restore_external_subtitle(path: Option<&std::ffi::CStr>) {
    let Some(path) = path else { return };
    if let Err(error) = jfn_mpv_sub_add_checked(path) {
        log_error(&format!(
            "MediaStation external subtitle restore failed: mpv_code={}",
            error.code
        ));
    }
}

fn player_track_selection_failure(action: &str, error: &jfn_mpv::Error) -> LoadFailure {
    log_error(&format!(
        "MediaStation player track selection failed: action={action} mpv_code={}",
        error.code
    ));
    LoadFailure::new(
        "player_track_selection_failed",
        "The native player rejected the requested track",
    )
}

fn session_status_payload(state: &RuntimeState) -> Value {
    let Some(session) = state.session.as_ref() else {
        return json!({
            "configured": false,
            "baseUrl": jfn_config::server_url(),
        });
    };
    let profile = state.session_profile.as_ref();
    json!({
        "configured": true,
        "persisted": profile.is_some_and(|profile| profile.persisted),
        "accountId": account_credential_id(&session.base_url, &session.user_id),
        "serverId": server_id_from_base_url(&session.base_url),
        "baseUrl": session.base_url.as_str(),
        "userId": session.user_id,
        "userName": profile.map(|profile| profile.user_name.as_str()).unwrap_or(&session.user_id),
        "clientProfile": session.connection.client.as_str(),
        "proxyMode": session.connection.proxy.as_str(),
    })
}

fn activate_playback_report(
    state: &mut RuntimeState,
    snapshot: &SessionSnapshot,
    source: &PlaybackSource,
    preference: &PlaybackTrackPreference,
    preference_persistence: PlaybackPreferencePersistence,
    preference_scope_id: &str,
    start_ms: u64,
) -> Option<ReportJob> {
    let stopped = take_stopped_report(state);
    state.active_report = Some(ActivePlaybackReport {
        generation: snapshot.generation,
        session: snapshot.session.clone(),
        source: source.clone(),
        preference: preference.clone(),
        preference_persistence,
        preference_scope_id: preference_scope_id.to_string(),
        preference_revision: 0,
        runtime_tracks_reconciled: false,
        started: false,
        paused: false,
        last_position_ms: start_ms,
        last_report_at: None,
    });
    stopped
}

fn playback_reload_preference(
    active: Option<&ActivePlaybackReport>,
    source: &PlaybackSource,
    preference_scope_id: &str,
) -> Option<PlaybackTrackPreferenceState> {
    let active = active?;
    if active.source.media_id != source.media_id
        || active.source.media_source_id != source.media_source_id
        || active.preference_scope_id != preference_scope_id
    {
        return None;
    }
    Some(PlaybackTrackPreferenceState {
        preference: active.preference.clone(),
        persistence: active.preference_persistence,
    })
}

fn plan_playback_reports(
    state: &mut RuntimeState,
    event: &PlaybackEvent,
    now: Instant,
) -> Vec<ReportJob> {
    if matches!(
        event.kind,
        PlaybackEventKind::Finished | PlaybackEventKind::Canceled | PlaybackEventKind::Error
    ) {
        return take_stopped_report(state).into_iter().collect();
    }
    let Some(active) = state.active_report.as_mut() else {
        return Vec::new();
    };
    let event_position_ms = event.snapshot.position_us.max(0) as u64 / 1000;
    match event.kind {
        PlaybackEventKind::Started => {
            active.last_position_ms = event_position_ms;
            let kind = if !active.started {
                active.started = true;
                ReportKind::Playing
            } else if active.paused {
                ReportKind::Progress { paused: false }
            } else {
                return Vec::new();
            };
            active.paused = false;
            active.last_report_at = Some(now);
            vec![report_job(active, kind)]
        }
        PlaybackEventKind::Paused => {
            active.last_position_ms = event_position_ms;
            active.paused = true;
            if active.started {
                active.last_report_at = Some(now);
                vec![report_job(active, ReportKind::Progress { paused: true })]
            } else {
                Vec::new()
            }
        }
        PlaybackEventKind::PositionChanged => {
            active.last_position_ms = event_position_ms;
            let report_due = active.started
                && active.last_report_at.is_some_and(|last| {
                    now.saturating_duration_since(last) >= PROGRESS_REPORT_INTERVAL
                });
            if report_due {
                active.last_report_at = Some(now);
                vec![report_job(
                    active,
                    ReportKind::Progress {
                        paused: active.paused,
                    },
                )]
            } else {
                Vec::new()
            }
        }
        PlaybackEventKind::Seeked => {
            active.last_position_ms = event_position_ms;
            if active.started {
                active.last_report_at = Some(now);
                vec![report_job(
                    active,
                    ReportKind::Progress {
                        paused: active.paused,
                    },
                )]
            } else {
                Vec::new()
            }
        }
        PlaybackEventKind::Finished
        | PlaybackEventKind::Canceled
        | PlaybackEventKind::Error
        | PlaybackEventKind::SeekingChanged
        | PlaybackEventKind::BufferingChanged
        | PlaybackEventKind::MediaTypeChanged
        | PlaybackEventKind::TrackLoaded
        | PlaybackEventKind::DurationChanged
        | PlaybackEventKind::RateChanged
        | PlaybackEventKind::FullscreenChanged
        | PlaybackEventKind::BufferedRangesChanged
        | PlaybackEventKind::DisplayHzChanged
        | PlaybackEventKind::MetadataChanged
        | PlaybackEventKind::ArtworkChanged
        | PlaybackEventKind::QueueCapsChanged => Vec::new(),
    }
}

fn take_stopped_report(state: &mut RuntimeState) -> Option<ReportJob> {
    let active = state.active_report.take()?;
    active
        .started
        .then(|| report_job(&active, ReportKind::Stopped))
}

fn report_job(active: &ActivePlaybackReport, kind: ReportKind) -> ReportJob {
    ReportJob {
        generation: active.generation,
        session: active.session.clone(),
        source: active.source.clone(),
        kind,
        position_ms: active.last_position_ms,
    }
}

static RUNTIME: OnceLock<Result<Arc<MediaStationRuntime>, ()>> = OnceLock::new();
static STARTUP_SESSION: OnceLock<Result<bool, LoadFailure>> = OnceLock::new();

/// The player UI's danmaku switch before/without a runtime. See
/// [`set_danmaku_enabled`].
static DANMAKU_ENABLED: AtomicBool = AtomicBool::new(true);
static DANMAKU_SYNC_ENABLED: AtomicBool = AtomicBool::new(true);
static DANMAKU_STYLE: OnceLock<Mutex<DanmakuStyle>> = OnceLock::new();

fn stored_danmaku_style() -> DanmakuStyle {
    DANMAKU_STYLE
        .get_or_init(|| Mutex::new(DanmakuStyle::default()))
        .lock()
        .clone()
}

fn runtime() -> Result<Arc<MediaStationRuntime>, LoadFailure> {
    match RUNTIME.get_or_init(|| {
        let runtime = Arc::new(MediaStationRuntime::new().map_err(|_| ())?);
        install_playback_cleanup(Arc::downgrade(&runtime));
        Ok(runtime)
    }) {
        Ok(runtime) => Ok(Arc::clone(runtime)),
        Err(()) => Err(LoadFailure::new(
            "runtime_initialization_failed",
            "The native MediaStation runtime could not be initialized",
        )),
    }
}

fn install_playback_cleanup(runtime: Weak<MediaStationRuntime>) {
    let track_runtime = runtime.clone();
    if !jfn_playback::register_event_sink(Box::new(move |event| {
        if let Some(runtime) = runtime.upgrade() {
            runtime.handle_playback_event(event);
        }
    })) {
        log_error("MediaStation playback event sink registration failed: coordinator unavailable");
        return;
    }
    jfn_playback::register_action_sink(Box::new(move |action| {
        if !jfn_mpv::api::jfn_mpv_pending_tracks_match_current_file() {
            return;
        }
        let Some(runtime) = track_runtime.upgrade() else {
            return;
        };
        {
            let mut state = runtime.state.lock();
            let session_id = state.active_stream_session;
            let media_id = state
                .active_report
                .as_ref()
                .map(|active| active.source.media_id.clone());
            if let Some(timing) = state.startup_timing.as_mut() {
                let (stage, time) = match action.kind {
                    jfn_playback::PlaybackActionKind::PreparePendingTracks => {
                        ("preloaded", &mut timing.preloaded)
                    }
                    jfn_playback::PlaybackActionKind::ApplyPendingTrackSelectionAndPlay => {
                        ("file_loaded", &mut timing.file_loaded)
                    }
                };
                if time.is_none() {
                    *time = Some(Instant::now());
                    log_info(&format!(
                        "mediastation playback startup stage: media_id={media_id:?} session_id={session_id:?} stage={stage} native_elapsed_ms={} total_ms={}",
                        timing.native_started.elapsed().as_millis(),
                        timing.load_started.elapsed().as_millis()
                    ));
                }
            }
        }
        if action.kind == jfn_playback::PlaybackActionKind::PreparePendingTracks
            && let Err(failure) = runtime.prepare_loaded_subtitle()
        {
            log_error(&format!(
                "MediaStation subtitle preparation before playback failed: code={}",
                failure.code
            ));
        }
    }));
}

pub(crate) fn release_playback_resources() {
    if let Some(Ok(runtime)) = RUNTIME.get() {
        runtime.release_playback_resources();
    }
}

/// Apply the danmaku visibility resolved by the player UI.
///
/// The shared switch updates the session playing right now and seeds later
/// sessions. The UI is the only persistence owner and saves one global state.
///
/// It is kept in a static as well, because the UI pushes its saved preference as
/// soon as the settings page loads — before any MediaStation session (and
/// therefore before the runtime) exists. Reading it here must not build the
/// runtime just to store a boolean.
pub(crate) fn set_danmaku_sync_enabled(enabled: bool) {
    if DANMAKU_SYNC_ENABLED.swap(enabled, Ordering::Relaxed) == enabled {
        return;
    }
    if let Some(Ok(runtime)) = RUNTIME.get() {
        runtime.state.lock().active_danmaku = None;
    }
    if DANMAKU_ENABLED.load(Ordering::Relaxed) {
        set_danmaku_enabled(true);
    }
}

pub(crate) fn set_danmaku_enabled(enabled: bool) {
    DANMAKU_ENABLED.store(enabled, Ordering::Relaxed);
    dispatch_danmaku_event(json!({ "kind": "enabled", "enabled": enabled }));
    if enabled {
        let runtime = match runtime() {
            Ok(runtime) => runtime,
            Err(error) => {
                log_warn(&format!("Cannot enable local danmaku: {}", error.message));
                return;
            }
        };
        let active = {
            let state = runtime.state.lock();
            state.active_report.as_ref().map(|active| {
                (
                    SessionSnapshot {
                        session: active.session.clone(),
                        generation: active.generation,
                    },
                    active.source.clone(),
                )
            })
        };
        if let Some((snapshot, source)) = active {
            runtime.start_active_danmaku(&snapshot, &source);
        }
    }
}

/// Apply the global danmaku style resolved by the player UI. The CEF compositor
/// immediately restarts the currently visible comments with the new settings.
pub(crate) fn set_danmaku_style(style: DanmakuStyle) {
    *DANMAKU_STYLE
        .get_or_init(|| Mutex::new(DanmakuStyle::default()))
        .lock() = style.clone();
    dispatch_danmaku_event(json!({
        "kind": "style",
        "style": danmaku_style_payload(&style),
    }));
}

pub(crate) fn shutdown_playback_resources() {
    if let Some(Ok(runtime)) = RUNTIME.get() {
        runtime.shutdown_resources();
    }
}

/// Configure credentials from native code. This API is deliberately not
/// exposed through the renderer bridge, so tokens never enter JavaScript.
pub fn jfn_web_configure_mediastation_session(session: MediaStationSession) -> Result<u64, String> {
    runtime()
        .map(|runtime| runtime.configure_session(session))
        .map_err(|error| error.message.to_string())
}

/// Clear the native session and invalidate all in-flight request generations.
pub fn jfn_web_clear_mediastation_session() -> Result<u64, String> {
    runtime()
        .map(|runtime| runtime.clear_session())
        .map_err(|error| error.message.to_string())
}

pub(crate) fn session_is_configured() -> bool {
    runtime()
        .map(|runtime| runtime.state.lock().session.is_some())
        .unwrap_or(false)
}

fn restore_persisted_session_on_startup() -> Result<bool, LoadFailure> {
    let runtime = runtime()?;
    let generation = runtime.state.lock().generation;
    let read_failure = |error: CredentialError| {
        LoadFailure::new(error.code(), "The saved session could not be read")
    };
    let Some(active) = WindowsCredentialStore::active()
        .load()
        .map_err(read_failure)?
    else {
        return Ok(false);
    };
    if parse_server_url(&jfn_config::server_url())? != active.base_url {
        return Err(LoadFailure::new(
            "credential_server_mismatch",
            "The saved session belongs to a different server",
        ));
    }
    let account_store = WindowsCredentialStore::account(&active.base_url, &active.user_id);
    // Older installations may only have an active session. Migrate it even
    // if its token has expired so Edit is available on the account screen.
    let previous = match account_store.load().map_err(read_failure)? {
        Some(saved) => saved,
        None => {
            account_store.save(&active).map_err(|error| {
                LoadFailure::new(error.code(), "The legacy account could not be saved")
            })?;
            active.clone()
        }
    };
    if previous.account_id() != active.account_id() {
        return Err(LoadFailure::new(
            "credential_account_mismatch",
            "The saved account does not match the active session",
        ));
    }
    let (stored, session) = connect_saved_account(&runtime.api, &previous)?;
    runtime.commit_persisted_session(generation, session, &stored, Some(&previous))?;
    Ok(true)
}

pub(crate) fn handle_danmaku_reference_message(
    layer: Option<Arc<Inner>>,
    args: Option<&ListValue>,
) -> bool {
    handle_danmaku_message(layer, args, false)
}

pub(crate) fn handle_danmaku_search_message(
    layer: Option<Arc<Inner>>,
    args: Option<&ListValue>,
) -> bool {
    handle_danmaku_message(layer, args, true)
}

fn handle_danmaku_message(
    layer: Option<Arc<Inner>>,
    args: Option<&ListValue>,
    search: bool,
) -> bool {
    let operation = if search {
        "danmaku_candidates"
    } else {
        "danmaku_association"
    };
    let Some(layer) = layer else {
        log_warn("Danmaku association rejected: web layer unavailable");
        return true;
    };
    let request_id = match parse_request_id(args) {
        Ok(id) => id,
        Err((id, failure)) => {
            dispatch_response(&layer, &id, operation, false, failure.payload());
            return true;
        }
    };
    let preparation = (|| -> Result<_, LoadFailure> {
        let input: Value =
            serde_json::from_str(&args.map(|a| list_string(a, 1)).unwrap_or_default())
                .map_err(|_| LoadFailure::new("invalid_reference", "弹幕关联格式无效"))?;
        let runtime = runtime()?;
        let (snapshot, guard) = runtime.begin_catalog_request(&request_id)?;
        let media_id = input["media_id"]
            .as_str()
            .ok_or_else(|| LoadFailure::new("invalid_reference", "缺少播放项目"))?;
        let source = runtime.active_playback_source(&snapshot, media_id)?;
        if input["play_session_id"].as_str() != source.play_session_id.as_deref()
            || input["task_id"].as_str()
                != Some(
                    runtime
                        .danmaku_generation
                        .load(Ordering::Relaxed)
                        .to_string()
                        .as_str(),
                )
        {
            return Err(LoadFailure::new(
                "playback_changed",
                "播放项目已切换，请重新打开弹幕设置",
            ));
        }
        Ok((runtime, snapshot, guard, source, input))
    })();
    let (runtime, snapshot, guard, source, input) = match preparation {
        Ok(value) => value,
        Err(failure) => {
            dispatch_response(&layer, &request_id, operation, false, failure.payload());
            return true;
        }
    };
    let worker_layer = Arc::clone(&layer);
    let worker_request_id = request_id.clone();
    let spawn = thread::Builder::new().name("mediastation-danmaku-reference".to_string()).spawn(move || {
        let _guard = guard;
        if search {
            let task_id = input["task_id"].as_str().unwrap_or_default().to_string();
            let current = || {
                let state = runtime.state.lock();
                DANMAKU_ENABLED.load(Ordering::Relaxed)
                    && runtime.danmaku_generation.load(Ordering::Relaxed).to_string() == task_id
                    && state.generation == snapshot.generation
                    && state.active_report.as_ref().is_some_and(|active| active.source.media_id == source.media_id
                        && active.source.play_session_id == source.play_session_id)
            };
            let result = (|| -> Result<Value, String> {
                let module = std::env::current_exe().map_err(|error| error.to_string())?
                    .parent().ok_or("播放器路径无效")?.join("danmaku");
                let request = json!({ "action": "candidates", "source": input["source"], "query": input["query"] });
                fetch_local_danmaku(&module, &jfn_paths::cache_dir().join("danmaku"), &request, current)
            })();
            match result {
                Ok(payload) if current() => dispatch_response(&worker_layer, &worker_request_id, operation, true, payload),
                Ok(_) => dispatch_response(&worker_layer, &worker_request_id, operation, false,
                    LoadFailure::new("playback_changed", "播放项目已切换").payload()),
                Err(error) => dispatch_response(&worker_layer, &worker_request_id, operation, false,
                    LoadFailure::dynamic("danmaku_search_failed", error).payload()),
            }
            return;
        }
        if !danmaku_sync_active(&snapshot) {
            let task = runtime.danmaku_generation.load(Ordering::Relaxed);
            let current = || {
                let state = runtime.state.lock();
                DANMAKU_ENABLED.load(Ordering::Relaxed) && runtime.danmaku_generation.load(Ordering::Relaxed) == task
                    && input["task_id"].as_str() == Some(task.to_string().as_str())
                    && danmaku_playback_matches(&state, &snapshot, &source)
            };
            let result = (|| -> Result<_, String> {
                let mut context = runtime.state.lock().active_danmaku.as_ref()
                    .filter(|active| active.matches(&snapshot, &source)).map(|active| active.context.clone())
                    .ok_or("本地弹幕尚未就绪，请稍后再试")?;
                if input["expected_revision"] != context["revision"] { return Err("弹幕设置已变化，请重新调整".to_string()); }
                let next_revision = context["revision"].as_str().and_then(|revision| revision.parse::<u64>().ok())
                    .and_then(|revision| revision.checked_add(1)).ok_or("本地弹幕修订号无效")?;
                let association = json!({ "source": input["source"], "episode_url": input["episode_url"],
                    "anime_title": input["anime_title"], "episode_title": input["episode_title"], "offset_seconds": input["offset_seconds"] });
                let module = std::env::current_exe().map_err(|error| error.to_string())?
                    .parent().ok_or("播放器路径无效")?.join("danmaku");
                let mut payload = fetch_local_danmaku(&module, &jfn_paths::cache_dir().join("danmaku"),
                    &json!({ "target": context["target"], "association": association }), current)?;
                if payload["status"] != "matched" { return Err("所选弹幕节目未能加载".to_string()); }
                let mut state = runtime.state.lock();
                if !DANMAKU_ENABLED.load(Ordering::Relaxed) || !danmaku_playback_matches(&state, &snapshot, &source)
                    || input["task_id"].as_str() != Some(task.to_string().as_str()) {
                    return Err("播放项目已切换".to_string());
                }
                let active = state.active_danmaku.as_mut().filter(|active| active.matches(&snapshot, &source))
                    .ok_or("播放项目已切换")?;
                if runtime.danmaku_generation.load(Ordering::Relaxed) != task || active.context["revision"] != input["expected_revision"] {
                    return Err("弹幕设置已变化，请重新调整".to_string());
                }
                payload["association"]["revision"] = json!(next_revision.to_string());
                context["association"] = payload["association"].clone();
                context["revision"] = json!(next_revision.to_string());
                write_local_danmaku_preference(&local_danmaku_preference_path(&jfn_paths::config_dir(), &snapshot.session, &source), &context)?;
                active.context = context.clone();
                let next_task = runtime.danmaku_generation.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
                payload["persistence"] = context["persistence"].clone();
                payload["notice"] = context["notice"].clone();
                payload["target"] = context["target"].clone();
                Ok((context, payload, next_task))
            })();
            match result {
                Ok((context, payload, task)) => {
                    dispatch_danmaku_context(&source, task, &context);
                    dispatch_danmaku_loaded(&source, task, &payload);
                    dispatch_response(&worker_layer, &worker_request_id, operation, true, context);
                },
                Err(error) => dispatch_response(&worker_layer, &worker_request_id, operation, false,
                    LoadFailure::dynamic("danmaku_local_apply_failed", error).payload()),
            }
            return;
        }
        match runtime.api.save_danmaku_association(&snapshot.session, &source.media_id, source.media_source_id.as_deref(), &input) {
            Ok(saved) => {
                let current = {
                    let state = runtime.state.lock();
                    state.generation == snapshot.generation && state.active_report.as_ref().is_some_and(|active|
                        active.source.media_id == source.media_id && active.source.media_source_id == source.media_source_id && active.source.play_session_id == source.play_session_id)
                };
                if current { runtime.start_active_danmaku(&snapshot, &source); }
                dispatch_response(&worker_layer, &worker_request_id, operation, true, saved);
            }
            Err(error) => {
                // Surface conflicts and refresh the form; never silently overwrite another device.
                match runtime.api.danmaku_context(&snapshot.session, &source.media_id, source.media_source_id.as_deref(), true) {
                    Ok(context) => {
                    let state = runtime.state.lock();
                    if state.generation == snapshot.generation && state.active_report.as_ref().is_some_and(|active| active.source.media_id == source.media_id && active.source.media_source_id == source.media_source_id && active.source.play_session_id == source.play_session_id) {
                        dispatch_danmaku_context(&source, runtime.danmaku_generation.load(Ordering::Relaxed), &context);
                    }
                    },
                    Err(refresh_error) => log_warn(&format!("Cannot refresh danmaku association after a rejected save: {refresh_error}")),
                }
                dispatch_response(&worker_layer, &worker_request_id, operation, false,
                    LoadFailure::dynamic("danmaku_sync_failed", format!("弹幕关联保存失败：{error}")).payload());
            }
        }
    });
    if let Err(error) = spawn {
        dispatch_response(
            &layer,
            &request_id,
            operation,
            false,
            LoadFailure::dynamic(
                "request_thread_failed",
                format!("无法启动弹幕同步任务：{error}"),
            )
            .payload(),
        );
    }
    true
}

pub(crate) fn handle_authenticate_message(
    layer: Option<Arc<Inner>>,
    args: Option<&ListValue>,
) -> bool {
    let Some(layer) = layer else {
        log_error("MediaStation authentication rejected: web layer unavailable");
        return true;
    };
    let request = match parse_auth_request(args) {
        Ok(request) => request,
        Err((request_id, failure)) => {
            dispatch_response(
                &layer,
                &request_id,
                OPERATION_AUTHENTICATE,
                false,
                failure.payload(),
            );
            return true;
        }
    };
    let runtime = match runtime() {
        Ok(runtime) => runtime,
        Err(failure) => {
            dispatch_response(
                &layer,
                &request.request_id,
                OPERATION_AUTHENTICATE,
                false,
                failure.payload(),
            );
            return true;
        }
    };
    let guard = match runtime.begin_auth_request(&request.request_id) {
        Ok(guard) => guard,
        Err(failure) => {
            dispatch_response(
                &layer,
                &request.request_id,
                OPERATION_AUTHENTICATE,
                false,
                failure.payload(),
            );
            return true;
        }
    };

    let request_id = request.request_id.clone();
    let spawn_request_id = request_id.clone();
    let expected_generation = guard.generation;
    let worker_layer = Arc::clone(&layer);
    let worker_runtime = Arc::clone(&runtime);
    let spawn = thread::Builder::new()
        .name("mediastation-authentication".to_string())
        .spawn(move || {
            let _guard = guard;
            match execute_authentication(&worker_runtime, expected_generation, &request) {
                Ok(payload) => dispatch_response(
                    &worker_layer,
                    &request_id,
                    OPERATION_AUTHENTICATE,
                    true,
                    payload,
                ),
                Err(failure) => dispatch_response(
                    &worker_layer,
                    &request_id,
                    OPERATION_AUTHENTICATE,
                    false,
                    failure.payload(),
                ),
            }
        });
    if let Err(error) = spawn {
        log_error(&format!(
            "MediaStation authentication worker could not start: kind={}",
            error.kind()
        ));
        dispatch_response(
            &layer,
            &spawn_request_id,
            OPERATION_AUTHENTICATE,
            false,
            LoadFailure::new(
                "request_thread_failed",
                "The native authentication worker could not be started",
            )
            .payload(),
        );
    }
    true
}

pub(crate) fn handle_session_status_message(
    layer: Option<Arc<Inner>>,
    args: Option<&ListValue>,
) -> bool {
    let Some(layer) = layer else {
        log_error("MediaStation session status rejected: web layer unavailable");
        return true;
    };
    let request_id = match parse_request_id(args) {
        Ok(request_id) => request_id,
        Err((request_id, failure)) => {
            dispatch_response(
                &layer,
                &request_id,
                OPERATION_SESSION_STATUS,
                false,
                failure.payload(),
            );
            return true;
        }
    };
    // The first page request restores credentials off the CEF/UI thread. In
    // particular, server capability discovery must not delay browser creation
    // or freeze its splash while the network times out. Restore at most once
    // so later status requests cannot undo logout or account changes.
    let worker_layer = Arc::clone(&layer);
    let worker_request_id = request_id.clone();
    let spawn = thread::Builder::new()
        .name("mediastation-session-status".to_string())
        .spawn(move || {
            let restored = STARTUP_SESSION.get_or_init(|| {
                let result = restore_persisted_session_on_startup();
                match &result {
                    Ok(true) => jfn_logging::log(
                        jfn_logging::CATEGORY_CEF,
                        jfn_logging::LEVEL_INFO,
                        "MediaStation native session restored from Windows Credential Manager",
                    ),
                    Ok(false) => {}
                    Err(failure) => log_error(&format!(
                        "MediaStation native session restore failed: code={}",
                        failure.code
                    )),
                }
                result
            });
            let response = runtime().and_then(|runtime| {
                if let Err(failure) = restored
                    && runtime.state.lock().session.is_none()
                {
                    return Err(failure.clone());
                }
                Ok(runtime.session_status_payload())
            });
            let (ok, payload) = match response {
                Ok(payload) => (true, payload),
                Err(failure) => (false, failure.payload()),
            };
            dispatch_response(
                &worker_layer,
                &worker_request_id,
                OPERATION_SESSION_STATUS,
                ok,
                payload,
            );
        });
    if let Err(error) = spawn {
        log_error(&format!(
            "MediaStation session status worker could not start: kind={}",
            error.kind()
        ));
        dispatch_response(
            &layer,
            &request_id,
            OPERATION_SESSION_STATUS,
            false,
            LoadFailure::new(
                "request_thread_failed",
                "The native session status worker could not be started",
            )
            .payload(),
        );
    }
    true
}

pub(crate) fn handle_logout_message(layer: Option<Arc<Inner>>, args: Option<&ListValue>) -> bool {
    let Some(layer) = layer else {
        log_error("MediaStation logout rejected: web layer unavailable");
        return true;
    };
    let request_id = match parse_request_id(args) {
        Ok(request_id) => request_id,
        Err((request_id, failure)) => {
            dispatch_response(
                &layer,
                &request_id,
                OPERATION_LOGOUT,
                false,
                failure.payload(),
            );
            return true;
        }
    };
    let runtime = match runtime() {
        Ok(runtime) => runtime,
        Err(failure) => {
            dispatch_response(
                &layer,
                &request_id,
                OPERATION_LOGOUT,
                false,
                failure.payload(),
            );
            return true;
        }
    };
    match runtime.logout_persisted_session() {
        Ok(deleted) => dispatch_response(
            &layer,
            &request_id,
            OPERATION_LOGOUT,
            true,
            json!({ "configured": false, "credentialDeleted": deleted }),
        ),
        Err(failure) => dispatch_response(
            &layer,
            &request_id,
            OPERATION_LOGOUT,
            false,
            failure.payload(),
        ),
    }
    true
}

pub(crate) fn handle_list_accounts_message(
    layer: Option<Arc<Inner>>,
    args: Option<&ListValue>,
) -> bool {
    let Some(layer) = layer else {
        log_error("MediaStation account list rejected: web layer unavailable");
        return true;
    };
    let request_id = match parse_request_id(args) {
        Ok(request_id) => request_id,
        Err((request_id, failure)) => {
            dispatch_response(
                &layer,
                &request_id,
                OPERATION_LIST_ACCOUNTS,
                false,
                failure.payload(),
            );
            return true;
        }
    };
    match WindowsCredentialStore::list_saved_accounts() {
        Ok(accounts) => {
            log_debug(&format!(
                "MediaStation saved accounts listed: count={}",
                accounts.len()
            ));
            match saved_accounts_payload(&accounts) {
                Ok(payload) => {
                    dispatch_response(&layer, &request_id, OPERATION_LIST_ACCOUNTS, true, payload)
                }
                Err(failure) => dispatch_response(
                    &layer,
                    &request_id,
                    OPERATION_LIST_ACCOUNTS,
                    false,
                    failure.payload(),
                ),
            }
        }
        Err(error) => {
            log_error(&format!(
                "MediaStation saved account enumeration failed: code={}",
                error.code()
            ));
            dispatch_response(
                &layer,
                &request_id,
                OPERATION_LIST_ACCOUNTS,
                false,
                json!({ "code": error.code(), "message": "The saved accounts could not be listed" }),
            )
        }
    }
    true
}

pub(crate) fn handle_switch_account_message(
    layer: Option<Arc<Inner>>,
    args: Option<&ListValue>,
) -> bool {
    let Some(layer) = layer else {
        log_error("MediaStation account switch rejected: web layer unavailable");
        return true;
    };
    let (request_id, account_id) = match parse_account_id_request(args) {
        Ok((request_id, account_id)) => (request_id, account_id),
        Err((request_id, failure)) => {
            dispatch_response(
                &layer,
                &request_id,
                OPERATION_SWITCH_ACCOUNT,
                false,
                failure.payload(),
            );
            return true;
        }
    };
    let runtime = match runtime() {
        Ok(runtime) => runtime,
        Err(failure) => {
            dispatch_response(
                &layer,
                &request_id,
                OPERATION_SWITCH_ACCOUNT,
                false,
                failure.payload(),
            );
            return true;
        }
    };
    let guard = match runtime.begin_auth_request(&request_id) {
        Ok(guard) => guard,
        Err(failure) => {
            dispatch_response(
                &layer,
                &request_id,
                OPERATION_SWITCH_ACCOUNT,
                false,
                failure.payload(),
            );
            return true;
        }
    };
    let worker_layer = Arc::clone(&layer);
    let spawn = thread::Builder::new()
        .name("mediastation-account-switch".to_string())
        .spawn(move || {
            let result = runtime.switch_to_saved_account(guard.generation, &account_id);
            let (ok, payload) = match result {
                Ok(payload) => (true, payload),
                Err(failure) => (false, failure.payload()),
            };
            dispatch_response(
                &worker_layer,
                &guard.request_id,
                OPERATION_SWITCH_ACCOUNT,
                ok,
                payload,
            );
        });
    if let Err(error) = spawn {
        log_error(&format!(
            "MediaStation switch worker could not start: kind={}",
            error.kind()
        ));
        dispatch_response(
            &layer,
            &request_id,
            OPERATION_SWITCH_ACCOUNT,
            false,
            LoadFailure::new(
                "request_thread_failed",
                "The switch worker could not be started",
            )
            .payload(),
        );
    }
    true
}

pub(crate) fn handle_delete_account_message(
    layer: Option<Arc<Inner>>,
    args: Option<&ListValue>,
) -> bool {
    let Some(layer) = layer else {
        log_error("MediaStation account deletion rejected: web layer unavailable");
        return true;
    };
    let (request_id, account_id) = match parse_account_id_request(args) {
        Ok(request) => request,
        Err((request_id, failure)) => {
            dispatch_response(
                &layer,
                &request_id,
                OPERATION_DELETE_ACCOUNT,
                false,
                failure.payload(),
            );
            return true;
        }
    };
    let runtime = match runtime() {
        Ok(runtime) => runtime,
        Err(failure) => {
            dispatch_response(
                &layer,
                &request_id,
                OPERATION_DELETE_ACCOUNT,
                false,
                failure.payload(),
            );
            return true;
        }
    };
    match runtime.delete_saved_account(&account_id) {
        Ok(payload) => {
            dispatch_response(&layer, &request_id, OPERATION_DELETE_ACCOUNT, true, payload)
        }
        Err(failure) => dispatch_response(
            &layer,
            &request_id,
            OPERATION_DELETE_ACCOUNT,
            false,
            failure.payload(),
        ),
    }
    true
}

pub(crate) fn handle_update_account_message(
    layer: Option<Arc<Inner>>,
    args: Option<&ListValue>,
) -> bool {
    let Some(layer) = layer else {
        log_error("MediaStation account update rejected: web layer unavailable");
        return true;
    };
    let request = match parse_update_account_request(args) {
        Ok(request) => request,
        Err((request_id, failure)) => {
            dispatch_response(
                &layer,
                &request_id,
                OPERATION_UPDATE_ACCOUNT,
                false,
                failure.payload(),
            );
            return true;
        }
    };
    let runtime = match runtime() {
        Ok(runtime) => runtime,
        Err(failure) => {
            dispatch_response(
                &layer,
                &request.request_id,
                OPERATION_UPDATE_ACCOUNT,
                false,
                failure.payload(),
            );
            return true;
        }
    };
    let guard = match runtime.begin_auth_request(&request.request_id) {
        Ok(guard) => guard,
        Err(failure) => {
            dispatch_response(
                &layer,
                &request.request_id,
                OPERATION_UPDATE_ACCOUNT,
                false,
                failure.payload(),
            );
            return true;
        }
    };

    let request_id = request.request_id.clone();
    let spawn_request_id = request_id.clone();
    let expected_generation = guard.generation;
    let worker_layer = Arc::clone(&layer);
    let worker_runtime = Arc::clone(&runtime);
    let spawn = thread::Builder::new()
        .name("mediastation-account-update".to_string())
        .spawn(move || {
            let _guard = guard;
            match execute_account_update(&worker_runtime, expected_generation, &request) {
                Ok(payload) => dispatch_response(
                    &worker_layer,
                    &request_id,
                    OPERATION_UPDATE_ACCOUNT,
                    true,
                    payload,
                ),
                Err(failure) => dispatch_response(
                    &worker_layer,
                    &request_id,
                    OPERATION_UPDATE_ACCOUNT,
                    false,
                    failure.payload(),
                ),
            }
        });
    if let Err(error) = spawn {
        log_error(&format!(
            "MediaStation account update worker could not start: kind={}",
            error.kind()
        ));
        dispatch_response(
            &layer,
            &spawn_request_id,
            OPERATION_UPDATE_ACCOUNT,
            false,
            LoadFailure::new(
                "request_thread_failed",
                "The native account update worker could not be started",
            )
            .payload(),
        );
    }
    true
}

pub(crate) fn handle_set_proxy_mode_message(
    layer: Option<Arc<Inner>>,
    args: Option<&ListValue>,
) -> bool {
    let Some(layer) = layer else {
        log_error("MediaStation global proxy setting rejected: web layer unavailable");
        return true;
    };
    let request = match parse_proxy_mode_request(args) {
        Ok(request) => request,
        Err((request_id, failure)) => {
            dispatch_response(
                &layer,
                &request_id,
                OPERATION_SET_PROXY_MODE,
                false,
                failure.payload(),
            );
            return true;
        }
    };
    let runtime = match runtime() {
        Ok(runtime) => runtime,
        Err(failure) => {
            dispatch_response(
                &layer,
                &request.request_id,
                OPERATION_SET_PROXY_MODE,
                false,
                failure.payload(),
            );
            return true;
        }
    };
    match runtime.set_global_proxy_mode(request.proxy) {
        Ok(payload) => dispatch_response(
            &layer,
            &request.request_id,
            OPERATION_SET_PROXY_MODE,
            true,
            payload,
        ),
        Err(failure) => dispatch_response(
            &layer,
            &request.request_id,
            OPERATION_SET_PROXY_MODE,
            false,
            failure.payload(),
        ),
    }
    true
}

pub(crate) fn handle_catalog_message(layer: Option<Arc<Inner>>, args: Option<&ListValue>) -> bool {
    let Some(layer) = layer else {
        log_error("MediaStation catalog request rejected: web layer unavailable");
        return true;
    };
    let request = match parse_catalog_request(args) {
        Ok(request) => request,
        Err((request_id, operation, failure)) => {
            dispatch_response(&layer, &request_id, operation, false, failure.payload());
            return true;
        }
    };
    let runtime = match runtime() {
        Ok(runtime) => runtime,
        Err(failure) => {
            dispatch_response(
                &layer,
                &request.request_id,
                request.operation.label(),
                false,
                failure.payload(),
            );
            return true;
        }
    };
    let (snapshot, guard) = match runtime.begin_catalog_request(&request.request_id) {
        Ok(active) => active,
        Err(failure) => {
            dispatch_response(
                &layer,
                &request.request_id,
                request.operation.label(),
                false,
                failure.payload(),
            );
            return true;
        }
    };
    let request_id = request.request_id.clone();
    let operation = request.operation.label();
    let spawn_request_id = request_id.clone();
    let worker_layer = Arc::clone(&layer);
    let worker_runtime = Arc::clone(&runtime);
    let spawn = thread::Builder::new()
        .name(format!("mediastation-{operation}"))
        .spawn(move || {
            let _guard = guard;
            match worker_runtime.with_session_retry(&snapshot, |session| {
                execute_catalog_request(&worker_runtime, session, &request)
            }) {
                Ok(payload) => {
                    dispatch_response(&worker_layer, &request_id, operation, true, payload)
                }
                Err(failure) => dispatch_response(
                    &worker_layer,
                    &request_id,
                    operation,
                    false,
                    failure.payload(),
                ),
            }
        });
    if let Err(error) = spawn {
        log_error(&format!(
            "MediaStation catalog worker could not start: operation={operation} kind={}",
            error.kind()
        ));
        dispatch_response(
            &layer,
            &spawn_request_id,
            operation,
            false,
            LoadFailure::new(
                "request_thread_failed",
                "The native catalog worker could not be started",
            )
            .payload(),
        );
    }
    true
}

pub(crate) fn handle_image_message(layer: Option<Arc<Inner>>, args: Option<&ListValue>) -> bool {
    let Some(layer) = layer else {
        log_error("MediaStation image request rejected: web layer unavailable");
        return true;
    };
    let request = match parse_image_request(args) {
        Ok(request) => request,
        Err((request_id, failure)) => {
            dispatch_response(
                &layer,
                &request_id,
                OPERATION_IMAGE,
                false,
                failure.payload(),
            );
            return true;
        }
    };
    let runtime = match runtime() {
        Ok(runtime) => runtime,
        Err(failure) => {
            dispatch_response(
                &layer,
                &request.request_id,
                OPERATION_IMAGE,
                false,
                failure.payload(),
            );
            return true;
        }
    };
    let (snapshot, guard) = match runtime.begin_image_request(&request.request_id) {
        Ok(active) => active,
        Err(failure) => {
            dispatch_response(
                &layer,
                &request.request_id,
                OPERATION_IMAGE,
                false,
                failure.payload(),
            );
            return true;
        }
    };
    let request_id = request.request_id.clone();
    let spawn_request_id = request_id.clone();
    let worker_layer = Arc::clone(&layer);
    let worker_runtime = Arc::clone(&runtime);
    let spawn = thread::Builder::new()
        .name("mediastation-image".to_string())
        .spawn(move || {
            let _guard = guard;
            match execute_image_request(&worker_runtime, &snapshot, &request) {
                Ok(payload) => {
                    dispatch_response(&worker_layer, &request_id, OPERATION_IMAGE, true, payload)
                }
                Err(failure) => dispatch_response(
                    &worker_layer,
                    &request_id,
                    OPERATION_IMAGE,
                    false,
                    failure.payload(),
                ),
            }
        });
    if let Err(error) = spawn {
        log_error(&format!(
            "MediaStation image worker could not start: kind={}",
            error.kind()
        ));
        dispatch_response(
            &layer,
            &spawn_request_id,
            OPERATION_IMAGE,
            false,
            LoadFailure::new(
                "request_thread_failed",
                "The native image worker could not be started",
            )
            .payload(),
        );
    }
    true
}

#[derive(Clone, Copy)]
enum CatalogOperation {
    Home,
    Recommendations,
    Items,
    Filters,
    Detail,
    SeriesEpisodes,
    PersonItems,
    Search,
    Favorites,
    SetFavorite,
    CacheStats,
    ClearImageCache,
}

impl CatalogOperation {
    const fn label(self) -> &'static str {
        match self {
            Self::Home => "home",
            Self::Recommendations => "recommendations",
            Self::Items => "items",
            Self::Filters => "filters",
            Self::Detail => "detail",
            Self::SeriesEpisodes => "series_episodes",
            Self::PersonItems => "person_items",
            Self::Search => "search",
            Self::Favorites => "favorites",
            Self::SetFavorite => "set_favorite",
            Self::CacheStats => "cache_stats",
            Self::ClearImageCache => "clear_image_cache",
        }
    }
}

struct CatalogRequest {
    request_id: String,
    operation: CatalogOperation,
    params: Value,
}

struct ImageRequest {
    request_id: String,
    key: String,
    image: MediaImageRef,
    max_width: u32,
}

fn parse_catalog_request(
    args: Option<&ListValue>,
) -> Result<CatalogRequest, (String, &'static str, LoadFailure)> {
    let request_id =
        parse_request_id(args).map_err(|(request_id, failure)| (request_id, "catalog", failure))?;
    let Some(args) = args else {
        unreachable!("parse_request_id rejects missing arguments")
    };
    if args.size() < 3
        || args.get_type(1).as_ref() != &sys::cef_value_type_t::VTYPE_STRING
        || args.get_type(2).as_ref() != &sys::cef_value_type_t::VTYPE_STRING
    {
        return Err((
            request_id,
            "catalog",
            LoadFailure::new(
                "invalid_request",
                "Catalog arguments are missing or invalid",
            ),
        ));
    }
    let raw_operation = list_string(args, 1);
    let operation = match raw_operation.as_str() {
        "home" => CatalogOperation::Home,
        "recommendations" => CatalogOperation::Recommendations,
        "items" => CatalogOperation::Items,
        "filters" => CatalogOperation::Filters,
        "detail" => CatalogOperation::Detail,
        "series_episodes" => CatalogOperation::SeriesEpisodes,
        "person_items" => CatalogOperation::PersonItems,
        "search" => CatalogOperation::Search,
        "favorites" => CatalogOperation::Favorites,
        "set_favorite" => CatalogOperation::SetFavorite,
        "cache_stats" => CatalogOperation::CacheStats,
        "clear_image_cache" => CatalogOperation::ClearImageCache,
        _ => {
            return Err((
                request_id,
                "catalog",
                LoadFailure::new("invalid_operation", "The catalog operation is unsupported"),
            ));
        }
    };
    let raw_params = list_string(args, 2);
    if raw_params.len() > 8_192 {
        return Err((
            request_id,
            operation.label(),
            LoadFailure::new("invalid_request", "The catalog request is too large"),
        ));
    }
    let params = serde_json::from_str::<Value>(&raw_params).map_err(|_| {
        (
            request_id.clone(),
            operation.label(),
            LoadFailure::new("invalid_request", "The catalog request is not valid JSON"),
        )
    })?;
    if !params.is_object() {
        return Err((
            request_id,
            operation.label(),
            LoadFailure::new(
                "invalid_request",
                "The catalog request must be a JSON object",
            ),
        ));
    }
    Ok(CatalogRequest {
        request_id,
        operation,
        params,
    })
}

fn parse_image_request(args: Option<&ListValue>) -> Result<ImageRequest, (String, LoadFailure)> {
    let request_id = parse_request_id(args)?;
    let Some(args) = args else {
        unreachable!("parse_request_id rejects missing arguments")
    };
    if args.size() < 3
        || args.get_type(1).as_ref() != &sys::cef_value_type_t::VTYPE_STRING
        || args.get_type(2).as_ref() != &sys::cef_value_type_t::VTYPE_INT
    {
        return Err((
            request_id,
            LoadFailure::new(
                "invalid_image_request",
                "Image arguments are missing or invalid",
            ),
        ));
    }
    let raw = list_string(args, 1);
    let (key, image, max_width) = parse_image_descriptor(&raw, args.int(2))
        .map_err(|failure| (request_id.clone(), failure))?;
    Ok(ImageRequest {
        request_id,
        key,
        image,
        max_width,
    })
}

fn parse_image_descriptor(
    raw: &str,
    raw_width: i32,
) -> Result<(String, MediaImageRef, u32), LoadFailure> {
    if raw.len() > 4_096 {
        return Err(LoadFailure::new(
            "invalid_image_request",
            "The image request is too large",
        ));
    }
    let value: Value = serde_json::from_str(raw).map_err(|_| {
        LoadFailure::new(
            "invalid_image_request",
            "The image request is not valid JSON",
        )
    })?;
    let object = value.as_object().ok_or_else(|| {
        LoadFailure::new(
            "invalid_image_request",
            "The image request must be an object",
        )
    })?;
    let required = |field: &str| {
        object
            .get(field)
            .and_then(Value::as_str)
            .map(str::to_string)
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| {
                LoadFailure::new(
                    "invalid_image_request",
                    "The image descriptor is incomplete",
                )
            })
    };
    let key = required("key")?;
    let item_id = required("itemId")?;
    let tag = required("tag")?;
    let image_type = match required("type")?.as_str() {
        "primary" => MediaImageType::Primary,
        "thumb" => MediaImageType::Thumb,
        "backdrop" => MediaImageType::Backdrop,
        "logo" => MediaImageType::Logo,
        _ => {
            return Err(LoadFailure::new(
                "invalid_image_request",
                "The image type is unsupported",
            ));
        }
    };
    let image_index = object
        .get("index")
        .and_then(Value::as_u64)
        .and_then(|value| u32::try_from(value).ok());
    let max_width = u32::try_from(raw_width).unwrap_or(0);
    if !(80..=2_000).contains(&max_width) {
        return Err(LoadFailure::new(
            "invalid_image_width",
            "The image width is outside the allowed range",
        ));
    }
    Ok((
        key,
        MediaImageRef {
            item_id,
            image_type,
            image_index,
            tag,
        },
        max_width,
    ))
}

fn execute_catalog_request(
    runtime: &MediaStationRuntime,
    snapshot: &SessionSnapshot,
    request: &CatalogRequest,
) -> Result<Value, LoadFailure> {
    runtime.ensure_generation(snapshot.generation)?;
    let payload = match request.operation {
        CatalogOperation::Home => {
            let refresh = bool_param(&request.params, "refresh", false)?;
            if !refresh {
                match runtime.home_cache.load(&snapshot.session) {
                    Ok(Some(cached)) => {
                        log_debug(&format!(
                            "MediaStation home snapshot hit: age_ms={}",
                            unix_time_ms().saturating_sub(cached.saved_at_ms)
                        ));
                        runtime.ensure_generation(snapshot.generation)?;
                        return Ok(with_home_cache_status(
                            cached.payload,
                            "hit",
                            Some(cached.saved_at_ms),
                            false,
                        ));
                    }
                    Ok(None) => log_debug("MediaStation home snapshot miss"),
                    Err(error) => {
                        log_error(&format!("MediaStation home snapshot read failed: {error}"));
                        if let Err(remove_error) = runtime.home_cache.remove(&snapshot.session) {
                            log_error(&format!(
                                "MediaStation invalid home snapshot could not be removed: {remove_error}"
                            ));
                        }
                    }
                }
            }
            let payload = home_payload(
                &runtime
                    .api
                    .load_home(&snapshot.session)
                    .map_err(|error| catalog_failure(request.operation, &error))?,
            );
            let cache_write_failed =
                if let Err(error) = runtime.home_cache.store(&snapshot.session, &payload) {
                    log_error(&format!("MediaStation home snapshot write failed: {error}"));
                    true
                } else {
                    false
                };
            with_home_cache_status(
                payload,
                if refresh { "refreshed" } else { "miss" },
                None,
                cache_write_failed,
            )
        }
        CatalogOperation::Recommendations => {
            let refresh = bool_param(&request.params, "refresh", false)?;
            if let Some(cached) = cached_recommendations(runtime, snapshot, !refresh)? {
                return Ok(cached);
            }
            // Only network refreshes serialize. Cached artwork stays readable during a slow refresh.
            let _refresh = runtime.recommendation_refresh.lock();
            if let Some(cached) = cached_recommendations(runtime, snapshot, false)? {
                return Ok(cached);
            }
            let items = runtime
                .api
                .load_home_recommendations(&snapshot.session)
                .map_err(|error| catalog_failure(request.operation, &error))?;
            runtime.ensure_generation(snapshot.generation)?;
            let payload =
                json!({ "items": items.iter().map(media_card_payload).collect::<Vec<_>>() });
            let saved_at_ms = unix_time_ms();
            let write_failed = if let Err(error) =
                runtime
                    .recommendation_cache
                    .lock()
                    .store(&snapshot.session, &payload, saved_at_ms)
            {
                log_error(&format!(
                    "MediaStation recommendation cache write failed: {error}"
                ));
                true
            } else {
                false
            };
            recommendation_payload(payload, saved_at_ms, "miss", write_failed)
        }
        CatalogOperation::Items => {
            let parent_id = required_param(&request.params, "parentId")?;
            let start_index = usize_param(&request.params, "startIndex", 0)?;
            let limit = usize_param(&request.params, "limit", 60)?;
            let item_type = optional_param(&request.params, "itemType")?;
            let genre = optional_param(&request.params, "genre")?;
            let sort = optional_param(&request.params, "sort")?;
            page_payload(
                &runtime
                    .api
                    .load_library_page_sorted(
                        &snapshot.session,
                        &parent_id,
                        start_index,
                        limit,
                        item_type.as_deref(),
                        genre.as_deref(),
                        sort.as_deref().unwrap_or("DateCreated"),
                    )
                    .map_err(|error| catalog_failure(request.operation, &error))?,
            )
        }
        CatalogOperation::Filters => {
            let parent_id = required_param(&request.params, "parentId")?;
            let collection_type = optional_param(&request.params, "collectionType")?;
            let filters = runtime
                .api
                .load_library_filters(&snapshot.session, &parent_id, collection_type.as_deref())
                .map_err(|error| catalog_failure(request.operation, &error))?;
            json!({
                "itemTypes": filters.item_types,
                "genres": filters.genres,
            })
        }
        CatalogOperation::Detail => {
            let media_id = required_param(&request.params, "mediaId")?;
            let refresh = bool_param(&request.params, "refresh", false)?;
            if !refresh {
                match runtime
                    .series_detail_cache
                    .lock()
                    .load(&snapshot.session, &media_id)
                {
                    Ok(Some(cached)) => {
                        log_debug(&format!(
                            "MediaStation series detail snapshot hit: age_ms={}",
                            unix_time_ms().saturating_sub(cached.saved_at_ms)
                        ));
                        runtime.ensure_generation(snapshot.generation)?;
                        return Ok(with_series_detail_cache_status(
                            cached.payload,
                            "hit",
                            Some(cached.saved_at_ms),
                            false,
                        ));
                    }
                    Ok(None) => log_debug("MediaStation series detail snapshot miss"),
                    Err(error) => {
                        log_error(&format!(
                            "MediaStation series detail snapshot read failed: {error}"
                        ));
                        if let Err(remove_error) = runtime
                            .series_detail_cache
                            .lock()
                            .remove(&snapshot.session, &media_id)
                        {
                            log_error(&format!(
                                "MediaStation invalid series detail snapshot could not be removed: {remove_error}"
                            ));
                        }
                    }
                }
            }
            let detail = detail_payload(
                &runtime
                    .api
                    .load_media_detail(&snapshot.session, &media_id)
                    .map_err(|error| catalog_failure(request.operation, &error))?,
            );
            let cache_write_failed = if detail
                .get("item")
                .and_then(|item| item.get("type"))
                .and_then(Value::as_str)
                == Some("Series")
            {
                if let Err(error) = runtime.series_detail_cache.lock().store_detail(
                    &snapshot.session,
                    &media_id,
                    &detail,
                ) {
                    log_error(&format!(
                        "MediaStation series detail snapshot write failed: {error}"
                    ));
                    true
                } else {
                    false
                }
            } else {
                false
            };
            with_series_detail_cache_status(
                detail,
                if refresh { "refreshed" } else { "miss" },
                None,
                cache_write_failed,
            )
        }
        CatalogOperation::SeriesEpisodes => {
            let series_id = required_param(&request.params, "seriesId")?;
            let season_id = optional_param(&request.params, "seasonId")?;
            let refresh = bool_param(&request.params, "refresh", false)?;
            if let Some(season_id) = season_id.as_deref()
                && !refresh
            {
                match runtime.series_detail_cache.lock().load_season(
                    &snapshot.session,
                    &series_id,
                    season_id,
                ) {
                    Ok(Some(cached)) => {
                        log_debug(&format!(
                            "MediaStation series season snapshot hit: age_ms={}",
                            unix_time_ms().saturating_sub(cached.saved_at_ms)
                        ));
                        runtime.ensure_generation(snapshot.generation)?;
                        return Ok(with_series_detail_cache_status(
                            cached.payload,
                            "hit",
                            Some(cached.saved_at_ms),
                            false,
                        ));
                    }
                    Ok(None) => log_debug("MediaStation series season snapshot miss"),
                    Err(error) => {
                        log_error(&format!(
                            "MediaStation series season snapshot read failed: {error}"
                        ));
                        if let Err(remove_error) = runtime
                            .series_detail_cache
                            .lock()
                            .remove(&snapshot.session, &series_id)
                        {
                            log_error(&format!(
                                "MediaStation invalid series season snapshot could not be removed: {remove_error}"
                            ));
                        }
                    }
                }
            }
            let episodes = runtime
                .api
                .load_series_episodes(&snapshot.session, &series_id, season_id.as_deref())
                .map_err(|error| catalog_failure(request.operation, &error))?;
            let episodes_payload =
                Value::Array(episodes.iter().map(media_card_payload).collect::<Vec<_>>());
            let payload = json!({ "episodes": &episodes_payload });
            let cache_write_failed = if let Some(season_id) = season_id.as_deref() {
                if let Err(error) = runtime.series_detail_cache.lock().store_season(
                    &snapshot.session,
                    &series_id,
                    season_id,
                    &episodes_payload,
                ) {
                    log_error(&format!(
                        "MediaStation series season snapshot write failed: {error}"
                    ));
                    true
                } else {
                    false
                }
            } else {
                false
            };
            with_series_detail_cache_status(
                payload,
                if refresh { "refreshed" } else { "miss" },
                None,
                cache_write_failed,
            )
        }
        CatalogOperation::PersonItems => {
            let person_id = required_param(&request.params, "personId")?;
            let start_index = usize_param(&request.params, "startIndex", 0)?;
            let limit = usize_param(&request.params, "limit", 60)?;
            page_payload(
                &runtime
                    .api
                    .load_person_page(&snapshot.session, &person_id, start_index, limit)
                    .map_err(|error| catalog_failure(request.operation, &error))?,
            )
        }
        CatalogOperation::Favorites => {
            let start_index = usize_param(&request.params, "startIndex", 0)?;
            let limit = usize_param(&request.params, "limit", 48)?;
            page_payload(
                &runtime
                    .api
                    .load_favorites_page(&snapshot.session, start_index, limit)
                    .map_err(|error| catalog_failure(request.operation, &error))?,
            )
        }
        CatalogOperation::SetFavorite => {
            let media_id = required_param(&request.params, "mediaId")?;
            let favorite = request
                .params
                .get("favorite")
                .and_then(Value::as_bool)
                .ok_or_else(|| LoadFailure::new("invalid_request", "favorite must be a boolean"))?;
            let actual = runtime
                .api
                .set_favorite(&snapshot.session, &media_id, favorite)
                .map_err(|error| catalog_failure(request.operation, &error))?;
            let mut cache_warning = false;
            if let Err(error) = runtime
                .series_detail_cache
                .lock()
                .remove(&snapshot.session, &media_id)
            {
                log_error(&format!(
                    "MediaStation favorite detail cache invalidation failed: {error}"
                ));
                cache_warning = true;
            }
            if let Err(error) = runtime.home_cache.remove(&snapshot.session) {
                log_error(&format!(
                    "MediaStation favorite home cache invalidation failed: {error}"
                ));
                cache_warning = true;
            }
            if let Err(error) = runtime.recommendation_cache.lock().update_favorite(
                &snapshot.session,
                &media_id,
                actual,
            ) {
                log_error(&format!(
                    "MediaStation recommendation favorite cache update failed: {error}"
                ));
                cache_warning = true;
            }
            json!({ "mediaId": media_id, "isFavorite": actual, "cacheWarning": cache_warning })
        }
        CatalogOperation::Search => {
            let query = required_param(&request.params, "query")?;
            let limit = usize_param(&request.params, "limit", 60)?;
            json!({
                "items": runtime
                    .api
                    .search_media(&snapshot.session, &query, limit)
                    .map_err(|error| catalog_failure(request.operation, &error))?
                    .iter()
                    .map(media_card_payload)
                    .collect::<Vec<_>>()
            })
        }
        CatalogOperation::CacheStats => image_cache_stats_payload(
            runtime
                .image_cache
                .lock()
                .stats()
                .map_err(|error| cache_failure("cache_stats_failed", &error))?,
        ),
        CatalogOperation::ClearImageCache => image_cache_stats_payload(
            runtime
                .image_cache
                .lock()
                .clear()
                .map_err(|error| cache_failure("cache_clear_failed", &error))?,
        ),
    };
    runtime.ensure_generation(snapshot.generation)?;
    Ok(payload)
}

fn cached_recommendations(
    runtime: &MediaStationRuntime,
    snapshot: &SessionSnapshot,
    allow_stale: bool,
) -> Result<Option<Value>, LoadFailure> {
    let cache = runtime.recommendation_cache.lock();
    let at_ms = unix_time_ms();
    let loaded = if allow_stale {
        cache.load_for_display(&snapshot.session, at_ms)
    } else {
        cache.load(&snapshot.session, at_ms)
    };
    match loaded {
        Ok(Some(cached)) => {
            runtime.ensure_generation(snapshot.generation)?;
            let status = if at_ms - cached.saved_at_ms >= HOME_RECOMMENDATION_TTL_MS {
                "stale"
            } else {
                "hit"
            };
            Ok(Some(recommendation_payload(
                cached.payload,
                cached.saved_at_ms,
                status,
                false,
            )))
        }
        Ok(None) => Ok(None),
        Err(error) => {
            log_error(&format!(
                "MediaStation recommendation cache read failed: {error}"
            ));
            cache
                .remove(&snapshot.session)
                .map_err(|error| cache_failure("recommendation_cache_remove_failed", &error))?;
            Ok(None)
        }
    }
}

fn recommendation_payload(
    mut payload: Value,
    saved_at_ms: u64,
    status: &str,
    write_failed: bool,
) -> Value {
    payload["cache"] = json!({
        "status": status,
        "savedAtMs": saved_at_ms,
        "expiresAtMs": saved_at_ms.saturating_add(HOME_RECOMMENDATION_TTL_MS),
        "writeFailed": write_failed,
    });
    payload
}

fn execute_image_request(
    runtime: &MediaStationRuntime,
    snapshot: &SessionSnapshot,
    request: &ImageRequest,
) -> Result<Value, LoadFailure> {
    runtime.ensure_generation(snapshot.generation)?;
    let cache_key = image_cache_key(&snapshot.session, &request.image, request.max_width);
    let cache_lookup = runtime.image_cache.lock().get(&cache_key);
    let (image, cache_status, cache_write_failed) = match cache_lookup {
        Ok(Some(image)) => (image, "disk", false),
        Ok(None) => download_and_cache_image(runtime, snapshot, request, &cache_key)?,
        Err(error) => {
            log_error(&format!("MediaStation image cache read failed: {error}"));
            if let Err(remove_error) = runtime.image_cache.lock().remove(&cache_key) {
                log_error(&format!(
                    "MediaStation invalid image cache entry could not be removed: {remove_error}"
                ));
            }
            download_and_cache_image(runtime, snapshot, request, &cache_key)?
        }
    };
    runtime.ensure_generation(snapshot.generation)?;
    let encoded = base64::engine::general_purpose::STANDARD.encode(image.bytes);
    Ok(json!({
        "key": request.key,
        "dataUrl": format!("data:{};base64,{encoded}", image.content_type),
        "cache": cache_status,
        "cacheWriteFailed": cache_write_failed,
    }))
}

fn download_and_cache_image(
    runtime: &MediaStationRuntime,
    snapshot: &SessionSnapshot,
    request: &ImageRequest,
    cache_key: &str,
) -> Result<(jfn_mediastation::MediaImage, &'static str, bool), LoadFailure> {
    let image = runtime
        .api
        .download_media_image(
            &snapshot.session,
            &request.image,
            request.max_width,
            MAX_IMAGE_BYTES,
        )
        .map_err(|error| {
            log_error(&format!(
                "MediaStation image request failed: code={}",
                api_error_code(&error)
            ));
            LoadFailure::new("image_load_failed", "The media image could not be loaded")
        })?;
    let cache_write_failed = if let Err(error) = runtime.image_cache.lock().put(cache_key, &image) {
        log_error(&format!("MediaStation image cache write failed: {error}"));
        true
    } else {
        false
    };
    Ok((image, "network", cache_write_failed))
}

fn required_param(params: &Value, field: &'static str) -> Result<String, LoadFailure> {
    params
        .get(field)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty() && value.len() <= 512)
        .map(str::to_string)
        .ok_or_else(|| LoadFailure::new("invalid_request", "A required request field is invalid"))
}

fn optional_param(params: &Value, field: &'static str) -> Result<Option<String>, LoadFailure> {
    match params.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => {
            let value = value.trim();
            if value.is_empty() {
                Ok(None)
            } else if value.len() <= 512 {
                Ok(Some(value.to_string()))
            } else {
                Err(LoadFailure::new(
                    "invalid_request",
                    "An optional request field is too large",
                ))
            }
        }
        Some(_) => Err(LoadFailure::new(
            "invalid_request",
            "An optional request field has an invalid type",
        )),
    }
}

fn bool_param(params: &Value, field: &'static str, default: bool) -> Result<bool, LoadFailure> {
    match params.get(field) {
        None => Ok(default),
        Some(value) => value.as_bool().ok_or_else(|| {
            LoadFailure::new(
                "invalid_request",
                "A catalog boolean parameter has an invalid type",
            )
        }),
    }
}

fn unix_time_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

fn with_home_cache_status(
    mut payload: Value,
    status: &'static str,
    saved_at_ms: Option<u64>,
    write_failed: bool,
) -> Value {
    if let Some(object) = payload.as_object_mut() {
        object.insert(
            "cache".to_string(),
            json!({
                "status": status,
                "savedAtMs": saved_at_ms,
                "writeFailed": write_failed,
            }),
        );
    }
    payload
}

fn with_series_detail_cache_status(
    mut payload: Value,
    status: &'static str,
    saved_at_ms: Option<u64>,
    write_failed: bool,
) -> Value {
    if let Some(object) = payload.as_object_mut() {
        object.insert(
            "cache".to_string(),
            json!({
                "status": status,
                "savedAtMs": saved_at_ms,
                "writeFailed": write_failed,
            }),
        );
    }
    payload
}

fn image_cache_stats_payload(stats: crate::mediastation_cache::ImageCacheStats) -> Value {
    json!({
        "imageBytes": stats.bytes,
        "imageCount": stats.count,
    })
}

fn cache_failure(code: &'static str, error: &impl std::fmt::Display) -> LoadFailure {
    log_error(&format!(
        "MediaStation cache operation failed: code={code} error={error}"
    ));
    LoadFailure::new(code, "The MediaStation cache operation failed")
}

fn usize_param(params: &Value, field: &'static str, default: usize) -> Result<usize, LoadFailure> {
    params
        .get(field)
        .map(|value| {
            value
                .as_u64()
                .and_then(|value| usize::try_from(value).ok())
                .ok_or_else(|| {
                    LoadFailure::new("invalid_request", "A numeric request field is invalid")
                })
        })
        .unwrap_or(Ok(default))
}

fn catalog_failure(operation: CatalogOperation, error: &ApiError) -> LoadFailure {
    if matches!(
        error,
        ApiError::HttpStatus {
            status_code: 401,
            ..
        }
    ) {
        return session_unauthorized();
    }
    log_error(&format!(
        "MediaStation catalog request failed: operation={} code={}",
        operation.label(),
        api_error_code(error)
    ));
    LoadFailure::new(
        "catalog_load_failed",
        "The MediaStation catalog request failed",
    )
}

fn home_payload(home: &MediaHome) -> Value {
    json!({
        "libraries": home.libraries.iter().map(media_card_payload).collect::<Vec<_>>(),
        "resume": home.resume.iter().map(media_card_payload).collect::<Vec<_>>(),
        "latest": home.latest.iter().map(media_card_payload).collect::<Vec<_>>(),
        "latestSections": home.latest_by_library.iter().map(|section| json!({
            "library": media_card_payload(&section.library),
            "items": section.items.iter().map(media_card_payload).collect::<Vec<_>>(),
        })).collect::<Vec<_>>(),
    })
}

fn page_payload(page: &MediaPage) -> Value {
    json!({
        "items": page.items.iter().map(media_card_payload).collect::<Vec<_>>(),
        "startIndex": page.start_index,
        "nextStartIndex": page.start_index.saturating_add(page.items.len()),
        "totalRecordCount": page.total_record_count,
    })
}

fn detail_payload(detail: &MediaDetail) -> Value {
    json!({
        "item": media_card_payload(&detail.item),
        "episodes": detail.episodes.iter().map(media_card_payload).collect::<Vec<_>>(),
        "seasons": detail.seasons.iter().map(|season| json!({
            "id": season.id,
            "title": season.title,
            "indexNumber": season.index_number,
            "episodeCount": season.episode_count,
        })).collect::<Vec<_>>(),
        "seasonCount": detail.season_count,
        "episodeCount": detail.episode_count,
        "people": detail.people.iter().map(|person| json!({
            "id": person.id,
            "name": person.name,
            "role": person.role,
            "type": person.person_type,
            "primaryImage": person.primary_image.as_ref().map(image_ref_payload),
        })).collect::<Vec<_>>(),
        "sources": detail.sources.iter().map(media_source_option_payload).collect::<Vec<_>>(),
    })
}

/// 片源版本选择所需的元数据。服务端文件系统 `Path` 与播放直链都不下发。
fn media_source_option_payload(source: &MediaSourceOption) -> Value {
    json!({
        "id": source.id,
        "container": source.container,
        "width": source.width,
        "height": source.height,
        "videoCodec": source.video_codec,
        "dynamicRange": source.dynamic_range,
        "bitDepth": source.bit_depth,
        "bitrate": source.bitrate,
        "sizeBytes": source.size_bytes,
        "isRemote": source.is_remote,
        "supportsDirectPlay": source.supports_direct_play,
    })
}

fn media_card_payload(card: &MediaCard) -> Value {
    json!({
        "id": card.id,
        "title": card.title,
        "type": card.media_type,
        "overview": card.overview,
        "collectionType": card.collection_type,
        "year": card.year,
        "durationMs": card.duration_ms,
        "resumePositionMs": card.resume_position_ms,
        "played": card.played,
        "isFavorite": card.is_favorite,
        "lastPlayedAt": card.last_played_at,
        "indexNumber": card.index_number,
        "parentIndexNumber": card.parent_index_number,
        "childCount": card.child_count,
        "recursiveItemCount": card.recursive_item_count,
        "parentId": card.parent_id,
        "seasonId": card.season_id,
        "seriesId": card.series_id,
        "seriesName": card.series_name,
        "communityRating": card.community_rating,
        "officialRating": card.official_rating,
        "genres": card.genres,
        "videoCodec": card.video_codec,
        "videoProfile": card.video_profile,
        "videoWidth": card.video_width,
        "videoHeight": card.video_height,
        "dynamicRange": card.dynamic_range,
        "playable": card.is_playable(),
        "primaryImage": card.primary_image.as_ref().map(image_ref_payload),
        "landscapeImage": card.landscape_image.as_ref().map(image_ref_payload),
        "backdropImage": card.backdrop_image.as_ref().map(image_ref_payload),
        "logoImage": card.logo_image.as_ref().map(image_ref_payload),
    })
}

fn image_ref_payload(image: &MediaImageRef) -> Value {
    let image_type = match image.image_type {
        MediaImageType::Primary => "primary",
        MediaImageType::Thumb => "thumb",
        MediaImageType::Backdrop => "backdrop",
        MediaImageType::Logo => "logo",
    };
    let index = image.image_index.unwrap_or(0);
    json!({
        "key": format!("{}:{image_type}:{index}:{}", image.item_id, image.tag),
        "itemId": image.item_id,
        "type": image_type,
        "index": image.image_index,
        "tag": image.tag,
    })
}

struct AuthRequest {
    request_id: String,
    base_url: Url,
    username: String,
    password: String,
    connection: MediaStationConnectionProfile,
}

struct UpdateAccountRequest {
    request_id: String,
    account_id: String,
    username: String,
    password: String,
    connection: MediaStationConnectionProfile,
}

struct ProxyModeRequest {
    request_id: String,
    proxy: MediaStationProxyMode,
}

fn parse_auth_request(args: Option<&ListValue>) -> Result<AuthRequest, (String, LoadFailure)> {
    let request_id = parse_request_id(args)?;
    let Some(args) = args else {
        unreachable!("parse_request_id rejects missing arguments")
    };
    if args.size() != 4 && args.size() != 5 {
        return Err((
            request_id,
            LoadFailure::new("invalid_request", "Authentication arguments are missing"),
        ));
    }
    for index in 1..4 {
        if args.get_type(index).as_ref() != &sys::cef_value_type_t::VTYPE_STRING {
            return Err((
                request_id,
                LoadFailure::new(
                    "invalid_request",
                    "Authentication arguments must be strings",
                ),
            ));
        }
    }
    let raw_base_url = list_string(args, 1);
    let base_url =
        parse_server_url(&raw_base_url).map_err(|failure| (request_id.clone(), failure))?;
    let username = list_string(args, 2);
    if !valid_text(&username, MAX_USERNAME_LEN) {
        return Err((
            request_id,
            LoadFailure::new("invalid_username", "The username is empty or invalid"),
        ));
    }
    let password = list_string(args, 3);
    if password.len() > MAX_PASSWORD_LEN {
        return Err((
            request_id,
            LoadFailure::new("invalid_password", "The password is too long"),
        ));
    }
    let connection = if args.size() == 4 {
        parse_client_connection("mediastation_windows")
            .map_err(|failure| (request_id.clone(), failure))?
    } else {
        if args.get_type(4).as_ref() != &sys::cef_value_type_t::VTYPE_STRING {
            return Err((
                request_id,
                LoadFailure::new(
                    "invalid_request",
                    "Authentication arguments must be strings",
                ),
            ));
        }
        parse_client_connection(&list_string(args, 4))
            .map_err(|failure| (request_id.clone(), failure))?
    };
    Ok(AuthRequest {
        request_id,
        base_url,
        username,
        password,
        connection,
    })
}

fn parse_request_id(args: Option<&ListValue>) -> Result<String, (String, LoadFailure)> {
    let Some(args) = args else {
        return Err((
            String::new(),
            LoadFailure::new("invalid_request", "Request arguments are missing"),
        ));
    };
    let request_id =
        if args.size() > 0 && args.get_type(0).as_ref() == &sys::cef_value_type_t::VTYPE_STRING {
            list_string(args, 0)
        } else {
            String::new()
        };
    if !valid_identifier(&request_id, MAX_REQUEST_ID_LEN) {
        return Err((
            request_id,
            LoadFailure::new(
                "invalid_request_id",
                "The request identifier is empty or invalid",
            ),
        ));
    }
    Ok(request_id)
}

fn parse_account_id_request(
    args: Option<&ListValue>,
) -> Result<(String, String), (String, LoadFailure)> {
    let request_id = parse_request_id(args)?;
    let Some(args) = args else {
        unreachable!("parse_request_id rejects missing arguments")
    };
    let account_id = parse_account_id(args, 1).map_err(|failure| (request_id.clone(), failure))?;
    Ok((request_id, account_id))
}

fn parse_proxy_mode_request(
    args: Option<&ListValue>,
) -> Result<ProxyModeRequest, (String, LoadFailure)> {
    let request_id = parse_request_id(args)?;
    let Some(args) = args else {
        unreachable!("parse_request_id rejects missing arguments")
    };
    if args.size() != 2 || args.get_type(1).as_ref() != &sys::cef_value_type_t::VTYPE_STRING {
        return Err((
            request_id,
            LoadFailure::new("invalid_request", "Global proxy mode arguments are invalid"),
        ));
    }
    let proxy = MediaStationProxyMode::parse(&list_string(args, 1)).ok_or_else(|| {
        (
            request_id.clone(),
            LoadFailure::new(
                "invalid_proxy_mode",
                "The selected global proxy mode is invalid",
            ),
        )
    })?;
    Ok(ProxyModeRequest { request_id, proxy })
}

fn parse_update_account_request(
    args: Option<&ListValue>,
) -> Result<UpdateAccountRequest, (String, LoadFailure)> {
    let request_id = parse_request_id(args)?;
    let Some(args) = args else {
        unreachable!("parse_request_id rejects missing arguments")
    };
    if args.size() != 5 {
        return Err((
            request_id,
            LoadFailure::new("invalid_request", "Account update arguments are missing"),
        ));
    }
    let account_id = parse_account_id(args, 1).map_err(|failure| (request_id.clone(), failure))?;
    for index in 2..5 {
        if args.get_type(index).as_ref() != &sys::cef_value_type_t::VTYPE_STRING {
            return Err((
                request_id,
                LoadFailure::new(
                    "invalid_request",
                    "Account update arguments must be strings",
                ),
            ));
        }
    }
    let username = list_string(args, 2);
    if !valid_text(&username, MAX_USERNAME_LEN) {
        return Err((
            request_id,
            LoadFailure::new("invalid_username", "The username is empty or invalid"),
        ));
    }
    let password = list_string(args, 3);
    if password.len() > MAX_PASSWORD_LEN {
        return Err((
            request_id,
            LoadFailure::new("invalid_password", "The password is too long"),
        ));
    }
    let connection = parse_client_connection(&list_string(args, 4))
        .map_err(|failure| (request_id.clone(), failure))?;
    Ok(UpdateAccountRequest {
        request_id,
        account_id,
        username,
        password,
        connection,
    })
}

fn configured_proxy_mode() -> MediaStationProxyMode {
    match jfn_config::media_station_proxy_mode().as_str() {
        "direct" => MediaStationProxyMode::Direct,
        "system" => MediaStationProxyMode::System,
        value => {
            log_error(&format!(
                "MediaStation global proxy setting is invalid and was ignored: mode={value}"
            ));
            MediaStationProxyMode::Direct
        }
    }
}

fn parse_client_connection(
    client_profile: &str,
) -> Result<MediaStationConnectionProfile, LoadFailure> {
    let client = MediaStationClientProfile::parse(client_profile).ok_or_else(|| {
        LoadFailure::new(
            "invalid_client_profile",
            "The selected server client profile is invalid",
        )
    })?;
    let connection = MediaStationConnectionProfile {
        client,
        proxy: configured_proxy_mode(),
    };
    if !connection.is_supported() {
        return Err(LoadFailure::new(
            "invalid_connection_profile",
            "The selected client and proxy combination is not supported",
        ));
    }
    Ok(connection)
}

fn runtime_session_from_stored(
    stored: &StoredSession,
    authorization: String,
) -> Result<MediaStationSession, ApiError> {
    stored.to_session_with_proxy(authorization, configured_proxy_mode())
}

fn discover_session_protocol_extensions(
    api: &MediaStationApiClient,
    mut session: MediaStationSession,
) -> Result<MediaStationSession, ApiError> {
    let extensions = api.load_protocol_extensions(&session)?;
    if let Some(policy) = extensions.update_download_policy() {
        match SystemTime::now().duration_since(UNIX_EPOCH) {
            Ok(elapsed) => {
                let expires_at = elapsed.as_secs().saturating_add(policy.max_age_seconds);
                if jfn_config::set_cached_update_download_sources(
                    &policy.sources.join("\n"),
                    expires_at,
                ) {
                    jfn_config::settings_save_async();
                } else {
                    log_error("MediaStation server update download policy could not be cached");
                }
            }
            Err(error) => log_error(&format!(
                "MediaStation server update download policy cache clock failed: {error}"
            )),
        }
    } else if jfn_config::clear_cached_update_download_sources() {
        jfn_config::settings_save_async();
    }
    session.set_protocol_extensions(extensions);
    Ok(session)
}

fn parse_account_id(args: &ListValue, index: usize) -> Result<String, LoadFailure> {
    if args.size() <= index || args.get_type(index).as_ref() != &sys::cef_value_type_t::VTYPE_STRING
    {
        return Err(LoadFailure::new(
            "invalid_account_id",
            "The account identifier is missing or invalid",
        ));
    }
    let account_id = list_string(args, index);
    if account_id.len() != ACCOUNT_ID_LEN
        || !account_id
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(LoadFailure::new(
            "invalid_account_id",
            "The account identifier is invalid",
        ));
    }
    Ok(account_id)
}

fn saved_accounts_payload(accounts: &[SavedAccount]) -> Result<Value, LoadFailure> {
    let mut grouped: BTreeMap<String, Vec<&SavedAccount>> = BTreeMap::new();
    for account in accounts {
        grouped
            .entry(account.session.base_url.as_str().to_string())
            .or_default()
            .push(account);
    }
    if grouped.values().any(|accounts| {
        let expected = accounts[0].session.connection.client;
        accounts
            .iter()
            .any(|account| account.session.connection.client != expected)
    }) {
        return Err(LoadFailure::new(
            "server_connection_mismatch",
            "Saved users for the same server have inconsistent connection profiles",
        ));
    }
    Ok(json!({
        "servers": grouped
            .into_iter()
            .map(|(base_url, accounts)| json!({
                "serverId": server_id_from_base_url(&accounts[0].session.base_url),
                "baseUrl": base_url,
                "clientProfile": accounts[0].session.connection.client.as_str(),
                "users": accounts.into_iter().map(|account| json!({
                    "accountId": account.account_id,
                    "userId": account.session.user_id,
                    "userName": account.session.user_name,
                })).collect::<Vec<_>>(),
            }))
            .collect::<Vec<_>>(),
    }))
}

fn account_public_payload(account_id: &str, stored: &StoredSession, configured: bool) -> Value {
    json!({
        "configured": configured,
        "accountId": account_id,
        "serverId": server_id_from_base_url(&stored.base_url),
        "baseUrl": stored.base_url.as_str(),
        "userId": stored.user_id,
        "userName": stored.user_name,
        "clientProfile": stored.connection.client.as_str(),
    })
}

fn server_id_from_base_url(base_url: &Url) -> String {
    let digest = Sha256::digest(base_url.as_str().as_bytes());
    format!("{digest:x}")
}

fn authenticate_account(
    api: &MediaStationApiClient,
    base_url: &Url,
    username: &str,
    password: &str,
    connection: MediaStationConnectionProfile,
) -> Result<StoredSession, LoadFailure> {
    let authorization = native_authorization_header(base_url, None, connection.client)?;
    let authenticated = api
        .authenticate_with_profile(base_url, username, password, &authorization, connection)
        .map_err(|error| authentication_failure(&error))?;
    let access_token = authenticated.access_token_secret().to_string();
    StoredSession::new_with_profile(
        authenticated.base_url,
        authenticated.user_id,
        authenticated.user_name,
        access_token,
        connection,
    )
    .and_then(|stored| stored.with_login(username.trim(), password))
    .map_err(|error| {
        log_error(&format!(
            "MediaStation authenticated session was rejected: code={}",
            error.code()
        ));
        LoadFailure::new(error.code(), "The authenticated session is invalid")
    })
}

fn validated_session(
    api: &MediaStationApiClient,
    stored: &StoredSession,
) -> Result<MediaStationSession, LoadFailure> {
    let authorization = native_authorization_header(
        &stored.base_url,
        Some(stored.access_token_secret()),
        stored.connection.client,
    )?;
    let session = runtime_session_from_stored(stored, authorization).map_err(|error| {
        LoadFailure::new(
            api_error_code(&error),
            "The authenticated session is invalid",
        )
    })?;
    discover_session_protocol_extensions(api, session).map_err(|error| {
        if let ApiError::HttpStatus { status_code, .. } = error {
            log_error(&format!(
                "MediaStation System/Info failed: http_status={status_code}"
            ));
            if status_code == 401 {
                return session_unauthorized();
            }
            return LoadFailure::dynamic(
                "server_capabilities_http_error",
                format!("无法读取服务器信息（HTTP {status_code}）"),
            );
        }
        log_error(&format!(
            "MediaStation System/Info failed: code={}",
            api_error_code(&error)
        ));
        LoadFailure::new(
            "server_capabilities_unavailable",
            "The server capabilities could not be loaded",
        )
    })
}

fn session_unauthorized() -> LoadFailure {
    LoadFailure::new(
        "session_unauthorized",
        "The server rejected the access token",
    )
}

fn reauthenticate_account(
    api: &MediaStationApiClient,
    previous: &StoredSession,
) -> Result<(StoredSession, MediaStationSession), LoadFailure> {
    let (username, password) = previous.login_secret().ok_or_else(|| {
        LoadFailure::new("saved_login_required", "The saved account needs a password")
    })?;
    let connection = MediaStationConnectionProfile {
        client: previous.connection.client,
        proxy: configured_proxy_mode(),
    };
    let stored = authenticate_account(api, &previous.base_url, username, password, connection)
        .map_err(|failure| {
            if failure.code == "invalid_credentials" {
                LoadFailure::new("saved_login_invalid", "The server rejected the saved login")
            } else {
                failure
            }
        })?;
    if stored.account_id() != previous.account_id() {
        return Err(LoadFailure::new(
            "account_identity_changed",
            "The authenticated user does not match the saved account",
        ));
    }
    // A fresh token must work before either persisted entry is replaced.
    // A second 401 is final, never another password request.
    let session = validated_session(api, &stored)?;
    Ok((stored, session))
}

fn connect_saved_account(
    api: &MediaStationApiClient,
    stored: &StoredSession,
) -> Result<(StoredSession, MediaStationSession), LoadFailure> {
    match validated_session(api, stored) {
        Ok(session) => Ok((stored.clone(), session)),
        Err(failure) if failure.code == "session_unauthorized" => {
            reauthenticate_account(api, stored)
        }
        Err(failure) => Err(failure),
    }
}

fn execute_authentication(
    runtime: &MediaStationRuntime,
    expected_generation: u64,
    request: &AuthRequest,
) -> Result<Value, LoadFailure> {
    ensure_server_connection_profile(&request.base_url, request.connection)?;
    let stored = authenticate_account(
        &runtime.api,
        &request.base_url,
        &request.username,
        &request.password,
        request.connection,
    )?;
    let session = validated_session(&runtime.api, &stored)?;
    runtime.commit_persisted_session(expected_generation, session, &stored, None)
}

fn execute_account_update(
    runtime: &MediaStationRuntime,
    expected_generation: u64,
    request: &UpdateAccountRequest,
) -> Result<Value, LoadFailure> {
    let store = WindowsCredentialStore::account_by_id(&request.account_id).map_err(|error| {
        LoadFailure::new(error.code(), "The selected account identifier is invalid")
    })?;
    let previous = store
        .load()
        .map_err(|error| {
            log_error(&format!(
                "MediaStation saved account read before authentication update failed: code={}",
                error.code()
            ));
            LoadFailure::new(error.code(), "The selected account could not be read")
        })?
        .ok_or_else(|| {
            LoadFailure::new(
                "account_not_found",
                "The selected account is no longer available",
            )
        })?;
    if previous.account_id() != request.account_id {
        return Err(LoadFailure::new(
            "credential_account_mismatch",
            "The selected credential does not match its account identifier",
        ));
    }
    if request.connection.client != previous.connection.client {
        return Err(LoadFailure::new(
            "server_connection_mismatch",
            "The server client profile cannot be changed while updating a user",
        ));
    }

    let stored = authenticate_account(
        &runtime.api,
        &previous.base_url,
        &request.username,
        &request.password,
        request.connection,
    )?;
    runtime.update_saved_account(expected_generation, &request.account_id, &stored)
}

fn ensure_server_connection_profile(
    base_url: &Url,
    requested: MediaStationConnectionProfile,
) -> Result<(), LoadFailure> {
    let accounts = WindowsCredentialStore::list_saved_accounts().map_err(|error| {
        log_error(&format!(
            "MediaStation saved account read before authentication failed: code={}",
            error.code()
        ));
        LoadFailure::new(
            error.code(),
            "The saved server connection profile could not be read",
        )
    })?;
    if saved_server_client_profile_conflicts(&accounts, base_url, requested.client) {
        return Err(LoadFailure::new(
            "server_connection_mismatch",
            "This server already uses a different client profile",
        ));
    }
    Ok(())
}

fn saved_server_client_profile_conflicts(
    accounts: &[SavedAccount],
    base_url: &Url,
    requested: MediaStationClientProfile,
) -> bool {
    accounts.iter().any(|account| {
        account.session.base_url == *base_url && account.session.connection.client != requested
    })
}

fn persist_active_session(
    stored: &StoredSession,
    expected_account: Option<&StoredSession>,
) -> Result<(), LoadFailure> {
    let account_store = WindowsCredentialStore::account(&stored.base_url, &stored.user_id);
    let active_store = WindowsCredentialStore::active();
    let previous_account = account_store.load().map_err(|error| {
        log_error(&format!(
            "MediaStation account credential snapshot failed: code={}",
            error.code()
        ));
        LoadFailure::new(
            error.code(),
            "The existing MediaStation account could not be read securely",
        )
    })?;
    if expected_account.is_some() && previous_account.as_ref() != expected_account {
        return Err(session_changed());
    }
    if previous_account
        .as_ref()
        .is_some_and(|session| session.account_id() != stored.account_id())
    {
        return Err(LoadFailure::new(
            "credential_account_mismatch",
            "The saved account credential does not match its identifier",
        ));
    }
    let previous_active = active_store.load().map_err(|error| {
        log_error(&format!(
            "MediaStation active credential snapshot failed: code={}",
            error.code()
        ));
        LoadFailure::new(
            error.code(),
            "The existing MediaStation session could not be read securely",
        )
    })?;
    let previous_server_url = jfn_config::server_url();
    let server_changed = previous_server_url != stored.base_url.as_str();
    if server_changed {
        jfn_config::set_server_url(stored.base_url.as_str());
        if !jfn_config::settings_save() {
            jfn_config::set_server_url(&previous_server_url);
            log_error("MediaStation server URL persistence failed");
            return Err(LoadFailure::new(
                "settings_write_failed",
                "The server selection could not be persisted",
            ));
        }
    }

    let account_changed = previous_account.as_ref() != Some(stored);
    if account_changed && let Err(error) = account_store.save(stored) {
        log_error(&format!(
            "MediaStation account credential persistence failed: code={}",
            error.code()
        ));
        if rollback_active_session_persistence(
            server_changed.then_some(previous_server_url.as_str()),
            Some((&account_store, previous_account.as_ref())),
            None,
        ) {
            return Err(persistence_rollback_failure());
        }
        return Err(LoadFailure::new(
            error.code(),
            "The MediaStation account could not be persisted securely",
        ));
    }

    let active = stored.session_only();
    if previous_active.as_ref() != Some(&active)
        && let Err(error) = active_store.save(&active)
    {
        log_error(&format!(
            "MediaStation credential persistence failed: code={}",
            error.code()
        ));
        if rollback_active_session_persistence(
            server_changed.then_some(previous_server_url.as_str()),
            account_changed.then_some((&account_store, previous_account.as_ref())),
            Some((&active_store, previous_active.as_ref())),
        ) {
            return Err(persistence_rollback_failure());
        }
        return Err(LoadFailure::new(
            error.code(),
            "The MediaStation session could not be persisted securely",
        ));
    }
    Ok(())
}

fn rollback_active_session_persistence(
    previous_server_url: Option<&str>,
    account: Option<(&WindowsCredentialStore, Option<&StoredSession>)>,
    active: Option<(&WindowsCredentialStore, Option<&StoredSession>)>,
) -> bool {
    let mut failed = false;
    if let Some((store, previous)) = active
        && let Err(error) = restore_credential(store, previous)
    {
        failed = true;
        log_error(&format!(
            "MediaStation active credential rollback failed: code={}",
            error.code()
        ));
    }
    if let Some((store, previous)) = account
        && let Err(error) = restore_credential(store, previous)
    {
        failed = true;
        log_error(&format!(
            "MediaStation account credential rollback failed: code={}",
            error.code()
        ));
    }
    if let Some(previous_server_url) = previous_server_url {
        jfn_config::set_server_url(previous_server_url);
        if !jfn_config::settings_save() {
            failed = true;
            log_error("MediaStation server URL rollback failed");
        }
    }
    failed
}

fn restore_credential(
    store: &WindowsCredentialStore,
    previous: Option<&StoredSession>,
) -> Result<(), CredentialError> {
    match previous {
        Some(previous) => store.save(previous),
        None => store.delete().map(|_| ()),
    }
}

fn persistence_rollback_failure() -> LoadFailure {
    LoadFailure::new(
        "credential_persist_rollback_failed",
        "The account update failed and its previous persisted state could not be restored",
    )
}

fn parse_server_url(raw: &str) -> Result<Url, LoadFailure> {
    let value = raw.trim();
    if value.is_empty() || value.len() > MAX_SERVER_URL_LEN || value.chars().any(char::is_control) {
        return Err(LoadFailure::new(
            "invalid_server_url",
            "The server URL is empty or invalid",
        ));
    }
    let url = Url::parse(value).map_err(|_| {
        LoadFailure::new("invalid_server_url", "The server URL could not be parsed")
    })?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(LoadFailure::new(
            "invalid_server_url",
            "The server URL is not an allowed HTTP origin",
        ));
    }
    Ok(url)
}

fn emby_device_id(base_url: &Url, instance_id: &str) -> String {
    // Keep one identity per installation and server, including any base path.
    // The device ID contains neither the raw installation ID nor account credentials.
    let server = base_url.as_str().trim_end_matches('/');
    let digest = Sha256::digest(format!("MediaStationGo.Windows|{server}|{instance_id}"));
    format!("{digest:x}")[..32].to_string()
}

fn native_authorization_header(
    base_url: &Url,
    token: Option<&str>,
    client_profile: MediaStationClientProfile,
) -> Result<String, LoadFailure> {
    if token.is_some_and(|token| {
        token.is_empty()
            || token.len() > 2_048
            || !token.is_ascii()
            || token
                .chars()
                .any(|character| character.is_ascii_control() || matches!(character, '"' | '\\'))
    }) {
        return Err(LoadFailure::new(
            "invalid_access_token",
            "The server returned an invalid access token",
        ));
    }
    let instance_id = jfn_config::instance_id().map_err(|error| {
        log_error(&format!(
            "MediaStation device identity unavailable: kind={}",
            error.kind()
        ));
        LoadFailure::new(
            "device_identity_unavailable",
            "Cannot load persistent device identity",
        )
    })?;
    let device_id = emby_device_id(base_url, instance_id);
    let client = client_profile.authorization_client();
    let version = client_profile.authorization_version(APP_VERSION);
    let mut authorization = format!(
        "MediaBrowser Client=\"{client}\", Device=\"Windows\", DeviceId=\"{device_id}\", Version=\"{version}\""
    );
    if let Some(token) = token {
        authorization.push_str(", Token=\"");
        authorization.push_str(token);
        authorization.push('"');
    }
    Ok(authorization)
}

fn authentication_failure(error: &ApiError) -> LoadFailure {
    let code = match error {
        ApiError::HttpStatus {
            status_code: 401, ..
        } => "invalid_credentials",
        ApiError::HttpStatus {
            status_code: 403, ..
        } => "authentication_forbidden",
        ApiError::Transport { .. } => "authentication_transport_failed",
        _ => api_error_code(error),
    };
    if let ApiError::HttpStatus { status_code, .. } = error {
        log_error(&format!(
            "MediaStation authentication failed: code={code} http_status={status_code}"
        ));
    } else {
        log_error(&format!("MediaStation authentication failed: code={code}"));
    }
    LoadFailure::new(code, "MediaStation authentication failed")
}

fn valid_text(value: &str, maximum_len: usize) -> bool {
    !value.trim().is_empty() && value.len() <= maximum_len && !value.chars().any(char::is_control)
}

#[derive(Debug, PartialEq)]
struct InterpolationVideoInputs {
    width: u32,
    height: u32,
    source_fps: f64,
    source_fps_origin: &'static str,
    dynamic_range: Option<String>,
    color_space: Option<String>,
    color_transfer: Option<String>,
    color_range: Option<String>,
}

fn interpolation_video_inputs(
    server: &VideoStream,
    runtime: Option<&VideoStream>,
) -> InterpolationVideoInputs {
    let width = preferred_positive_u64(server.width, runtime.and_then(|value| value.width))
        .and_then(|value| u32::try_from(value).ok())
        .unwrap_or(0);
    let height = preferred_positive_u64(server.height, runtime.and_then(|value| value.height))
        .and_then(|value| u32::try_from(value).ok())
        .unwrap_or(0);
    let (source_fps, source_fps_origin) = select_interpolation_source_fps(
        server.frame_rate,
        runtime.and_then(|value| value.frame_rate),
    );
    InterpolationVideoInputs {
        width,
        height,
        source_fps,
        source_fps_origin,
        dynamic_range: preferred_string(
            server.dynamic_range.as_deref(),
            runtime.and_then(|value| value.dynamic_range.as_deref()),
        ),
        color_space: preferred_string(
            server.color_space.as_deref(),
            runtime.and_then(|value| value.color_space.as_deref()),
        ),
        color_transfer: preferred_string(
            server.color_transfer.as_deref(),
            runtime.and_then(|value| value.color_transfer.as_deref()),
        ),
        color_range: preferred_string(
            server.color_range.as_deref(),
            runtime.and_then(|value| value.color_range.as_deref()),
        ),
    }
}

fn frame_interpolation_plan(
    source: &PlaybackSource,
    mode: InterpolationMode,
    model: InterpolationModel,
    runtime_video: Option<&VideoStream>,
) -> Result<Option<InterpolationPlan>, LoadFailure> {
    if mode == InterpolationMode::Off {
        return Ok(None);
    }
    let video = source.video.as_ref().ok_or_else(|| {
        LoadFailure::new(
            "frame_interpolation_video_metadata_missing",
            "Frame interpolation requires a video stream",
        )
    })?;
    let inputs = interpolation_video_inputs(video, runtime_video);
    let request = PlanRequest {
        mode,
        model,
        width: inputs.width,
        height: inputs.height,
        source_fps: inputs.source_fps,
        display_fps: jfn_playback::ingest_driver::jfn_playback_display_hz(),
        dynamic_range: inputs.dynamic_range,
        color_space: inputs.color_space,
        color_transfer: inputs.color_transfer,
        color_range: inputs.color_range,
    };
    match prepare_plan(request) {
        Ok(plan) => {
            log_debug(&format!(
                "RIFE source metadata selected: media_id={} dimensions={}x{} fps_origin={} source_fps={:.6}",
                source.media_id,
                inputs.width,
                inputs.height,
                inputs.source_fps_origin,
                inputs.source_fps,
            ));
            Ok(plan)
        }
        Err(error) => {
            log_error(&format!(
                "RTX frame interpolation plan rejected: code={} detail={} dimensions={}x{} fps_origin={} source_fps={:.6}",
                error.code,
                error.detail,
                inputs.width,
                inputs.height,
                inputs.source_fps_origin,
                inputs.source_fps,
            ));
            Err(LoadFailure::new(
                error.code,
                "Frame interpolation could not be enabled for this video",
            ))
        }
    }
}

fn select_interpolation_source_fps(
    playback_info_fps: Option<f64>,
    runtime_source_fps: Option<f64>,
) -> (f64, &'static str) {
    if let Some(value) = runtime_source_fps.filter(|value| value.is_finite() && *value > 0.0) {
        return (value, "mpv_container");
    }
    (playback_info_fps.unwrap_or(0.0), "playback_info")
}

fn runtime_metadata_for_media<'a>(
    active_media_id: Option<&str>,
    requested_media_id: &str,
    metadata: Option<&'a RuntimeMediaMetadata>,
) -> Option<&'a RuntimeMediaMetadata> {
    if active_media_id != Some(requested_media_id) {
        return None;
    }
    metadata
}

pub(crate) fn handle_load_message(layer: Option<Arc<Inner>>, args: Option<&ListValue>) -> bool {
    let Some(layer) = layer else {
        log_error("MediaStation load rejected: web layer unavailable");
        return true;
    };
    let request = match parse_request(args) {
        Ok(request) => request,
        Err((request_id, failure)) => {
            dispatch_response(
                &layer,
                &request_id,
                OPERATION_LOAD,
                false,
                failure.payload(),
            );
            return true;
        }
    };
    let runtime = match runtime() {
        Ok(runtime) => runtime,
        Err(failure) => {
            dispatch_response(
                &layer,
                &request.request_id,
                OPERATION_LOAD,
                false,
                failure.payload(),
            );
            return true;
        }
    };
    let (snapshot, guard) = match runtime.begin_request(&request.request_id) {
        Ok(request) => request,
        Err(failure) => {
            dispatch_response(
                &layer,
                &request.request_id,
                OPERATION_LOAD,
                false,
                failure.payload(),
            );
            return true;
        }
    };

    let request_id = request.request_id.clone();
    let spawn_failure_request_id = request_id.clone();
    let layer_for_worker = Arc::clone(&layer);
    let worker_runtime = Arc::clone(&runtime);
    let spawn = thread::Builder::new()
        .name("mediastation-load".to_string())
        .spawn(move || {
            let _guard = guard;
            let result = worker_runtime.with_session_retry(&snapshot, |session| {
                execute_load(&worker_runtime, session, &request)
            });
            match result {
                Ok(payload) => dispatch_response(
                    &layer_for_worker,
                    &request_id,
                    OPERATION_LOAD,
                    true,
                    payload,
                ),
                Err(failure) => dispatch_response(
                    &layer_for_worker,
                    &request_id,
                    OPERATION_LOAD,
                    false,
                    failure.payload(),
                ),
            }
        });
    if let Err(error) = spawn {
        log_error(&format!(
            "MediaStation load worker could not start: {error}"
        ));
        dispatch_response(
            &layer,
            &spawn_failure_request_id,
            OPERATION_LOAD,
            false,
            LoadFailure::new(
                "request_thread_failed",
                "The native playback request worker could not be started",
            )
            .payload(),
        );
    }
    true
}

pub(crate) fn handle_tracks_message(layer: Option<Arc<Inner>>, args: Option<&ListValue>) -> bool {
    let Some(layer) = layer else {
        log_error("MediaStation runtime tracks rejected: web layer unavailable");
        return true;
    };
    let request = match parse_tracks_request(args) {
        Ok(request) => request,
        Err((request_id, failure)) => {
            dispatch_response(
                &layer,
                &request_id,
                OPERATION_TRACKS,
                false,
                failure.payload(),
            );
            return true;
        }
    };
    let runtime = match runtime() {
        Ok(runtime) => runtime,
        Err(failure) => {
            dispatch_response(
                &layer,
                &request.request_id,
                OPERATION_TRACKS,
                false,
                failure.payload(),
            );
            return true;
        }
    };
    let (snapshot, guard) = match runtime.begin_request(&request.request_id) {
        Ok(request) => request,
        Err(failure) => {
            dispatch_response(
                &layer,
                &request.request_id,
                OPERATION_TRACKS,
                false,
                failure.payload(),
            );
            return true;
        }
    };

    let request_id = request.request_id.clone();
    let spawn_failure_request_id = request_id.clone();
    let layer_for_worker = Arc::clone(&layer);
    let worker_runtime = Arc::clone(&runtime);
    let spawn = thread::Builder::new()
        .name("mediastation-runtime-tracks".to_string())
        .spawn(move || {
            let _guard = guard;
            let result = execute_tracks_request(&worker_runtime, &snapshot, &request);
            match result {
                Ok(payload) => dispatch_response(
                    &layer_for_worker,
                    &request_id,
                    OPERATION_TRACKS,
                    true,
                    payload,
                ),
                Err(failure) => dispatch_response(
                    &layer_for_worker,
                    &request_id,
                    OPERATION_TRACKS,
                    false,
                    failure.payload(),
                ),
            }
        });
    if let Err(error) = spawn {
        log_error(&format!(
            "MediaStation runtime tracks worker could not start: {error}"
        ));
        dispatch_response(
            &layer,
            &spawn_failure_request_id,
            OPERATION_TRACKS,
            false,
            LoadFailure::new(
                "request_thread_failed",
                "The native runtime tracks worker could not be started",
            )
            .payload(),
        );
    }
    true
}

struct TracksRequest {
    request_id: String,
    media_id: String,
}

fn parse_tracks_request(args: Option<&ListValue>) -> Result<TracksRequest, (String, LoadFailure)> {
    let Some(args) = args else {
        return Err((
            String::new(),
            LoadFailure::new("invalid_request", "Request arguments are missing"),
        ));
    };
    let request_id =
        if args.size() > 0 && args.get_type(0).as_ref() == &sys::cef_value_type_t::VTYPE_STRING {
            list_string(args, 0)
        } else {
            String::new()
        };
    if !valid_identifier(&request_id, MAX_REQUEST_ID_LEN) {
        return Err((
            request_id,
            LoadFailure::new(
                "invalid_request_id",
                "The request identifier is empty or invalid",
            ),
        ));
    }
    if args.size() < 2 || args.get_type(1).as_ref() != &sys::cef_value_type_t::VTYPE_STRING {
        return Err((
            request_id,
            LoadFailure::new("invalid_media_id", "The media identifier is missing"),
        ));
    }
    let media_id = list_string(args, 1);
    if !valid_identifier(&media_id, MAX_MEDIA_ID_LEN) {
        return Err((
            request_id,
            LoadFailure::new("invalid_media_id", "The media identifier is invalid"),
        ));
    }
    Ok(TracksRequest {
        request_id,
        media_id,
    })
}

fn execute_tracks_request(
    runtime: &MediaStationRuntime,
    snapshot: &SessionSnapshot,
    request: &TracksRequest,
) -> Result<Value, LoadFailure> {
    let mut source = runtime.active_playback_source(snapshot, &request.media_id)?;
    let mut metadata_refresh_error = None;
    if playback_source_metadata_pending(&source) {
        // 元数据刷新必须留在正在播放的那个版本上，否则服务端的偏好排序会把
        // 另一个版本排到首位，音轨/字幕表就会与当前播放内容不符。
        let active_source_id = source.media_source_id.clone();
        match runtime.api.load_playback_source(
            &snapshot.session,
            &request.media_id,
            active_source_id.as_deref(),
        ) {
            Ok(refreshed) => {
                source = runtime.merge_active_playback_metadata(
                    snapshot,
                    &request.media_id,
                    &refreshed,
                )?;
            }
            Err(error) => {
                let code = api_error_code(&error);
                log_error(&format!(
                    "MediaStation playback metadata refresh failed: media_id={} code={code}",
                    request.media_id
                ));
                metadata_refresh_error = Some(code);
            }
        }
    }
    let mut runtime_track_list = current_runtime_track_list()?;
    let mut catalog = runtime_track_catalog(&source, &runtime_track_list)?;
    if restore_pending_embedded_subtitle_preference(
        runtime,
        snapshot,
        &source,
        &catalog,
        &request.media_id,
    )? {
        runtime_track_list = current_runtime_track_list()?;
        catalog = runtime_track_catalog(&source, &runtime_track_list)?;
    }
    let runtime_video = current_runtime_video_metadata(&runtime_track_list);
    runtime.active_playback_source(snapshot, &request.media_id)?;
    log_debug(&format!(
        "MediaStation runtime tracks: media_id={} audio_count={} subtitle_count={} subtitle_selected={}",
        request.media_id,
        catalog.audio.len(),
        catalog.subtitles.len(),
        catalog.subtitles.iter().any(|track| track.selected),
    ));
    let preference = runtime.active_playback_preference(snapshot, &request.media_id)?;
    let mut payload = runtime_tracks_payload(
        &catalog,
        Some(&source),
        Some(&runtime_video),
        metadata_refresh_error,
    );
    payload["subtitleRestorePending"] =
        Value::Bool(subtitle_restore_pending(&catalog, &preference));
    Ok(payload)
}

pub(crate) fn handle_track_selection_message(
    layer: Option<Arc<Inner>>,
    args: Option<&ListValue>,
) -> bool {
    let Some(layer) = layer else {
        log_error("MediaStation track selection rejected: web layer unavailable");
        return true;
    };
    let request = match parse_track_selection_request(args) {
        Ok(request) => request,
        Err((request_id, failure)) => {
            dispatch_response(
                &layer,
                &request_id,
                OPERATION_TRACK_SELECTION,
                false,
                failure.payload(),
            );
            return true;
        }
    };
    let runtime = match runtime() {
        Ok(runtime) => runtime,
        Err(failure) => {
            dispatch_response(
                &layer,
                &request.request_id,
                OPERATION_TRACK_SELECTION,
                false,
                failure.payload(),
            );
            return true;
        }
    };
    let (snapshot, guard) = match runtime.begin_request(&request.request_id) {
        Ok(request) => request,
        Err(failure) => {
            dispatch_response(
                &layer,
                &request.request_id,
                OPERATION_TRACK_SELECTION,
                false,
                failure.payload(),
            );
            return true;
        }
    };

    let request_id = request.request_id.clone();
    let spawn_failure_request_id = request_id.clone();
    let layer_for_worker = Arc::clone(&layer);
    let worker_runtime = Arc::clone(&runtime);
    let spawn = thread::Builder::new()
        .name("mediastation-track-selection".to_string())
        .spawn(move || {
            let _guard = guard;
            let result = execute_track_selection(&worker_runtime, &snapshot, &request);
            match result {
                Ok(payload) => dispatch_response(
                    &layer_for_worker,
                    &request_id,
                    OPERATION_TRACK_SELECTION,
                    true,
                    payload,
                ),
                Err(failure) => dispatch_response(
                    &layer_for_worker,
                    &request_id,
                    OPERATION_TRACK_SELECTION,
                    false,
                    failure.payload(),
                ),
            }
        });
    if let Err(error) = spawn {
        log_error(&format!(
            "MediaStation track selection worker could not start: {error}"
        ));
        dispatch_response(
            &layer,
            &spawn_failure_request_id,
            OPERATION_TRACK_SELECTION,
            false,
            LoadFailure::new(
                "request_thread_failed",
                "The native track selection worker could not be started",
            )
            .payload(),
        );
    }
    true
}

pub(crate) fn handle_frame_interpolation_message(
    layer: Option<Arc<Inner>>,
    args: Option<&ListValue>,
) -> bool {
    let Some(layer) = layer else {
        log_error("RTX frame interpolation request rejected: web layer unavailable");
        return true;
    };
    let request_id = match parse_request_id(args) {
        Ok(request_id) => request_id,
        Err((request_id, failure)) => {
            dispatch_response(
                &layer,
                &request_id,
                "frame_interpolation_status",
                false,
                failure.payload(),
            );
            return true;
        }
    };
    let Some(args) = args else {
        unreachable!("parse_request_id rejects missing arguments")
    };
    if args.size() < 2 || args.get_type(1).as_ref() != &sys::cef_value_type_t::VTYPE_STRING {
        dispatch_response(
            &layer,
            &request_id,
            "frame_interpolation_status",
            false,
            LoadFailure::new(
                "frame_interpolation_request_invalid",
                "The frame interpolation operation is missing",
            )
            .payload(),
        );
        return true;
    }
    let operation = list_string(args, 1);
    if operation == "frame_interpolation_diagnostics" {
        let media_id = (args.size() >= 3
            && args.get_type(2).as_ref() == &sys::cef_value_type_t::VTYPE_STRING)
            .then(|| list_string(args, 2));
        let worker_layer = Arc::clone(&layer);
        let worker_request_id = request_id.clone();
        // Metadata/property reads wait for the mpv core, including GPU filters.
        // Never make CEF's UI/paint thread wait for them during playback.
        let spawn = thread::Builder::new()
            .name("mediastation-video-diagnostics".to_string())
            .spawn(move || {
                let (ok, payload) =
                    match frame_interpolation_diagnostics_payload(media_id.as_deref()) {
                        Ok(payload) => (true, payload),
                        Err(failure) => (false, failure.payload()),
                    };
                dispatch_response(
                    &worker_layer,
                    &worker_request_id,
                    "frame_interpolation_diagnostics",
                    ok,
                    payload,
                );
            });
        if let Err(error) = spawn {
            log_error(&format!(
                "Video diagnostics worker could not start: {error}"
            ));
            dispatch_response(
                &layer,
                &request_id,
                &operation,
                false,
                LoadFailure::new(
                    "request_thread_failed",
                    "The video diagnostics worker could not be started",
                )
                .payload(),
            );
        }
        return true;
    }
    let result = match operation.as_str() {
        "video_components_status" => Ok(video_components_status_payload()),
        "video_component_install"
        | "video_component_import"
        | "video_component_uninstall"
        | "video_component_cancel"
        | "video_component_restart" => video_component_operation(args, &operation),
        "frame_interpolation_status" => Ok(frame_interpolation_status_payload()),
        "frame_interpolation_component_install" => crate::business_interpolation::install()
            .map(|()| frame_interpolation_status_payload())
            .map_err(|(code, detail)| LoadFailure::dynamic(code, detail)),
        "frame_interpolation_component_uninstall" => crate::business_interpolation::uninstall()
            .map(|()| frame_interpolation_status_payload())
            .map_err(|(code, detail)| LoadFailure::dynamic(code, detail)),
        "frame_interpolation_component_cancel_install" => {
            crate::business_interpolation::cancel_install()
                .map(|()| frame_interpolation_status_payload())
                .map_err(|(code, detail)| LoadFailure::dynamic(code, detail))
        }
        "frame_interpolation_component_restart" => crate::business_interpolation::restart()
            .map(|()| json!({"restarting": true}))
            .map_err(|(code, detail)| LoadFailure::dynamic(code, detail)),
        "frame_interpolation_set_model" => set_frame_interpolation_model(args),
        _ => Err(LoadFailure::new(
            "frame_interpolation_operation_invalid",
            "The frame interpolation operation is unsupported",
        )),
    };
    match result {
        Ok(payload) => {
            dispatch_response(&layer, &request_id, &operation, true, payload);
            if operation == "frame_interpolation_component_restart"
                || operation == "video_component_restart"
            {
                jfn_playback::shutdown::jfn_shutdown_initiate();
            }
        }
        Err(failure) => {
            log_error(&format!(
                "RTX frame interpolation request failed: operation={operation} code={}",
                failure.code
            ));
            dispatch_response(&layer, &request_id, &operation, false, failure.payload());
        }
    }
    true
}

fn video_components_status_payload() -> Value {
    use jfn_frame_interpolation::components::ComponentKind;
    json!({"components": ComponentKind::ALL.into_iter().filter(|kind| *kind != ComponentKind::Rife).map(|kind| {
        let mut status = crate::business_interpolation::status_for(kind);
        status["id"] = json!(kind.id()); status["name"] = json!(kind.name());
        status["runtime"] = jfn_frame_interpolation::enhancement::status(kind);
        status
    }).collect::<Vec<_>>()})
}
fn video_component_operation(args: &ListValue, operation: &str) -> Result<Value, LoadFailure> {
    use jfn_frame_interpolation::components::ComponentKind;
    if args.size() != 3 || args.get_type(2).as_ref() != &sys::cef_value_type_t::VTYPE_STRING {
        return Err(LoadFailure::new(
            "component_request_invalid",
            "A component identity is required",
        ));
    }
    let kind = ComponentKind::parse(&list_string(args, 2))
        .ok_or_else(|| LoadFailure::new("component_request_invalid", "Unknown component"))?;
    match operation {
        "video_component_install" => crate::business_interpolation::install_for(kind),
        "video_component_import" => crate::business_interpolation::import_for(kind),
        "video_component_uninstall" => crate::business_interpolation::uninstall_for(kind),
        "video_component_cancel" => crate::business_interpolation::cancel_install_for(kind),
        "video_component_restart" => crate::business_interpolation::restart_for(kind),
        _ => {
            return Err(LoadFailure::new(
                "component_request_invalid",
                "Unknown operation",
            ));
        }
    }
    .map_err(|(code, detail)| LoadFailure::dynamic(code, detail))?;
    if operation == "video_component_restart" {
        Ok(json!({"restarting": true}))
    } else {
        Ok(video_components_status_payload())
    }
}

fn frame_interpolation_status_payload() -> Value {
    let report = jfn_frame_interpolation::capability_report();
    let models = report
        .models
        .iter()
        .map(|model| {
            json!({
                "id": model.id,
                "name": model.name,
                "engineCount": model.engine_count,
            })
        })
        .collect::<Vec<_>>();
    json!({
        "componentStatus": if report.ready { "ready" } else { "unavailable" },
        "component": crate::business_interpolation::status(),
        "gpuName": report.gpu_name,
        "gpuUuid": report.gpu_uuid,
        "driverVersion": report.driver_version,
        "runtimeVersion": report.runtime_version,
        "model": report.model,
        "models": models,
        "selectedModel": jfn_config::frame_interpolation_model(),
        "engineCount": report.engine_count,
        "backend": report.backend,
        "filter": report.filter,
        "failureCode": report.failure.as_ref().map(|failure| failure.code),
        "failureDetail": report.failure.map(|failure| failure.detail),
    })
}

fn set_frame_interpolation_model(args: &ListValue) -> Result<Value, LoadFailure> {
    if args.size() < 3 || args.get_type(2).as_ref() != &sys::cef_value_type_t::VTYPE_STRING {
        return Err(LoadFailure::new(
            "frame_interpolation_model_invalid",
            "The RIFE model selection is missing",
        ));
    }
    let model = parse_interpolation_model_value(&list_string(args, 2))?;
    let previous = jfn_config::frame_interpolation_model();
    jfn_config::set_frame_interpolation_model(model.as_str());
    if !jfn_config::settings_save() {
        jfn_config::set_frame_interpolation_model(&previous);
        return Err(LoadFailure::new(
            "frame_interpolation_setting_save_failed",
            "The RIFE model selection could not be persisted",
        ));
    }
    log_debug(&format!(
        "RIFE frame interpolation model selected: model={} name={}",
        model.as_str(),
        model.display_name()
    ));
    Ok(frame_interpolation_status_payload())
}

fn frame_interpolation_diagnostics_payload(media_id: Option<&str>) -> Result<Value, LoadFailure> {
    if let Some(media_id) = media_id
        && !valid_identifier(media_id, MAX_MEDIA_ID_LEN)
    {
        return Err(LoadFailure::new(
            "invalid_media_id",
            "The media identifier is invalid",
        ));
    }
    let active = RUNTIME
        .get()
        .and_then(|result| result.as_ref().ok())
        .and_then(|runtime| {
            let state = runtime.state.lock();
            let active = state.active_interpolation.as_ref()?;
            if media_id.is_some_and(|requested| requested != active.media_id) {
                return None;
            }
            Some(frame_interpolation_payload(&active.plan))
        });
    let container_fps = mpv_property_double(c"container-fps");
    let estimated_vf_fps = mpv_property_double(c"estimated-vf-fps");
    let display_fps = mpv_property_double(c"display-fps");
    let frame_drop_count = mpv_property_int(c"frame-drop-count");
    let decoder_frame_drop_count = mpv_property_int(c"decoder-frame-drop-count");
    let mistimed_frame_count = mpv_property_int(c"mistimed-frame-count");
    let vo_delayed_frame_count = mpv_property_int(c"vo-delayed-frame-count");
    let hwdec_current = mpv_property_string(c"hwdec-current");
    log_debug(&format!(
        "RTX frame interpolation diagnostics: active={} container_fps={:?} estimated_vf_fps={:?} display_fps={:?} frame_drop_count={:?} decoder_frame_drop_count={:?} mistimed_frame_count={:?} vo_delayed_frame_count={:?} hwdec_current={:?}",
        active.is_some(),
        container_fps,
        estimated_vf_fps,
        display_fps,
        frame_drop_count,
        decoder_frame_drop_count,
        mistimed_frame_count,
        vo_delayed_frame_count,
        hwdec_current,
    ));
    Ok(json!({
        "status": frame_interpolation_status_payload(),
        "active": active,
        "playback": {
            "containerFps": container_fps,
            "estimatedVfFps": estimated_vf_fps,
            "displayFps": display_fps,
            "frameDropCount": frame_drop_count,
            "decoderFrameDropCount": decoder_frame_drop_count,
            "mistimedFrameCount": mistimed_frame_count,
            "voDelayedFrameCount": vo_delayed_frame_count,
            "hwdecCurrent": hwdec_current,
            "vfg": vfg_diagnostics_payload(),
        },
    }))
}

fn vfg_diagnostics_payload() -> Option<Value> {
    let metadata = jfn_mpv_get_property_node(c"vf-metadata/enhance_vfg").ok()?;
    let number = |key| {
        runtime_node_string(&metadata, key)
            .and_then(|value| value.parse::<f64>().ok())
            .filter(|value| value.is_finite())
    };
    Some(json!({
        "sourceFps": number("source-fps"),
        "targetFps": number("target-fps"),
        "displayFps": number("display-fps"),
        "displayDivisor": number("display-divisor"),
        "avgProcessMs": number("avg-process-ms"),
        "maxProcessMs": number("max-process-ms"),
        "outputFrames": number("output-frames"),
        "maxTimingErrorMs": number("max-timing-error-ms"),
        "videoSync": mpv_property_string(c"video-sync"),
        "displaySyncActive": mpv_property_string(c"display-sync-active"),
        "audioSpeedCorrection": mpv_property_double(c"audio-speed-correction"),
        "videoSpeedCorrection": mpv_property_double(c"video-speed-correction"),
    }))
}

fn mpv_property_double(name: &CStr) -> Option<f64> {
    let mut value = 0.0;
    (unsafe { jfn_mpv_get_property_double(name.as_ptr(), &mut value) } >= 0).then_some(value)
}

fn mpv_property_int(name: &CStr) -> Option<i64> {
    let mut value = 0;
    (unsafe { jfn_mpv_get_property_int(name.as_ptr(), &mut value) } >= 0).then_some(value)
}

fn mpv_property_string(name: &CStr) -> Option<String> {
    let pointer = unsafe { jfn_mpv_get_property_string(name.as_ptr()) };
    if pointer.is_null() {
        return None;
    }
    let value = unsafe { CStr::from_ptr(pointer) }
        .to_string_lossy()
        .into_owned();
    unsafe { jfn_mpv_free_string(pointer) };
    Some(value)
}

enum RequestedTrackKind {
    Audio,
    Subtitle,
}

struct TrackSelectionRequest {
    request_id: String,
    media_id: String,
    kind: RequestedTrackKind,
    track_key: Option<String>,
}

fn parse_track_selection_request(
    args: Option<&ListValue>,
) -> Result<TrackSelectionRequest, (String, LoadFailure)> {
    let Some(args) = args else {
        return Err((
            String::new(),
            LoadFailure::new("invalid_request", "Request arguments are missing"),
        ));
    };
    let request_id =
        if args.size() > 0 && args.get_type(0).as_ref() == &sys::cef_value_type_t::VTYPE_STRING {
            list_string(args, 0)
        } else {
            String::new()
        };
    if !valid_identifier(&request_id, MAX_REQUEST_ID_LEN) {
        return Err((
            request_id,
            LoadFailure::new(
                "invalid_request_id",
                "The request identifier is empty or invalid",
            ),
        ));
    }
    if args.size() < 4
        || (1..=3)
            .any(|index| args.get_type(index).as_ref() != &sys::cef_value_type_t::VTYPE_STRING)
    {
        return Err((
            request_id,
            LoadFailure::new("invalid_track_selection", "Track selection is incomplete"),
        ));
    }
    let media_id = list_string(args, 1);
    if !valid_identifier(&media_id, MAX_MEDIA_ID_LEN) {
        return Err((
            request_id,
            LoadFailure::new("invalid_media_id", "The media identifier is invalid"),
        ));
    }
    let kind = match list_string(args, 2).as_str() {
        "audio" => RequestedTrackKind::Audio,
        "subtitle" => RequestedTrackKind::Subtitle,
        _ => {
            return Err((
                request_id,
                LoadFailure::new("invalid_track_kind", "The track type is not supported"),
            ));
        }
    };
    let raw_key = list_string(args, 3);
    let track_key = if raw_key.is_empty() {
        None
    } else if valid_identifier(&raw_key, MAX_TRACK_KEY_LEN) {
        Some(raw_key)
    } else {
        return Err((
            request_id,
            LoadFailure::new("invalid_track_key", "The track identifier is invalid"),
        ));
    };
    if matches!(kind, RequestedTrackKind::Audio) && track_key.is_none() {
        return Err((
            request_id,
            LoadFailure::new("invalid_track_key", "An audio track is required"),
        ));
    }
    Ok(TrackSelectionRequest {
        request_id,
        media_id,
        kind,
        track_key,
    })
}

fn execute_track_selection(
    runtime: &MediaStationRuntime,
    snapshot: &SessionSnapshot,
    request: &TrackSelectionRequest,
) -> Result<Value, LoadFailure> {
    let source = runtime.active_playback_source(snapshot, &request.media_id)?;
    let preference_scope_id = runtime.active_preference_scope_id(snapshot, &request.media_id)?;
    let preference_persistence =
        runtime.active_preference_persistence(snapshot, &request.media_id)?;
    let catalog = current_runtime_track_catalog(&source)?;
    let previous_preference = runtime_preference_update(&catalog);
    let (update, selection) = match request.kind {
        RequestedTrackKind::Audio => {
            let key = request.track_key.as_deref().ok_or_else(|| {
                LoadFailure::new("invalid_track_key", "An audio track is required")
            })?;
            let track = catalog
                .audio
                .iter()
                .find(|track| track.key == key)
                .ok_or_else(|| {
                    LoadFailure::new(
                        "audio_track_unavailable",
                        "The selected audio track is no longer available",
                    )
                })?;
            let mpv_track = track.mpv_id.ok_or_else(|| {
                LoadFailure::new(
                    "audio_track_unavailable",
                    "The selected audio track has no native player identifier",
                )
            })?;
            (
                PlaybackTrackPreferenceUpdate {
                    audio_track_key: Some(key.to_string()),
                    ..PlaybackTrackPreferenceUpdate::default()
                },
                TrackSelection::Audio {
                    mpv_track,
                    key: key.to_string(),
                },
            )
        }
        RequestedTrackKind::Subtitle => {
            let Some(key) = request.track_key.as_deref() else {
                let update = PlaybackTrackPreferenceUpdate {
                    subtitle_enabled: Some(false),
                    ..PlaybackTrackPreferenceUpdate::default()
                };
                runtime.ensure_generation(snapshot.generation)?;
                persist_track_preference(
                    runtime,
                    snapshot,
                    preference_persistence,
                    &preference_scope_id,
                    &update,
                )?;
                runtime.ensure_generation(snapshot.generation)?;
                runtime.bump_preference_revision(snapshot);
                return match runtime.apply_track_selection(
                    snapshot,
                    &request.media_id,
                    TrackSelection::SubtitleOff,
                ) {
                    Ok(mut payload) => {
                        runtime.commit_active_preference_update(
                            snapshot,
                            &request.media_id,
                            &update,
                        );
                        payload["preferencePersistence"] =
                            Value::String(preference_persistence.as_str().to_string());
                        Ok(payload)
                    }
                    Err(failure) => {
                        rollback_track_preference(
                            runtime,
                            snapshot,
                            preference_persistence,
                            &preference_scope_id,
                            &previous_preference,
                        );
                        Err(failure)
                    }
                };
            };
            let source_track = source.subtitles.iter().find(|track| track.key == key);
            let update = PlaybackTrackPreferenceUpdate {
                subtitle_enabled: Some(true),
                subtitle_track_key: Some(key.to_string()),
                ..PlaybackTrackPreferenceUpdate::default()
            };
            let selection = if let Some(track) = source_track.filter(|track| track.is_external) {
                TrackSelection::SubtitleExternal {
                    subtitle: prepare_external_subtitle_track(runtime, snapshot, track)?,
                    key: key.to_string(),
                }
            } else {
                let track = catalog
                    .subtitles
                    .iter()
                    .find(|candidate| !candidate.external && candidate.key == key)
                    .ok_or_else(|| {
                        LoadFailure::new(
                            "subtitle_track_unavailable",
                            "The selected subtitle track is no longer available",
                        )
                    })?;
                let mpv_track = track.mpv_id.ok_or_else(|| {
                    LoadFailure::new(
                        "subtitle_track_unavailable",
                        "The selected subtitle track has no native player identifier",
                    )
                })?;
                TrackSelection::SubtitleEmbedded {
                    mpv_track,
                    key: key.to_string(),
                }
            };
            (update, selection)
        }
    };

    runtime.ensure_generation(snapshot.generation)?;
    persist_track_preference(
        runtime,
        snapshot,
        preference_persistence,
        &preference_scope_id,
        &update,
    )?;
    runtime.ensure_generation(snapshot.generation)?;
    // Record that the user explicitly changed the track preference so the
    // first-frame reconcile worker will not re-apply or correct it.
    runtime.bump_preference_revision(snapshot);
    match runtime.apply_track_selection(snapshot, &request.media_id, selection) {
        Ok(mut payload) => {
            runtime.commit_active_preference_update(snapshot, &request.media_id, &update);
            payload["preferencePersistence"] =
                Value::String(preference_persistence.as_str().to_string());
            Ok(payload)
        }
        Err(failure) => {
            rollback_track_preference(
                runtime,
                snapshot,
                preference_persistence,
                &preference_scope_id,
                &previous_preference,
            );
            Err(failure)
        }
    }
}

fn persist_track_preference(
    runtime: &MediaStationRuntime,
    snapshot: &SessionSnapshot,
    persistence: PlaybackPreferencePersistence,
    media_id: &str,
    update: &PlaybackTrackPreferenceUpdate,
) -> Result<(), LoadFailure> {
    if persistence == PlaybackPreferencePersistence::SessionOnly {
        return Ok(());
    }
    runtime
        .api
        .update_playback_preference(&snapshot.session, media_id, update)
        .map(|_| ())
        .map_err(|error| api_failure("preference_update_failed", &error))
}

fn runtime_preference_update(catalog: &RuntimeTrackCatalog) -> PlaybackTrackPreferenceUpdate {
    let audio_track_key = catalog
        .audio
        .iter()
        .find(|track| track.selected)
        .map(|track| track.key.clone());
    let subtitle_track_key = catalog
        .subtitles
        .iter()
        .find(|track| track.selected)
        .map(|track| track.key.clone());
    PlaybackTrackPreferenceUpdate {
        subtitle_enabled: Some(subtitle_track_key.is_some()),
        subtitle_track_key,
        audio_track_key,
    }
}

fn rollback_track_preference(
    runtime: &MediaStationRuntime,
    snapshot: &SessionSnapshot,
    persistence: PlaybackPreferencePersistence,
    media_id: &str,
    previous: &PlaybackTrackPreferenceUpdate,
) {
    if persistence == PlaybackPreferencePersistence::SessionOnly {
        return;
    }
    if runtime.ensure_generation(snapshot.generation).is_err() {
        return;
    }
    if let Err(error) =
        runtime
            .api
            .update_playback_preference(&snapshot.session, media_id, previous)
    {
        log_error(&format!(
            "MediaStation track preference rollback failed: code={}",
            api_error_code(&error)
        ));
    }
}

fn reconcile_runtime_track_preference(
    runtime: &MediaStationRuntime,
    reconcile: RuntimeTrackReconcile,
) {
    if let Err(failure) = reconcile_runtime_track_preference_inner(runtime, &reconcile) {
        log_error(&format!(
            "MediaStation runtime track reconciliation failed: media_id={} code={}",
            reconcile.source.media_id, failure.code
        ));
    }
}

fn reconcile_runtime_track_preference_inner(
    runtime: &MediaStationRuntime,
    reconcile: &RuntimeTrackReconcile,
) -> Result<(), LoadFailure> {
    runtime.active_playback_source(&reconcile.snapshot, &reconcile.source.media_id)?;
    // If the user saved a track preference after playback loaded, the
    // reconcile worker must not re-apply the load-time preference or write a
    // correction over the user's explicit choice.
    if runtime.active_preference_revision(&reconcile.snapshot)? != reconcile.preference_revision {
        return Ok(());
    }
    let catalog = current_runtime_track_catalog(&reconcile.source)?;
    let baseline = runtime_preference_update(&catalog);
    let mut correction = PlaybackTrackPreferenceUpdate::default();

    if let Some(key) = reconcile.preference.audio_track_key.as_deref() {
        if let Some(track) = catalog.audio.iter().find(|track| track.key == key) {
            if !track.selected {
                let mpv_track = track.mpv_id.ok_or_else(|| {
                    LoadFailure::new(
                        "audio_track_unavailable",
                        "The preferred audio track has no native player identifier",
                    )
                })?;
                if runtime
                    .apply_track_selection(
                        &reconcile.snapshot,
                        &reconcile.source.media_id,
                        TrackSelection::Audio {
                            mpv_track,
                            key: key.to_string(),
                        },
                    )
                    .is_err()
                {
                    correction.audio_track_key = baseline
                        .audio_track_key
                        .clone()
                        .or_else(|| catalog.audio.first().map(|track| track.key.clone()));
                    log_error(&format!(
                        "MediaStation preferred audio track fallback: media_id={} key={}",
                        reconcile.source.media_id, key
                    ));
                }
            }
        } else if reconcile.preference.configured {
            correction.audio_track_key = baseline
                .audio_track_key
                .clone()
                .or_else(|| catalog.audio.first().map(|track| track.key.clone()));
            log_error(&format!(
                "MediaStation saved audio track unavailable: media_id={} key={}",
                reconcile.source.media_id, key
            ));
        }
    }

    if reconcile.preference.subtitle_enabled {
        let requested_key = reconcile.preference.subtitle_track_key.as_deref();
        if let Some(key) = requested_key {
            let already_selected = catalog
                .subtitles
                .iter()
                .any(|track| subtitle_track_matches_key(track, key) && track.selected);
            if !already_selected {
                if is_legacy_runtime_subtitle_key(key) {
                    let Some((track, migration)) = legacy_runtime_subtitle_migration(&catalog, key)
                    else {
                        log_error(&format!(
                            "MediaStation legacy subtitle preference migration unavailable: media_id={} key={}",
                            reconcile.source.media_id, key
                        ));
                        return Err(LoadFailure::new(
                            "subtitle_preference_migration_unavailable",
                            "The saved runtime subtitle preference could not be mapped safely",
                        ));
                    };
                    let mpv_track = track.mpv_id.ok_or_else(|| {
                        LoadFailure::new(
                            "subtitle_track_unavailable",
                            "The migrated subtitle track has no native player identifier",
                        )
                    })?;
                    if !track.selected {
                        runtime.apply_track_selection(
                            &reconcile.snapshot,
                            &reconcile.source.media_id,
                            TrackSelection::SubtitleEmbedded {
                                mpv_track,
                                key: track.key.clone(),
                            },
                        )?;
                    }
                    correction.subtitle_enabled = migration.subtitle_enabled;
                    correction.subtitle_track_key = migration.subtitle_track_key;
                    log_debug(&format!(
                        "MediaStation legacy subtitle preference migrated: media_id={} old_key={} new_key={}",
                        reconcile.source.media_id, key, track.key
                    ));
                } else {
                    match runtime_subtitle_selection(
                        runtime,
                        &reconcile.snapshot,
                        &reconcile.source,
                        &catalog,
                        key,
                    ) {
                        Ok(selection) => {
                            if let Err(failure) = runtime.apply_track_selection(
                                &reconcile.snapshot,
                                &reconcile.source.media_id,
                                selection,
                            ) {
                                if is_runtime_subtitle_key(key) {
                                    log_error(&format!(
                                        "MediaStation runtime subtitle restore failed without changing preference: media_id={} key={} code={}",
                                        reconcile.source.media_id, key, failure.code
                                    ));
                                    return Err(failure);
                                }
                                correction_from_subtitle_baseline(&mut correction, &baseline);
                                log_error(&format!(
                                    "MediaStation preferred subtitle fallback: media_id={} key={}",
                                    reconcile.source.media_id, key
                                ));
                            }
                        }
                        Err(failure) => {
                            if is_runtime_subtitle_key(key) {
                                log_error(&format!(
                                    "MediaStation runtime subtitle preference unavailable without changing preference: media_id={} key={} code={}",
                                    reconcile.source.media_id, key, failure.code
                                ));
                                return Err(failure);
                            }
                            // Server-backed stream keys retain the existing
                            // correction behavior when the stream disappeared.
                            correction_from_subtitle_baseline(&mut correction, &baseline);
                            log_error(&format!(
                                "MediaStation saved subtitle unavailable: media_id={} key={}",
                                reconcile.source.media_id, key
                            ));
                        }
                    }
                }
            }
        } else if reconcile.preference.configured {
            correction.subtitle_enabled = Some(false);
        } else if let Some(track) = preferred_runtime_subtitle_track(&catalog) {
            let mpv_track = track.mpv_id.ok_or_else(|| {
                LoadFailure::new(
                    "subtitle_track_unavailable",
                    "The preferred runtime subtitle has no native player identifier",
                )
            })?;
            if !track.selected {
                runtime.apply_track_selection(
                    &reconcile.snapshot,
                    &reconcile.source.media_id,
                    TrackSelection::SubtitleEmbedded {
                        mpv_track,
                        key: track.key.clone(),
                    },
                )?;
            }
            log_debug(&format!(
                "MediaStation unconfigured runtime subtitle selected: media_id={} key={}",
                reconcile.source.media_id, track.key
            ));
        }
    } else if baseline.subtitle_enabled == Some(true) {
        runtime.apply_track_selection(
            &reconcile.snapshot,
            &reconcile.source.media_id,
            TrackSelection::SubtitleOff,
        )?;
    }

    if preference_update_has_values(&correction)
        && reconcile.preference_persistence == PlaybackPreferencePersistence::ServerExtension
    {
        runtime.ensure_generation(reconcile.snapshot.generation)?;
        runtime
            .api
            .update_playback_preference(
                &reconcile.snapshot.session,
                &reconcile.preference_scope_id,
                &correction,
            )
            .map_err(|error| api_failure("preference_correction_failed", &error))?;
        runtime.commit_active_preference_update(
            &reconcile.snapshot,
            &reconcile.source.media_id,
            &correction,
        );
        log_debug(&format!(
            "MediaStation runtime track preference corrected: media_id={}",
            reconcile.source.media_id
        ));
    }

    Ok(())
}

fn runtime_subtitle_selection(
    runtime: &MediaStationRuntime,
    snapshot: &SessionSnapshot,
    source: &PlaybackSource,
    catalog: &RuntimeTrackCatalog,
    key: &str,
) -> Result<TrackSelection, LoadFailure> {
    if let Some(track) = source
        .subtitles
        .iter()
        .find(|track| track.is_external && track.key == key)
    {
        return Ok(TrackSelection::SubtitleExternal {
            subtitle: prepare_external_subtitle_track(runtime, snapshot, track)?,
            key: key.to_string(),
        });
    }
    let track = catalog
        .subtitles
        .iter()
        .find(|track| !track.external && subtitle_track_matches_key(track, key))
        .ok_or_else(|| {
            LoadFailure::new(
                "subtitle_track_unavailable",
                "The preferred subtitle track is no longer available",
            )
        })?;
    let mpv_track = track.mpv_id.ok_or_else(|| {
        LoadFailure::new(
            "subtitle_track_unavailable",
            "The preferred subtitle track has no native player identifier",
        )
    })?;
    Ok(TrackSelection::SubtitleEmbedded {
        mpv_track,
        key: track.key.clone(),
    })
}

fn subtitle_track_matches_key(track: &RuntimeTrack, key: &str) -> bool {
    track.key == key || track.runtime_key.as_deref() == Some(key)
}

const RUNTIME_SUBTITLE_KEY_PREFIX: &str = "runtime:subtitle:";
const RUNTIME_SUBTITLE_KEY_V2_PREFIX: &str = "runtime:subtitle:v2:";

fn is_runtime_subtitle_key(key: &str) -> bool {
    key.starts_with(RUNTIME_SUBTITLE_KEY_PREFIX)
}

fn is_legacy_runtime_subtitle_key(key: &str) -> bool {
    is_runtime_subtitle_key(key) && !key.starts_with(RUNTIME_SUBTITLE_KEY_V2_PREFIX)
}

fn preferred_runtime_subtitle_track(catalog: &RuntimeTrackCatalog) -> Option<&RuntimeTrack> {
    let eligible = |track: &&RuntimeTrack| !track.external && track.mpv_id.is_some();
    catalog
        .subtitles
        .iter()
        .enumerate()
        .filter(|(_, track)| eligible(track))
        .filter_map(|(index, track)| {
            chinese_subtitle_preference_rank(
                track.language.as_deref(),
                track.label.as_deref(),
                track.is_default,
                track.is_forced,
            )
            .map(|rank| (track, (rank, index)))
        })
        .min_by_key(|(_, rank)| *rank)
        .map(|(track, _)| track)
        .or_else(|| {
            catalog
                .subtitles
                .iter()
                .filter(eligible)
                .find(|track| track.is_default || track.is_forced)
        })
}

fn legacy_runtime_subtitle_migration<'a>(
    catalog: &'a RuntimeTrackCatalog,
    key: &str,
) -> Option<(&'a RuntimeTrack, PlaybackTrackPreferenceUpdate)> {
    if !is_legacy_runtime_subtitle_key(key) {
        return None;
    }
    let track = preferred_runtime_subtitle_track(catalog)?;
    Some((
        track,
        PlaybackTrackPreferenceUpdate {
            subtitle_enabled: Some(true),
            subtitle_track_key: Some(track.key.clone()),
            ..PlaybackTrackPreferenceUpdate::default()
        },
    ))
}

fn preferred_embedded_subtitle_track<'a>(
    catalog: &'a RuntimeTrackCatalog,
    preference: &PlaybackTrackPreference,
) -> Option<&'a RuntimeTrack> {
    if !preference.subtitle_enabled {
        return None;
    }
    if let Some(key) = preference.subtitle_track_key.as_deref() {
        catalog
            .subtitles
            .iter()
            .find(|track| !track.external && subtitle_track_matches_key(track, key))
            .or_else(|| legacy_runtime_subtitle_migration(catalog, key).map(|(track, _)| track))
    } else if !preference.configured {
        preferred_runtime_subtitle_track(catalog)
    } else {
        None
    }
}

fn pending_embedded_subtitle_preference(
    catalog: &RuntimeTrackCatalog,
    preference: &PlaybackTrackPreference,
) -> Option<(i64, String)> {
    let track = preferred_embedded_subtitle_track(catalog, preference)?;
    if track.selected {
        return None;
    }
    Some((track.mpv_id?, track.key.clone()))
}

fn subtitle_restore_pending(
    catalog: &RuntimeTrackCatalog,
    preference: &PlaybackTrackPreference,
) -> bool {
    if !preference.subtitle_enabled {
        return false;
    }
    if let Some(key) = preference.subtitle_track_key.as_deref() {
        let track = catalog
            .subtitles
            .iter()
            .find(|track| subtitle_track_matches_key(track, key))
            .or_else(|| legacy_runtime_subtitle_migration(catalog, key).map(|(track, _)| track));
        return track.is_none_or(|track| !track.selected);
    }
    !preference.configured
        && preferred_runtime_subtitle_track(catalog).is_some_and(|track| !track.selected)
}

fn restore_pending_embedded_subtitle_preference(
    runtime: &MediaStationRuntime,
    snapshot: &SessionSnapshot,
    source: &PlaybackSource,
    catalog: &RuntimeTrackCatalog,
    media_id: &str,
) -> Result<bool, LoadFailure> {
    let preference = runtime.active_playback_preference(snapshot, media_id)?;
    let Some((mpv_track, key)) = pending_embedded_subtitle_preference(catalog, &preference) else {
        return Ok(false);
    };
    runtime.apply_track_selection(
        snapshot,
        media_id,
        TrackSelection::SubtitleEmbedded { mpv_track, key },
    )?;
    log_debug(&format!(
        "MediaStation pending subtitle preference restored during track refresh: media_id={}",
        source.media_id
    ));
    Ok(true)
}

fn correction_from_subtitle_baseline(
    correction: &mut PlaybackTrackPreferenceUpdate,
    baseline: &PlaybackTrackPreferenceUpdate,
) {
    correction.subtitle_enabled = baseline.subtitle_enabled;
    correction.subtitle_track_key = baseline.subtitle_track_key.clone();
}

fn preference_update_has_values(update: &PlaybackTrackPreferenceUpdate) -> bool {
    update.subtitle_enabled.is_some()
        || update.subtitle_track_key.is_some()
        || update.audio_track_key.is_some()
}

struct LoadRequest {
    request_id: String,
    media_id: String,
    preference_scope_id: String,
    start_ms: u64,
    interpolation_mode: InterpolationMode,
    interpolation_model: InterpolationModel,
    enhancement: jfn_frame_interpolation::enhancement::Selection,
    subtitle_font_size: f64,
    subtitle_position: f64,
    /// 用户选定的片源版本；为空表示沿用服务端偏好顺序中的第一个版本。
    media_source_id: Option<String>,
}

fn parse_request(args: Option<&ListValue>) -> Result<LoadRequest, (String, LoadFailure)> {
    let Some(args) = args else {
        return Err((
            String::new(),
            LoadFailure::new("invalid_request", "Request arguments are missing"),
        ));
    };
    let request_id =
        if args.size() > 0 && args.get_type(0).as_ref() == &sys::cef_value_type_t::VTYPE_STRING {
            list_string(args, 0)
        } else {
            String::new()
        };
    if !valid_identifier(&request_id, MAX_REQUEST_ID_LEN) {
        return Err((
            request_id,
            LoadFailure::new(
                "invalid_request_id",
                "The request identifier is empty or invalid",
            ),
        ));
    }
    if args.size() < 3 || args.get_type(1).as_ref() != &sys::cef_value_type_t::VTYPE_STRING {
        return Err((
            request_id,
            LoadFailure::new("invalid_media_id", "The media identifier is missing"),
        ));
    }
    let media_id = list_string(args, 1);
    if !valid_identifier(&media_id, MAX_MEDIA_ID_LEN) {
        return Err((
            request_id,
            LoadFailure::new(
                "invalid_media_id",
                "The media identifier is empty or invalid",
            ),
        ));
    }
    let start_ms = parse_start_ms(args).map_err(|failure| (request_id.clone(), failure))?;
    let interpolation_mode =
        parse_load_interpolation_mode(args).map_err(|failure| (request_id.clone(), failure))?;
    let interpolation_model =
        parse_load_interpolation_model(args).map_err(|failure| (request_id.clone(), failure))?;
    let preference_scope_id = parse_preference_scope_id(args, &media_id)
        .map_err(|failure| (request_id.clone(), failure))?;
    let (subtitle_font_size, subtitle_position) =
        parse_subtitle_style(args).map_err(|failure| (request_id.clone(), failure))?;
    let media_source_id =
        parse_load_media_source_id(args).map_err(|failure| (request_id.clone(), failure))?;
    let enhancement = if args.size() < 10 {
        jfn_frame_interpolation::enhancement::Selection::default()
    } else {
        if args.get_type(9).as_ref() != &sys::cef_value_type_t::VTYPE_STRING {
            return Err((
                request_id,
                LoadFailure::new(
                    "video_enhancement_request_invalid",
                    "Enhancement selection must be JSON",
                ),
            ));
        }
        jfn_frame_interpolation::enhancement::Selection::parse(&list_string(args, 9)).map_err(
            |error| {
                (
                    request_id.clone(),
                    LoadFailure::dynamic(error.code, error.detail),
                )
            },
        )?
    };
    if enhancement.vfg && interpolation_mode != InterpolationMode::Off {
        return Err((
            request_id,
            LoadFailure::new(
                "video_enhancement_conflict",
                "RIFE and VFG cannot run together",
            ),
        ));
    }
    Ok(LoadRequest {
        enhancement,
        request_id,
        media_id,
        preference_scope_id,
        start_ms,
        interpolation_mode,
        interpolation_model,
        subtitle_font_size,
        subtitle_position,
        media_source_id,
    })
}

/// 第 9 个参数（下标 8）为用户选定的片源版本。旧版前端不传该参数，此时保持
/// `None` 并由服务端偏好顺序决定版本。
fn parse_load_media_source_id(args: &ListValue) -> Result<Option<String>, LoadFailure> {
    if args.size() < 9 {
        return Ok(None);
    }
    let value_type = args.get_type(8);
    if value_type.as_ref() == &sys::cef_value_type_t::VTYPE_NULL {
        return Ok(None);
    }
    if value_type.as_ref() != &sys::cef_value_type_t::VTYPE_STRING {
        return Err(LoadFailure::new(
            "invalid_media_source_id",
            "The media version identifier is invalid",
        ));
    }
    let value = list_string(args, 8);
    if value.is_empty() {
        return Ok(None);
    }
    if !valid_identifier(&value, MAX_MEDIA_ID_LEN) {
        return Err(LoadFailure::new(
            "invalid_media_source_id",
            "The media version identifier is invalid",
        ));
    }
    Ok(Some(value))
}

fn parse_preference_scope_id(args: &ListValue, media_id: &str) -> Result<String, LoadFailure> {
    if args.size() < 6 {
        return Ok(media_id.to_string());
    }
    if args.get_type(5).as_ref() != &sys::cef_value_type_t::VTYPE_STRING {
        return Err(LoadFailure::new(
            "invalid_preference_scope_id",
            "The playback preference scope identifier is invalid",
        ));
    }
    let value = list_string(args, 5);
    if value.is_empty() {
        return Ok(media_id.to_string());
    }
    if !valid_identifier(&value, MAX_MEDIA_ID_LEN) {
        return Err(LoadFailure::new(
            "invalid_preference_scope_id",
            "The playback preference scope identifier is invalid",
        ));
    }
    Ok(value)
}

fn parse_subtitle_style(args: &ListValue) -> Result<(f64, f64), LoadFailure> {
    if args.size() < 8 {
        return Err(LoadFailure::new(
            "subtitle_style_invalid",
            "The MediaStation subtitle style is missing",
        ));
    }
    let font_size = parse_bounded_number(args, 6, MIN_SUBTITLE_FONT_SIZE, MAX_SUBTITLE_FONT_SIZE)?;
    let position = parse_bounded_number(args, 7, MIN_SUBTITLE_POSITION, MAX_SUBTITLE_POSITION)?;
    Ok((font_size, position))
}

pub(crate) fn mediastation_subtitle_style_supported(
    font_size: f64,
    subtitle_position: f64,
) -> bool {
    font_size.is_finite()
        && (MIN_SUBTITLE_FONT_SIZE..=MAX_SUBTITLE_FONT_SIZE).contains(&font_size)
        && subtitle_position.is_finite()
        && (MIN_SUBTITLE_POSITION..=MAX_SUBTITLE_POSITION).contains(&subtitle_position)
}

pub(crate) fn mediastation_danmaku_style_supported(
    font_size: f64,
    opacity_percent: f64,
    scroll_seconds: f64,
    fixed_seconds: f64,
    display_area_percent: f64,
) -> bool {
    [
        (font_size, MIN_DANMAKU_FONT_SIZE, MAX_DANMAKU_FONT_SIZE),
        (opacity_percent, MIN_DANMAKU_OPACITY, MAX_DANMAKU_OPACITY),
        (
            scroll_seconds,
            MIN_DANMAKU_SCROLL_SECONDS,
            MAX_DANMAKU_SCROLL_SECONDS,
        ),
        (
            fixed_seconds,
            MIN_DANMAKU_FIXED_SECONDS,
            MAX_DANMAKU_FIXED_SECONDS,
        ),
        (
            display_area_percent,
            MIN_DANMAKU_DISPLAY_AREA,
            MAX_DANMAKU_DISPLAY_AREA,
        ),
    ]
    .into_iter()
    .all(|(value, minimum, maximum)| value.is_finite() && (minimum..=maximum).contains(&value))
}

fn parse_bounded_number(
    args: &ListValue,
    index: usize,
    minimum: f64,
    maximum: f64,
) -> Result<f64, LoadFailure> {
    let value_type = args.get_type(index);
    let value = if value_type.as_ref() == &sys::cef_value_type_t::VTYPE_INT {
        f64::from(args.int(index))
    } else if value_type.as_ref() == &sys::cef_value_type_t::VTYPE_DOUBLE {
        args.double(index)
    } else {
        return Err(LoadFailure::new(
            "subtitle_style_invalid",
            "The MediaStation subtitle style must contain numbers",
        ));
    };
    if !value.is_finite() || value < minimum || value > maximum {
        return Err(LoadFailure::new(
            "subtitle_style_invalid",
            "The MediaStation subtitle style is outside the supported range",
        ));
    }
    Ok(value.round())
}

fn parse_start_ms(args: &ListValue) -> Result<u64, LoadFailure> {
    let value_type = args.get_type(2);
    let value = if value_type.as_ref() == &sys::cef_value_type_t::VTYPE_INT {
        f64::from(args.int(2))
    } else if value_type.as_ref() == &sys::cef_value_type_t::VTYPE_DOUBLE {
        args.double(2)
    } else {
        return Err(LoadFailure::new(
            "invalid_start_position",
            "The start position must be a non-negative number",
        ));
    };
    let maximum = (i64::MAX / 1000) as f64;
    if !value.is_finite() || value < 0.0 || value > maximum {
        return Err(LoadFailure::new(
            "invalid_start_position",
            "The start position is outside the supported range",
        ));
    }
    Ok(value.round() as u64)
}

fn parse_load_interpolation_mode(args: &ListValue) -> Result<InterpolationMode, LoadFailure> {
    if args.size() < 4 || args.get_type(3).as_ref() != &sys::cef_value_type_t::VTYPE_STRING {
        return Err(LoadFailure::new(
            "frame_interpolation_mode_invalid",
            "The playback frame interpolation mode is missing",
        ));
    }
    parse_load_interpolation_mode_value(&list_string(args, 3))
}

fn parse_load_interpolation_mode_value(value: &str) -> Result<InterpolationMode, LoadFailure> {
    match value {
        "off" => Ok(InterpolationMode::Off),
        "2x" => Ok(InterpolationMode::X2),
        _ => Err(LoadFailure::new(
            "frame_interpolation_mode_invalid",
            "The playback frame interpolation mode is invalid",
        )),
    }
}

fn parse_load_interpolation_model(args: &ListValue) -> Result<InterpolationModel, LoadFailure> {
    if args.size() < 5 || args.get_type(4).as_ref() != &sys::cef_value_type_t::VTYPE_STRING {
        return Err(LoadFailure::new(
            "frame_interpolation_model_invalid",
            "The RIFE model selection is missing",
        ));
    }
    parse_interpolation_model_value(&list_string(args, 4))
}

fn parse_interpolation_model_value(value: &str) -> Result<InterpolationModel, LoadFailure> {
    InterpolationModel::parse(value).ok_or_else(|| {
        LoadFailure::new(
            "frame_interpolation_model_invalid",
            "The RIFE model selection is invalid",
        )
    })
}

fn valid_identifier(value: &str, maximum_len: usize) -> bool {
    !value.trim().is_empty() && value.len() <= maximum_len && !value.chars().any(char::is_control)
}

fn enhancement_color_mode(range: &str, transfer: &str, dolby: bool) -> bool {
    let range = range.trim().to_ascii_lowercase();
    let transfer = transfer.trim().to_ascii_lowercase();
    dolby
        || range.contains("dolby")
        || range.contains("dovi")
        || range == "dv"
        || range.contains("hdr10+")
        || range.contains("hdr10plus")
        || range.contains("hdr10 plus")
        || range.starts_with("hdr")
        || range.contains("hlg")
        || matches!(
            transfer.as_str(),
            "pq" | "smpte2084" | "hlg" | "arib-std-b67"
        )
}

fn execute_load(
    runtime: &MediaStationRuntime,
    snapshot: &SessionSnapshot,
    request: &LoadRequest,
) -> Result<Value, LoadFailure> {
    let load_started = Instant::now();
    log_info(&format!(
        "mediastation playback load started: media_id={:?}",
        request.media_id
    ));
    runtime.ensure_generation(snapshot.generation)?;
    let active_media_id_before = runtime.active_playback_media_id(snapshot)?;
    let runtime_metadata =
        if request.interpolation_mode == InterpolationMode::Off && !request.enhancement.enabled() {
            None
        } else if active_media_id_before.as_deref() == Some(request.media_id.as_str()) {
            jfn_mpv_get_property_node(c"track-list")
                .ok()
                .map(|track_list| current_runtime_video_metadata(&track_list))
        } else {
            None
        };
    let source = runtime
        .api
        .load_playback_source(
            &snapshot.session,
            &request.media_id,
            request.media_source_id.as_deref(),
        )
        .map_err(|error| api_failure("playback_info_failed", &error))?;
    log_info(&format!(
        "mediastation playback info ready: media_id={:?} elapsed_ms={}",
        request.media_id,
        load_started.elapsed().as_millis(),
    ));
    let active_media_id_after = runtime.active_playback_media_id(snapshot)?;
    let runtime_video = runtime_metadata_for_media(
        active_media_id_after.as_deref(),
        &request.media_id,
        runtime_metadata.as_ref(),
    )
    .and_then(|metadata| metadata.video.as_ref());
    let audio_summary = source
        .audio_tracks
        .iter()
        .map(|track| {
            format!(
                "{}:{}:{}ch",
                track.key,
                track.codec.as_deref().unwrap_or("unknown"),
                track
                    .channel_count
                    .map_or_else(|| "?".to_string(), |channels| channels.to_string())
            )
        })
        .collect::<Vec<_>>()
        .join(",");
    log_debug(&format!(
        "MediaStation PlaybackInfo tracks: media_id={} audio_count={} audio=[{}] subtitle_count={}",
        request.media_id,
        source.audio_tracks.len(),
        audio_summary,
        source.subtitles.len()
    ));
    let mut enhancement_hdr = false;
    if request.enhancement.enabled()
        && let Some(video) = source.video.as_ref().or(runtime_video)
    {
        let inputs = interpolation_video_inputs(video, runtime_video);
        let range = inputs
            .dynamic_range
            .or_else(|| {
                preferred_string(
                    video.range_type.as_deref(),
                    runtime_video.and_then(|video| video.range_type.as_deref()),
                )
            })
            .unwrap_or_default();
        let transfer = inputs.color_transfer.unwrap_or_default();
        let dolby = video.dolby_vision_profile.is_some()
            || runtime_video.is_some_and(|video| video.dolby_vision_profile.is_some());
        enhancement_hdr = enhancement_color_mode(&range, &transfer, dolby);
    }
    let interpolation = frame_interpolation_plan(
        &source,
        request.interpolation_mode,
        request.interpolation_model,
        runtime_video,
    )?;
    log_debug(&format!(
        "MediaStation playback interpolation request: media_id={} mode={} model={}",
        request.media_id,
        request.interpolation_mode.as_str(),
        request.interpolation_model.as_str()
    ));
    if let Some(plan) = &interpolation {
        let display_fps = jfn_playback::ingest_driver::jfn_playback_display_hz();
        log_debug(&format!(
            "RIFE frame interpolation planned: media_id={} mode={} source_fps={}/{} target_fps={} display_fps={} backend={} runtime={} model={} engine_key={} scale={} precision={} hwdec={} filter={}",
            request.media_id,
            plan.mode.as_str(),
            plan.source_fps_num,
            plan.source_fps_den,
            plan.target_fps,
            display_fps,
            plan.backend,
            plan.runtime_version,
            plan.model,
            plan.engine_key,
            plan.scale,
            plan.precision,
            plan.hwdec,
            plan.video_filter,
        ));
        let cadence_multiple = (display_fps / plan.target_fps).round().max(1.0);
        let cadence_target = plan.target_fps * cadence_multiple;
        let cadence_error = (display_fps - cadence_target).abs();
        if cadence_error > 0.5 {
            log_warn(&format!(
                "RIFE display cadence mismatch: display_fps={display_fps:.3} target_fps={:.3} nearest_multiple={cadence_multiple:.0} expected_display_fps={cadence_target:.3} error_hz={cadence_error:.3}; fixed-refresh presentation can judder when VRR is inactive",
                plan.target_fps,
            ));
        }
    }

    runtime.ensure_generation(snapshot.generation)?;
    // A feature toggle reloads the same source. Its current track selection
    // belongs to this playback, including an explicit subtitle-off choice on
    // servers that only support session-local preferences.
    let reload_preference = playback_reload_preference(
        runtime.state.lock().active_report.as_ref(),
        &source,
        &request.preference_scope_id,
    );
    let preference_started = Instant::now();
    let preference_state = match reload_preference {
        Some(preference) => preference,
        None => runtime
            .api
            .load_playback_preference(&snapshot.session, &request.preference_scope_id, &source)
            .map_err(|error| api_failure("preference_load_failed", &error))?,
    };
    log_info(&format!(
        "mediastation playback preference ready: media_id={:?} elapsed_ms={} load_elapsed_ms={}",
        request.media_id,
        preference_started.elapsed().as_millis(),
        load_started.elapsed().as_millis(),
    ));
    let preference = preference_state.preference;
    let preference_persistence = preference_state.persistence;
    log_debug(&format!(
        "MediaStation playback preference capability: media_id={} persistence={}",
        request.media_id,
        preference_persistence.as_str()
    ));
    let plan = build_playback_track_plan(&source, &preference);

    // PlaybackInfo can omit embedded streams. Correcting an unknown key here
    // would overwrite a valid runtime-track preference before mpv has parsed
    // the container, so defer validation until the first frame.
    let correction_status = if plan.preference_correction.is_some() {
        "deferred_runtime_tracks"
    } else {
        "not_needed"
    };
    let correction_error_code: Option<&'static str> = None;

    runtime.ensure_generation(snapshot.generation)?;
    let resolve_input = snapshot
        .session
        .playback_resolve_input(
            &request.media_id,
            source.url.clone(),
            snapshot
                .session
                .connection
                .client
                .user_agent(&runtime.user_agent),
        )
        .map_err(|error| playback_session_failure("resolve_input_failed", &error))?;
    let resolve_started = Instant::now();
    log_info(&format!(
        "mediastation playback resolve started: media_id={:?} source_host={} proxy_mode={:?} requested_user_agent={:?}",
        request.media_id,
        resolve_input.source_url.host_str().unwrap_or_default(),
        resolve_input.proxy_mode,
        resolve_input.user_agent,
    ));
    let http_preparation = if source.standard_emby_stream {
        Some(
            jfn_mpv::stream_cb::HttpStreamPreparation::new(
                resolve_input.source_url.as_str(),
                &resolve_input.user_agent,
                native_stream_proxy(resolve_input.proxy_mode),
            )
            .map_err(|error| {
                LoadFailure::dynamic("playback_http_prepare_failed", error.to_string())
            })?,
        )
    } else {
        None
    };
    let playback = if let Some(preparation) = &http_preparation {
        runtime
            .resolver
            .resolve_open_stream(&resolve_input, &NativeHttpTransport(preparation))
    } else {
        runtime.resolver.resolve_with_initial_head(&resolve_input)
    }
    .map_err(|error| {
        log_warn(&format!(
            "mediastation playback resolve failed: media_id={:?} elapsed_ms={}",
            request.media_id,
            resolve_started.elapsed().as_millis(),
        ));
        playback_session_failure("playback_resolve_failed", &error)
    })?;
    let media_user_agent = playback.request_headers.get("user-agent");
    let link_id = jfn_mpv::stream_cb::diagnostic_link_id(playback.resolved_url.as_str());
    log_info(&format!(
        "mediastation playback resolved: media_id={:?} link_id={:016x} reused={} resolve_ms={} elapsed_ms={} redirects={} status={} host={} expires_in_ms={} expiry_source={:?} requested_user_agent={:?} playback_user_agent={:?} ua_matches={} transport={}",
        request.media_id,
        link_id,
        playback.metrics.reused,
        playback.metrics.resolve_ms,
        resolve_started.elapsed().as_millis(),
        playback.metrics.redirect_count,
        playback.metrics.status_code,
        playback.metrics.target_host,
        playback.expires_at_epoch_ms.saturating_sub(unix_time_ms()),
        playback.metrics.expiry_source,
        resolve_input.user_agent,
        media_user_agent,
        media_user_agent == Some(resolve_input.user_agent.as_str()),
        if source.standard_emby_stream {
            "ureq_http_reused_response"
        } else {
            "ureq_stream"
        },
    ));

    runtime.ensure_generation(snapshot.generation)?;
    let prepared_subtitle = prepare_external_subtitle(runtime, snapshot, &source, &plan)?;
    let subtitle_delivery = if prepared_subtitle.is_some() {
        "isolated_local"
    } else if plan.subtitle_track != 0 {
        "embedded"
    } else {
        "disabled"
    };
    let subtitle_bytes = prepared_subtitle
        .as_ref()
        .map(|subtitle| subtitle.byte_count);
    let subtitle_redirect_count = prepared_subtitle
        .as_ref()
        .map(|subtitle| subtitle.redirect_count);
    let subtitle_target_host = prepared_subtitle
        .as_ref()
        .map(|subtitle| subtitle.target_host.clone());
    let header_fields = playback
        .request_headers
        .to_mpv_http_header_fields()
        .map_err(header_encoding_failure)?;
    let http_stream = http_preparation
        .map(jfn_mpv::stream_cb::HttpStreamPreparation::finish)
        .transpose()
        .map_err(|error| LoadFailure::dynamic("playback_http_prepare_failed", error.to_string()))?;
    let playback_url = CString::new(match &http_stream {
        Some(stream) => stream.uri(),
        None => native_playback_url(&playback, snapshot.session.connection.proxy),
    })
    .map_err(|_| {
        LoadFailure::new(
            "invalid_playback_url",
            "The source playback URL contains an invalid byte",
        )
    })?;
    let header_fields = CString::new(header_fields).map_err(|_| {
        LoadFailure::new(
            "invalid_playback_headers",
            "The playback headers contain an invalid byte",
        )
    })?;
    let playback_proxy = runtime
        .api
        .playback_proxy_url(&snapshot.session)
        .map_err(|error| api_failure("playback_proxy_unavailable", &error))?;
    let playback_proxy = playback_proxy.map(CString::new).transpose().map_err(|_| {
        LoadFailure::new(
            "invalid_playback_proxy",
            "The system HTTP proxy URL contains an invalid byte",
        )
    })?;
    let filter = request
        .enhancement
        .filter(
            interpolation
                .as_ref()
                .map(|plan| plan.video_filter.as_str()),
            enhancement_hdr,
        )
        .map_err(|error| LoadFailure::dynamic(error.code, error.detail))?;
    let video_filter = if filter.is_empty() {
        None
    } else {
        Some(CString::new(filter))
    }
    .transpose()
    .map_err(|_| {
        LoadFailure::new(
            "frame_interpolation_filter_invalid",
            "The generated frame interpolation filter contains an invalid byte",
        )
    })?;
    let interpolation_hwdec = if request.enhancement.enabled() {
        Some("d3d11va")
    } else {
        interpolation.as_ref().map(|plan| plan.hwdec)
    }
    .map(CString::new)
    .transpose()
    .map_err(|_| {
        LoadFailure::new(
            "frame_interpolation_hwdec_invalid",
            "The generated frame interpolation decoder mode is invalid",
        )
    })?;
    let options = JfnMpvLoadOptions {
        start_secs: request.start_ms as f64 / 1000.0,
        video_track: plan.video_track,
        audio_track: plan.audio_track,
        sub_track: plan.subtitle_track,
        external_audio_url: c"".as_ptr(),
        external_sub_url: prepared_subtitle
            .as_ref()
            .map_or(c"".as_ptr(), |subtitle| subtitle.path.as_ptr()),
        http_header_fields: header_fields.as_ptr(),
        http_proxy: playback_proxy
            .as_ref()
            .map_or(c"".as_ptr(), |value| value.as_ptr()),
        video_filter: video_filter
            .as_ref()
            .map_or(c"".as_ptr(), |value| value.as_ptr()),
        hwdec: interpolation_hwdec
            .as_ref()
            .map_or(c"".as_ptr(), |value| value.as_ptr()),
        vfg_display_sync: request.enhancement.vfg,
        subtitle_style_override: true,
        subtitle_font_size: request.subtitle_font_size,
        subtitle_position: request.subtitle_position,
        defer_audio_to_mpv: source.audio_tracks.is_empty(),
    };
    let native_load_started = Instant::now();
    log_info(&format!(
        "mediastation playback native load requested: media_id={:?} link_id={:016x} load_elapsed_ms={}",
        request.media_id,
        link_id,
        load_started.elapsed().as_millis(),
    ));
    runtime.load_if_current(NativeLoadRequest {
        load_started,
        snapshot,
        source: &source,
        preference: &preference,
        preference_persistence,
        preference_scope_id: &request.preference_scope_id,
        media_id: &request.media_id,
        start_ms: request.start_ms,
        url: &playback_url,
        options: &options,
        initial_head: playback.initial_head.clone(),
        http_stream,
        subtitle: prepared_subtitle,
        interpolation: interpolation.clone(),
        enhancement: request.enhancement,
    })?;
    log_info(&format!(
        "mediastation playback native load queued: media_id={:?} link_id={:016x} native_call_ms={} load_elapsed_ms={}",
        request.media_id,
        link_id,
        native_load_started.elapsed().as_millis(),
        load_started.elapsed().as_millis(),
    ));

    Ok(json!({
        "state": "queued",
        "deliveryMode": match playback.metrics.delivery_mode {
            DeliveryMode::Server => "server",
            DeliveryMode::DirectCdn => "direct_cdn",
        },
        "redirectCount": playback.metrics.redirect_count,
        "resolveMs": playback.metrics.resolve_ms,
        "probeStatus": playback.metrics.status_code,
        "targetHost": playback.metrics.target_host,
        "acceptsRanges": playback.metrics.accepts_ranges,
        "contentLength": playback.content_length,
        "serverCredentialQueryRemoved": source.server_credential_query_removed,
        "expirySource": match playback.metrics.expiry_source {
            SessionExpirySource::QueryTimestamp => "query_timestamp",
            SessionExpirySource::DefaultTtl => "default_ttl",
        },
        "reused": playback.metrics.reused,
        "audioTrackKey": plan.audio_track_key,
        "subtitleTrackKey": plan.subtitle_track_key,
        "subtitleEnabled": plan.subtitle_track_key.is_some(),
        "audioTracks": audio_tracks_payload(&source),
        "subtitleTracks": subtitle_tracks_payload(&source),
        "sourceVideo": source_video_payload(&source),
        "container": source.container,
        "bitrate": source.bitrate,
        "mediaMetadataPending": playback_source_metadata_pending(&source),
        "subtitleDelivery": subtitle_delivery,
        "subtitleBytes": subtitle_bytes,
        "subtitleRedirectCount": subtitle_redirect_count,
        "subtitleTargetHost": subtitle_target_host,
        "reportingAvailable": runtime.reporter.is_available(),
        "preferencePersistence": preference_persistence.as_str(),
        "preferenceScopeId": request.preference_scope_id,
        "preferenceCorrection": correction_status,
        "preferenceCorrectionErrorCode": correction_error_code,
        "mediaSourceId": source.media_source_id,
        "videoEnhancement": request.enhancement.payload(),
        "frameInterpolation": interpolation.as_ref().map(frame_interpolation_payload),
    }))
}

struct NativeHttpTransport<'a>(&'a jfn_mpv::stream_cb::HttpStreamPreparation);

impl jfn_mediastation::ProbeTransport for NativeHttpTransport<'_> {
    fn probe(
        &self,
        request: &jfn_mediastation::ProbeRequest,
    ) -> Result<jfn_mediastation::ProbeResponse, jfn_mediastation::TransportError> {
        let response = self
            .0
            .open(request.url.as_str(), request.headers.iter())
            .map_err(|error| jfn_mediastation::TransportError::new(error.to_string()))?;
        let mut headers = jfn_mediastation::HeaderMap::default();
        for (name, value) in response.headers {
            headers.insert(name, value);
        }
        Ok(jfn_mediastation::ProbeResponse {
            status_code: response.status_code,
            headers,
            initial_head: Arc::from([]),
        })
    }
}

fn native_stream_proxy(proxy: MediaStationProxyMode) -> jfn_mpv::stream_cb::StreamProxyMode {
    match proxy {
        MediaStationProxyMode::Direct => jfn_mpv::stream_cb::StreamProxyMode::Direct,
        MediaStationProxyMode::System => jfn_mpv::stream_cb::StreamProxyMode::System,
    }
}

fn native_playback_url(playback: &PlaybackSession, proxy_mode: MediaStationProxyMode) -> String {
    let media_user_agent = playback
        .request_headers
        .get("user-agent")
        .unwrap_or("MediaStationGoWindows/0.1.0-dev");
    jfn_mpv::stream_cb::build_uri(
        playback.resolved_url.as_str(),
        media_user_agent,
        playback.content_length,
        native_stream_proxy(proxy_mode),
    )
}

fn frame_interpolation_payload(plan: &InterpolationPlan) -> Value {
    json!({
        "enabled": true,
        "mode": plan.mode.as_str(),
        "sourceFps": plan.source_fps_num as f64 / plan.source_fps_den as f64,
        "targetFps": plan.target_fps,
        "hwdec": plan.hwdec,
        "backend": plan.backend,
        "runtimeVersion": plan.runtime_version,
        "modelId": plan.model_id,
        "model": plan.model,
        "modelSha256": plan.model_sha256,
        "engineKey": plan.engine_key,
        "enginePath": plan.engine_path,
        "scale": plan.scale,
        "precision": plan.precision,
        "videoFilter": plan.video_filter,
    })
}

fn audio_tracks_payload(source: &PlaybackSource) -> Value {
    Value::Array(
        source
            .audio_tracks
            .iter()
            .map(|track| {
                json!({
                    "key": track.key,
                    "label": track.label,
                    "language": track.language,
                    "codec": track.codec,
                    "channels": track.channel_count,
                })
            })
            .collect(),
    )
}

fn subtitle_tracks_payload(source: &PlaybackSource) -> Value {
    Value::Array(
        source
            .subtitles
            .iter()
            .map(|track| {
                json!({
                    "key": track.key,
                    "label": track.label,
                    "language": track.language,
                    "codec": track.codec,
                    "external": track.is_external,
                    "default": track.is_default,
                    "forced": track.is_forced,
                })
            })
            .collect(),
    )
}

fn current_runtime_track_catalog(
    source: &PlaybackSource,
) -> Result<RuntimeTrackCatalog, LoadFailure> {
    let node = current_runtime_track_list()?;
    runtime_track_catalog(source, &node)
}

fn current_runtime_track_list() -> Result<jfn_mpv::Node, LoadFailure> {
    jfn_mpv_get_property_node(c"track-list").map_err(|error| {
        log_error(&format!(
            "MediaStation runtime track-list read failed: code={}",
            error.code
        ));
        LoadFailure::new(
            "runtime_tracks_unavailable",
            "The player runtime track list is unavailable",
        )
    })
}

fn runtime_track_catalog(
    source: &PlaybackSource,
    node: &jfn_mpv::Node,
) -> Result<RuntimeTrackCatalog, LoadFailure> {
    let tracks = node.as_array().ok_or_else(|| {
        LoadFailure::new(
            "runtime_tracks_invalid",
            "The player returned an invalid runtime track list",
        )
    })?;
    let parsed = tracks
        .iter()
        .filter_map(parse_mpv_runtime_track)
        .collect::<Vec<_>>();
    let mut catalog = RuntimeTrackCatalog::default();
    let mut audio_ordinal = 0usize;
    let mut embedded_subtitle_ordinal = 0usize;
    let mut external_subtitle_ordinal = 0usize;
    let mut matched_subtitle_keys = HashSet::new();

    for track in parsed {
        match track.kind {
            RuntimeTrackKind::Audio => {
                let server = source.audio_tracks.get(audio_ordinal);
                let key = server.map_or_else(
                    || runtime_fallback_track_key(&track, audio_ordinal),
                    |server| server.key.clone(),
                );
                catalog.audio.push(RuntimeTrack {
                    kind: RuntimeTrackKind::Audio,
                    key,
                    runtime_key: None,
                    mpv_id: Some(track.id),
                    codec: track
                        .codec
                        .or_else(|| server.and_then(|value| value.codec.clone())),
                    language: track
                        .language
                        .or_else(|| server.and_then(|value| value.language.clone())),
                    label: track
                        .title
                        .or_else(|| server.and_then(|value| value.label.clone())),
                    channel_count: track
                        .channel_count
                        .map(u64::from)
                        .or_else(|| server.and_then(|value| value.channel_count)),
                    selected: track.selected,
                    external: track.external,
                    is_default: track.is_default,
                    is_forced: false,
                });
                audio_ordinal += 1;
            }
            RuntimeTrackKind::Subtitle => {
                let ordinal = if track.external {
                    let ordinal = external_subtitle_ordinal;
                    external_subtitle_ordinal += 1;
                    ordinal
                } else {
                    let ordinal = embedded_subtitle_ordinal;
                    embedded_subtitle_ordinal += 1;
                    ordinal
                };
                let server = source
                    .subtitles
                    .iter()
                    .filter(|candidate| candidate.is_external == track.external)
                    .nth(ordinal);
                let runtime_key = runtime_fallback_track_key(&track, ordinal);
                let key = server.map_or_else(|| runtime_key.clone(), |server| server.key.clone());
                if server.is_some() {
                    matched_subtitle_keys.insert(key.clone());
                }
                catalog.subtitles.push(RuntimeTrack {
                    kind: RuntimeTrackKind::Subtitle,
                    key,
                    runtime_key: Some(runtime_key),
                    mpv_id: Some(track.id),
                    codec: track
                        .codec
                        .or_else(|| server.and_then(|value| value.codec.clone())),
                    language: track
                        .language
                        .or_else(|| server.and_then(|value| value.language.clone())),
                    label: track
                        .title
                        .or_else(|| server.and_then(|value| value.label.clone())),
                    channel_count: None,
                    selected: track.selected,
                    external: track.external,
                    is_default: track.is_default || server.is_some_and(|value| value.is_default),
                    is_forced: track.is_forced || server.is_some_and(|value| value.is_forced),
                });
            }
        }
    }

    // Disabled external subtitles are not present in mpv until selected, but
    // remain valid server-backed choices that can be downloaded on demand.
    for track in source.subtitles.iter().filter(|track| track.is_external) {
        if matched_subtitle_keys.contains(&track.key) {
            continue;
        }
        catalog.subtitles.push(RuntimeTrack {
            kind: RuntimeTrackKind::Subtitle,
            key: track.key.clone(),
            runtime_key: None,
            mpv_id: None,
            codec: track.codec.clone(),
            language: track.language.clone(),
            label: track.label.clone(),
            channel_count: None,
            selected: false,
            external: true,
            is_default: track.is_default,
            is_forced: track.is_forced,
        });
    }

    Ok(catalog)
}

fn parse_mpv_runtime_track(node: &jfn_mpv::Node) -> Option<MpvRuntimeTrack> {
    let kind = match node.get("type")?.as_str()? {
        "audio" => RuntimeTrackKind::Audio,
        "sub" => RuntimeTrackKind::Subtitle,
        _ => return None,
    };
    let id = node.get("id")?.as_int()?;
    if id <= 0 {
        return None;
    }
    Some(MpvRuntimeTrack {
        kind,
        id,
        source_id: node.get("src-id").and_then(jfn_mpv::Node::as_int),
        ff_index: node.get("ff-index").and_then(jfn_mpv::Node::as_int),
        codec: runtime_node_string(node, "codec"),
        language: runtime_node_string(node, "lang"),
        title: runtime_node_string(node, "title"),
        channel_count: runtime_node_u32(node, "demux-channel-count"),
        sample_rate: runtime_node_u32(node, "demux-samplerate"),
        selected: runtime_node_flag(node, "selected"),
        external: runtime_node_flag(node, "external"),
        is_default: runtime_node_flag(node, "default"),
        is_forced: runtime_node_flag(node, "forced"),
    })
}

fn runtime_node_string(node: &jfn_mpv::Node, key: &str) -> Option<String> {
    node.get(key)
        .and_then(jfn_mpv::Node::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn runtime_node_u32(node: &jfn_mpv::Node, key: &str) -> Option<u32> {
    node.get(key)
        .and_then(jfn_mpv::Node::as_int)
        .and_then(|value| u32::try_from(value).ok())
        .filter(|value| *value > 0)
}

fn runtime_node_flag(node: &jfn_mpv::Node, key: &str) -> bool {
    node.get(key)
        .and_then(jfn_mpv::Node::as_flag)
        .unwrap_or(false)
}

fn current_runtime_video_metadata(track_list: &jfn_mpv::Node) -> RuntimeMediaMetadata {
    let decoder_params = jfn_mpv_get_property_node(c"video-dec-params").ok();
    runtime_video_metadata(
        track_list,
        decoder_params.as_ref(),
        mpv_property_double(c"container-fps"),
        mpv_property_string(c"file-format"),
    )
}

fn runtime_video_metadata(
    track_list: &jfn_mpv::Node,
    decoder_params: Option<&jfn_mpv::Node>,
    container_fps: Option<f64>,
    container: Option<String>,
) -> RuntimeMediaMetadata {
    let video_track = track_list.as_array().and_then(|tracks| {
        tracks
            .iter()
            .find(|track| runtime_video_track(track) && runtime_node_flag(track, "selected"))
            .or_else(|| tracks.iter().find(|track| runtime_video_track(track)))
    });
    let runtime_string = |key| decoder_params.and_then(|node| runtime_node_string(node, key));
    let pixel_format = ["hw-pixelformat", "pixelformat"]
        .into_iter()
        .filter_map(runtime_string)
        .chain(video_track.and_then(|track| runtime_node_string(track, "format-name")))
        .find_map(|value| pixel_format_bit_depth(&value));
    let dolby_vision_profile = video_track
        .and_then(|track| track.get("dolby-vision-profile"))
        .and_then(jfn_mpv::Node::as_int)
        .filter(|value| *value >= 0);
    let dolby_vision_level = video_track
        .and_then(|track| track.get("dolby-vision-level"))
        .and_then(jfn_mpv::Node::as_int)
        .filter(|value| *value >= 0);
    let color_transfer = runtime_string("gamma");
    let dynamic_range = runtime_dynamic_range(dolby_vision_profile, color_transfer.as_deref());
    let range_type = dynamic_range.as_ref().map(|_| "HDR".to_string());
    let video = VideoStream {
        dynamic_range,
        range_type,
        codec: video_track.and_then(|track| runtime_node_string(track, "codec")),
        profile: video_track.and_then(|track| runtime_node_string(track, "codec-profile")),
        level: None,
        width: decoder_params
            .and_then(|node| runtime_node_u64(node, "w"))
            .or_else(|| video_track.and_then(|track| runtime_node_u64(track, "demux-w"))),
        height: decoder_params
            .and_then(|node| runtime_node_u64(node, "h"))
            .or_else(|| video_track.and_then(|track| runtime_node_u64(track, "demux-h"))),
        frame_rate: video_track
            .and_then(|track| runtime_node_positive_f64(track, "demux-fps"))
            .or_else(|| container_fps.filter(|value| value.is_finite() && *value > 0.0)),
        color_space: runtime_string("colormatrix"),
        color_transfer,
        color_range: runtime_string("colorlevels"),
        bit_depth: pixel_format,
        max_content_light_level: decoder_params
            .and_then(|node| runtime_node_rounded_u64(node, "max-cll")),
        max_frame_average_light_level: decoder_params
            .and_then(|node| runtime_node_rounded_u64(node, "max-fall")),
        dolby_vision_profile,
        dolby_vision_level,
        dolby_vision_base_layer_present: None,
        dolby_vision_compatibility_id: None,
    };
    RuntimeMediaMetadata {
        container: normalized_runtime_string(container),
        video: runtime_video_has_values(&video).then_some(video),
    }
}

fn runtime_video_track(node: &jfn_mpv::Node) -> bool {
    node.get("type").and_then(jfn_mpv::Node::as_str) == Some("video")
        && !runtime_node_flag(node, "image")
        && !runtime_node_flag(node, "albumart")
}

fn runtime_node_u64(node: &jfn_mpv::Node, key: &str) -> Option<u64> {
    node.get(key)
        .and_then(jfn_mpv::Node::as_int)
        .and_then(|value| u64::try_from(value).ok())
        .filter(|value| *value > 0)
}

fn runtime_node_positive_f64(node: &jfn_mpv::Node, key: &str) -> Option<f64> {
    node.get(key)
        .and_then(jfn_mpv::Node::as_double)
        .filter(|value| value.is_finite() && *value > 0.0)
}

fn runtime_node_rounded_u64(node: &jfn_mpv::Node, key: &str) -> Option<u64> {
    node.get(key)
        .and_then(jfn_mpv::Node::as_double)
        .filter(|value| value.is_finite() && *value > 0.0 && *value <= u64::MAX as f64)
        .map(|value| value.round() as u64)
}

fn normalized_runtime_string(value: Option<String>) -> Option<String> {
    value
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn runtime_dynamic_range(
    dolby_vision_profile: Option<i64>,
    color_transfer: Option<&str>,
) -> Option<String> {
    if dolby_vision_profile.is_some() {
        return Some("Dolby Vision".to_string());
    }
    match color_transfer
        .map(str::trim)
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("pq" | "smpte2084") => Some("HDR10".to_string()),
        Some("hlg" | "arib-std-b67") => Some("HLG".to_string()),
        _ => None,
    }
}

fn pixel_format_bit_depth(value: &str) -> Option<u64> {
    let normalized = value.trim().to_ascii_lowercase();
    let explicit_depths = [
        ("p016", 16),
        ("p014", 14),
        ("p012", 12),
        ("p010", 10),
        ("p16", 16),
        ("p14", 14),
        ("p12", 12),
        ("p10", 10),
        ("y216", 16),
        ("y212", 12),
        ("y210", 10),
        ("v410", 10),
        ("v210", 10),
        ("gray16", 16),
        ("gray14", 14),
        ("gray12", 12),
        ("gray10", 10),
        ("rgb48", 16),
        ("bgr48", 16),
        ("rgba64", 16),
        ("bgra64", 16),
        ("x2rgb10", 10),
        ("x2bgr10", 10),
    ];
    if let Some((_, depth)) = explicit_depths
        .iter()
        .find(|(marker, _)| normalized.contains(marker))
    {
        return Some(*depth);
    }
    [
        "yuv", "yuva", "nv12", "nv21", "rgb", "bgr", "rgba", "bgra", "argb", "abgr", "gray", "gbr",
        "pal8", "monow", "monob", "yuyv", "uyvy",
    ]
    .iter()
    .any(|prefix| normalized.starts_with(prefix))
    .then_some(8)
}

fn runtime_video_has_values(video: &VideoStream) -> bool {
    video.dynamic_range.is_some()
        || video.codec.is_some()
        || video.profile.is_some()
        || video.width.is_some()
        || video.height.is_some()
        || video.frame_rate.is_some()
        || video.color_space.is_some()
        || video.color_transfer.is_some()
        || video.color_range.is_some()
        || video.bit_depth.is_some()
        || video.max_content_light_level.is_some()
        || video.max_frame_average_light_level.is_some()
        || video.dolby_vision_profile.is_some()
}

fn runtime_fallback_track_key(track: &MpvRuntimeTrack, ordinal: usize) -> String {
    if track.kind == RuntimeTrackKind::Subtitle {
        return runtime_subtitle_fallback_track_key_v2(track, ordinal);
    }
    let identity = [
        "audio".to_string(),
        track
            .source_id
            .map_or_else(String::new, |value| value.to_string()),
        track
            .ff_index
            .map_or_else(String::new, |value| value.to_string()),
        track.codec.clone().unwrap_or_default(),
        track.language.clone().unwrap_or_default(),
        track.title.clone().unwrap_or_default(),
        track
            .channel_count
            .map_or_else(String::new, |value| value.to_string()),
        track
            .sample_rate
            .map_or_else(String::new, |value| value.to_string()),
        ordinal.to_string(),
    ]
    .join("\0");
    let digest = Sha256::digest(identity.as_bytes());
    format!("runtime:audio:{digest:x}")
}

fn normalize_runtime_track_identity(value: Option<&str>) -> String {
    value
        .unwrap_or_default()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn runtime_subtitle_fallback_track_key_v2(track: &MpvRuntimeTrack, ordinal: usize) -> String {
    let identity = [
        normalize_runtime_track_identity(track.codec.as_deref()),
        normalize_runtime_track_identity(track.language.as_deref()).replace('_', "-"),
        normalize_runtime_track_identity(track.title.as_deref()),
        if track.external {
            "external".to_string()
        } else {
            "embedded".to_string()
        },
        ordinal.to_string(),
    ]
    .join("\0");
    let digest = Sha256::digest(identity.as_bytes());
    format!("{RUNTIME_SUBTITLE_KEY_V2_PREFIX}{digest:x}")
}

fn playback_source_metadata_pending(source: &PlaybackSource) -> bool {
    source.video.is_none() || source.audio_tracks.is_empty()
}

fn merge_playback_source_metadata(current: &mut PlaybackSource, refreshed: &PlaybackSource) {
    if let Some(container) = refreshed
        .container
        .as_ref()
        .filter(|value| !value.trim().is_empty())
    {
        current.container = Some(container.clone());
    }
    if refreshed.bitrate.is_some() {
        current.bitrate = refreshed.bitrate;
    }
    if refreshed.video.is_some() {
        current.video.clone_from(&refreshed.video);
    }
    if !refreshed.audio_tracks.is_empty() {
        current.audio_tracks.clone_from(&refreshed.audio_tracks);
        current.default_audio_stream_index = refreshed.default_audio_stream_index;
    }
}

fn runtime_tracks_payload(
    catalog: &RuntimeTrackCatalog,
    source: Option<&PlaybackSource>,
    runtime_video: Option<&RuntimeMediaMetadata>,
    metadata_refresh_error: Option<&str>,
) -> Value {
    json!({
        "audioTrackKey": catalog.audio.iter().find(|track| track.selected).map(|track| &track.key),
        "subtitleTrackKey": catalog.subtitles.iter().find(|track| track.selected).map(|track| &track.key),
        "subtitleEnabled": catalog.subtitles.iter().any(|track| track.selected),
        "audioTracks": catalog.audio.iter().map(runtime_audio_track_payload).collect::<Vec<_>>(),
        "subtitleTracks": catalog.subtitles.iter().map(runtime_subtitle_track_payload).collect::<Vec<_>>(),
        "sourceVideo": merged_source_video_payload(
            source.and_then(|value| value.video.as_ref()),
            runtime_video.and_then(|value| value.video.as_ref()),
        ),
        "container": preferred_string(
            source.and_then(|value| value.container.as_deref()),
            runtime_video.and_then(|value| value.container.as_deref()),
        ),
        "bitrate": source.and_then(|value| value.bitrate),
        "mediaMetadataPending": source.is_some_and(playback_source_metadata_pending),
        "metadataRefreshErrorCode": metadata_refresh_error,
    })
}

fn runtime_audio_track_payload(track: &RuntimeTrack) -> Value {
    json!({
        "key": track.key,
        "label": track.label,
        "language": track.language,
        "codec": track.codec,
        "channels": track.channel_count,
    })
}

fn runtime_subtitle_track_payload(track: &RuntimeTrack) -> Value {
    json!({
        "key": track.key,
        "label": track.label,
        "language": track.language,
        "codec": track.codec,
        "external": track.external,
        "default": track.is_default,
        "forced": track.is_forced,
    })
}

fn source_video_payload(source: &PlaybackSource) -> Value {
    merged_source_video_payload(source.video.as_ref(), None)
}

fn merged_source_video_payload(
    server: Option<&VideoStream>,
    runtime: Option<&VideoStream>,
) -> Value {
    if server.is_none() && runtime.is_none() {
        return Value::Null;
    }
    json!({
        "codec": preferred_string(
            server.and_then(|value| value.codec.as_deref()),
            runtime.and_then(|value| value.codec.as_deref()),
        ),
        "profile": preferred_string(
            server.and_then(|value| value.profile.as_deref()),
            runtime.and_then(|value| value.profile.as_deref()),
        ),
        "level": server.and_then(|value| value.level).or_else(|| runtime.and_then(|value| value.level)),
        "width": preferred_positive_u64(
            server.and_then(|value| value.width),
            runtime.and_then(|value| value.width),
        ),
        "height": preferred_positive_u64(
            server.and_then(|value| value.height),
            runtime.and_then(|value| value.height),
        ),
        "frameRate": preferred_positive_f64(
            server.and_then(|value| value.frame_rate),
            runtime.and_then(|value| value.frame_rate),
        ),
        "dynamicRange": preferred_string(
            server.and_then(|value| value.dynamic_range.as_deref()),
            runtime.and_then(|value| value.dynamic_range.as_deref()),
        ),
        "rangeType": preferred_string(
            server.and_then(|value| value.range_type.as_deref()),
            runtime.and_then(|value| value.range_type.as_deref()),
        ),
        "colorSpace": preferred_string(
            server.and_then(|value| value.color_space.as_deref()),
            runtime.and_then(|value| value.color_space.as_deref()),
        ),
        "colorTransfer": preferred_string(
            server.and_then(|value| value.color_transfer.as_deref()),
            runtime.and_then(|value| value.color_transfer.as_deref()),
        ),
        "colorRange": preferred_string(
            server.and_then(|value| value.color_range.as_deref()),
            runtime.and_then(|value| value.color_range.as_deref()),
        ),
        "bitDepth": preferred_positive_u64(
            server.and_then(|value| value.bit_depth),
            runtime.and_then(|value| value.bit_depth),
        ),
        "maxCll": preferred_positive_u64(
            server.and_then(|value| value.max_content_light_level),
            runtime.and_then(|value| value.max_content_light_level),
        ),
        "maxFall": preferred_positive_u64(
            server.and_then(|value| value.max_frame_average_light_level),
            runtime.and_then(|value| value.max_frame_average_light_level),
        ),
        "dolbyVisionProfile": server
            .and_then(|value| value.dolby_vision_profile)
            .or_else(|| runtime.and_then(|value| value.dolby_vision_profile)),
        "dolbyVisionLevel": server
            .and_then(|value| value.dolby_vision_level)
            .or_else(|| runtime.and_then(|value| value.dolby_vision_level)),
        "dolbyVisionBaseLayerPresent": server
            .and_then(|value| value.dolby_vision_base_layer_present)
            .or_else(|| runtime.and_then(|value| value.dolby_vision_base_layer_present)),
        "dolbyVisionCompatibilityId": server
            .and_then(|value| value.dolby_vision_compatibility_id)
            .or_else(|| runtime.and_then(|value| value.dolby_vision_compatibility_id)),
    })
}

fn preferred_string(server: Option<&str>, runtime: Option<&str>) -> Option<String> {
    server
        .and_then(|value| usable_metadata_string(value))
        .or_else(|| runtime.and_then(|value| usable_metadata_string(value)))
}

fn usable_metadata_string(value: &str) -> Option<String> {
    let value = value.trim();
    (!value.is_empty() && !value.eq_ignore_ascii_case("unknown")).then(|| value.to_string())
}

fn preferred_positive_u64(server: Option<u64>, runtime: Option<u64>) -> Option<u64> {
    server
        .filter(|value| *value > 0)
        .or_else(|| runtime.filter(|value| *value > 0))
}

fn preferred_positive_f64(server: Option<f64>, runtime: Option<f64>) -> Option<f64> {
    server
        .filter(|value| value.is_finite() && *value > 0.0)
        .or_else(|| runtime.filter(|value| value.is_finite() && *value > 0.0))
}

fn prepare_external_subtitle(
    runtime: &MediaStationRuntime,
    snapshot: &SessionSnapshot,
    source: &PlaybackSource,
    plan: &PlaybackTrackPlan,
) -> Result<Option<PreparedExternalSubtitle>, LoadFailure> {
    let Some(subtitle_url) = plan.external_subtitle_url.as_ref() else {
        return Ok(None);
    };
    let subtitle_key = plan.subtitle_track_key.as_deref().ok_or_else(|| {
        LoadFailure::new(
            "external_subtitle_selection_invalid",
            "The selected external subtitle is missing its stable track key",
        )
    })?;
    let track = source
        .subtitles
        .iter()
        .find(|track| {
            track.is_external
                && track.key == subtitle_key
                && track.url.as_ref() == Some(subtitle_url)
        })
        .ok_or_else(|| {
            LoadFailure::new(
                "external_subtitle_selection_invalid",
                "The selected external subtitle is no longer available",
            )
        })?;

    prepare_external_subtitle_track(runtime, snapshot, track).map(Some)
}

fn prepare_external_subtitle_track(
    runtime: &MediaStationRuntime,
    snapshot: &SessionSnapshot,
    track: &SubtitleTrack,
) -> Result<PreparedExternalSubtitle, LoadFailure> {
    let subtitle_url = track.url.as_ref().ok_or_else(|| {
        LoadFailure::new(
            "external_subtitle_selection_invalid",
            "The selected external subtitle has no source URL",
        )
    })?;
    runtime.ensure_generation(snapshot.generation)?;
    let download = runtime
        .api
        .download_external_subtitle(&snapshot.session, subtitle_url, MAX_EXTERNAL_SUBTITLE_BYTES)
        .map_err(|error| api_failure("external_subtitle_download_failed", &error))?;
    runtime.ensure_generation(snapshot.generation)?;
    store_external_subtitle(&download, track, subtitle_url)
}

fn store_external_subtitle(
    download: &ExternalSubtitleDownload,
    track: &SubtitleTrack,
    source_url: &Url,
) -> Result<PreparedExternalSubtitle, LoadFailure> {
    let directory = jfn_paths::cache_dir().join(SUBTITLE_CACHE_DIRECTORY);
    store_external_subtitle_in(download, track, source_url, &directory)
}

fn store_external_subtitle_in(
    download: &ExternalSubtitleDownload,
    track: &SubtitleTrack,
    source_url: &Url,
    directory: &Path,
) -> Result<PreparedExternalSubtitle, LoadFailure> {
    let suffix =
        subtitle_suffix(track, source_url, download.content_type.as_deref()).ok_or_else(|| {
            LoadFailure::new(
                "unsupported_external_subtitle_format",
                "The selected external subtitle format is not supported",
            )
        })?;
    fs::create_dir_all(directory).map_err(|error| subtitle_storage_failure(&error))?;
    let mut file = tempfile::Builder::new()
        .prefix(SUBTITLE_FILE_PREFIX)
        .suffix(suffix)
        .tempfile_in(directory)
        .map_err(|error| subtitle_storage_failure(&error))?;
    file.write_all(&download.bytes)
        .and_then(|_| file.flush())
        .map_err(|error| subtitle_storage_failure(&error))?;
    let path = file.path().to_str().ok_or_else(|| {
        log_error("MediaStation external subtitle cache path is not valid UTF-8");
        LoadFailure::new(
            "external_subtitle_storage_failed",
            "The external subtitle could not be stored safely",
        )
    })?;
    let path = CString::new(path).map_err(|_| {
        log_error("MediaStation external subtitle cache path contains an invalid byte");
        LoadFailure::new(
            "external_subtitle_storage_failed",
            "The external subtitle could not be stored safely",
        )
    })?;
    Ok(PreparedExternalSubtitle {
        _file: file,
        path,
        byte_count: download.bytes.len(),
        redirect_count: download.redirect_count,
        target_host: download.target_host.clone(),
    })
}

fn subtitle_suffix(
    track: &SubtitleTrack,
    source_url: &Url,
    content_type: Option<&str>,
) -> Option<&'static str> {
    Path::new(source_url.path())
        .extension()
        .and_then(|extension| extension.to_str())
        .and_then(subtitle_suffix_from_value)
        .or_else(|| track.codec.as_deref().and_then(subtitle_suffix_from_value))
        .or_else(|| {
            content_type
                .and_then(|value| value.split(';').next())
                .and_then(subtitle_suffix_from_value)
        })
}

fn subtitle_suffix_from_value(value: &str) -> Option<&'static str> {
    match value.trim().to_ascii_lowercase().as_str() {
        "srt" | "subrip" | "text/subrip" | "application/x-subrip" | "mov_text" | "text" => {
            Some(".srt")
        }
        "ass" | "application/x-ass" => Some(".ass"),
        "ssa" | "application/x-ssa" => Some(".ssa"),
        "vtt" | "webvtt" | "text/vtt" => Some(".vtt"),
        "ttml" | "application/ttml+xml" => Some(".ttml"),
        "dfxp" | "application/ttaf+xml" => Some(".dfxp"),
        "sub" | "microdvd" | "dvdsub" | "vobsub" => Some(".sub"),
        "sup" | "pgs" | "pgssub" | "hdmv_pgs_subtitle" => Some(".sup"),
        "smi" | "sami" => Some(".smi"),
        "lrc" => Some(".lrc"),
        _ => None,
    }
}

fn subtitle_storage_failure(error: &std::io::Error) -> LoadFailure {
    log_error(&format!(
        "MediaStation external subtitle storage failed: kind={}",
        error.kind()
    ));
    LoadFailure::new(
        "external_subtitle_storage_failed",
        "The external subtitle could not be stored safely",
    )
}

fn session_changed() -> LoadFailure {
    LoadFailure::new(
        "session_changed",
        "The native MediaStation session changed before playback could start",
    )
}

fn api_failure(stage: &'static str, error: &ApiError) -> LoadFailure {
    // A CDN error or an expired signed stream URL must never trigger login.
    if stage == "playback_info_failed"
        && matches!(
            error,
            ApiError::HttpStatus {
                status_code: 401,
                ..
            }
        )
    {
        return session_unauthorized();
    }
    log_error(&format!(
        "MediaStation API stage failed: stage={stage} code={}",
        api_error_code(error)
    ));
    LoadFailure::new(stage, "A MediaStation server request failed")
}

fn api_error_code(error: &ApiError) -> &'static str {
    match error {
        ApiError::InvalidInput { .. } => "invalid_input",
        ApiError::UnsupportedScheme { .. } => "unsupported_scheme",
        ApiError::EmbeddedCredentials { .. } => "embedded_credentials",
        ApiError::InvalidEndpoint { .. } => "invalid_endpoint",
        ApiError::SystemProxyUnavailable => "system_proxy_unavailable",
        ApiError::Transport { .. } => "transport",
        ApiError::HttpStatus { .. } => "http_status",
        ApiError::InvalidJson { .. } => "invalid_json",
        ApiError::MissingField { .. } => "missing_field",
        ApiError::InvalidMediaUrl { .. } => "invalid_media_url",
        ApiError::RedirectLimitExceeded { .. } => "redirect_limit_exceeded",
        ApiError::RedirectMissingLocation { .. } => "redirect_missing_location",
        ApiError::RedirectLocationInvalid { .. } => "redirect_location_invalid",
        ApiError::RedirectSecurityDowngrade { .. } => "redirect_security_downgrade",
        ApiError::ResponseTooLarge { .. } => "response_too_large",
        ApiError::EmptyResponse { .. } => "empty_response",
        ApiError::EmptyPreferenceUpdate => "empty_preference_update",
        ApiError::InvalidServerContract { .. } => "invalid_server_contract",
        ApiError::UnsupportedProtocolExtension { .. } => "unsupported_protocol_extension",
    }
}

fn playback_session_failure(stage: &'static str, error: &PlaybackSessionError) -> LoadFailure {
    log_error(&format!(
        "MediaStation playback stage failed: stage={stage} code={}",
        playback_session_error_code(error)
    ));
    LoadFailure::new(stage, "The playback URL could not be resolved safely")
}

fn playback_session_error_code(error: &PlaybackSessionError) -> &'static str {
    match error {
        PlaybackSessionError::InvalidInput { .. } => "invalid_input",
        PlaybackSessionError::UnsupportedScheme { .. } => "unsupported_scheme",
        PlaybackSessionError::EmbeddedCredentials { .. } => "embedded_credentials",
        PlaybackSessionError::SourceOriginMismatch { .. } => "source_origin_mismatch",
        PlaybackSessionError::Transport { .. } => "transport",
        PlaybackSessionError::RedirectLimitExceeded { .. } => "redirect_limit_exceeded",
        PlaybackSessionError::RedirectMissingLocation { .. } => "redirect_missing_location",
        PlaybackSessionError::RedirectLocationInvalid { .. } => "redirect_location_invalid",
        PlaybackSessionError::RedirectSecurityDowngrade { .. } => "redirect_security_downgrade",
        PlaybackSessionError::UnexpectedStatus { .. } => "unexpected_status",
        PlaybackSessionError::RangeUnsupported { .. } => "range_unsupported",
        PlaybackSessionError::InvalidResponseHeader { .. } => "invalid_response_header",
    }
}

fn header_encoding_failure(error: HeaderEncodingError) -> LoadFailure {
    log_error(&format!("MediaStation playback headers rejected: {error}"));
    LoadFailure::new(
        "invalid_playback_headers",
        "The native player headers could not be encoded safely",
    )
}

fn log_mpv_error(error: &LoadError) {
    log_error(&format!("MediaStation native player load failed: {error}"));
}

fn dispatch_response(
    layer: &Arc<Inner>,
    request_id: &str,
    operation: &str,
    ok: bool,
    payload: Value,
) {
    if !post_renderer_message(
        Arc::clone(layer),
        "mediaStationResponse",
        vec![
            RendererValue::String(request_id.to_string()),
            RendererValue::String(operation.to_string()),
            RendererValue::Bool(ok),
            RendererValue::String(payload.to_string()),
        ],
    ) {
        log_error("MediaStation response could not be queued for the renderer");
    }
}

fn danmaku_style_payload(style: &DanmakuStyle) -> Value {
    json!({
        "fontSize": style.font_size,
        "opacity": style.opacity * 100.0,
        "scrollSeconds": style.scroll_seconds,
        "fixedSeconds": style.fixed_seconds,
        "displayArea": style.display_area * 100.0,
    })
}

fn danmaku_sync_active(snapshot: &SessionSnapshot) -> bool {
    DANMAKU_SYNC_ENABLED.load(Ordering::Relaxed)
        && snapshot
            .session
            .protocol_extensions()
            .supports_danmaku_associations()
}

fn local_danmaku_preference_path(
    root: &Path,
    session: &MediaStationSession,
    source: &PlaybackSource,
) -> std::path::PathBuf {
    let account = account_credential_id(&session.base_url, &session.user_id);
    let scope = json!([
        account,
        source
            .media_source_id
            .as_deref()
            .unwrap_or(&source.media_id)
    ]);
    let key = format!("{:x}", Sha256::digest(scope.to_string().as_bytes()));
    root.join("danmaku-associations")
        .join(format!("{key}.json"))
}

fn read_local_danmaku_preference(path: &Path) -> Result<Option<Value>, String> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("读取本机弹幕设置失败：{error}")),
    };
    if bytes.len() > 8192 {
        return Err("本机弹幕设置超过大小限制".to_string());
    }
    let saved: Value =
        serde_json::from_slice(&bytes).map_err(|error| format!("本机弹幕设置格式无效：{error}"))?;
    if saved["revision"]
        .as_str()
        .and_then(|revision| revision.parse::<u64>().ok())
        .is_none()
        || !saved["association"].is_object()
    {
        return Err("本机弹幕设置缺少节目关联或修订号".to_string());
    }
    Ok(Some(saved))
}

fn write_local_danmaku_preference(path: &Path, context: &Value) -> Result<(), String> {
    let saved = json!({ "association": context["association"], "revision": context["revision"] })
        .to_string();
    if saved.len() > 8192 {
        return Err("本机弹幕设置超过大小限制".to_string());
    }
    let directory = path.parent().ok_or("本机弹幕设置目录无效")?;
    fs::create_dir_all(directory).map_err(|error| format!("创建本机弹幕设置目录失败：{error}"))?;
    jfn_paths::write_atomic(path, saved.as_bytes())
        .map_err(|error| format!("保存本机弹幕设置失败：{error}"))
}

fn danmaku_playback_matches(
    state: &RuntimeState,
    snapshot: &SessionSnapshot,
    source: &PlaybackSource,
) -> bool {
    state.generation == snapshot.generation
        && state.active_report.as_ref().is_some_and(|active| {
            active.source.media_id == source.media_id
                && active.source.media_source_id == source.media_source_id
                && active.source.play_session_id == source.play_session_id
        })
}

fn dispatch_danmaku_context(source: &PlaybackSource, task: u64, context: &Value) {
    dispatch_danmaku_event(json!({ "kind": "context", "mediaId": source.media_id,
        "playSessionId": source.play_session_id, "taskId": task.to_string(), "association": context["association"],
        "revision": context["revision"], "target": context["target"], "persistence": context["persistence"], "notice": context["notice"] }));
}

fn dispatch_danmaku_loaded(source: &PlaybackSource, task: u64, payload: &Value) {
    dispatch_danmaku_event(json!({ "kind": "load", "mediaId": source.media_id,
        "playSessionId": source.play_session_id, "taskId": task.to_string(),
        "enabled": DANMAKU_ENABLED.load(Ordering::Relaxed), "style": danmaku_style_payload(&stored_danmaku_style()),
        "association": payload["association"], "comments": payload["comments"], "target": payload["target"],
        "persistence": payload["persistence"], "notice": payload["notice"],
        "total": payload["total"], "filtered": payload["filtered"], "skipped": payload["skipped"] }));
}

fn dispatch_danmaku_event(payload: Value) {
    let Some(layer) = crate::business_web::active_web_layer() else {
        return;
    };
    dispatch_response(&layer, "", OPERATION_DANMAKU_EVENT, true, payload);
}

pub(crate) fn log_error(message: &str) {
    jfn_logging::log(jfn_logging::CATEGORY_CEF, jfn_logging::LEVEL_ERROR, message);
}

fn log_warn(message: &str) {
    jfn_logging::log(jfn_logging::CATEGORY_CEF, jfn_logging::LEVEL_WARN, message);
}

fn log_info(message: &str) {
    jfn_logging::log(jfn_logging::CATEGORY_CEF, jfn_logging::LEVEL_INFO, message);
}

fn log_debug(message: &str) {
    jfn_logging::log(jfn_logging::CATEGORY_CEF, jfn_logging::LEVEL_DEBUG, message);
}

#[cfg(test)]
mod tests {
    use super::*;
    use jfn_mpv::api::jfn_mpv_load_file;
    use jfn_playback::{MediaMetadata, PlaybackSnapshot};
    use std::io::Read as _;
    use std::net::TcpListener;

    #[test]
    fn authentication_failure_distinguishes_unauthorized_and_forbidden() {
        for (status_code, expected_code) in [
            (401, "invalid_credentials"),
            (403, "authentication_forbidden"),
            (502, "http_status"),
        ] {
            let error = ApiError::HttpStatus {
                url: "https://private.example/Users/AuthenticateByName".to_string(),
                status_code,
                message: "sensitive server response".to_string(),
            };
            assert_eq!(
                authentication_failure(&error).payload(),
                json!({ "code": expected_code, "message": "MediaStation authentication failed" }),
            );
        }
        let error = ApiError::Transport {
            url: "https://private.example/Users/AuthenticateByName".to_string(),
            message: "sensitive transport detail".to_string(),
        };
        assert_eq!(
            authentication_failure(&error).payload(),
            json!({ "code": "authentication_transport_failed", "message": "MediaStation authentication failed" }),
        );
    }

    fn session(user_id: &str) -> MediaStationSession {
        session_at(
            Url::parse("https://media.example").expect("URL should parse"),
            user_id,
        )
    }

    fn session_at(base_url: Url, user_id: &str) -> MediaStationSession {
        MediaStationSession::new(
            base_url,
            user_id,
            "test-token",
            "MediaBrowser Client=\"MediaStation Windows\", Token=\"test-token\"",
        )
        .expect("session should be valid")
    }

    fn playback_source(base_url: &Url) -> PlaybackSource {
        PlaybackSource {
            media_id: "media-1".to_string(),
            url: base_url
                .join("/Videos/media-1/stream")
                .expect("media URL should resolve"),
            standard_emby_stream: false,
            server_credential_query_removed: false,
            container: Some("mkv".to_string()),
            bitrate: Some(10_000_000),
            media_source_id: Some("source-1".to_string()),
            play_session_id: Some("play-session-1".to_string()),
            default_audio_stream_index: None,
            default_subtitle_stream_index: None,
            video: None,
            subtitles: Vec::new(),
            audio_tracks: Vec::new(),
        }
    }

    #[test]
    fn local_danmaku_settings_persist_and_isolate_accounts_and_versions() {
        let root = tempfile::tempdir().expect("temporary settings directory");
        let base = Url::parse("https://media.example").expect("test URL");
        let session = session_at(base.clone(), "user-1");
        let source = playback_source(&base);
        let path = local_danmaku_preference_path(root.path(), &session, &source);
        assert!(
            read_local_danmaku_preference(&path)
                .expect("missing settings")
                .is_none()
        );
        let context = json!({ "association": { "source": "iqiyi", "episode_url": "https://www.iqiyi.com/v_test.html", "offset_seconds": -2.5 },
            "revision": "3", "target": { "title": "节目" }, "unrelated": "must not persist" });
        write_local_danmaku_preference(&path, &context).expect("save settings");
        let saved = read_local_danmaku_preference(&path)
            .expect("read settings")
            .expect("saved record");
        assert_eq!(saved["association"], context["association"]);
        assert_eq!(saved["revision"], "3");
        assert!(saved.get("target").is_none() && saved.get("unrelated").is_none());
        let other_account =
            local_danmaku_preference_path(root.path(), &session_at(base, "user-2"), &source);
        assert_ne!(path, other_account);
        let mut other_source = source;
        other_source.media_source_id = Some("another-version".to_string());
        assert_ne!(
            path,
            local_danmaku_preference_path(root.path(), &session, &other_source)
        );
        fs::write(&path, b"broken").expect("write damaged fixture");
        assert!(
            read_local_danmaku_preference(&path).is_err(),
            "damaged settings must remain an explicit error"
        );
        let blocked = root.path().join("not-a-directory");
        fs::write(&blocked, b"file").expect("write blocked directory fixture");
        assert!(write_local_danmaku_preference(&blocked.join("settings.json"), &context).is_err());
    }

    #[test]
    #[ignore = "requires ffmpeg, libmpv, and an isolated MPV_HOME configured with vo=null"]
    fn local_subtitle_is_ready_before_playback_on_load_and_reload() {
        use jfn_mpv::api::{
            WaitEvent, jfn_mpv_apply_pending_track_selection_and_play, wait_event_owned,
        };
        use jfn_mpv::boot::{
            DisplayBackend, JfnMpvBoot, jfn_mpv_handle_init, jfn_mpv_handle_terminate,
        };
        use jfn_mpv::{EndFileReason, Event, PropertyValue};

        assert!(
            std::env::var_os("MPV_HOME").is_some(),
            "isolate mpv configuration"
        );
        let fixture = tempfile::tempdir().expect("fixture directory should be created");
        fs::write(
            fixture.path().join("sync.srt"),
            "1\n00:00:00,000 --> 00:00:02,000\nSubtitle synchronization test\n",
        )
        .expect("fixture subtitle should be written");
        let output = std::process::Command::new("ffmpeg")
            .current_dir(fixture.path())
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=c=black:s=160x90:r=24:d=2",
                "-i",
                "sync.srt",
                "-map",
                "0:v",
                "-map",
                "1:s",
                "-map",
                "1:s",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-c:s",
                "srt",
                "-metadata:s:s:0",
                "language=eng",
                "-metadata:s:s:0",
                "title=English",
                "-metadata:s:s:1",
                "language=chi",
                "-metadata:s:s:1",
                "title=Chinese",
                "-disposition:s:0",
                "default",
                "-disposition:s:1",
                "0",
                "fixture.mkv",
            ])
            .output()
            .expect("ffmpeg should be available");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );

        struct MpvGuard;
        impl Drop for MpvGuard {
            fn drop(&mut self) {
                jfn_mpv_stop();
                jfn_mpv_handle_terminate();
            }
        }
        let boot = JfnMpvBoot {
            display_backend: DisplayBackend::Other as u8,
            hwdec: c"no".as_ptr(),
            user_agent: c"MediaStationSubtitleTest".as_ptr(),
            audio_passthrough: std::ptr::null(),
            audio_exclusive: false,
            audio_channels: std::ptr::null(),
            geometry: std::ptr::null(),
            force_window_position: false,
            window_maximized_at_boot: false,
            mpv_log_level: c"warn".as_ptr(),
            client_side_decorations: false,
        };
        let raw = unsafe { jfn_mpv_handle_init(&boot) };
        assert!(!raw.is_null(), "libmpv should initialize");
        let _mpv_guard = MpvGuard;
        assert_eq!(mpv_property_string(c"vo").as_deref(), Some("null"));
        const PAUSE_OBSERVER: u64 = 0x5355_4250;
        assert!(
            unsafe {
                jfn_mpv::sys::mpv_observe_property(
                    raw,
                    PAUSE_OBSERVER,
                    c"pause".as_ptr(),
                    jfn_mpv::sys::mpv_format::MPV_FORMAT_FLAG,
                )
            } >= 0
        );
        struct CacheGuard(std::path::PathBuf);
        impl Drop for CacheGuard {
            fn drop(&mut self) {
                jfn_paths::set_cache_dir_override(self.0.clone());
            }
        }
        let _cache_guard = CacheGuard(jfn_paths::cache_dir());
        jfn_paths::set_cache_dir_override(fixture.path().join("cache"));
        let runtime = MediaStationRuntime::new().expect("runtime should initialize");
        let session = session("user-1");
        let source = playback_source(&session.base_url);
        let snapshot = SessionSnapshot {
            generation: runtime.configure_session(session.clone()),
            session,
        };
        let path = CString::new(
            fixture
                .path()
                .join("fixture.mkv")
                .to_str()
                .expect("UTF-8 path"),
        )
        .expect("fixture path should contain no NUL");
        let options = JfnMpvLoadOptions {
            start_secs: 0.0,
            video_track: 1,
            audio_track: 0,
            sub_track: 0,
            external_audio_url: c"".as_ptr(),
            external_sub_url: c"".as_ptr(),
            http_header_fields: c"".as_ptr(),
            http_proxy: c"".as_ptr(),
            video_filter: c"".as_ptr(),
            hwdec: c"no".as_ptr(),
            vfg_display_sync: false,
            subtitle_style_override: false,
            subtitle_font_size: 0.0,
            subtitle_position: 100.0,
            defer_audio_to_mpv: false,
        };
        let mut preference = PlaybackTrackPreference {
            configured: false,
            subtitle_enabled: true,
            subtitle_track_key: None,
            audio_track_key: None,
        };
        for (case, expected_sid) in [
            ("automatic-Chinese", "2"),
            ("reload-English", "1"),
            ("reload-off", "no"),
        ] {
            activate_playback_report(
                &mut runtime.state.lock(),
                &snapshot,
                &source,
                &preference,
                PlaybackPreferencePersistence::SessionOnly,
                "media-1",
                0,
            );
            unsafe { jfn_mpv_load_file(path.as_ptr(), &options) }
                .expect("native load should queue");
            let deadline = Instant::now() + Duration::from_secs(10);
            let mut loaded_at = None;
            let mut preparation = Duration::ZERO;
            let mut playing = false;
            while Instant::now() < deadline && !playing {
                match wait_event_owned(0.1) {
                    WaitEvent::Event(Event::Hook { reply, name }) if name == "on_preloaded" => {
                        let prepared_at = Instant::now();
                        runtime
                            .prepare_loaded_subtitle()
                            .expect("subtitle should prepare locally");
                        jfn_mpv::api::jfn_mpv_prepare_pending_tracks()
                            .expect("startup tracks should prepare");
                        preparation = prepared_at.elapsed();
                        jfn_mpv::api::jfn_mpv_continue_preloaded(reply)
                            .expect("startup hook should continue");
                    }
                    WaitEvent::Event(Event::FileLoaded) => {
                        assert_eq!(mpv_property_string(c"pause").as_deref(), Some("yes"));
                        loaded_at = Some(Instant::now());
                        jfn_mpv_apply_pending_track_selection_and_play()
                            .expect("prepared playback should start");
                    }
                    WaitEvent::Event(Event::PropertyChange {
                        id: PAUSE_OBSERVER,
                        value: PropertyValue::Flag(false),
                        ..
                    }) if loaded_at.is_some() => {
                        assert_eq!(
                            mpv_property_string(c"sid").as_deref(),
                            Some(expected_sid),
                            "{case}"
                        );
                        println!(
                            "LOCAL_SUBTITLE_READY case={case} preparation_us={} loaded_to_playback_ms={}",
                            preparation.as_micros(),
                            loaded_at.expect("load time recorded").elapsed().as_millis()
                        );
                        playing = true;
                    }
                    WaitEvent::Event(Event::EndFile(EndFileReason::Error(error))) => {
                        panic!("local playback failed: {error}");
                    }
                    _ => {}
                }
            }
            assert!(playing, "{case} should start with the intended subtitle");
            if case == "automatic-Chinese" {
                let catalog =
                    current_runtime_track_catalog(&source).expect("local tracks should load");
                preference.configured = true;
                preference.subtitle_track_key = Some(catalog.subtitles[0].key.clone());
            } else {
                preference.subtitle_enabled = false;
            }
        }
    }

    fn playback_session(base_url: Url, delivery_mode: DeliveryMode) -> PlaybackSession {
        let mut request_headers = jfn_mediastation::HeaderMap::default();
        request_headers.insert("user-agent", "MediaStationWindows/test");
        PlaybackSession {
            user_id: "user-1".to_string(),
            media_id: "media-1".to_string(),
            source_url: base_url.clone(),
            resolved_url: base_url,
            initial_head: Arc::from([]),
            request_headers,
            content_length: Some(42),
            content_version: None,
            expires_at_epoch_ms: u64::MAX,
            metrics: jfn_mediastation::PlaybackSessionMetrics {
                redirect_count: 0,
                resolve_ms: 0,
                status_code: 206,
                target_host: "media.example".to_string(),
                delivery_mode,
                accepts_ranges: true,
                expiry_source: SessionExpirySource::DefaultTtl,
                reused: false,
            },
        }
    }

    #[test]
    fn retained_http_transport_uses_resolver_auth_policy_on_real_loopback_requests() {
        fn serve(listener: TcpListener, response: String) -> thread::JoinHandle<String> {
            thread::spawn(move || {
                let (mut socket, _) = listener.accept().expect("loopback request");
                socket
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .expect("read timeout");
                let mut bytes = Vec::new();
                let mut buffer = [0_u8; 1024];
                while !bytes.windows(4).any(|part| part == b"\r\n\r\n") {
                    let count = socket.read(&mut buffer).expect("read headers");
                    assert_ne!(count, 0);
                    bytes.extend_from_slice(&buffer[..count]);
                }
                socket
                    .write_all(response.as_bytes())
                    .expect("write response");
                String::from_utf8(bytes).expect("HTTP headers")
            })
        }
        for redirect in [false, true] {
            let origin = TcpListener::bind("127.0.0.1:0").expect("origin listener");
            let url = Url::parse(&format!(
                "http://{}/stream",
                origin.local_addr().expect("origin address")
            ))
            .expect("origin URL");
            let media_response = "HTTP/1.1 206 Partial Content\r\nContent-Length: 6\r\nContent-Range: bytes 0-5/6\r\nConnection: close\r\n\r\nabcdef";
            let (origin_response, cdn_server) = if redirect {
                let cdn = TcpListener::bind("127.0.0.1:0").expect("CDN listener");
                (
                    format!(
                        "HTTP/1.1 302 Found\r\nLocation: http://{}/media\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        cdn.local_addr().expect("CDN address")
                    ),
                    Some(serve(cdn, media_response.to_string())),
                )
            } else {
                (media_response.to_string(), None)
            };
            let origin_server = serve(origin, origin_response);
            let input = jfn_mediastation::ResolveInput {
                user_id: "test-user".to_string(),
                media_id: "test-media".to_string(),
                source_url: url.clone(),
                server_base_url: url,
                user_agent: "test-UA".to_string(),
                proxy_mode: MediaStationProxyMode::Direct,
                auth: jfn_mediastation::ServerAuth::new("test-token", "test-auth")
                    .expect("test auth"),
            };
            let preparation = jfn_mpv::stream_cb::HttpStreamPreparation::new(
                input.source_url.as_str(),
                &input.user_agent,
                native_stream_proxy(input.proxy_mode),
            )
            .expect("media transport");
            let playback = PlaybackSessionResolver::new(UreqTransport::new())
                .resolve_open_stream(&input, &NativeHttpTransport(&preparation))
                .expect("resolve full stream");
            let prepared = preparation.finish().expect("retained response");
            assert!(prepared.uri().starts_with("mediastation-http://"));
            assert_eq!(playback.content_length, Some(6));
            assert_eq!(playback.metrics.redirect_count, usize::from(redirect));
            let request = origin_server
                .join()
                .expect("origin thread")
                .to_ascii_lowercase();
            assert!(request.contains("x-emby-token: test-token\r\n"));
            assert!(request.contains("x-emby-authorization: test-auth\r\n"));
            assert!(request.contains("range: bytes=0-\r\n"));
            assert!(request.contains("user-agent: test-ua\r\n"));
            if let Some(server) = cdn_server {
                let request = server.join().expect("CDN thread").to_ascii_lowercase();
                assert!(!request.contains("x-emby-"));
                assert!(!request.contains("test-token"));
                assert!(request.contains("user-agent: test-ua\r\n"));
                assert!(request.contains("range: bytes=0-\r\n"));
            }
        }
    }

    #[test]
    fn direct_stream_url_uses_native_protocol() {
        let url =
            Url::parse("https://cdn.example/video.mkv?sig=redacted").expect("URL should parse");
        let playback = playback_session(url, DeliveryMode::DirectCdn);

        let native_url = native_playback_url(&playback, MediaStationProxyMode::Direct);
        assert_eq!(
            native_url.rsplit_once('|').map(|(prefix, _)| prefix),
            Some(
                "mediastation://https://cdn.example/video.mkv?sig=redacted|MediaStationWindows/test|42|direct"
            )
        );
        assert!(jfn_mpv::stream_cb::session_id(&native_url).is_some());
    }

    #[test]
    fn same_origin_direct_stream_url_uses_native_protocol() {
        let url =
            Url::parse("https://media.example/Videos/media-1/stream").expect("URL should parse");
        let playback = playback_session(url, DeliveryMode::Server);

        assert!(
            native_playback_url(&playback, MediaStationProxyMode::Direct)
                .starts_with("mediastation://")
        );
    }

    #[test]
    fn proxied_direct_stream_url_carries_system_mode() {
        let url = Url::parse("https://cdn.example/video.mkv").expect("URL should parse");
        let playback = playback_session(url, DeliveryMode::DirectCdn);

        let native_url = native_playback_url(&playback, MediaStationProxyMode::System);
        assert_eq!(native_url.split('|').nth(3), Some("system"));
        assert!(jfn_mpv::stream_cb::session_id(&native_url).is_some());
    }

    fn playback_event(kind: PlaybackEventKind, position_ms: u64) -> PlaybackEvent {
        PlaybackEvent {
            kind,
            item_id: String::new(),
            flag: false,
            error_message: String::new(),
            stream_failure: None,
            snapshot: PlaybackSnapshot {
                position_us: i64::try_from(position_ms.saturating_mul(1000)).unwrap_or(i64::MAX),
                ..Default::default()
            },
            metadata: MediaMetadata::default(),
            artwork_uri: String::new(),
            can_go_next: false,
            can_go_prev: false,
        }
    }

    fn saved_login_fixture(base_url: Url) -> StoredSession {
        StoredSession::new_with_profile(
            base_url.join("emby").expect("base path"),
            "user-1",
            "Display Name",
            "old-token",
            MediaStationConnectionProfile::emby(MediaStationClientProfile::SenPlayer),
        )
        .expect("account")
        .with_login("login-name", "password-fixture")
        .expect("login")
    }

    const NEW_LOGIN: &str =
        r#"{"User":{"Id":"user-1","Name":"Display Name"},"AccessToken":"fresh-token"}"#;

    #[test]
    fn saved_account_renews_once_and_validates_before_replacing_the_token() {
        let api = MediaStationApiClient::new("test".to_string()).expect("API");
        let (url, server) = response_server(vec![(401, "{}"), (200, NEW_LOGIN), (200, "{}")]);
        let old = saved_login_fixture(url);
        let (stored, session) = connect_saved_account(&api, &old).expect("renewed");
        assert_eq!(stored.account_id(), old.account_id());
        assert_eq!(stored.login_secret(), old.login_secret());
        assert_eq!(session.access_token_secret(), "fresh-token");
        assert_eq!(stored.access_token_secret(), session.access_token_secret());
        let requests = server.join().expect("server");
        let expected = emby_device_id(
            &old.base_url,
            jfn_config::instance_id().expect("installation"),
        );
        for request in &requests {
            assert!(request.contains(&format!("DeviceId=\"{expected}\"")));
            assert!(!request.contains("DeviceId=\"mediastation-windows\""));
        }
        assert!(requests[0].starts_with("GET /emby/System/Info "));
        assert!(requests[0].contains("old-token"));
        assert!(requests[1].starts_with("POST /emby/Users/AuthenticateByName "));
        assert!(requests[1].contains("SenPlayer"));
        assert!(!requests[1].contains("old-token"));
        let body: Value = serde_json::from_str(requests[1].split_once("\r\n\r\n").expect("body").1)
            .expect("JSON");
        assert_eq!(
            body,
            json!({"Username":"login-name", "Pw":"password-fixture"})
        );
        assert!(requests[2].starts_with("GET /emby/System/Info "));
        assert!(requests[2].contains("fresh-token"));
        assert!(!requests[2].contains("password-fixture"));
    }

    #[test]
    fn saved_account_never_submits_a_password_without_401() {
        let api = MediaStationApiClient::new("test".to_string()).expect("API");
        for status in [200, 302, 403, 429, 502] {
            let (url, server) = response_server(vec![(status, "{}")]);
            let old = saved_login_fixture(url);
            let result = connect_saved_account(&api, &old);
            if status == 200 {
                assert_eq!(result.expect("valid token").0, old);
            } else {
                let failure = result.expect_err("HTTP status");
                assert_eq!(failure.code, "server_capabilities_http_error");
                assert!(failure.message.contains(&status.to_string()));
            }
            let requests = server.join().expect("server");
            assert!(!requests[0].contains("password-fixture"));
        }
    }

    #[test]
    fn saved_account_requires_manual_login_for_old_credentials_and_rejects_wrong_users() {
        let api = MediaStationApiClient::new("test".to_string()).expect("API");
        let denied = (401, "{}");
        let other = (
            200,
            r#"{"User":{"Id":"user-2","Name":"Other"},"AccessToken":"other-token"}"#,
        );
        for (responses, code) in [
            (vec![denied], "saved_login_required"),
            (vec![denied, denied], "saved_login_invalid"),
            (vec![denied, other], "account_identity_changed"),
            (
                vec![denied, (200, NEW_LOGIN), denied],
                "session_unauthorized",
            ),
        ] {
            let (url, server) = response_server(responses);
            let mut stored = saved_login_fixture(url);
            if code == "saved_login_required" {
                stored = stored.session_only();
            }
            let failure = connect_saved_account(&api, &stored).expect_err("login rejected");
            assert_eq!(failure.code, code);
            assert_eq!(stored.access_token_secret(), "old-token");
            assert!(!failure.payload().to_string().contains("password-fixture"));
            assert!(
                server
                    .join()
                    .expect("server")
                    .iter()
                    .filter(|r| r.starts_with("POST "))
                    .count()
                    <= 1
            );
        }
    }

    #[test]
    fn concurrent_unauthorized_requests_reuse_the_new_token_without_switching_accounts() {
        let runtime = MediaStationRuntime::new().expect("runtime");
        let old = session("user-1");
        let generation = runtime.configure_session_profile(old.clone(), "User".to_string(), true);
        let original = SessionSnapshot {
            session: old,
            generation,
        };
        let renewed = MediaStationSession::new(
            original.session.base_url.clone(),
            "user-1",
            "renewed",
            "MediaBrowser Token=\"renewed\"",
        )
        .expect("session");
        runtime.state.lock().session = Some(renewed);
        let calls = std::cell::Cell::new(0);
        let result = runtime.with_session_retry(&original, |snapshot| {
            calls.set(calls.get() + 1);
            if snapshot.session.access_token_secret() == "test-token" {
                return Err(session_unauthorized());
            }
            Ok(snapshot.session.access_token_secret().to_string())
        });
        assert_eq!(result.expect("retry"), "renewed");
        assert_eq!(calls.get(), 2);
        runtime.clear_session();
        let error = runtime
            .with_session_retry(&original, |_| Err::<(), _>(session_unauthorized()))
            .expect_err("stale");
        assert_eq!(error.code, "session_changed");
    }

    fn report_server(request_count: usize) -> (Url, thread::JoinHandle<Vec<String>>) {
        response_server(vec![(204, ""); request_count])
    }

    fn response_server(
        responses: Vec<(u16, &'static str)>,
    ) -> (Url, thread::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("listener should bind");
        let address = listener.local_addr().expect("address should resolve");
        let server = thread::spawn(move || {
            let mut requests = Vec::new();
            for (status, body) in responses {
                let (mut stream, _) = listener.accept().expect("request should arrive");
                let mut request = Vec::new();
                let mut buffer = [0_u8; 4096];
                loop {
                    let read = stream
                        .read(&mut buffer)
                        .expect("request should be readable");
                    if read == 0 {
                        break;
                    }
                    request.extend_from_slice(&buffer[..read]);
                    let Some(header_end) = request
                        .windows(4)
                        .position(|window| window == b"\r\n\r\n")
                        .map(|position| position + 4)
                    else {
                        continue;
                    };
                    let content_length = String::from_utf8_lossy(&request[..header_end])
                        .lines()
                        .find_map(|line| {
                            line.strip_prefix("content-length: ")
                                .or_else(|| line.strip_prefix("Content-Length: "))
                        })
                        .and_then(|value| value.trim().parse::<usize>().ok())
                        .unwrap_or(0);
                    if request.len() >= header_end + content_length {
                        break;
                    }
                }
                requests.push(String::from_utf8(request).expect("request should be UTF-8"));
                stream
                    .write_all(
                        format!("HTTP/1.1 {status} Test\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes(),
                    )
                    .expect("response should be writable");
            }
            requests
        });
        (
            Url::parse(&format!("http://{address}")).expect("URL should parse"),
            server,
        )
    }

    fn external_subtitle_track(url: Url, codec: &str) -> SubtitleTrack {
        SubtitleTrack {
            key: "stream:2".to_string(),
            stream_index: Some(2),
            url: Some(url),
            codec: Some(codec.to_string()),
            language: Some("zh-CN".to_string()),
            label: Some("Chinese".to_string()),
            is_default: true,
            is_forced: false,
            is_external: true,
        }
    }

    #[test]
    fn session_generation_invalidates_work_and_limits_loads() {
        let runtime = Arc::new(MediaStationRuntime::new().expect("runtime should initialize"));
        let first_session = session("user-1");
        let generation = runtime.configure_session(first_session.clone());
        assert_eq!(generation, 1);
        assert_eq!(runtime.configure_session(first_session), generation);

        let (_, guard) = runtime
            .begin_request("request-1")
            .expect("first request should start");
        let error = match runtime.begin_request("request-2") {
            Err(error) => error,
            Ok(_) => panic!("only one request may resolve at a time"),
        };
        assert_eq!(error.code, "load_request_in_progress");

        let next_generation = runtime.configure_session(session("user-2"));
        assert_ne!(generation, next_generation);
        let error = runtime
            .ensure_generation(generation)
            .expect_err("old work must be invalidated after a session switch");
        assert_eq!(error.code, "session_changed");

        drop(guard);
        runtime
            .begin_request("request-2")
            .expect("request slot should be released after completion");
    }

    #[test]
    fn authentication_requests_are_bounded_independently_from_loads() {
        let runtime = Arc::new(MediaStationRuntime::new().expect("runtime should initialize"));
        runtime.configure_session(session("user-1"));
        let (_, load_guard) = runtime
            .begin_request("load-1")
            .expect("load request should start");
        let auth_guard = runtime
            .begin_auth_request("auth-1")
            .expect("authentication should start alongside a load");

        let error = match runtime.begin_auth_request("auth-2") {
            Err(error) => error,
            Ok(_) => panic!("only one authentication request may be active"),
        };
        assert_eq!(error.code, "authentication_in_progress");

        drop(auth_guard);
        runtime
            .begin_auth_request("auth-2")
            .expect("authentication slot should be released");
        drop(load_guard);
    }

    #[test]
    fn playback_interpolation_mode_accepts_only_explicit_session_values() {
        assert_eq!(
            parse_load_interpolation_mode_value("off").expect("off should be valid"),
            InterpolationMode::Off
        );
        assert_eq!(
            parse_load_interpolation_mode_value("2x").expect("2x should be valid"),
            InterpolationMode::X2
        );
        for stale_or_invalid in ["auto", "60", "", "on"] {
            let error = parse_load_interpolation_mode_value(stale_or_invalid)
                .expect_err("only the playback control's explicit values are accepted");
            assert_eq!(error.code, "frame_interpolation_mode_invalid");
        }
    }

    #[test]
    fn enhancement_plans_dynamic_hdr_without_discarding_its_metadata() {
        for (range, transfer) in [
            ("HDR10", "smpte2084"),
            ("HDR", "pq"),
            ("", "pq"),
            ("hdr10", ""),
            ("HLG", ""),
            ("HLG", "arib-std-b67"),
            ("", "hlg"),
            ("HDR", "arib-std-b67"),
        ] {
            assert!(enhancement_color_mode(range, transfer, false));
        }
        for (range, transfer) in [("SDR", "bt709"), ("", "")] {
            assert!(!enhancement_color_mode(range, transfer, false));
        }
        for (range, transfer, dolby) in [
            ("HDR10+", "pq", false),
            ("HDR10Plus", "pq", false),
            ("Dolby Vision", "pq", false),
            ("DV", "", false),
            ("DoVi", "", false),
            ("HDR10", "pq", true),
        ] {
            assert!(enhancement_color_mode(range, transfer, dolby));
        }
    }

    #[test]
    fn runtime_metadata_is_scoped_to_the_active_media() {
        let metadata = RuntimeMediaMetadata::default();
        assert!(runtime_metadata_for_media(Some("media-1"), "media-1", Some(&metadata)).is_some());
        assert!(runtime_metadata_for_media(Some("media-1"), "media-2", Some(&metadata)).is_none());
        assert!(runtime_metadata_for_media(None, "media-1", Some(&metadata)).is_none());
        assert!(runtime_metadata_for_media(Some("media-1"), "media-1", None).is_none());
    }

    #[test]
    fn interpolation_source_fps_prefers_valid_runtime_container_metadata() {
        assert_eq!(
            select_interpolation_source_fps(Some(0.0), Some(23.976)),
            (23.976, "mpv_container")
        );
        assert_eq!(
            select_interpolation_source_fps(Some(24.0), None),
            (24.0, "playback_info")
        );
        assert_eq!(
            select_interpolation_source_fps(Some(24.0), Some(0.0)),
            (24.0, "playback_info")
        );
    }

    #[test]
    fn interpolation_metadata_fills_missing_server_fields_from_active_runtime() {
        let server = VideoStream {
            dynamic_range: None,
            range_type: None,
            codec: Some("hevc".to_string()),
            profile: None,
            level: None,
            width: None,
            height: None,
            frame_rate: Some(0.0),
            color_space: None,
            color_transfer: None,
            color_range: None,
            bit_depth: None,
            max_content_light_level: None,
            max_frame_average_light_level: None,
            dolby_vision_profile: None,
            dolby_vision_level: None,
            dolby_vision_base_layer_present: None,
            dolby_vision_compatibility_id: None,
        };
        let runtime = VideoStream {
            dynamic_range: Some("HDR10".to_string()),
            range_type: Some("HDR".to_string()),
            codec: Some("hevc".to_string()),
            profile: Some("Main 10".to_string()),
            level: None,
            width: Some(3840),
            height: Some(2160),
            frame_rate: Some(25.0),
            color_space: Some("bt.2020-ncl".to_string()),
            color_transfer: Some("pq".to_string()),
            color_range: Some("limited".to_string()),
            bit_depth: Some(10),
            max_content_light_level: None,
            max_frame_average_light_level: None,
            dolby_vision_profile: None,
            dolby_vision_level: None,
            dolby_vision_base_layer_present: None,
            dolby_vision_compatibility_id: None,
        };

        let inputs = interpolation_video_inputs(&server, Some(&runtime));

        assert_eq!(inputs.width, 3840);
        assert_eq!(inputs.height, 2160);
        assert_eq!(inputs.source_fps, 25.0);
        assert_eq!(inputs.source_fps_origin, "mpv_container");
        assert_eq!(inputs.dynamic_range.as_deref(), Some("HDR10"));
        assert_eq!(inputs.color_space.as_deref(), Some("bt.2020-ncl"));
        assert_eq!(inputs.color_transfer.as_deref(), Some("pq"));
        assert_eq!(inputs.color_range.as_deref(), Some("limited"));
    }

    #[test]
    fn subtitle_style_accepts_only_supported_mpv_positions() {
        assert!(mediastation_subtitle_style_supported(24.0, 70.0));
        assert!(mediastation_subtitle_style_supported(36.0, 92.0));
        assert!(mediastation_subtitle_style_supported(64.0, 100.0));
        assert!(!mediastation_subtitle_style_supported(23.0, 92.0));
        assert!(!mediastation_subtitle_style_supported(36.0, 69.0));
        assert!(!mediastation_subtitle_style_supported(36.0, 101.0));
        assert!(!mediastation_subtitle_style_supported(f64::NAN, 92.0));
    }

    #[test]
    fn danmaku_style_accepts_only_supported_ranges() {
        assert!(mediastation_danmaku_style_supported(
            25.0, 80.0, 12.0, 4.0, 80.0
        ));
        assert!(mediastation_danmaku_style_supported(
            20.0, 35.0, 6.0, 3.0, 30.0
        ));
        assert!(mediastation_danmaku_style_supported(
            40.0, 100.0, 20.0, 8.0, 100.0
        ));
        assert!(!mediastation_danmaku_style_supported(
            19.0, 80.0, 12.0, 4.0, 80.0
        ));
        assert!(!mediastation_danmaku_style_supported(
            25.0, 34.0, 12.0, 4.0, 80.0
        ));
        assert!(!mediastation_danmaku_style_supported(
            25.0, 80.0, 5.0, 4.0, 80.0
        ));
        assert!(!mediastation_danmaku_style_supported(
            25.0, 80.0, 12.0, 9.0, 80.0
        ));
        assert!(!mediastation_danmaku_style_supported(
            25.0, 80.0, 12.0, 4.0, 29.0
        ));
        assert!(!mediastation_danmaku_style_supported(
            f64::NAN,
            80.0,
            12.0,
            4.0,
            80.0
        ));
    }

    #[test]
    fn danmaku_style_payload_uses_the_web_compositor_contract() {
        let style = DanmakuStyle {
            font_size: 25.0,
            opacity: 0.8,
            scroll_seconds: 12.0,
            fixed_seconds: 4.0,
            display_area: 0.8,
            ..DanmakuStyle::default()
        };
        assert_eq!(
            danmaku_style_payload(&style),
            json!({
                "fontSize": 25.0,
                "opacity": 80.0,
                "scrollSeconds": 12.0,
                "fixedSeconds": 4.0,
                "displayArea": 80.0,
            })
        );
    }

    #[test]
    fn playback_interpolation_model_accepts_only_bundled_models() {
        assert_eq!(
            parse_interpolation_model_value("rife-v4.26").expect("v4.26 should be valid"),
            InterpolationModel::RifeV426
        );
        assert_eq!(
            parse_interpolation_model_value("rife-v4.25-lite").expect("v4.25 Lite should be valid"),
            InterpolationModel::RifeV425Lite
        );
        assert_eq!(
            parse_interpolation_model_value("rife-v4.26-scale0.5")
                .expect("v4.26 scale=0.5 should be valid"),
            InterpolationModel::RifeV426Scale05
        );
        for invalid in ["", "auto", "rife-v4.26-heavy"] {
            let error = parse_interpolation_model_value(invalid)
                .expect_err("unbundled models must be rejected");
            assert_eq!(error.code, "frame_interpolation_model_invalid");
        }
    }

    #[test]
    fn stale_authentication_cannot_reconfigure_a_cleared_session() {
        let runtime = Arc::new(MediaStationRuntime::new().expect("runtime should initialize"));
        runtime.configure_session(session("user-1"));
        let guard = runtime
            .begin_auth_request("auth-1")
            .expect("authentication should start");
        runtime.clear_session();
        let replacement = session("user-2");
        let stored = StoredSession::new(
            replacement.base_url.clone(),
            replacement.user_id.clone(),
            "Replacement User",
            replacement.access_token_secret(),
        )
        .expect("stored session should be valid");

        let error = runtime
            .commit_persisted_session(guard.generation, replacement, &stored, None)
            .expect_err("stale authentication must not commit");

        assert_eq!(error.code, "session_changed");
        assert_eq!(runtime.session_status_payload()["configured"], false);
    }

    #[test]
    fn session_status_contains_only_non_sensitive_account_fields() {
        let runtime = MediaStationRuntime::new().expect("runtime should initialize");
        runtime.configure_session_profile(session("user-1"), "Test User".to_string(), true);

        let payload = runtime.session_status_payload();
        let text = payload.to_string();

        assert_eq!(payload["configured"], true);
        assert_eq!(payload["persisted"], true);
        assert_eq!(
            payload["accountId"],
            account_credential_id(&session("user-1").base_url, "user-1")
        );
        assert_eq!(
            payload["serverId"],
            server_id_from_base_url(&session("user-1").base_url)
        );
        assert_eq!(payload["userId"], "user-1");
        assert_eq!(payload["userName"], "Test User");
        assert!(payload.get("serverType").is_none());
        assert_eq!(payload["clientProfile"], "mediastation_windows");
        assert_eq!(payload["proxyMode"], "direct");
        assert!(!text.contains("test-token"));
        assert!(!text.to_ascii_lowercase().contains("authorization"));
    }

    #[test]
    fn saved_accounts_payload_groups_users_by_server_without_secrets() {
        let stored = StoredSession::new(
            Url::parse("https://media.example/base").expect("URL should parse"),
            "saved-user",
            "Saved User",
            "saved-account-secret",
        )
        .expect("stored session should be valid")
        .with_login("private-login", "private-password")
        .expect("login");
        let second = StoredSession::new(
            Url::parse("https://other.example/emby").expect("URL should parse"),
            "second-user",
            "Second User",
            "second-account-secret",
        )
        .expect("second stored session should be valid");
        let account_id = stored.account_id();
        let second_id = second.account_id();
        let payload = saved_accounts_payload(&[
            SavedAccount {
                account_id: account_id.clone(),
                session: stored,
            },
            SavedAccount {
                account_id: second_id.clone(),
                session: second,
            },
        ])
        .expect("consistent server groups should encode");
        let servers = payload["servers"]
            .as_array()
            .expect("server groups should be an array");
        assert_eq!(servers.len(), 2);
        let server = servers
            .iter()
            .find(|server| server["baseUrl"] == "https://media.example/base")
            .expect("media server group should be present");
        let account = server["users"][0]
            .as_object()
            .expect("account payload should be an object");
        let text = payload.to_string();

        assert_eq!(
            server["serverId"],
            server_id_from_base_url(&Url::parse("https://media.example/base").unwrap())
        );
        assert_eq!(account.len(), 3);
        assert_eq!(account["accountId"], account_id);
        assert_eq!(account["userId"], "saved-user");
        assert_eq!(account["userName"], "Saved User");
        assert_eq!(account["accountId"], account_id);
        assert_ne!(account["accountId"], second_id);
        assert!(server.get("serverType").is_none());
        assert_eq!(server["clientProfile"], "mediastation_windows");
        assert!(server.get("proxyMode").is_none());
        assert!(!text.contains("saved-account-secret"));
        assert!(!text.contains("private-login"));
        assert!(!text.contains("private-password"));
        assert!(!text.contains("second-account-secret"));
        assert!(!text.to_ascii_lowercase().contains("token"));
        assert!(!text.to_ascii_lowercase().contains("authorization"));
    }

    #[test]
    fn saved_accounts_reject_mixed_profiles_for_one_server() {
        let base_url = Url::parse("https://media.example/base").expect("URL should parse");
        let default = StoredSession::new_with_profile(
            base_url.clone(),
            "default-user",
            "Default User",
            "default-secret",
            MediaStationConnectionProfile::default_emby(),
        )
        .expect("default session should be valid");
        let senplayer = StoredSession::new_with_profile(
            base_url,
            "senplayer-user",
            "SenPlayer User",
            "senplayer-secret",
            MediaStationConnectionProfile::emby(MediaStationClientProfile::SenPlayer),
        )
        .expect("SenPlayer session should be valid");

        let error = saved_accounts_payload(&[
            SavedAccount {
                account_id: default.account_id(),
                session: default,
            },
            SavedAccount {
                account_id: senplayer.account_id(),
                session: senplayer,
            },
        ])
        .expect_err("one server cannot expose mixed connection profiles");

        assert_eq!(error.code, "server_connection_mismatch");
    }

    #[test]
    fn saved_server_identity_check_ignores_global_proxy_mode() {
        let base_url = Url::parse("https://media.example/base").expect("URL should parse");
        let stored = StoredSession::new_with_profile(
            base_url.clone(),
            "saved-user",
            "Saved User",
            "saved-secret",
            MediaStationConnectionProfile::default_emby(),
        )
        .expect("stored session should be valid");
        let accounts = [SavedAccount {
            account_id: stored.account_id(),
            session: stored,
        }];

        assert!(!saved_server_client_profile_conflicts(
            &accounts,
            &base_url,
            MediaStationClientProfile::MediaStationWindows,
        ));
        assert!(saved_server_client_profile_conflicts(
            &accounts,
            &base_url,
            MediaStationClientProfile::SenPlayer,
        ));
    }

    #[test]
    fn expired_recommendations_remain_readable_during_network_refresh() {
        let root = tempfile::tempdir().expect("cache directory should be created");
        let mut runtime = MediaStationRuntime::new().expect("runtime should initialize");
        runtime.recommendation_cache =
            Mutex::new(HomeRecommendationCache::new(root.path().to_path_buf()));
        let runtime = Arc::new(runtime);
        runtime.configure_session(session("user-1"));
        let (snapshot, _request_guard) = runtime
            .begin_catalog_request("cached-recommendations")
            .unwrap();
        let saved_at_ms = unix_time_ms() - HOME_RECOMMENDATION_TTL_MS - 1;
        runtime
            .recommendation_cache
            .lock()
            .store(
                &snapshot.session,
                &json!({"items": [{"id": "cached-banner"}]}),
                saved_at_ms,
            )
            .unwrap();

        // A slow request may hold this lock. Display reads must never acquire it.
        let _refresh_guard = runtime.recommendation_refresh.lock();
        let payload = execute_catalog_request(
            &runtime,
            &snapshot,
            &CatalogRequest {
                request_id: "cached-recommendations".to_string(),
                operation: CatalogOperation::Recommendations,
                params: json!({}),
            },
        )
        .unwrap();
        assert_eq!(payload["items"][0]["id"], "cached-banner");
        assert_eq!(payload["cache"]["status"], "stale");
        assert_eq!(payload["cache"]["savedAtMs"], saved_at_ms);
        assert!(
            cached_recommendations(&runtime, &snapshot, false)
                .unwrap()
                .is_none()
        );
        runtime.configure_session(session("user-2"));
        assert!(cached_recommendations(&runtime, &snapshot, true).is_err());
    }

    #[test]
    fn catalog_and_image_requests_enforce_bounded_concurrency() {
        let runtime = Arc::new(MediaStationRuntime::new().expect("runtime should initialize"));
        runtime.configure_session(session("user-1"));

        let mut catalog_guards = Vec::new();
        for index in 0..MAX_ACTIVE_CATALOG_REQUESTS {
            let (_, guard) = runtime
                .begin_catalog_request(&format!("catalog-{index}"))
                .expect("catalog request inside limit should start");
            catalog_guards.push(guard);
        }
        let catalog_error = runtime
            .begin_catalog_request("catalog-over-limit")
            .err()
            .expect("catalog request above limit should fail");
        assert_eq!(catalog_error.code, "catalog_request_limit");
        catalog_guards.pop();
        runtime
            .begin_catalog_request("catalog-after-drop")
            .expect("dropping a catalog guard should release capacity");

        let mut image_guards = Vec::new();
        for index in 0..MAX_ACTIVE_IMAGE_REQUESTS {
            let (_, guard) = runtime
                .begin_image_request(&format!("image-{index}"))
                .expect("image request inside limit should start");
            image_guards.push(guard);
        }
        let image_error = runtime
            .begin_image_request("image-over-limit")
            .err()
            .expect("image request above limit should fail");
        assert_eq!(image_error.code, "image_request_limit");
        image_guards.pop();
        runtime
            .begin_image_request("image-after-drop")
            .expect("dropping an image guard should release capacity");
    }

    #[test]
    fn image_request_accepts_logo_and_rejects_unsupported_type_and_width() {
        let (_, logo, width) = parse_image_descriptor(
            r#"{"key":"item:logo:tag","itemId":"item","type":"logo","tag":"tag"}"#,
            360,
        )
        .expect("logo image type should be accepted");
        assert_eq!(logo.image_type, MediaImageType::Logo);
        assert_eq!(width, 360);

        let type_error = parse_image_descriptor(
            r#"{"key":"item:banner:tag","itemId":"item","type":"banner","tag":"tag"}"#,
            360,
        )
        .expect_err("unsupported image type should fail");
        assert_eq!(type_error.code, "invalid_image_request");

        for width in [79, 2_001] {
            let width_error = parse_image_descriptor(
                r#"{"key":"item:primary:tag","itemId":"item","type":"primary","tag":"tag"}"#,
                width,
            )
            .expect_err("out-of-range width should fail");
            assert_eq!(width_error.code, "invalid_image_width");
        }
    }

    #[test]
    fn media_card_payload_contains_only_whitelisted_descriptors() {
        let image = MediaImageRef {
            item_id: "item-1".to_string(),
            image_type: MediaImageType::Primary,
            image_index: None,
            tag: "image-tag".to_string(),
        };
        let card = MediaCard {
            id: "item-1".to_string(),
            title: "Example".to_string(),
            media_type: "Movie".to_string(),
            overview: "Overview".to_string(),
            collection_type: None,
            year: Some(2026),
            duration_ms: 90_000,
            resume_position_ms: 10_000,
            played: false,
            is_favorite: false,
            last_played_at: None,
            index_number: None,
            parent_index_number: None,
            child_count: None,
            recursive_item_count: None,
            parent_id: None,
            season_id: None,
            series_id: None,
            series_name: None,
            community_rating: Some(8.0),
            official_rating: None,
            genres: vec!["Drama".to_string()],
            video_codec: Some("hevc".to_string()),
            video_profile: Some("Main 10".to_string()),
            video_width: Some(3_840),
            video_height: Some(2_160),
            dynamic_range: Some("HDR10".to_string()),
            primary_image: Some(image),
            landscape_image: None,
            backdrop_image: None,
            logo_image: None,
        };

        let text = media_card_payload(&card).to_string().to_ascii_lowercase();
        assert!(!text.contains("authorization"));
        assert!(!text.contains("token"));
        assert!(!text.contains("https://"));
        assert!(!text.contains("http://"));
    }

    #[test]
    fn media_source_option_payload_exposes_only_version_descriptors() {
        let option = MediaSourceOption {
            id: "version-2160p".to_string(),
            container: Some("mkv".to_string()),
            width: Some(3_840),
            height: Some(2_160),
            video_codec: Some("hevc".to_string()),
            dynamic_range: Some("HDR10".to_string()),
            bit_depth: Some(10),
            bitrate: Some(20_000_000),
            size_bytes: Some(30_000_000_000),
            is_remote: true,
            supports_direct_play: true,
        };

        let payload = media_source_option_payload(&option);

        assert_eq!(
            payload.get("id").and_then(Value::as_str),
            Some("version-2160p")
        );
        assert_eq!(payload.get("width").and_then(Value::as_u64), Some(3_840));
        assert_eq!(payload.get("height").and_then(Value::as_u64), Some(2_160));
        assert_eq!(
            payload.get("videoCodec").and_then(Value::as_str),
            Some("hevc")
        );
        assert_eq!(
            payload.get("dynamicRange").and_then(Value::as_str),
            Some("HDR10")
        );
        assert_eq!(payload.get("isRemote").and_then(Value::as_bool), Some(true));
        // 服务端文件系统 Path 与任何播放直链都不能进入渲染进程。
        let text = payload.to_string().to_ascii_lowercase();
        assert!(!text.contains("path"));
        assert!(!text.contains("http://"));
        assert!(!text.contains("https://"));
        assert!(!text.contains("token"));
    }

    #[test]
    fn detail_payload_lists_every_selectable_version() {
        let card = MediaCard {
            id: "movie-1".to_string(),
            title: "Dune".to_string(),
            media_type: "Movie".to_string(),
            overview: String::new(),
            collection_type: None,
            year: Some(2021),
            duration_ms: 9_000_000,
            resume_position_ms: 0,
            played: false,
            is_favorite: false,
            last_played_at: None,
            index_number: None,
            parent_index_number: None,
            child_count: None,
            recursive_item_count: None,
            parent_id: None,
            season_id: None,
            series_id: None,
            series_name: None,
            community_rating: None,
            official_rating: None,
            genres: Vec::new(),
            video_codec: Some("hevc".to_string()),
            video_profile: None,
            video_width: Some(3_840),
            video_height: Some(2_160),
            dynamic_range: Some("HDR10".to_string()),
            primary_image: None,
            landscape_image: None,
            backdrop_image: None,
            logo_image: None,
        };
        let detail = MediaDetail {
            item: card,
            episodes: Vec::new(),
            seasons: Vec::new(),
            season_count: 0,
            episode_count: None,
            people: Vec::new(),
            sources: vec![
                MediaSourceOption {
                    id: "version-1080p".to_string(),
                    container: Some("mkv".to_string()),
                    width: Some(1_920),
                    height: Some(1_080),
                    video_codec: Some("h264".to_string()),
                    dynamic_range: None,
                    bit_depth: Some(8),
                    bitrate: None,
                    size_bytes: None,
                    is_remote: false,
                    supports_direct_play: true,
                },
                MediaSourceOption {
                    id: "version-2160p".to_string(),
                    container: Some("mkv".to_string()),
                    width: Some(3_840),
                    height: Some(2_160),
                    video_codec: Some("hevc".to_string()),
                    dynamic_range: Some("HDR10".to_string()),
                    bit_depth: Some(10),
                    bitrate: None,
                    size_bytes: None,
                    is_remote: true,
                    supports_direct_play: true,
                },
            ],
        };

        let payload = detail_payload(&detail);
        let sources = payload
            .get("sources")
            .and_then(Value::as_array)
            .expect("detail payload should carry the selectable versions");

        assert_eq!(sources.len(), 2);
        assert_eq!(
            sources[0].get("id").and_then(Value::as_str),
            Some("version-1080p")
        );
        assert_eq!(
            sources[1].get("id").and_then(Value::as_str),
            Some("version-2160p")
        );
    }

    #[test]
    fn playback_track_payload_contains_descriptors_without_urls() {
        let mut source = playback_source(&Url::parse("https://media.example").expect("URL"));
        source.audio_tracks.push(jfn_mediastation::AudioTrack {
            key: "stream:1".to_string(),
            stream_index: Some(1),
            codec: Some("eac3".to_string()),
            language: Some("eng".to_string()),
            label: Some("English Atmos".to_string()),
            channel_count: Some(8),
        });
        source.subtitles.push(SubtitleTrack {
            key: "stream:2".to_string(),
            stream_index: Some(2),
            url: Some(
                Url::parse("https://media.example/subtitle.ass?api_key=secret")
                    .expect("subtitle URL"),
            ),
            codec: Some("ass".to_string()),
            language: Some("zho".to_string()),
            label: Some("Chinese Simplified".to_string()),
            is_default: true,
            is_forced: false,
            is_external: true,
        });

        let payload = json!({
            "audioTracks": audio_tracks_payload(&source),
            "subtitleTracks": subtitle_tracks_payload(&source),
        });
        let text = payload.to_string().to_ascii_lowercase();

        assert_eq!(payload["audioTracks"][0]["key"], "stream:1");
        assert_eq!(payload["subtitleTracks"][0]["key"], "stream:2");
        assert!(!text.contains("media.example"));
        assert!(!text.contains("api_key"));
        assert!(!text.contains("secret"));
        assert!(!text.contains("url"));
    }

    #[allow(clippy::too_many_arguments)] // Mirrors the mpv track-list fields used by this test.
    fn mpv_track_node(
        kind: &str,
        id: i64,
        ff_index: i64,
        codec: &str,
        language: &str,
        title: &str,
        selected: bool,
        external: bool,
    ) -> jfn_mpv::Node {
        jfn_mpv::Node::Map(vec![
            ("type".to_string(), jfn_mpv::Node::String(kind.to_string())),
            ("id".to_string(), jfn_mpv::Node::Int(id)),
            ("ff-index".to_string(), jfn_mpv::Node::Int(ff_index)),
            (
                "codec".to_string(),
                jfn_mpv::Node::String(codec.to_string()),
            ),
            (
                "lang".to_string(),
                jfn_mpv::Node::String(language.to_string()),
            ),
            (
                "title".to_string(),
                jfn_mpv::Node::String(title.to_string()),
            ),
            ("selected".to_string(), jfn_mpv::Node::Flag(selected)),
            ("external".to_string(), jfn_mpv::Node::Flag(external)),
        ])
    }

    fn runtime_subtitle_candidate(
        key: &str,
        mpv_id: i64,
        language: &str,
        label: &str,
        selected: bool,
        is_default: bool,
    ) -> RuntimeTrack {
        RuntimeTrack {
            kind: RuntimeTrackKind::Subtitle,
            key: key.to_string(),
            runtime_key: Some(key.to_string()),
            mpv_id: Some(mpv_id),
            codec: Some("ass".to_string()),
            language: Some(language.to_string()),
            label: Some(label.to_string()),
            channel_count: None,
            selected,
            external: false,
            is_default,
            is_forced: false,
        }
    }

    #[test]
    fn runtime_track_catalog_merges_server_keys_with_complete_mpv_tracks() {
        let base_url = Url::parse("https://media.example").expect("URL");
        let mut source = playback_source(&base_url);
        source.audio_tracks.push(jfn_mediastation::AudioTrack {
            key: "stream:7".to_string(),
            stream_index: Some(7),
            codec: Some("aac".to_string()),
            language: Some("eng".to_string()),
            label: Some("Server audio".to_string()),
            channel_count: Some(2),
        });
        source.subtitles.extend([
            SubtitleTrack {
                key: "stream:14".to_string(),
                stream_index: Some(14),
                url: None,
                codec: Some("ass".to_string()),
                language: Some("zho".to_string()),
                label: Some("Server embedded".to_string()),
                is_default: false,
                is_forced: false,
                is_external: false,
            },
            external_subtitle_track(
                base_url
                    .join("/Subtitles/external.srt?token=private")
                    .expect("subtitle URL"),
                "subrip",
            ),
        ]);
        source.subtitles[1].key = "stream:99".to_string();
        source.subtitles[1].stream_index = Some(99);

        let node = jfn_mpv::Node::Array(vec![
            mpv_track_node("audio", 2, 7, "aac", "eng", "Stereo", true, false),
            mpv_track_node("audio", 8, 8, "ac3", "jpn", "5.1", false, false),
            mpv_track_node("audio", 13, 9, "truehd", "zho", "Atmos", false, false),
            mpv_track_node("sub", 20, 14, "ass", "zho", "Chinese", true, false),
            mpv_track_node("sub", 27, 15, "subrip", "eng", "English", false, false),
            mpv_track_node("sub", 35, 99, "subrip", "zho", "External", false, true),
        ]);

        let catalog = runtime_track_catalog(&source, &node).expect("catalog should parse");
        let repeated = runtime_track_catalog(&source, &node).expect("catalog should be stable");

        assert_eq!(catalog.audio.len(), 3);
        assert_eq!(
            catalog
                .audio
                .iter()
                .filter_map(|track| track.mpv_id)
                .collect::<Vec<_>>(),
            vec![2, 8, 13]
        );
        assert_eq!(catalog.audio[0].key, "stream:7");
        assert!(catalog.audio[1].key.starts_with("runtime:audio:"));
        assert!(catalog.audio[2].key.starts_with("runtime:audio:"));
        assert_eq!(catalog.audio[1].key, repeated.audio[1].key);
        assert_eq!(catalog.audio[2].key, repeated.audio[2].key);

        assert_eq!(catalog.subtitles.len(), 3);
        assert_eq!(catalog.subtitles[0].key, "stream:14");
        assert!(
            catalog.subtitles[1]
                .key
                .starts_with(RUNTIME_SUBTITLE_KEY_V2_PREFIX)
        );
        assert_eq!(catalog.subtitles[2].key, "stream:99");
        assert!(!catalog.subtitles[0].external);
        assert!(catalog.subtitles[2].external);

        let payload = runtime_tracks_payload(&catalog, Some(&source), None, None);
        let text = payload.to_string().to_ascii_lowercase();
        assert!(payload["audioTracks"][0].get("id").is_none());
        assert!(payload["audioTracks"][0].get("mpvId").is_none());
        assert!(!text.contains("media.example"));
        assert!(!text.contains("private"));
        assert!(!text.contains("token"));
    }

    #[test]
    fn runtime_video_metadata_reads_the_decoded_mkv_source() {
        let track_list = jfn_mpv::Node::Array(vec![jfn_mpv::Node::Map(vec![
            (
                "type".to_string(),
                jfn_mpv::Node::String("video".to_string()),
            ),
            ("id".to_string(), jfn_mpv::Node::Int(1)),
            ("selected".to_string(), jfn_mpv::Node::Flag(true)),
            (
                "codec".to_string(),
                jfn_mpv::Node::String("hevc".to_string()),
            ),
            (
                "codec-profile".to_string(),
                jfn_mpv::Node::String("Main 10".to_string()),
            ),
            ("demux-w".to_string(), jfn_mpv::Node::Int(3840)),
            ("demux-h".to_string(), jfn_mpv::Node::Int(1608)),
            ("demux-fps".to_string(), jfn_mpv::Node::Double(23.976)),
            (
                "format-name".to_string(),
                jfn_mpv::Node::String("yuv420p10le".to_string()),
            ),
        ])]);
        let decoder = jfn_mpv::Node::Map(vec![
            ("w".to_string(), jfn_mpv::Node::Int(3840)),
            ("h".to_string(), jfn_mpv::Node::Int(1608)),
            (
                "hw-pixelformat".to_string(),
                jfn_mpv::Node::String("p010".to_string()),
            ),
            (
                "colormatrix".to_string(),
                jfn_mpv::Node::String("bt.2020-ncl".to_string()),
            ),
            ("gamma".to_string(), jfn_mpv::Node::String("pq".to_string())),
            (
                "colorlevels".to_string(),
                jfn_mpv::Node::String("limited".to_string()),
            ),
            ("max-cll".to_string(), jfn_mpv::Node::Double(1000.0)),
            ("max-fall".to_string(), jfn_mpv::Node::Double(400.0)),
        ]);

        let metadata = runtime_video_metadata(
            &track_list,
            Some(&decoder),
            Some(24.0),
            Some("matroska,webm".to_string()),
        );
        let video = metadata.video.expect("runtime video metadata");

        assert_eq!(metadata.container.as_deref(), Some("matroska,webm"));
        assert_eq!(video.codec.as_deref(), Some("hevc"));
        assert_eq!(video.profile.as_deref(), Some("Main 10"));
        assert_eq!(video.width, Some(3840));
        assert_eq!(video.height, Some(1608));
        assert_eq!(video.frame_rate, Some(23.976));
        assert_eq!(video.dynamic_range.as_deref(), Some("HDR10"));
        assert_eq!(video.color_space.as_deref(), Some("bt.2020-ncl"));
        assert_eq!(video.color_transfer.as_deref(), Some("pq"));
        assert_eq!(video.color_range.as_deref(), Some("limited"));
        assert_eq!(video.bit_depth, Some(10));
        assert_eq!(video.max_content_light_level, Some(1000));
        assert_eq!(video.max_frame_average_light_level, Some(400));
    }

    #[test]
    fn playback_video_payload_prefers_server_fields_and_fills_only_missing_values() {
        let server = VideoStream {
            dynamic_range: Some("SDR".to_string()),
            range_type: Some("SDR".to_string()),
            codec: Some("av1".to_string()),
            profile: None,
            level: Some(41),
            width: Some(1920),
            height: Some(0),
            frame_rate: None,
            color_space: None,
            color_transfer: None,
            color_range: None,
            bit_depth: Some(0),
            max_content_light_level: None,
            max_frame_average_light_level: None,
            dolby_vision_profile: None,
            dolby_vision_level: None,
            dolby_vision_base_layer_present: None,
            dolby_vision_compatibility_id: None,
        };
        let runtime = VideoStream {
            dynamic_range: Some("HDR10".to_string()),
            range_type: Some("HDR".to_string()),
            codec: Some("hevc".to_string()),
            profile: Some("Main 10".to_string()),
            level: None,
            width: Some(3840),
            height: Some(1608),
            frame_rate: Some(23.976),
            color_space: Some("bt.2020-ncl".to_string()),
            color_transfer: Some("pq".to_string()),
            color_range: Some("limited".to_string()),
            bit_depth: Some(10),
            max_content_light_level: Some(1000),
            max_frame_average_light_level: Some(400),
            dolby_vision_profile: None,
            dolby_vision_level: None,
            dolby_vision_base_layer_present: None,
            dolby_vision_compatibility_id: None,
        };

        let payload = merged_source_video_payload(Some(&server), Some(&runtime));

        assert_eq!(payload["codec"], "av1");
        assert_eq!(payload["width"], 1920);
        assert_eq!(payload["dynamicRange"], "SDR");
        assert_eq!(payload["height"], 1608);
        assert_eq!(payload["frameRate"], 23.976);
        assert_eq!(payload["profile"], "Main 10");
        assert_eq!(payload["bitDepth"], 10);
        assert_eq!(payload["colorTransfer"], "pq");
        assert_eq!(payload["maxCll"], 1000);
    }

    #[test]
    fn refreshed_metadata_preserves_active_playback_identity() {
        let base_url = Url::parse("https://media.example").expect("base URL");
        let mut current = playback_source(&base_url);
        current.container = Some("strm".to_string());
        current.bitrate = None;
        let original_url = current.url.clone();
        let original_media_source_id = current.media_source_id.clone();
        let original_play_session_id = current.play_session_id.clone();

        let mut refreshed = current.clone();
        refreshed.url = Url::parse("https://cdn.example/video.mkv").expect("refreshed URL");
        refreshed.media_source_id = Some("refreshed-source".to_string());
        refreshed.play_session_id = Some("refreshed-session".to_string());
        refreshed.container = Some("mkv".to_string());
        refreshed.bitrate = Some(12_000_000);
        refreshed.video = Some(jfn_mediastation::VideoStream {
            dynamic_range: Some("HDR10".to_string()),
            range_type: None,
            codec: Some("hevc".to_string()),
            profile: Some("Main 10".to_string()),
            level: None,
            width: Some(3840),
            height: Some(2160),
            frame_rate: Some(23.976),
            color_space: None,
            color_transfer: None,
            color_range: None,
            bit_depth: Some(10),
            max_content_light_level: None,
            max_frame_average_light_level: None,
            dolby_vision_profile: None,
            dolby_vision_level: None,
            dolby_vision_base_layer_present: None,
            dolby_vision_compatibility_id: None,
        });
        refreshed.audio_tracks.push(jfn_mediastation::AudioTrack {
            key: "stream:1".to_string(),
            stream_index: Some(1),
            codec: Some("eac3".to_string()),
            language: Some("zho".to_string()),
            label: Some("5.1".to_string()),
            channel_count: Some(6),
        });
        refreshed.default_audio_stream_index = Some(1);

        assert!(playback_source_metadata_pending(&current));
        merge_playback_source_metadata(&mut current, &refreshed);

        assert!(!playback_source_metadata_pending(&current));
        assert_eq!(current.url, original_url);
        assert_eq!(current.media_source_id, original_media_source_id);
        assert_eq!(current.play_session_id, original_play_session_id);
        assert_eq!(current.container.as_deref(), Some("mkv"));
        assert_eq!(current.bitrate, Some(12_000_000));
        assert_eq!(current.audio_tracks.len(), 1);
        assert_eq!(current.default_audio_stream_index, Some(1));
    }

    #[test]
    fn runtime_subtitle_v2_key_ignores_transient_mpv_indexes() {
        let mut track = MpvRuntimeTrack {
            kind: RuntimeTrackKind::Subtitle,
            id: 4,
            source_id: Some(1),
            ff_index: Some(7),
            codec: Some(" ASS ".to_string()),
            language: Some("ZH_CN".to_string()),
            title: Some(" Simplified   Chinese ".to_string()),
            channel_count: None,
            sample_rate: None,
            selected: false,
            external: false,
            is_default: false,
            is_forced: false,
        };
        let original = runtime_fallback_track_key(&track, 0);

        track.id = 18;
        track.source_id = Some(9);
        track.ff_index = Some(22);
        track.selected = true;
        track.is_default = true;
        track.is_forced = true;
        let reparsed = runtime_fallback_track_key(&track, 0);

        assert!(original.starts_with(RUNTIME_SUBTITLE_KEY_V2_PREFIX));
        assert_eq!(original, reparsed);
    }

    #[test]
    fn runtime_subtitle_v2_key_tracks_stable_identity_changes() {
        let track = MpvRuntimeTrack {
            kind: RuntimeTrackKind::Subtitle,
            id: 4,
            source_id: Some(1),
            ff_index: Some(7),
            codec: Some("ass".to_string()),
            language: Some("zh-cn".to_string()),
            title: Some("Simplified Chinese".to_string()),
            channel_count: None,
            sample_rate: None,
            selected: false,
            external: false,
            is_default: false,
            is_forced: false,
        };
        let original = runtime_fallback_track_key(&track, 0);

        let mut changed = track.clone();
        changed.codec = Some("subrip".to_string());
        assert_ne!(original, runtime_fallback_track_key(&changed, 0));
        changed = track.clone();
        changed.language = Some("eng".to_string());
        assert_ne!(original, runtime_fallback_track_key(&changed, 0));
        changed = track.clone();
        changed.title = Some("Traditional Chinese".to_string());
        assert_ne!(original, runtime_fallback_track_key(&changed, 0));
        changed = track.clone();
        changed.external = true;
        assert_ne!(original, runtime_fallback_track_key(&changed, 0));
        assert_ne!(original, runtime_fallback_track_key(&track, 1));
    }

    #[test]
    fn legacy_runtime_subtitle_migration_prefers_chinese_and_keeps_enabled() {
        let catalog = RuntimeTrackCatalog {
            subtitles: vec![
                runtime_subtitle_candidate(
                    "runtime:subtitle:v2:english",
                    2,
                    "eng",
                    "English",
                    false,
                    true,
                ),
                runtime_subtitle_candidate(
                    "runtime:subtitle:v2:chinese",
                    4,
                    "zh-CN",
                    "Simplified Chinese",
                    false,
                    false,
                ),
            ],
            ..RuntimeTrackCatalog::default()
        };

        let (track, update) =
            legacy_runtime_subtitle_migration(&catalog, "runtime:subtitle:old-unstable-key")
                .expect("legacy runtime key should migrate");

        assert_eq!(track.key, "runtime:subtitle:v2:chinese");
        assert_eq!(update.subtitle_enabled, Some(true));
        assert_eq!(
            update.subtitle_track_key.as_deref(),
            Some("runtime:subtitle:v2:chinese")
        );
        assert_eq!(update.audio_track_key, None);
        let preference = PlaybackTrackPreference {
            configured: true,
            subtitle_enabled: true,
            subtitle_track_key: Some("runtime:subtitle:old-unstable-key".to_string()),
            audio_track_key: None,
        };
        assert_eq!(
            pending_embedded_subtitle_preference(&catalog, &preference),
            Some((4, "runtime:subtitle:v2:chinese".to_string()))
        );
    }

    #[test]
    fn runtime_subtitle_migration_without_safe_candidate_preserves_preference() {
        let catalog = RuntimeTrackCatalog {
            subtitles: vec![runtime_subtitle_candidate(
                "runtime:subtitle:v2:spanish",
                2,
                "spa",
                "Spanish",
                false,
                false,
            )],
            ..RuntimeTrackCatalog::default()
        };

        assert!(
            legacy_runtime_subtitle_migration(&catalog, "runtime:subtitle:old-unstable-key")
                .is_none()
        );
        assert!(legacy_runtime_subtitle_migration(&catalog, "stream:missing").is_none());
    }

    #[test]
    fn legacy_runtime_subtitle_migration_uses_default_when_chinese_is_absent() {
        let catalog = RuntimeTrackCatalog {
            subtitles: vec![runtime_subtitle_candidate(
                "runtime:subtitle:v2:english-default",
                2,
                "eng",
                "English",
                false,
                true,
            )],
            ..RuntimeTrackCatalog::default()
        };

        let (track, update) =
            legacy_runtime_subtitle_migration(&catalog, "runtime:subtitle:old-unstable-key")
                .expect("default runtime subtitle should be a safe migration target");

        assert_eq!(track.key, "runtime:subtitle:v2:english-default");
        assert_eq!(update.subtitle_enabled, Some(true));
        assert_eq!(
            update.subtitle_track_key.as_deref(),
            Some(track.key.as_str())
        );
    }

    #[test]
    fn unconfigured_enabled_runtime_subtitle_prefers_chinese_without_mutating_preference() {
        let catalog = RuntimeTrackCatalog {
            subtitles: vec![
                runtime_subtitle_candidate(
                    "runtime:subtitle:v2:english-default",
                    2,
                    "eng",
                    "English",
                    false,
                    true,
                ),
                runtime_subtitle_candidate(
                    "runtime:subtitle:v2:chinese",
                    4,
                    "chi",
                    "简体",
                    false,
                    false,
                ),
            ],
            ..RuntimeTrackCatalog::default()
        };
        let preference = PlaybackTrackPreference {
            configured: false,
            subtitle_enabled: true,
            subtitle_track_key: None,
            audio_track_key: None,
        };

        assert_eq!(
            pending_embedded_subtitle_preference(&catalog, &preference),
            Some((4, "runtime:subtitle:v2:chinese".to_string()))
        );
        assert!(!preference.configured);
        assert_eq!(preference.subtitle_track_key, None);
    }

    #[test]
    fn unconfigured_enabled_runtime_subtitle_uses_default_without_chinese() {
        let catalog = RuntimeTrackCatalog {
            subtitles: vec![
                runtime_subtitle_candidate(
                    "runtime:subtitle:v2:spanish",
                    2,
                    "spa",
                    "Spanish",
                    false,
                    false,
                ),
                runtime_subtitle_candidate(
                    "runtime:subtitle:v2:english-default",
                    4,
                    "eng",
                    "English",
                    false,
                    true,
                ),
            ],
            ..RuntimeTrackCatalog::default()
        };
        let preference = PlaybackTrackPreference {
            configured: false,
            subtitle_enabled: true,
            subtitle_track_key: None,
            audio_track_key: None,
        };

        assert_eq!(
            pending_embedded_subtitle_preference(&catalog, &preference),
            Some((4, "runtime:subtitle:v2:english-default".to_string()))
        );
    }

    #[test]
    fn runtime_subtitle_auto_restore_respects_disabled_and_configured_preferences() {
        let catalog = RuntimeTrackCatalog {
            subtitles: vec![runtime_subtitle_candidate(
                "runtime:subtitle:v2:chinese",
                4,
                "chi",
                "简体",
                false,
                true,
            )],
            ..RuntimeTrackCatalog::default()
        };
        let mut preference = PlaybackTrackPreference {
            configured: false,
            subtitle_enabled: false,
            subtitle_track_key: None,
            audio_track_key: None,
        };

        assert_eq!(
            pending_embedded_subtitle_preference(&catalog, &preference),
            None
        );
        assert!(!subtitle_restore_pending(&catalog, &preference));
        preference.subtitle_enabled = true;
        preference.configured = true;
        assert_eq!(
            pending_embedded_subtitle_preference(&catalog, &preference),
            None
        );
        assert!(!subtitle_restore_pending(&catalog, &preference));
    }

    #[test]
    fn reload_preserves_session_track_choices_only_for_the_same_media_source_and_scope() {
        let base_url = Url::parse("https://media.example").expect("URL");
        let source = playback_source(&base_url);
        let mut active = ActivePlaybackReport {
            generation: 7,
            session: session_at(base_url, "user-1"),
            source: source.clone(),
            preference: PlaybackTrackPreference {
                configured: true,
                subtitle_enabled: false,
                subtitle_track_key: Some("runtime:subtitle:v2:saved".to_string()),
                audio_track_key: Some("stream:3".to_string()),
            },
            preference_persistence: PlaybackPreferencePersistence::SessionOnly,
            preference_scope_id: "series-1".to_string(),
            preference_revision: 1,
            runtime_tracks_reconciled: true,
            started: true,
            paused: true,
            last_position_ms: 30_000,
            last_report_at: None,
        };
        let disabled = playback_reload_preference(Some(&active), &source, "series-1")
            .expect("same playback preserves session preference");
        assert_eq!(disabled.preference, active.preference);
        assert_eq!(
            disabled.persistence,
            PlaybackPreferencePersistence::SessionOnly
        );
        active.preference.subtitle_enabled = true;
        assert_eq!(
            playback_reload_preference(Some(&active), &source, "series-1")
                .expect("enabled subtitle retained")
                .preference,
            active.preference
        );
        assert!(playback_reload_preference(Some(&active), &source, "other-series").is_none());
        let mut other = source.clone();
        other.media_source_id = Some("another-version".to_string());
        assert!(playback_reload_preference(Some(&active), &other, "series-1").is_none());
        other = source.clone();
        other.media_id = "another-episode".to_string();
        assert!(playback_reload_preference(Some(&active), &other, "series-1").is_none());
        assert!(playback_reload_preference(None, &source, "series-1").is_none());
    }

    #[test]
    fn saved_runtime_subtitle_survives_server_metadata_and_mpv_id_changes() {
        let base_url = Url::parse("https://media.example").expect("URL");
        let mut source = playback_source(&base_url);
        source.subtitles.clear();
        let initial = jfn_mpv::Node::Array(vec![mpv_track_node(
            "sub",
            4,
            7,
            "ass",
            "chi",
            "Simplified Chinese",
            false,
            false,
        )]);
        let initial_catalog = runtime_track_catalog(&source, &initial).expect("runtime catalog");
        let saved_key = initial_catalog.subtitles[0].key.clone();
        let mut preference = PlaybackTrackPreference {
            configured: true,
            subtitle_enabled: true,
            subtitle_track_key: Some(saved_key.clone()),
            audio_track_key: None,
        };
        source.subtitles.push(SubtitleTrack {
            key: "stream:7".to_string(),
            stream_index: Some(7),
            url: None,
            codec: Some("ass".to_string()),
            language: Some("chi".to_string()),
            label: Some("Server subtitle".to_string()),
            is_default: true,
            is_forced: false,
            is_external: false,
        });
        let reloaded = jfn_mpv::Node::Array(vec![mpv_track_node(
            "sub",
            12,
            7,
            "ass",
            "chi",
            "Simplified Chinese",
            false,
            false,
        )]);
        let mut catalog = runtime_track_catalog(&source, &reloaded).expect("reloaded catalog");
        assert_eq!(catalog.subtitles[0].key, "stream:7");
        assert!(subtitle_track_matches_key(
            &catalog.subtitles[0],
            &saved_key
        ));
        assert_eq!(
            pending_embedded_subtitle_preference(&catalog, &preference),
            Some((12, "stream:7".to_string()))
        );
        assert!(subtitle_restore_pending(&catalog, &preference));
        catalog.subtitles[0].selected = true;
        assert_eq!(
            preferred_embedded_subtitle_track(&catalog, &preference).and_then(|track| track.mpv_id),
            Some(12),
            "FILE_LOADED must retain the selector even if mpv already selected this track"
        );
        assert!(!subtitle_restore_pending(&catalog, &preference));
        preference.subtitle_enabled = false;
        assert_eq!(
            pending_embedded_subtitle_preference(&catalog, &preference),
            None
        );
        assert!(!subtitle_restore_pending(&catalog, &preference));
    }

    #[test]
    fn subtitle_restore_reselects_saved_track_when_another_track_is_active() {
        let mut catalog = RuntimeTrackCatalog {
            subtitles: vec![
                runtime_subtitle_candidate("stream:1", 2, "eng", "English", true, true),
                runtime_subtitle_candidate("stream:2", 4, "chi", "Chinese", false, false),
            ],
            ..RuntimeTrackCatalog::default()
        };
        let preference = PlaybackTrackPreference {
            configured: true,
            subtitle_enabled: true,
            subtitle_track_key: Some("stream:2".to_string()),
            audio_track_key: None,
        };
        assert!(subtitle_restore_pending(&catalog, &preference));
        assert_eq!(
            pending_embedded_subtitle_preference(&catalog, &preference),
            Some((4, "stream:2".to_string()))
        );
        catalog.subtitles[1].selected = true;
        assert!(!subtitle_restore_pending(&catalog, &preference));
    }

    #[test]
    fn missing_saved_subtitle_remains_pending_without_changing_preference() {
        let catalog = RuntimeTrackCatalog::default();
        let preference = PlaybackTrackPreference {
            configured: true,
            subtitle_enabled: true,
            subtitle_track_key: Some("runtime:subtitle:v2:saved".to_string()),
            audio_track_key: None,
        };
        assert!(subtitle_restore_pending(&catalog, &preference));
        assert_eq!(
            pending_embedded_subtitle_preference(&catalog, &preference),
            None
        );
        assert_eq!(
            preference.subtitle_track_key.as_deref(),
            Some("runtime:subtitle:v2:saved")
        );
        let unconfigured = PlaybackTrackPreference {
            configured: false,
            subtitle_track_key: None,
            ..preference
        };
        assert!(!subtitle_restore_pending(&catalog, &unconfigured));
    }

    #[test]
    fn legacy_subtitle_restore_completes_after_safe_migration() {
        let catalog = RuntimeTrackCatalog {
            subtitles: vec![runtime_subtitle_candidate(
                "stream:2", 4, "chi", "Chinese", true, true,
            )],
            ..RuntimeTrackCatalog::default()
        };
        let preference = PlaybackTrackPreference {
            configured: true,
            subtitle_enabled: true,
            subtitle_track_key: Some("runtime:subtitle:legacy".to_string()),
            audio_track_key: None,
        };
        assert!(!subtitle_restore_pending(&catalog, &preference));
    }

    #[test]
    fn pending_subtitle_restore_requires_enabled_matching_embedded_track() {
        let mut catalog = RuntimeTrackCatalog {
            subtitles: vec![RuntimeTrack {
                kind: RuntimeTrackKind::Subtitle,
                key: "runtime:subtitle:v2:saved".to_string(),
                runtime_key: Some("runtime:subtitle:v2:saved".to_string()),
                mpv_id: Some(4),
                codec: Some("subrip".to_string()),
                language: Some("zho".to_string()),
                label: Some("简体中文".to_string()),
                channel_count: None,
                selected: false,
                external: false,
                is_default: true,
                is_forced: false,
            }],
            ..RuntimeTrackCatalog::default()
        };
        let mut preference = PlaybackTrackPreference {
            configured: true,
            subtitle_enabled: true,
            subtitle_track_key: Some("runtime:subtitle:v2:saved".to_string()),
            audio_track_key: None,
        };

        assert_eq!(
            pending_embedded_subtitle_preference(&catalog, &preference),
            Some((4, "runtime:subtitle:v2:saved".to_string()))
        );

        preference.subtitle_enabled = false;
        assert_eq!(
            pending_embedded_subtitle_preference(&catalog, &preference),
            None
        );
        preference.subtitle_enabled = true;
        catalog.subtitles[0].selected = true;
        assert_eq!(
            pending_embedded_subtitle_preference(&catalog, &preference),
            None
        );
        catalog.subtitles[0].selected = false;
        catalog.subtitles[0].external = true;
        assert_eq!(
            pending_embedded_subtitle_preference(&catalog, &preference),
            None
        );
    }

    #[test]
    fn playback_event_payload_keeps_the_source_episode_identity() {
        for kind in [
            PlaybackEventKind::PositionChanged,
            PlaybackEventKind::Started,
            PlaybackEventKind::Finished,
        ] {
            let mut event = playback_event(kind, 42_000);
            event.item_id = "episode-old".to_string();
            assert_eq!(playback_event_payload(&event)["mediaId"], "episode-old");
        }
    }

    #[test]
    fn playback_event_payload_does_not_expose_native_error_or_urls() {
        let mut event = playback_event(PlaybackEventKind::Error, 42_000);
        event.error_message =
            "failed https://cdn.example/video.mkv?token=private-secret".to_string();
        event.artwork_uri = "https://media.example/image?api_key=private-secret".to_string();

        let payload = playback_event_payload(&event);
        let text = payload.to_string().to_ascii_lowercase();
        assert_eq!(payload["kind"], "error");
        assert_eq!(payload["positionMs"], 42_000);
        assert!(!text.contains("private-secret"));
        assert!(!text.contains("cdn.example"));
        assert!(!text.contains("media.example"));
        assert!(!text.contains("error_message"));
        assert!(!text.contains("artwork"));
        assert!(payload["errorCode"].is_null());
    }

    #[test]
    fn playback_event_payload_keeps_stream_http_status_and_safe_message() {
        let mut event = playback_event(PlaybackEventKind::Error, 0);
        event.stream_failure = Some(jfn_mpv::stream_cb::StreamFailure {
            session_id: 1,
            phase: "seek",
            offset: 1000,
            error: jfn_mpv::stream_cb::StreamError::Http {
                status: 403,
                message: "115 pmt 3-2 https://cdn.example/video?token=secret Cookie=private"
                    .to_string(),
            },
        });
        let payload = playback_event_payload(&event);
        assert_eq!(payload["errorCode"], "media_stream_failed");
        assert_eq!(payload["httpStatus"], 403);
        assert!(
            payload["errorMessage"]
                .as_str()
                .is_some_and(|message| message.contains("115 pmt 3-2"))
        );
        for secret in ["cdn.example", "secret", "private", "Cookie="] {
            assert!(!payload.to_string().contains(secret));
        }
    }

    #[test]
    fn playback_event_payload_exposes_only_known_interpolation_failure_code() {
        let mut event = playback_event(PlaybackEventKind::Error, 42_000);
        event.error_message = RIFE_FILTER_INACTIVE.to_string();

        let payload = playback_event_payload(&event);
        assert_eq!(payload["errorCode"], RIFE_FILTER_INACTIVE);
    }

    #[test]
    fn dlssnr_filter_health_reads_its_actual_metadata_and_reports_loss() {
        let statuses = query_enhancement_status(|property| {
            (property == c"vf-metadata/enhance_nr/status").then(|| "active".to_string())
        });
        let status = statuses
            .iter()
            .find(|(label, _)| *label == "enhance_nr")
            .and_then(|(_, value)| value.as_deref());
        let mut seen = false;
        let mut missing = 0;
        assert!(!interpolation_filter_failed(
            &mut seen,
            &mut missing,
            status
        ));
        assert!(seen);
        assert!(interpolation_filter_failed(&mut seen, &mut missing, None));
    }

    #[test]
    fn interpolation_filter_health_fails_explicitly_without_fallback() {
        let mut seen = false;
        let mut missing = 0;
        assert!(!interpolation_filter_failed(&mut seen, &mut missing, None));
        assert!(!interpolation_filter_failed(&mut seen, &mut missing, None));
        assert!(interpolation_filter_failed(&mut seen, &mut missing, None));

        seen = false;
        missing = 0;
        assert!(!interpolation_filter_failed(
            &mut seen,
            &mut missing,
            Some("initializing"),
        ));
        assert!(seen);
        assert!(interpolation_filter_failed(&mut seen, &mut missing, None));

        assert!(interpolation_filter_failed(
            &mut seen,
            &mut missing,
            Some("unexpected"),
        ));
    }

    #[test]
    fn emby_identity_is_stable_and_isolated_by_installation_and_server() {
        let url = Url::parse("https://Media.Example:443/emby/").expect("server");
        let id = emby_device_id(&url, "install-a");
        assert_eq!(id.len(), 32);
        assert!(id.bytes().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(
            id,
            emby_device_id(
                &Url::parse("https://media.example/emby").expect("same server"),
                "install-a"
            )
        );
        assert_ne!(id, emby_device_id(&url, "install-b"));
        for other in [
            "https://other.example/emby",
            "https://media.example:8443/emby",
            "https://media.example/second",
        ] {
            assert_ne!(
                id,
                emby_device_id(&Url::parse(other).expect("other server"), "install-a")
            );
        }
        let installation = jfn_config::instance_id().expect("installation");
        let expected = emby_device_id(&url, installation);
        for client in [
            MediaStationClientProfile::MediaStationWindows,
            MediaStationClientProfile::SenPlayer,
            MediaStationClientProfile::Infuse,
        ] {
            for token in [None, Some("token-a"), Some("token-b")] {
                let header = native_authorization_header(&url, token, client).expect("header");
                assert!(header.contains(&format!("DeviceId=\"{expected}\"")));
                assert!(!header.contains(&format!("DeviceId=\"{installation}\"")));
            }
        }
    }

    #[test]
    fn native_authorization_rejects_header_injection() {
        let error = native_authorization_header(
            &Url::parse("https://media.example").expect("server"),
            Some("token\r\nInjected: value"),
            MediaStationClientProfile::MediaStationWindows,
        )
        .expect_err("control characters must fail");

        assert_eq!(error.code, "invalid_access_token");
    }

    #[test]
    fn native_authorization_uses_explicit_standard_emby_identity() {
        let authorization = native_authorization_header(
            &Url::parse("https://media.example").expect("server"),
            None,
            MediaStationClientProfile::SenPlayer,
        )
        .expect("SenPlayer authorization should encode");

        assert!(authorization.contains("Client=\"SenPlayer\""));
        assert!(authorization.contains("Version=\"1.0.0\""));
        assert!(!authorization.contains("MediaStation Windows"));
    }

    #[test]
    fn client_connection_parser_supports_identities_and_legacy_alias() {
        assert_eq!(
            parse_client_connection("mediastation_go")
                .expect("legacy MediaStationGo client profile should migrate")
                .client,
            MediaStationClientProfile::MediaStationWindows
        );
        assert_eq!(
            parse_client_connection("mediastation_windows")
                .expect("default client profile should parse")
                .client,
            MediaStationClientProfile::MediaStationWindows
        );
        assert_eq!(
            parse_client_connection("senplayer")
                .expect("SenPlayer client profile should parse")
                .client,
            MediaStationClientProfile::SenPlayer
        );
        assert_eq!(
            parse_client_connection("infuse")
                .expect("Infuse client profile should parse")
                .client,
            MediaStationClientProfile::Infuse
        );
    }

    #[test]
    fn playback_reports_follow_first_frame_and_keep_final_position() {
        let base_url = Url::parse("https://media.example").expect("URL should parse");
        let snapshot = SessionSnapshot {
            session: session_at(base_url.clone(), "user-1"),
            generation: 7,
        };
        let source = playback_source(&base_url);
        let mut state = RuntimeState {
            session: Some(snapshot.session.clone()),
            session_profile: None,
            generation: snapshot.generation,
            active_request_ids: HashSet::new(),
            active_auth_request_ids: HashSet::new(),
            active_catalog_request_ids: HashSet::new(),
            active_image_request_ids: HashSet::new(),
            active_subtitle: None,
            active_interpolation: None,
            active_enhancements: Vec::new(),
            active_report: None,
            active_danmaku: None,
            active_stream_session: None,
            startup_timing: None,
        };
        let preference = PlaybackTrackPreference {
            configured: false,
            subtitle_enabled: false,
            subtitle_track_key: None,
            audio_track_key: None,
        };
        assert!(
            activate_playback_report(
                &mut state,
                &snapshot,
                &source,
                &preference,
                PlaybackPreferencePersistence::ServerExtension,
                "series-1",
                250,
            )
            .is_none()
        );
        let now = Instant::now();

        assert!(
            plan_playback_reports(
                &mut state,
                &playback_event(PlaybackEventKind::PositionChanged, 500),
                now,
            )
            .is_empty()
        );
        let playing = plan_playback_reports(
            &mut state,
            &playback_event(PlaybackEventKind::Started, 600),
            now,
        );
        assert_eq!(playing.len(), 1);
        assert!(matches!(playing[0].kind, ReportKind::Playing));
        assert_eq!(playing[0].position_ms, 600);

        assert!(
            plan_playback_reports(
                &mut state,
                &playback_event(PlaybackEventKind::PositionChanged, 9_000),
                now + Duration::from_secs(9),
            )
            .is_empty()
        );
        let periodic = plan_playback_reports(
            &mut state,
            &playback_event(PlaybackEventKind::PositionChanged, 10_000),
            now + PROGRESS_REPORT_INTERVAL,
        );
        assert!(matches!(
            periodic[0].kind,
            ReportKind::Progress { paused: false }
        ));

        let paused = plan_playback_reports(
            &mut state,
            &playback_event(PlaybackEventKind::Paused, 11_000),
            now + Duration::from_secs(11),
        );
        assert!(matches!(
            paused[0].kind,
            ReportKind::Progress { paused: true }
        ));
        let resumed = plan_playback_reports(
            &mut state,
            &playback_event(PlaybackEventKind::Started, 11_000),
            now + Duration::from_secs(12),
        );
        assert!(matches!(
            resumed[0].kind,
            ReportKind::Progress { paused: false }
        ));

        let seeked = plan_playback_reports(
            &mut state,
            &playback_event(PlaybackEventKind::Seeked, 40_000),
            now + Duration::from_secs(13),
        );
        assert_eq!(seeked[0].position_ms, 40_000);
        let stopped = plan_playback_reports(
            &mut state,
            &playback_event(PlaybackEventKind::Canceled, 0),
            now + Duration::from_secs(14),
        );
        assert!(matches!(stopped[0].kind, ReportKind::Stopped));
        assert_eq!(stopped[0].position_ms, 40_000);
        assert!(state.active_report.is_none());
    }

    #[test]
    fn playback_report_worker_preserves_protocol_order() {
        let (base_url, server) = report_server(3);
        let api = MediaStationApiClient::new("MediaStationWindows/0.1")
            .expect("client should initialize");
        let reporter = PlaybackReportDispatcher::new(api);
        assert!(reporter.is_available());
        let session = session_at(base_url.clone(), "user-1");
        let source = playback_source(&base_url);
        for (kind, position_ms) in [
            (ReportKind::Playing, 1_000),
            (ReportKind::Progress { paused: true }, 2_000),
            (ReportKind::Stopped, 3_000),
        ] {
            reporter
                .enqueue(ReportJob {
                    generation: 1,
                    session: session.clone(),
                    source: source.clone(),
                    kind,
                    position_ms,
                })
                .expect("report should queue");
        }
        reporter.shutdown();
        let requests = server.join().expect("server thread should finish");

        assert!(requests[0].starts_with("POST /Sessions/Playing HTTP/1.1"));
        assert!(requests[1].starts_with("POST /Sessions/Playing/Progress HTTP/1.1"));
        assert!(requests[2].starts_with("POST /Sessions/Playing/Stopped HTTP/1.1"));
        let bodies = requests
            .iter()
            .map(|request| {
                serde_json::from_str::<Value>(
                    request
                        .split("\r\n\r\n")
                        .nth(1)
                        .expect("request body should exist"),
                )
                .expect("request body should be JSON")
            })
            .collect::<Vec<_>>();
        assert_eq!(bodies[0]["PositionTicks"], 10_000_000_u64);
        assert_eq!(bodies[1]["PositionTicks"], 20_000_000_u64);
        assert_eq!(bodies[1]["IsPaused"], true);
        assert_eq!(bodies[2]["PositionTicks"], 30_000_000_u64);
        assert_eq!(bodies[2]["IsPaused"], true);
    }

    #[test]
    fn external_subtitle_suffix_uses_only_supported_formats() {
        let url =
            Url::parse("https://media.example/subtitles/1/Stream.ass").expect("URL should parse");
        let track = external_subtitle_track(url.clone(), "subrip");

        assert_eq!(subtitle_suffix(&track, &url, None), Some(".ass"));

        let unknown_url =
            Url::parse("https://media.example/subtitles/1/Stream").expect("URL should parse");
        let unknown_track = external_subtitle_track(unknown_url.clone(), "unknown");
        assert_eq!(
            subtitle_suffix(
                &unknown_track,
                &unknown_url,
                Some("text/vtt; charset=utf-8")
            ),
            Some(".vtt")
        );
        assert_eq!(subtitle_suffix(&unknown_track, &unknown_url, None), None);
    }

    #[test]
    fn external_subtitle_file_is_private_to_runtime_lifetime() {
        let directory = tempfile::tempdir().expect("temporary directory should be created");
        let url =
            Url::parse("https://media.example/subtitles/1/Stream.srt").expect("URL should parse");
        let track = external_subtitle_track(url.clone(), "subrip");
        let download = ExternalSubtitleDownload {
            bytes: b"1\n00:00:00,000 --> 00:00:01,000\nSubtitle\n".to_vec(),
            content_type: Some("application/x-subrip".to_string()),
            redirect_count: 0,
            target_host: "media.example".to_string(),
        };
        let prepared = store_external_subtitle_in(&download, &track, &url, directory.path())
            .expect("subtitle should be stored");
        let path = prepared._file.path().to_path_buf();
        assert!(path.exists());
        assert_eq!(
            fs::read(&path).expect("subtitle should be readable"),
            download.bytes
        );

        let runtime = MediaStationRuntime::new().expect("runtime should initialize");
        runtime.state.lock().active_subtitle = Some(prepared);
        runtime.release_playback_resources();

        assert!(!path.exists());
    }
}
