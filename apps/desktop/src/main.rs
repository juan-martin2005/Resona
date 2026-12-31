#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod i18n;
mod instance_lock;
mod library_model;
mod library_worker;
mod os_media;
mod scan_queue;
mod session_saver;
mod taskbar_controls;
mod theme_engine;

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use crossbeam_channel::{Receiver, Sender};
use i18n::{EffectiveLang, LanguagePref};
use instance_lock::InstanceLock;
use library_model::{
    AlbumGridModel, ArtistListModel, CoverCache, QueueListModel, ThumbResult, TrackListModel,
    decode_to_slint_image, spawn_thumbnail_loader,
};
use library_worker::{DbResult, LibraryWorker, RemovalSnapshot, ViewPayload, ViewQuery};
use os_media::OsMediaController;
use resona_audio_engine::{AudioEngineError, RodioAudioEngine};
use resona_core::{
    AudioEngine, PlaybackQueue, PlaybackState, PlayerCommand, PlayerEvent, RepeatMode,
    SessionState, SortDirection, Track, TrackSortField, format_duration_ms,
};
use resona_library_db::{
    ArtworkCache, LibraryPaths, LibraryStore, LibraryWatcher, ScanEvent, ScanProgress, WatchEvent,
    spawn_folder_scan_cancellable,
};
use scan_queue::{ScanQueue, observe_scan_channel};
use session_saver::SessionSaver;
use slint::{
    CloseRequestResponse, Image, ModelRc, Rgba8Pixel, SharedPixelBuffer, SharedString, Timer,
    TimerMode, VecModel, Weak,
};
use souvlaki::{MediaControlEvent, SeekDirection};
use taskbar_controls::TaskbarControls;
use theme_engine::{
    ResonaPalette, ThemeRequest, ThemeUpdate, apply_palette, apply_palette_to_floating,
    base_palette, spawn_theme_worker,
};
use tracing::{debug, error, info, warn};
use tracing_subscriber::EnvFilter;

slint::include_modules!();

const SEEK_GUARD_MS: u64 = 250;
const SEARCH_DEBOUNCE_MS: u64 = 150;
const STATUS_TOAST_DURATION_MS: u64 = 5_000;
const STATUS_TOAST_FADE_MS: u64 = 340;
const FAVORITES_PLAYLIST_ID: i64 = 0;
const APP_XDG_ID: &str = "resona";
const FLOATING_V_MIN_WIDTH: f32 = 180.0;
const FLOATING_V_MIN_HEIGHT: f32 = 200.0;
const FLOATING_V_PREF_MIN_WIDTH: f32 = 188.0;
const FLOATING_V_PREF_MAX_WIDTH: f32 = 224.0;
const FLOATING_V_PREF_MIN_HEIGHT: f32 = 204.0;
const FLOATING_V_PREF_MAX_HEIGHT: f32 = 296.0;
const FLOATING_V_BASE_MIN_HEIGHT: f32 = 240.0;
const FLOATING_V_BASE_MAX_HEIGHT: f32 = 276.0;
const FLOATING_V_BASE_HEIGHT_RATIO: f32 = 0.20;
const FLOATING_V_MAX_WIDTH_RATIO: f32 = 0.30;
const FLOATING_V_MAX_HEIGHT_RATIO: f32 = 0.35;
const FLOATING_V_MAX_WIDTH_CAP: f32 = 320.0;
const FLOATING_V_MAX_HEIGHT_CAP: f32 = 380.0;
const FLOATING_V_NON_COVER_HEIGHT: f32 = 84.0;
const FLOATING_V_OUTER_PADDING_H: f32 = 8.0;
const FLOATING_H_MIN_WIDTH: f32 = 300.0;
const FLOATING_H_MIN_HEIGHT: f32 = 114.0;
const FLOATING_H_PREF_MIN_WIDTH: f32 = 310.0;
const FLOATING_H_PREF_MAX_WIDTH: f32 = 360.0;
const FLOATING_H_PREF_WIDTH_RATIO: f32 = 0.15;
const FLOATING_H_PREF_MIN_HEIGHT: f32 = 116.0;
const FLOATING_H_PREF_MAX_HEIGHT: f32 = 128.0;
const FLOATING_H_PREF_HEIGHT_RATIO: f32 = 0.10;
const FLOATING_H_MAX_WIDTH_RATIO: f32 = 0.35;
const FLOATING_H_MAX_HEIGHT_RATIO: f32 = 0.20;
const FLOATING_H_MAX_WIDTH_CAP: f32 = 460.0;
const FLOATING_H_MAX_HEIGHT_CAP: f32 = 180.0;
const FLOATING_COVER_MIN_ASPECT: f32 = 0.75;
const FLOATING_COVER_MAX_ASPECT: f32 = 1.50;

fn floating_min_size(compact_horizontal: bool) -> (f32, f32) {
    if compact_horizontal {
        (FLOATING_H_MIN_WIDTH, FLOATING_H_MIN_HEIGHT)
    } else {
        (FLOATING_V_MIN_WIDTH, FLOATING_V_MIN_HEIGHT)
    }
}

fn sanitize_scale_factor(scale_factor: f32) -> f32 {
    if scale_factor.is_finite() && scale_factor > 0.0 {
        scale_factor
    } else {
        1.0
    }
}

fn normalize_cover_aspect(aspect: f32) -> f32 {
    if aspect.is_finite() && aspect > 0.0 {
        aspect.clamp(FLOATING_COVER_MIN_ASPECT, FLOATING_COVER_MAX_ASPECT)
    } else {
        1.0
    }
}

fn cover_aspect_from_image(has_cover: bool, cover: &Image) -> f32 {
    if !has_cover {
        return 1.0;
    }
    let size = cover.size();
    if size.width == 0 || size.height == 0 {
        return 1.0;
    }
    normalize_cover_aspect(size.width as f32 / size.height as f32)
}

fn close_floating_and_unhide_main(ui: &AppWindow, state: &mut AppState, hide_floating: bool) {
    state.floating_player_open = false;
    ui.set_floating_player_open(false);
    if let Some(floating) = &state.floating_player {
        floating.set_marquee_active(false);
    }
    // Mostrar primero la ventana principal para conservar el keepalive del event loop de Slint.
    if let Err(err) = ui.show() {
        warn!(%err, "No se pudo restaurar la ventana principal");
    }
    ui.window().set_minimized(false);
    if hide_floating && let Some(floating) = &state.floating_player {
        let _ = floating.hide();
    }
}

fn compute_floating_max_logical_size(
    phys_screen_width: u32,
    phys_screen_height: u32,
    scale_factor: f32,
    compact_horizontal: bool,
) -> (f32, f32) {
    let sf = sanitize_scale_factor(scale_factor);
    let logical_w = phys_screen_width as f32 / sf;
    let logical_h = phys_screen_height as f32 / sf;
    let (min_w, min_h) = floating_min_size(compact_horizontal);
    let (max_w, max_h) = if compact_horizontal {
        (
            (logical_w * FLOATING_H_MAX_WIDTH_RATIO)
                .round()
                .min(FLOATING_H_MAX_WIDTH_CAP),
            (logical_h * FLOATING_H_MAX_HEIGHT_RATIO)
                .round()
                .min(FLOATING_H_MAX_HEIGHT_CAP),
        )
    } else {
        (
            (logical_w * FLOATING_V_MAX_WIDTH_RATIO)
                .round()
                .min(FLOATING_V_MAX_WIDTH_CAP),
            (logical_h * FLOATING_V_MAX_HEIGHT_RATIO)
                .round()
                .min(FLOATING_V_MAX_HEIGHT_CAP),
        )
    };
    (max_w.max(min_w), max_h.max(min_h))
}

fn compute_floating_target_logical_size(
    phys_screen_width: u32,
    phys_screen_height: u32,
    scale_factor: f32,
    compact_horizontal: bool,
    cover_aspect: f32,
) -> (f32, f32) {
    let sf = sanitize_scale_factor(scale_factor);
    let logical_w = phys_screen_width as f32 / sf;
    let logical_h = phys_screen_height as f32 / sf;
    let (min_w, min_h) = floating_min_size(compact_horizontal);
    let (max_w, max_h) = compute_floating_max_logical_size(
        phys_screen_width,
        phys_screen_height,
        sf,
        compact_horizontal,
    );

    if compact_horizontal {
        let target_w = (logical_w * FLOATING_H_PREF_WIDTH_RATIO)
            .round()
            .clamp(FLOATING_H_PREF_MIN_WIDTH, FLOATING_H_PREF_MAX_WIDTH)
            .clamp(min_w, max_w);
        let target_h = (logical_h * FLOATING_H_PREF_HEIGHT_RATIO)
            .round()
            .clamp(FLOATING_H_PREF_MIN_HEIGHT, FLOATING_H_PREF_MAX_HEIGHT)
            .clamp(min_h, max_h);
        (target_w, target_h)
    } else {
        let aspect = normalize_cover_aspect(cover_aspect);
        let base_h = (logical_h * FLOATING_V_BASE_HEIGHT_RATIO)
            .round()
            .clamp(FLOATING_V_BASE_MIN_HEIGHT, FLOATING_V_BASE_MAX_HEIGHT);
        let ideal_cover_side = (base_h - FLOATING_V_NON_COVER_HEIGHT).max(0.0);
        let target_w = (ideal_cover_side + FLOATING_V_OUTER_PADDING_H)
            .clamp(FLOATING_V_PREF_MIN_WIDTH, FLOATING_V_PREF_MAX_WIDTH)
            .clamp(min_w, max_w);
        let actual_cover_w = (target_w - FLOATING_V_OUTER_PADDING_H).max(0.0);
        let target_h = ((actual_cover_w / aspect).round() + FLOATING_V_NON_COVER_HEIGHT)
            .clamp(FLOATING_V_PREF_MIN_HEIGHT, FLOATING_V_PREF_MAX_HEIGHT)
            .clamp(min_h, max_h);
        (target_w, target_h)
    }
}

fn push_floating_winit_geometry(
    floating: &FloatingPlayerWindow,
    compact_horizontal: bool,
    max_w: f32,
    max_h: f32,
    target_w: f32,
    target_h: f32,
) {
    use slint::winit_030::{WinitWindowAccessor, winit};

    let (min_w, min_h) = floating_min_size(compact_horizontal);
    let window = floating.window();
    window.with_winit_window(|win| {
        win.set_min_inner_size(Some(winit::dpi::LogicalSize::new(
            f64::from(min_w),
            f64::from(min_h),
        )));
        win.set_max_inner_size(Some(winit::dpi::LogicalSize::new(
            f64::from(max_w),
            f64::from(max_h),
        )));
        let _ = win.request_inner_size(winit::dpi::LogicalSize::new(
            f64::from(target_w),
            f64::from(target_h),
        ));
    });
    window.set_size(slint::LogicalSize::new(target_w, target_h));
}

fn apply_floating_window_geometry(
    floating: &FloatingPlayerWindow,
    compact_horizontal: bool,
    phys_w: u32,
    phys_h: u32,
    scale_factor: f32,
    cover_aspect: f32,
) {
    let (max_w, max_h) =
        compute_floating_max_logical_size(phys_w, phys_h, scale_factor, compact_horizontal);
    let (target_w, target_h) = compute_floating_target_logical_size(
        phys_w,
        phys_h,
        scale_factor,
        compact_horizontal,
        cover_aspect,
    );

    floating.set_compact_horizontal(compact_horizontal);
    floating.set_max_window_width(max_w);
    floating.set_max_window_height(max_h);
    push_floating_winit_geometry(
        floating,
        compact_horizontal,
        max_w,
        max_h,
        target_w,
        target_h,
    );

    // Reconfirmar tras el commit asíncrono de Wayland/Mutter sin pisar un cambio rápido.
    let floating_weak = floating.as_weak();
    Timer::single_shot(Duration::from_millis(35), move || {
        if let Some(floating) = floating_weak.upgrade()
            && floating.get_compact_horizontal() == compact_horizontal
        {
            push_floating_winit_geometry(
                &floating,
                compact_horizontal,
                max_w,
                max_h,
                target_w,
                target_h,
            );
        }
    });
}

fn detect_monitor_metrics_via_winit(window: &slint::Window) -> Option<(u32, u32, f32)> {
    use slint::winit_030::WinitWindowAccessor;

    window.with_winit_window(|win| {
        let monitor = win
            .current_monitor()
            .or_else(|| win.primary_monitor())
            .or_else(|| win.available_monitors().next())?;
        let size = monitor.size();
        if size.width == 0 || size.height == 0 {
            return None;
        }
        let sf = sanitize_scale_factor(monitor.scale_factor() as f32);
        Some((size.width, size.height, sf))
    })?
}

fn detect_monitor_metrics(window: &slint::Window) -> (u32, u32, f32) {
    if let Some(metrics) = detect_monitor_metrics_via_winit(window) {
        return metrics;
    }
    let sf = sanitize_scale_factor(window.scale_factor());
    let (w, h) = detect_monitor_physical_size(window);
    (w, h, sf)
}

#[cfg(target_os = "windows")]
fn detect_monitor_physical_size(window: &slint::Window) -> (u32, u32) {
    use std::ffi::c_void;

    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use windows::Win32::Foundation::HWND;
    use windows::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
    };
    use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN};

    let handle = window.window_handle();
    if let Ok(raw) = handle.window_handle()
        && let RawWindowHandle::Win32(win32) = raw.as_raw()
    {
        let hwnd = HWND(win32.hwnd.get() as *mut c_void);
        // SAFETY: `hwnd` es el identificador Win32 válido de la ventana principal.
        let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
        if !monitor.is_invalid() {
            let mut info = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            // SAFETY: `info.cbSize` está inicializado correctamente.
            if unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool() {
                let w = info.rcMonitor.right.saturating_sub(info.rcMonitor.left);
                let h = info.rcMonitor.bottom.saturating_sub(info.rcMonitor.top);
                if w > 0 && h > 0 {
                    return (w as u32, h as u32);
                }
            }
        }
    }

    // SAFETY: consulta de métricas del monitor principal.
    let cx = unsafe { GetSystemMetrics(SM_CXSCREEN) };
    let cy = unsafe { GetSystemMetrics(SM_CYSCREEN) };
    if cx > 0 && cy > 0 {
        (cx as u32, cy as u32)
    } else {
        (1920, 1080)
    }
}

#[cfg(not(target_os = "windows"))]
fn detect_monitor_physical_size(_window: &slint::Window) -> (u32, u32) {
    (1920, 1080)
}

/// Estado compartido sin locks para coordinar Silent Scrubbing entre UI y puente de eventos.
#[derive(Clone)]
struct ScrubState {
    app_start: Instant,
    current_duration_ms: Arc<AtomicU64>,
    last_position_ms: Arc<AtomicU64>,
    is_scrubbing: Arc<AtomicBool>,
    seek_guard_until_ms: Arc<AtomicU64>,
}

impl ScrubState {
    fn new(initial_position_ms: u64) -> Self {
        Self {
            app_start: Instant::now(),
            current_duration_ms: Arc::new(AtomicU64::new(0)),
            last_position_ms: Arc::new(AtomicU64::new(initial_position_ms)),
            is_scrubbing: Arc::new(AtomicBool::new(false)),
            seek_guard_until_ms: Arc::new(AtomicU64::new(0)),
        }
    }

    fn now_ms(&self) -> u64 {
        self.app_start.elapsed().as_millis() as u64
    }

    fn reset(&self) {
        self.clear_scrub_guard();
        self.last_position_ms.store(0, Ordering::Release);
    }

    fn clear_scrub_guard(&self) {
        self.is_scrubbing.store(false, Ordering::Release);
        self.seek_guard_until_ms.store(0, Ordering::Release);
    }

    fn should_ignore_progress(&self) -> bool {
        self.is_scrubbing.load(Ordering::Acquire)
            || self.now_ms() < self.seek_guard_until_ms.load(Ordering::Acquire)
    }

    fn arm_seek_guard(&self) {
        let until = self.now_ms().saturating_add(SEEK_GUARD_MS);
        self.seek_guard_until_ms.store(until, Ordering::Release);
    }
}

struct ModelsBundle {
    covers: Rc<RefCell<CoverCache>>,
    tracks: Rc<TrackListModel>,
    albums: Rc<AlbumGridModel>,
    artists: Rc<ArtistListModel>,
    playlists: Rc<VecModel<PlaylistItem>>,
    folders: Rc<VecModel<FolderItem>>,
    queue: Rc<QueueListModel>,
}

enum PendingConfirmAction {
    DeletePlaylist(i64),
    RemoveFolder(PathBuf),
    ClearLibrary,
}

struct AppState {
    models: ModelsBundle,
    queue: PlaybackQueue,
    active_section: String,
    sort_field: TrackSortField,
    sort_dir: SortDirection,
    detail_album: Option<String>,
    detail_artist: Option<String>,
    active_playlist_id: Option<i64>,
    picker_track_id: Option<i64>,
    pending_confirm: Option<PendingConfirmAction>,
    active_track_id: Option<i64>,
    active_artwork_hash: Option<String>,
    extracted_palettes: Option<(ResonaPalette, ResonaPalette)>,
    theme_tx: Option<Sender<ThemeRequest>>,
    artwork_cache: ArtworkCache,
    os_media: Option<OsMediaController>,
    taskbar_controls: Option<TaskbarControls>,
    floating_player: Option<FloatingPlayerWindow>,
    floating_player_open: bool,
    floating_compact_horizontal: bool,
    floating_cover_aspect: f32,
    watcher: Option<LibraryWatcher>,
    session_saver: SessionSaver,
    library_worker: LibraryWorker,
    view_generation: u64,
    dark_mode: bool,
    dynamic_color: bool,
    language_pref: LanguagePref,
    effective_lang: Rc<Cell<EffectiveLang>>,
    now_playing_open: bool,
    volume: f32,
    is_muted: bool,
    queue_open: bool,
    auto_advancing: bool,
    consecutive_load_failures: usize,
    pending_resume_position_ms: Option<u64>,
}

fn runtime_shuffle_seed() -> u64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0x5245_534F_4E41_0004);
    let pid = u64::from(std::process::id());
    nanos ^ pid.rotate_left(17) ^ 0x9E37_79B9_7F4A_7C15
}

fn sanitize_restored_position_ms(saved_ms: u64, duration_ms: u64) -> u64 {
    if duration_ms > 0 {
        if saved_ms >= duration_ms { 0 } else { saved_ms }
    } else {
        saved_ms
    }
}

fn play_command_for_resume(path: PathBuf, resume_position_ms: Option<u64>) -> PlayerCommand {
    match resume_position_ms.filter(|&ms| ms > 0) {
        Some(ms) => PlayerCommand::LoadAndPlayAt {
            path,
            position: Duration::from_millis(ms),
        },
        None => PlayerCommand::LoadAndPlay(path),
    }
}

fn apply_position_to_ui(ui: &AppWindow, position_ms: u64, duration_ms: u64) {
    if duration_ms > 0 {
        let ratio = (position_ms as f64 / duration_ms as f64).clamp(0.0, 1.0) as f32;
        ui.set_progress(ratio);
        ui.set_duration_text(SharedString::from(format_duration_ms(duration_ms)));
    } else {
        ui.set_progress(0.0);
    }
    ui.set_elapsed_text(SharedString::from(format_duration_ms(position_ms)));
}

fn start_playback_of_current(
    ui: &AppWindow,
    state: &mut AppState,
    engine: &RodioAudioEngine,
    scrub: &ScrubState,
    track: Track,
) {
    let resume_ms = state.pending_resume_position_ms.take().filter(|&ms| ms > 0);
    scrub.clear_scrub_guard();
    scrub
        .current_duration_ms
        .store(track.duration_ms, Ordering::Release);
    scrub
        .last_position_ms
        .store(resume_ms.unwrap_or(0), Ordering::Release);
    state.display_track(ui, &track);
    if let Some(ms) = resume_ms {
        apply_position_to_ui(ui, ms, track.duration_ms);
    }
    dispatch_engine_command(engine, play_command_for_resume(track.path, resume_ms));
    persist_session(state, scrub);
}

fn next_track_after_auto_advance_error(
    queue: &mut PlaybackQueue,
    consecutive_failures: &mut usize,
) -> Option<Track> {
    *consecutive_failures = consecutive_failures.saturating_add(1);
    if queue.repeat_mode() == RepeatMode::One
        || queue.is_empty()
        || *consecutive_failures >= queue.len()
    {
        return None;
    }
    queue.on_track_ended().cloned()
}

impl AppState {
    fn lang(&self) -> EffectiveLang {
        self.effective_lang.get()
    }

    fn sync_queue_model(&self) {
        let ordered: Vec<Track> = self.queue.ordered_tracks().into_iter().cloned().collect();
        self.models
            .queue
            .sync(ordered, self.queue.current_position());
    }

    fn current_palette(&self) -> ResonaPalette {
        if self.dynamic_color
            && let Some((dark, light)) = self.extracted_palettes
        {
            if self.dark_mode { dark } else { light }
        } else {
            base_palette(self.dark_mode)
        }
    }

    fn apply_current_theme(&self, ui: &AppWindow) {
        let palette = self.current_palette();
        apply_palette(ui, &palette);
        if let Some(floating) = &self.floating_player {
            apply_palette_to_floating(floating, &palette);
        }
    }

    fn sync_floating_player_from_ui(&mut self, ui: &AppWindow) {
        if !self.floating_player_open {
            return;
        }
        let has_hi_res = ui.get_has_hi_res_cover();
        let has_cover = has_hi_res || ui.get_has_current_cover();
        let cover = if has_hi_res {
            ui.get_hi_res_cover()
        } else {
            ui.get_current_cover()
        };
        let new_aspect = cover_aspect_from_image(has_cover, &cover);
        let aspect_changed = (new_aspect - self.floating_cover_aspect).abs() > 0.02;
        if aspect_changed {
            self.floating_cover_aspect = new_aspect;
        }

        let Some(floating) = &self.floating_player else {
            return;
        };
        floating.set_current_title(ui.get_current_title());
        floating.set_current_artist(ui.get_current_artist());
        floating.set_has_cover(has_cover);
        floating.set_cover(cover);
        floating.set_is_playing(ui.get_is_playing());
        floating.set_progress(ui.get_progress());
        floating.set_elapsed_text(ui.get_elapsed_text());
        floating.set_duration_text(ui.get_duration_text());
        floating.set_compact_horizontal(self.floating_compact_horizontal);
        floating.set_marquee_active(true);

        if aspect_changed && !self.floating_compact_horizontal {
            let (phys_w, phys_h, sf) = detect_monitor_metrics(floating.window());
            apply_floating_window_geometry(floating, false, phys_w, phys_h, sf, new_aspect);
        }
    }

    fn ensure_os_media(&mut self, ui: &AppWindow, playback_state: PlaybackState, pos_ms: u64) {
        if self.os_media.is_none()
            && let Some(mut controller) = attach_os_media(ui)
        {
            if let Some(track) = self.queue.current() {
                let cover_path = track
                    .artwork_hash
                    .as_deref()
                    .and_then(|hash| self.artwork_cache.thumbnail_path(hash));
                controller.sync_metadata(track, cover_path.as_deref());
            }
            controller.sync_playback(playback_state, pos_ms);
            self.os_media = Some(controller);
        }

        if self.taskbar_controls.is_none()
            && let Some(mut controls) =
                TaskbarControls::new(ui, playback_state == PlaybackState::Playing, self.lang())
        {
            controls.sync_track(self.queue.current(), self.lang());
            self.taskbar_controls = Some(controls);
        }
    }

    fn display_track(&mut self, ui: &AppWindow, track: &Track) {
        let lang = self.lang();
        self.active_track_id = Some(track.id);
        self.models.tracks.set_active_track_id(Some(track.id));
        self.active_artwork_hash = track.artwork_hash.clone();

        ui.set_selected_track_id(track.id as i32);
        ui.set_has_active_track(track.id >= 0);
        ui.set_current_is_favorite(self.models.tracks.is_favorite(track.id));
        ui.set_current_title(SharedString::from(track.title.as_str()));
        ui.set_current_artist(SharedString::from(i18n::display_track_artist(track, lang)));
        ui.set_current_album(SharedString::from(i18n::display_track_album(track, lang)));
        ui.set_progress(0.0);
        ui.set_elapsed_text(SharedString::from("0:00"));
        ui.set_duration_text(SharedString::from(track.formatted_duration()));
        ui.set_error_message(SharedString::from(""));
        ui.set_has_hi_res_cover(false);
        ui.set_hi_res_cover(Image::default());

        if let Some(hash) = track.artwork_hash.as_deref()
            && let Some(cover) = self.models.covers.borrow_mut().get_or_request(hash)
        {
            ui.set_has_current_cover(true);
            ui.set_current_cover(cover);
        } else {
            ui.set_has_current_cover(false);
            ui.set_current_cover(Image::default());
        }

        if let Some(tx) = &self.theme_tx {
            let _ = tx.send(ThemeRequest {
                track_id: track.id,
                audio_path: track.path.clone(),
                artwork_hash: track.artwork_hash.clone(),
            });
        }

        self.ensure_os_media(ui, PlaybackState::Stopped, 0);
        if let Some(os_media) = self.os_media.as_mut() {
            let cover_path = track
                .artwork_hash
                .as_deref()
                .and_then(|hash| self.artwork_cache.thumbnail_path(hash));
            os_media.sync_metadata(track, cover_path.as_deref());
        }
        if let Some(taskbar_controls) = self.taskbar_controls.as_mut() {
            taskbar_controls.sync_track(Some(track), lang);
        }
        self.sync_floating_player_from_ui(ui);
    }

    fn shutdown(&mut self) {
        if let Some(floating) = self.floating_player.take() {
            floating.set_marquee_active(false);
            let _ = floating.hide();
        }
        self.floating_player_open = false;
        self.taskbar_controls.take();
        self.os_media.take();
        if let Some(mut watcher) = self.watcher.take() {
            watcher.shutdown();
        }
        self.theme_tx.take();
        self.models.covers.borrow_mut().close();
        self.library_worker.shutdown();
        self.session_saver.flush_and_shutdown();
    }

    fn snapshot_session(&self, last_position_ms: u64) -> SessionState {
        SessionState {
            volume: self.volume,
            shuffle: self.queue.shuffle(),
            repeat_mode: self.queue.repeat_mode(),
            last_track_path: self.queue.current().map(|t| t.path.clone()),
            last_position_ms,
            dark_mode: self.dark_mode,
            dynamic_color: self.dynamic_color,
            language: self.language_pref.as_code().to_owned(),
        }
    }
}

fn schedule_queue_sync(ui_weak: &Weak<AppWindow>) {
    let ui_weak = ui_weak.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = ui_weak.upgrade() {
            ui.invoke_sync_queue_ui(false);
        }
    });
}

fn schedule_queue_sync_and_follow(ui_weak: &Weak<AppWindow>) {
    let ui_weak = ui_weak.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = ui_weak.upgrade() {
            ui.invoke_sync_queue_ui(true);
        }
    });
}

fn sort_field_key(field: TrackSortField) -> &'static str {
    match field {
        TrackSortField::Title => "title",
        TrackSortField::Artist => "artist",
        TrackSortField::Album => "album",
        TrackSortField::Duration => "duration",
    }
}

fn parse_sort_field(key: &str) -> TrackSortField {
    match key {
        "artist" => TrackSortField::Artist,
        "album" => TrackSortField::Album,
        "duration" => TrackSortField::Duration,
        _ => TrackSortField::Title,
    }
}

fn build_view_query(ui: &AppWindow, state: &AppState) -> ViewQuery {
    match state.active_section.as_str() {
        "albums" => ViewQuery::Albums {
            query: ui.get_album_search_query().as_str().to_owned(),
            detail_album: state.detail_album.clone(),
        },
        "artists" => ViewQuery::Artists {
            query: ui.get_artist_search_query().as_str().to_owned(),
            detail_artist: state.detail_artist.clone(),
        },
        "playlists" => ViewQuery::Playlists {
            active_playlist_id: state.active_playlist_id,
        },
        "settings" => ViewQuery::Settings,
        _ => ViewQuery::Songs {
            query: ui.get_search_query().as_str().to_owned(),
            sort_field: state.sort_field,
            sort_dir: state.sort_dir,
        },
    }
}

fn schedule_active_view_refresh(ui: &AppWindow, state: &mut AppState) {
    let query = build_view_query(ui, state);
    state.view_generation = state.library_worker.request_view(query);
}

fn apply_playlists_sidebar_data(
    ui: &AppWindow,
    state: &mut AppState,
    playlists: Vec<resona_core::Playlist>,
    favorites_count: usize,
) -> Option<String> {
    let lang = state.lang();
    let favorites_name = i18n::favorites_playlist_name(lang);
    let valid_user_selection = state
        .active_playlist_id
        .is_some_and(|id| id == FAVORITES_PLAYLIST_ID || playlists.iter().any(|p| p.id == id));
    if !valid_user_selection {
        state.active_playlist_id = Some(FAVORITES_PLAYLIST_ID);
    }

    let active_name = match state.active_playlist_id {
        Some(FAVORITES_PLAYLIST_ID) => Some(favorites_name.to_owned()),
        Some(id) => playlists
            .iter()
            .find(|p| p.id == id)
            .map(|p| p.name.clone()),
        None => None,
    };

    let mut items = Vec::with_capacity(playlists.len() + 1);
    items.push(PlaylistItem {
        id: FAVORITES_PLAYLIST_ID as i32,
        name: SharedString::from(favorites_name),
        track_count_label: SharedString::from(i18n::track_count_label(favorites_count, lang)),
        is_favorites: true,
    });
    for p in playlists {
        items.push(PlaylistItem {
            id: p.id as i32,
            name: SharedString::from(p.name),
            track_count_label: SharedString::from(i18n::track_count_label(
                p.track_count as usize,
                lang,
            )),
            is_favorites: false,
        });
    }
    state.models.playlists.set_vec(items);
    let active_id = state.active_playlist_id.unwrap_or(FAVORITES_PLAYLIST_ID);
    ui.set_active_playlist_id(active_id as i32);
    active_name
}

fn apply_view_payload(ui: &AppWindow, state: &mut AppState, payload: ViewPayload) {
    let lang = state.lang();
    match payload {
        ViewPayload::Songs(tracks) => {
            if !matches!(state.active_section.as_str(), "songs" | "home") {
                return;
            }
            let count = tracks.len() as i32;
            state.models.tracks.set_tracks(tracks);
            ui.set_track_count(count);
        }
        ViewPayload::Albums(albums) => {
            if state.active_section != "albums" || state.detail_album.is_some() {
                return;
            }
            ui.set_in_detail_view(false);
            state.models.albums.set_albums(albums);
        }
        ViewPayload::AlbumDetail { title_key, tracks } => {
            if state.active_section != "albums"
                || state.detail_album.as_deref() != Some(title_key.as_str())
            {
                return;
            }
            let count = tracks.len();
            state.models.tracks.set_tracks(tracks);
            ui.set_in_detail_view(true);
            ui.set_detail_title(SharedString::from(i18n::display_album_str(
                Some(title_key.as_str()),
                lang,
            )));
            ui.set_detail_subtitle(SharedString::from(i18n::track_count_label(count, lang)));
            ui.set_track_count(count as i32);
        }
        ViewPayload::Artists(artists) => {
            if state.active_section != "artists" || state.detail_artist.is_some() {
                return;
            }
            ui.set_in_detail_view(false);
            state.models.artists.set_artists(artists);
        }
        ViewPayload::ArtistDetail { name_key, tracks } => {
            if state.active_section != "artists"
                || state.detail_artist.as_deref() != Some(name_key.as_str())
            {
                return;
            }
            let count = tracks.len();
            state.models.tracks.set_tracks(tracks);
            ui.set_in_detail_view(true);
            ui.set_detail_title(SharedString::from(i18n::display_artist_str(
                Some(name_key.as_str()),
                lang,
            )));
            ui.set_detail_subtitle(SharedString::from(i18n::track_count_label(count, lang)));
            ui.set_track_count(count as i32);
        }
        ViewPayload::Playlists {
            playlists,
            favorites_count,
            active_playlist_id,
            tracks,
        } => {
            if state.active_section != "playlists" {
                return;
            }
            state.active_playlist_id = active_playlist_id;
            let active_name = apply_playlists_sidebar_data(ui, state, playlists, favorites_count)
                .unwrap_or_default();
            ui.set_detail_title(SharedString::from(active_name));
            ui.set_track_count(tracks.len() as i32);
            state.models.tracks.set_tracks(tracks);
        }
        ViewPayload::Settings { folders } => {
            let items: Vec<FolderItem> = folders
                .into_iter()
                .map(|p| FolderItem {
                    path: SharedString::from(p.to_string_lossy().into_owned()),
                })
                .collect();
            state.models.folders.set_vec(items);
        }
    }
}

/// Actualiza únicamente la lista lateral de playlists (con "Mis favoritos" siempre primero)
/// sin sobrescribir `models.tracks`.
fn refresh_playlists_list(
    ui: &AppWindow,
    state: &mut AppState,
    library: &LibraryStore,
) -> Option<String> {
    let favorites_count = library
        .list_favorite_track_ids()
        .map(|s| s.len())
        .unwrap_or(0);
    match library.list_playlists() {
        Ok(playlists) => apply_playlists_sidebar_data(ui, state, playlists, favorites_count),
        Err(err) => {
            error!(%err, "Error cargando playlists");
            None
        }
    }
}

fn refresh_folders_view(state: &AppState, library: &LibraryStore) {
    if let Ok(folders) = library.list_library_folders() {
        let items: Vec<FolderItem> = folders
            .into_iter()
            .map(|p| FolderItem {
                path: SharedString::from(p.to_string_lossy().into_owned()),
            })
            .collect();
        state.models.folders.set_vec(items);
    }
}

fn persist_session(state: &AppState, scrub: &ScrubState) {
    let snapshot = state.snapshot_session(scrub.last_position_ms.load(Ordering::Acquire));
    state.session_saver.schedule(snapshot);
}

fn open_confirm_dialog(
    ui: &AppWindow,
    state: &mut AppState,
    action: PendingConfirmAction,
    title: &str,
    message: impl Into<String>,
    confirm_label: &str,
) {
    state.pending_confirm = Some(action);
    ui.set_confirm_dialog_title(SharedString::from(title));
    ui.set_confirm_dialog_message(SharedString::from(message.into()));
    ui.set_confirm_dialog_confirm_label(SharedString::from(confirm_label));
    ui.set_confirm_dialog_open(true);
}

fn sync_after_library_removal_snapshot(
    ui: &AppWindow,
    ui_weak: &Weak<AppWindow>,
    state: &mut AppState,
    engine: &RodioAudioEngine,
    scrub: &ScrubState,
    snapshot: RemovalSnapshot,
) {
    let lang = state.lang();
    let remaining_ids = snapshot.remaining_ids;
    state
        .models
        .tracks
        .set_favorites(snapshot.remaining_favorites);

    let active_removed = state
        .active_track_id
        .is_some_and(|id| !remaining_ids.contains(&id));
    if active_removed || remaining_ids.is_empty() {
        dispatch_engine_command(engine, PlayerCommand::Stop);
        scrub.reset();
        state.pending_resume_position_ms = None;
        state.queue.clear();
        state.active_track_id = None;
        state.active_artwork_hash = None;
        state.extracted_palettes = None;
        state.models.tracks.set_active_track_id(None);
        ui.set_selected_track_id(-1);
        ui.set_has_active_track(false);
        ui.set_current_is_favorite(false);
        ui.set_is_playing(false);
        ui.set_has_current_cover(false);
        ui.set_current_cover(Image::default());
        ui.set_has_hi_res_cover(false);
        ui.set_hi_res_cover(Image::default());
        ui.set_progress(0.0);
        ui.set_elapsed_text(SharedString::from("0:00"));
        ui.set_duration_text(SharedString::from("0:00"));
        ui.set_current_title(SharedString::from(i18n::not_playing(lang)));
        ui.set_current_artist(SharedString::from(i18n::select_a_track(lang)));
        ui.set_current_album(SharedString::from(""));
        state.apply_current_theme(ui);
        if let Some(os_media) = state.os_media.as_mut() {
            os_media.sync_playback(PlaybackState::Stopped, 0);
        }
        if let Some(taskbar_controls) = state.taskbar_controls.as_mut() {
            taskbar_controls.sync_track(None, lang);
            taskbar_controls.sync_playback(PlaybackState::Stopped);
        }
        state.sync_floating_player_from_ui(ui);
    } else {
        let filtered: Vec<Track> = state
            .queue
            .ordered_tracks()
            .into_iter()
            .filter(|t| remaining_ids.contains(&t.id))
            .cloned()
            .collect();
        let active_id = state.active_track_id;
        let start_idx = active_id.and_then(|id| filtered.iter().position(|t| t.id == id));
        state.queue.set_tracks(filtered, start_idx);
    }

    state.detail_album = None;
    state.detail_artist = None;
    let folder_items: Vec<FolderItem> = snapshot
        .folders
        .into_iter()
        .map(|p| FolderItem {
            path: SharedString::from(p.to_string_lossy().into_owned()),
        })
        .collect();
    state.models.folders.set_vec(folder_items);
    apply_playlists_sidebar_data(ui, state, snapshot.playlists, snapshot.favorites_count);
    schedule_active_view_refresh(ui, state);
    persist_session(state, scrub);
    schedule_queue_sync(ui_weak);
}

fn format_scan_progress(progress: &ScanProgress, lang: EffectiveLang) -> (f32, String) {
    i18n::scan_progress_text(progress, lang)
}

fn format_scan_summary(progress: &ScanProgress, lang: EffectiveLang) -> String {
    i18n::scan_summary_text(progress, lang)
}

thread_local! {
    static UI_WEAK_FOR_ENGINE: RefCell<Option<Weak<AppWindow>>> = const { RefCell::new(None) };
}

fn dispatch_engine_command(engine: &RodioAudioEngine, command: PlayerCommand) {
    let err = match engine.send_command(command.clone()) {
        Ok(()) => return,
        Err(err) => err,
    };
    error!(%err, "No se pudo enviar comando al motor de audio");

    if matches!(err, AudioEngineError::ChannelClosed) {
        let restart_res = engine.restart();
        let retry_res = if restart_res.is_ok() {
            engine.send_command(command)
        } else {
            Ok(())
        };

        UI_WEAK_FOR_ENGINE.with(|slot| {
            let Some(ui_weak) = slot.borrow().clone() else {
                return;
            };
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let lang =
                i18n::resolve_language(LanguagePref::from_code(ui.get_language_pref().as_str()));
            match (&restart_res, &retry_res) {
                (Ok(()), Ok(())) => {
                    ui.set_error_message(SharedString::from(i18n::audio_engine_restarted(lang)));
                }
                (Err(r_err), _) => {
                    error!(%r_err, "No se pudo reiniciar el motor de audio");
                    ui.set_error_message(SharedString::from(i18n::audio_engine_restart_failed(
                        r_err, lang,
                    )));
                }
                (Ok(()), Err(s_err)) => {
                    error!(%s_err, "Falló el reenvío tras reiniciar el motor de audio");
                    ui.set_error_message(SharedString::from(i18n::audio_engine_restart_failed(
                        s_err, lang,
                    )));
                }
            }
        });
    }
}

fn title_from_path(path: &Path, lang: EffectiveLang) -> String {
    path.file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| i18n::untitled_file(lang))
        .to_owned()
}

fn spawn_ui_bridge(
    ui_weak: Weak<AppWindow>,
    event_rx: Receiver<PlayerEvent>,
    scrub: ScrubState,
) -> Result<JoinHandle<()>> {
    thread::Builder::new()
        .name("resona-ui-bridge".into())
        .spawn(move || {
            while let Ok(event) = event_rx.recv() {
                let ui_weak = ui_weak.clone();
                let scrub = scrub.clone();

                let _ = slint::invoke_from_event_loop(move || {
                    let Some(ui) = ui_weak.upgrade() else {
                        return;
                    };
                    let lang = i18n::resolve_language(LanguagePref::from_code(
                        ui.get_language_pref().as_str(),
                    ));

                    match event {
                        PlayerEvent::StateChanged(state) => {
                            let encoded = match state {
                                PlaybackState::Stopped => 0,
                                PlaybackState::Playing => 1,
                                PlaybackState::Paused => 2,
                            };
                            ui.set_is_playing(state == PlaybackState::Playing);
                            ui.invoke_playback_state_synced(encoded);
                        }
                        PlayerEvent::TrackLoaded { path, duration_ms } => {
                            scrub.clear_scrub_guard();
                            if duration_ms > 0 {
                                scrub
                                    .current_duration_ms
                                    .store(duration_ms, Ordering::Release);
                                ui.set_duration_text(SharedString::from(format_duration_ms(
                                    duration_ms,
                                )));
                            }
                            if ui.get_current_title().is_empty() {
                                ui.set_current_title(SharedString::from(title_from_path(
                                    &path, lang,
                                )));
                            }
                            ui.set_error_message(SharedString::from(""));
                            ui.invoke_playback_state_synced(1);
                            ui.invoke_track_loaded_synced();
                        }
                        PlayerEvent::Progress {
                            position_ms,
                            duration_ms,
                        } => {
                            if duration_ms > 0 {
                                scrub
                                    .current_duration_ms
                                    .store(duration_ms, Ordering::Release);
                                ui.set_duration_text(SharedString::from(format_duration_ms(
                                    duration_ms,
                                )));
                            }

                            if scrub.should_ignore_progress() {
                                return;
                            }

                            scrub.last_position_ms.store(position_ms, Ordering::Release);
                            if duration_ms > 0 {
                                let ratio = (position_ms as f64 / duration_ms as f64)
                                    .clamp(0.0, 1.0)
                                    as f32;
                                ui.set_progress(ratio);
                                if ui.get_floating_player_open() {
                                    ui.invoke_floating_sync_progress(ratio);
                                }
                            } else {
                                ui.set_progress(0.0);
                                if ui.get_floating_player_open() {
                                    ui.invoke_floating_sync_progress(0.0);
                                }
                            }
                            ui.set_elapsed_text(SharedString::from(format_duration_ms(
                                position_ms,
                            )));
                        }
                        PlayerEvent::TrackEnded => {
                            scrub.reset();
                            ui.set_is_playing(false);
                            ui.set_progress(0.0);
                            ui.set_elapsed_text(SharedString::from("0:00"));
                            ui.invoke_playback_state_synced(0);
                            ui.invoke_track_ended_received();
                        }
                        PlayerEvent::VolumeChanged(volume) => {
                            ui.set_volume(volume);
                            ui.set_is_muted(volume <= 0.001);
                        }
                        PlayerEvent::Error(message) => {
                            warn!(%message, "Error emitido por el motor de audio");
                            ui.invoke_playback_error_received(SharedString::from(
                                i18n::map_audio_error(&message, lang),
                            ));
                        }
                    }
                });
            }
            info!("Hilo puente 'resona-ui-bridge' finalizado");
        })
        .context("No se pudo iniciar el hilo puente UI-audio")
}

struct AppContext {
    state: Rc<RefCell<AppState>>,
    library: Rc<RefCell<LibraryStore>>,
    library_paths: LibraryPaths,
    engine: Arc<RodioAudioEngine>,
    scrub: ScrubState,
    thumb_rx: Receiver<ThumbResult>,
    theme_rx: Receiver<ThemeUpdate>,
    db_rx: Receiver<DbResult>,
    search_debounce_timer: Rc<Timer>,
    scan_queue: Rc<RefCell<ScanQueue>>,
}

fn spawn_scan_worker_ui(
    ui: &AppWindow,
    ui_weak: Weak<AppWindow>,
    library_paths: &LibraryPaths,
    lang: EffectiveLang,
    folder: PathBuf,
    cancel: Arc<AtomicBool>,
) {
    ui.set_is_scanning(true);
    ui.set_scan_progress(0.0);
    ui.invoke_show_status_toast(SharedString::from(i18n::scan_preparing(lang)));

    let scanned_folder = folder.to_string_lossy().into_owned();
    let scan_rx = match spawn_folder_scan_cancellable(library_paths.clone(), folder, cancel, true) {
        Ok(rx) => rx,
        Err(err) => {
            ui.set_is_scanning(false);
            ui.invoke_clear_status_toast();
            ui.set_error_message(SharedString::from(i18n::err_scan_start(&err, lang)));
            let done_weak = ui_weak.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = done_weak.upgrade() {
                    ui.invoke_scan_finished();
                }
            });
            return;
        }
    };

    let _ = thread::Builder::new()
        .name("resona-scan-observer".into())
        .spawn(move || {
            let mut last_refresh_indexed: usize = 0;
            let event_ui_weak = ui_weak.clone();
            let abrupt_ui_weak = ui_weak.clone();
            let finish_ui_weak = ui_weak;
            observe_scan_channel(
                scan_rx,
                move |event| match event {
                    ScanEvent::Progress(progress) => {
                        let should_refresh =
                            progress.indexed.saturating_sub(last_refresh_indexed) >= 100;
                        if should_refresh {
                            last_refresh_indexed = progress.indexed;
                        }
                        let (ratio, text) = format_scan_progress(&progress, lang);
                        let ui_weak = event_ui_weak.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = ui_weak.upgrade() {
                                ui.set_scan_progress(ratio);
                                ui.set_scan_status(SharedString::from(text));
                                if should_refresh {
                                    ui.invoke_search_changed(ui.get_search_query());
                                }
                            }
                        });
                    }
                    ScanEvent::Completed(summary) => {
                        let text = format_scan_summary(&summary, lang);
                        let notify_folder = (summary.indexed > 0).then(|| scanned_folder.clone());
                        let ui_weak = event_ui_weak.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = ui_weak.upgrade() {
                                ui.set_is_scanning(false);
                                ui.set_scan_progress(1.0);
                                ui.invoke_show_status_toast(SharedString::from(text));
                                ui.invoke_search_changed(ui.get_search_query());
                                if let Some(folder) = notify_folder {
                                    ui.invoke_folder_scan_completed(SharedString::from(folder));
                                }
                            }
                        });
                    }
                    ScanEvent::Cancelled(_) => {
                        let ui_weak = event_ui_weak.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = ui_weak.upgrade() {
                                ui.set_is_scanning(false);
                                ui.set_scan_progress(0.0);
                                ui.invoke_clear_status_toast();
                                ui.invoke_search_changed(ui.get_search_query());
                            }
                        });
                    }
                    ScanEvent::Failed(message) => {
                        let error_text = i18n::err_scan_failed(&message, lang);
                        let ui_weak = event_ui_weak.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = ui_weak.upgrade() {
                                ui.set_is_scanning(false);
                                ui.set_scan_progress(0.0);
                                ui.invoke_clear_status_toast();
                                ui.set_error_message(SharedString::from(error_text));
                            }
                        });
                    }
                },
                move || {
                    warn!("El hilo escáner terminó sin evento final; restableciendo estado");
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = abrupt_ui_weak.upgrade() {
                            ui.set_is_scanning(false);
                            ui.set_scan_progress(0.0);
                            ui.invoke_clear_status_toast();
                        }
                    });
                },
                move || {
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = finish_ui_weak.upgrade() {
                            ui.invoke_scan_finished();
                        }
                    });
                },
            );
        });
}

fn enqueue_folder_scan_ui(
    ui: &AppWindow,
    ui_weak: Weak<AppWindow>,
    library: &Rc<RefCell<LibraryStore>>,
    library_paths: &LibraryPaths,
    scan_queue: &Rc<RefCell<ScanQueue>>,
    lang: EffectiveLang,
    folder: PathBuf,
) {
    // Guardar SIEMPRE la carpeta primero, aunque ya haya otro escaneo activo.
    if let Err(err) = library.borrow_mut().add_library_folder(&folder) {
        warn!(%err, "No se pudo persistir carpeta de biblioteca");
    }

    if let Some((next_folder, cancel)) = scan_queue.borrow_mut().enqueue(folder) {
        spawn_scan_worker_ui(ui, ui_weak, library_paths, lang, next_folder, cancel);
    } else {
        ui.invoke_show_status_toast(SharedString::from(i18n::scan_already_running(lang)));
    }
}

fn wire_callbacks(ui: &AppWindow, ctx: AppContext) {
    {
        let toast_hide_timer = Rc::new(Timer::default());
        let toast_clear_timer = Rc::new(Timer::default());
        let toast_generation = Rc::new(Cell::new(0u64));

        {
            let ui_weak = ui.as_weak();
            let hide_timer = Rc::clone(&toast_hide_timer);
            let clear_timer = Rc::clone(&toast_clear_timer);
            let generation = Rc::clone(&toast_generation);
            ui.on_show_status_toast(move |text| {
                let Some(ui) = ui_weak.upgrade() else {
                    return;
                };
                hide_timer.stop();
                clear_timer.stop();
                let current_gen = generation.get().wrapping_add(1);
                generation.set(current_gen);

                if text.is_empty() {
                    ui.set_scan_status_visible(false);
                    ui.set_scan_status(SharedString::from(""));
                    return;
                }

                ui.set_scan_status(text);
                ui.set_scan_status_visible(true);

                if !ui.get_is_scanning() {
                    let hide_ui_weak = ui_weak.clone();
                    let fade_clear_timer = Rc::clone(&clear_timer);
                    let fade_generation = Rc::clone(&generation);
                    hide_timer.start(
                        TimerMode::SingleShot,
                        Duration::from_millis(STATUS_TOAST_DURATION_MS),
                        move || {
                            if fade_generation.get() != current_gen {
                                return;
                            }
                            let Some(ui) = hide_ui_weak.upgrade() else {
                                return;
                            };
                            if ui.get_is_scanning() {
                                return;
                            }
                            ui.set_scan_status_visible(false);

                            let clear_ui_weak = hide_ui_weak.clone();
                            let clear_generation = Rc::clone(&fade_generation);
                            fade_clear_timer.start(
                                TimerMode::SingleShot,
                                Duration::from_millis(STATUS_TOAST_FADE_MS),
                                move || {
                                    if clear_generation.get() != current_gen {
                                        return;
                                    }
                                    if let Some(ui) = clear_ui_weak.upgrade()
                                        && !ui.get_is_scanning()
                                    {
                                        ui.set_scan_status(SharedString::from(""));
                                    }
                                },
                            );
                        },
                    );
                }
            });
        }

        {
            let ui_weak = ui.as_weak();
            ui.on_clear_status_toast(move || {
                toast_hide_timer.stop();
                toast_clear_timer.stop();
                toast_generation.set(toast_generation.get().wrapping_add(1));
                if let Some(ui) = ui_weak.upgrade()
                    && !ui.get_is_scanning()
                {
                    ui.set_scan_status_visible(false);
                    ui.set_scan_status(SharedString::from(""));
                }
            });
        }
    }

    {
        let ui_weak = ui.as_weak();
        let state = Rc::clone(&ctx.state);
        ui.on_section_selected(move |section_id| {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let id = section_id.as_str();
            debug!(section = id, "Cambio de sección (reproducción intacta)");

            let mut state = state.borrow_mut();
            let (title, subtitle) = i18n::section_metadata(id, state.lang());
            state.active_section = id.to_owned();
            state.detail_album = None;
            state.detail_artist = None;
            state.now_playing_open = false;
            ui.set_now_playing_open(false);
            ui.set_active_section(section_id);
            ui.set_section_title(SharedString::from(title));
            ui.set_section_subtitle(SharedString::from(subtitle));
            schedule_active_view_refresh(&ui, &mut state);
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = Rc::clone(&ctx.state);
        let engine = Arc::clone(&ctx.engine);
        let scrub = ctx.scrub.clone();
        let db_rx = ctx.db_rx.clone();
        ui.on_drain_library_updates(move || {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let mut state = state.borrow_mut();
            for result in db_rx.try_iter() {
                match result {
                    DbResult::ViewLoaded {
                        generation,
                        total_library_count,
                        payload,
                    } => {
                        if generation != state.view_generation {
                            continue;
                        }
                        ui.set_library_track_count(total_library_count as i32);
                        apply_view_payload(&ui, &mut state, payload);
                    }
                    DbResult::SingleFileImported { result } => {
                        let lang = state.lang();
                        match result {
                            Ok(snapshot) => {
                                ui.set_library_track_count(snapshot.total_library_count as i32);
                                if matches!(state.active_section.as_str(), "songs" | "home")
                                    && ui.get_search_query().trim().is_empty()
                                {
                                    state
                                        .models
                                        .tracks
                                        .set_tracks(snapshot.sorted_tracks.clone());
                                    ui.set_track_count(snapshot.sorted_tracks.len() as i32);
                                }
                                schedule_active_view_refresh(&ui, &mut state);

                                let start_idx = snapshot
                                    .sorted_tracks
                                    .iter()
                                    .position(|t| t.id == snapshot.track.id);
                                state.queue.set_tracks(snapshot.sorted_tracks, start_idx);
                                state.auto_advancing = false;
                                state.consecutive_load_failures = 0;
                                state.pending_resume_position_ms = None;
                                scrub.reset();
                                scrub
                                    .current_duration_ms
                                    .store(snapshot.track.duration_ms, Ordering::Release);
                                state.display_track(&ui, &snapshot.track);
                                dispatch_engine_command(
                                    &engine,
                                    PlayerCommand::LoadAndPlay(snapshot.track.path),
                                );
                                persist_session(&state, &scrub);
                                schedule_queue_sync_and_follow(&ui_weak);
                            }
                            Err(err) => {
                                warn!(%err, "No se pudo importar archivo de audio");
                                ui.set_error_message(SharedString::from(i18n::err_library(
                                    &err, lang,
                                )));
                            }
                        }
                    }
                    DbResult::FolderTracksLoaded {
                        total_library_count,
                        tracks,
                    } => {
                        ui.set_library_track_count(total_library_count as i32);
                        if !state.queue.is_empty()
                            && !tracks.is_empty()
                            && state.queue.insert_new_tracks(tracks) > 0
                        {
                            schedule_queue_sync(&ui_weak);
                        }
                    }
                    DbResult::FolderRemoved { result } => {
                        let lang = state.lang();
                        match result {
                            Ok(snapshot) => {
                                ui.invoke_show_status_toast(SharedString::from(
                                    i18n::folder_removed_status(snapshot.removed, lang),
                                ));
                                sync_after_library_removal_snapshot(
                                    &ui, &ui_weak, &mut state, &engine, &scrub, snapshot,
                                );
                            }
                            Err(err) => {
                                warn!(%err, "No se pudo quitar carpeta");
                                ui.set_error_message(SharedString::from(i18n::err_remove_folder(
                                    &err, lang,
                                )));
                            }
                        }
                    }
                    DbResult::LibraryCleared { result } => {
                        let lang = state.lang();
                        match result {
                            Ok(snapshot) => {
                                ui.invoke_show_status_toast(SharedString::from(
                                    i18n::library_cleared_status(snapshot.removed, lang),
                                ));
                                sync_after_library_removal_snapshot(
                                    &ui, &ui_weak, &mut state, &engine, &scrub, snapshot,
                                );
                            }
                            Err(err) => {
                                warn!(%err, "No se pudo vaciar biblioteca");
                                ui.set_error_message(SharedString::from(i18n::err_remove_folder(
                                    &err, lang,
                                )));
                            }
                        }
                    }
                    DbResult::Error {
                        generation,
                        message,
                    } => {
                        if generation != 0 && generation != state.view_generation {
                            continue;
                        }
                        let lang = state.lang();
                        error!(%message, "Error cargando datos de biblioteca");
                        ui.set_error_message(SharedString::from(i18n::err_library(&message, lang)));
                    }
                }
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = Rc::clone(&ctx.state);
        let thumb_rx = ctx.thumb_rx.clone();
        ui.on_drain_thumbnails(move || {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let mut state = state.borrow_mut();
            for result in thumb_rx.try_iter() {
                match result {
                    ThumbResult::Ready(decoded) => {
                        if let Some(image) = decode_to_slint_image(&decoded) {
                            let hash = decoded.hash;
                            state
                                .models
                                .covers
                                .borrow_mut()
                                .insert(hash.clone(), image.clone());
                            state.models.tracks.notify_cover_ready(&hash);
                            state.models.albums.notify_cover_ready(&hash);
                            state.models.artists.notify_cover_ready(&hash);
                            state.models.queue.notify_cover_ready(&hash);
                            if state.active_artwork_hash.as_deref() == Some(hash.as_str()) {
                                ui.set_has_current_cover(true);
                                ui.set_current_cover(image);
                                state.sync_floating_player_from_ui(&ui);
                            }
                        } else {
                            state.models.covers.borrow_mut().mark_missing(&decoded.hash);
                        }
                    }
                    ThumbResult::Missing(hash) => {
                        state.models.covers.borrow_mut().mark_missing(&hash);
                    }
                }
            }
        });
    }

    // ---- Paleta dinámica y portada en alta resolución ----
    {
        let ui_weak = ui.as_weak();
        let state = Rc::clone(&ctx.state);
        let theme_rx = ctx.theme_rx.clone();
        ui.on_drain_theme_updates(move || {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let mut state = state.borrow_mut();
            for update in theme_rx.try_iter() {
                if state.active_track_id != Some(update.track_id) {
                    continue;
                }
                state.extracted_palettes = update.palettes;
                if let Some((w, h, rgba)) = update.hi_res_cover {
                    let expected = (w as usize).saturating_mul(h as usize).saturating_mul(4);
                    if w > 0 && h > 0 && rgba.len() == expected {
                        let buffer = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(&rgba, w, h);
                        ui.set_hi_res_cover(Image::from_rgba8(buffer));
                        ui.set_has_hi_res_cover(true);
                    }
                }
                state.apply_current_theme(&ui);
                state.sync_floating_player_from_ui(&ui);
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = Rc::clone(&ctx.state);
        let scrub = ctx.scrub.clone();
        ui.on_toggle_dark_mode(move || {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let mut state = state.borrow_mut();
            state.dark_mode = !state.dark_mode;
            ui.set_dark_mode(state.dark_mode);
            state.apply_current_theme(&ui);
            persist_session(&state, &scrub);
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = Rc::clone(&ctx.state);
        let scrub = ctx.scrub.clone();
        ui.on_toggle_dynamic_color(move || {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let mut state = state.borrow_mut();
            state.dynamic_color = !state.dynamic_color;
            ui.set_dynamic_color(state.dynamic_color);
            state.apply_current_theme(&ui);
            persist_session(&state, &scrub);
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = Rc::clone(&ctx.state);
        let library = Rc::clone(&ctx.library);
        let scrub = ctx.scrub.clone();
        ui.on_language_selected(move |raw_code| {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let pref = LanguagePref::from_code(raw_code.as_str());
            let effective = i18n::resolve_language(pref);
            i18n::apply_slint_language(effective);

            let mut state = state.borrow_mut();
            state.language_pref = pref;
            state.effective_lang.set(effective);
            ui.set_language_pref(SharedString::from(pref.as_code()));

            let (title, subtitle) = i18n::section_metadata(&state.active_section, effective);
            ui.set_section_title(SharedString::from(title));
            ui.set_section_subtitle(SharedString::from(subtitle));

            if let Some(current) = state.queue.current() {
                ui.set_current_artist(SharedString::from(i18n::display_track_artist(
                    current, effective,
                )));
                ui.set_current_album(SharedString::from(i18n::display_track_album(
                    current, effective,
                )));
            } else {
                ui.set_current_title(SharedString::from(i18n::not_playing(effective)));
                ui.set_current_artist(SharedString::from(i18n::select_a_track(effective)));
            }

            state.models.tracks.refresh_language();
            state.models.albums.refresh_language();
            state.models.artists.refresh_language();
            state.models.queue.refresh_language();
            if let Some(mut taskbar_controls) = state.taskbar_controls.take() {
                taskbar_controls.sync_language(effective, state.queue.current());
                state.taskbar_controls = Some(taskbar_controls);
            }
            let lib = library.borrow();
            refresh_playlists_list(&ui, &mut state, &lib);
            drop(lib);
            schedule_active_view_refresh(&ui, &mut state);
            state.sync_queue_model();
            persist_session(&state, &scrub);
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = Rc::clone(&ctx.state);
        ui.on_toggle_now_playing(move || {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let next = {
                let mut state = state.borrow_mut();
                state.now_playing_open = !state.now_playing_open;
                state.now_playing_open
            };
            ui.set_now_playing_open(next);
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = Rc::clone(&ctx.state);
        ui.on_sync_queue_ui(move |follow_current| {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let (is_open, current_pos) = {
                let state = state.borrow();
                state.sync_queue_model();
                (state.queue_open, state.queue.current_position())
            };
            if follow_current
                && is_open
                && let Some(pos) = current_pos
            {
                ui.invoke_scroll_queue_to_row(pos as i32, false);
            }
        });
    }

    // ---- Integración con controles multimedia del SO ----
    {
        let ui_weak = ui.as_weak();
        let state = Rc::clone(&ctx.state);
        let scrub = ctx.scrub.clone();
        ui.on_playback_state_synced(move |raw_state| {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let playback_state = match raw_state {
                1 => PlaybackState::Playing,
                2 => PlaybackState::Paused,
                _ => PlaybackState::Stopped,
            };
            let pos = scrub.last_position_ms.load(Ordering::Acquire);
            let mut state = state.borrow_mut();
            state.ensure_os_media(&ui, playback_state, pos);
            if let Some(os_media) = state.os_media.as_mut() {
                os_media.sync_playback(playback_state, pos);
            }
            if let Some(taskbar_controls) = state.taskbar_controls.as_mut() {
                taskbar_controls.sync_playback(playback_state);
            }
            if state.floating_player_open
                && let Some(floating) = &state.floating_player
            {
                floating.set_is_playing(playback_state == PlaybackState::Playing);
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = Rc::clone(&ctx.state);
        ui.on_floating_sync_progress(move |ratio| {
            let state = state.borrow();
            if state.floating_player_open
                && let Some(floating) = &state.floating_player
            {
                floating.set_progress(ratio);
                if let Some(ui) = ui_weak.upgrade() {
                    floating.set_elapsed_text(ui.get_elapsed_text());
                    floating.set_duration_text(ui.get_duration_text());
                }
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = Rc::clone(&ctx.state);
        ui.on_toggle_floating_player(move || {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let currently_open = state.borrow().floating_player_open;
            if currently_open {
                let mut state = state.borrow_mut();
                close_floating_and_unhide_main(&ui, &mut state, true);
                return;
            }

            let needs_create = state.borrow().floating_player.is_none();
            if needs_create {
                let floating = match FloatingPlayerWindow::new() {
                    Ok(window) => window,
                    Err(err) => {
                        warn!(%err, "No se pudo crear la ventana del reproductor flotante");
                        return;
                    }
                };

                let prev_ui = ui_weak.clone();
                floating.on_previous_track(move || {
                    if let Some(ui) = prev_ui.upgrade() {
                        ui.invoke_previous_track();
                    }
                });
                let play_ui = ui_weak.clone();
                floating.on_toggle_play(move || {
                    if let Some(ui) = play_ui.upgrade() {
                        ui.invoke_toggle_play();
                    }
                });
                let next_ui = ui_weak.clone();
                floating.on_next_track(move || {
                    if let Some(ui) = next_ui.upgrade() {
                        ui.invoke_next_track();
                    }
                });
                let seek_ui = ui_weak.clone();
                floating.on_seek_requested(move |ratio| {
                    if let Some(ui) = seek_ui.upgrade() {
                        ui.invoke_seek_requested(ratio);
                    }
                });
                let layout_ui = ui_weak.clone();
                let layout_state = Rc::clone(&state);
                floating.on_toggle_layout(move || {
                    let Some(ui) = layout_ui.upgrade() else {
                        return;
                    };
                    let mut st = layout_state.borrow_mut();
                    let next = !st.floating_compact_horizontal;
                    st.floating_compact_horizontal = next;
                    let cover_aspect = st.floating_cover_aspect;
                    if let Some(floating) = &st.floating_player {
                        let (phys_w, phys_h, sf) = detect_monitor_metrics(floating.window());
                        apply_floating_window_geometry(
                            floating,
                            next,
                            phys_w,
                            phys_h,
                            sf,
                            cover_aspect,
                        );
                    } else {
                        let _ = ui;
                    }
                });
                let close_ui = ui_weak.clone();
                let close_state = Rc::clone(&state);
                floating.on_close_requested(move || {
                    if let Some(ui) = close_ui.upgrade() {
                        let mut st = close_state.borrow_mut();
                        close_floating_and_unhide_main(&ui, &mut st, true);
                    }
                });
                let win_close_ui = ui_weak.clone();
                let win_close_state = Rc::clone(&state);
                floating.window().on_close_requested(move || {
                    if let Some(ui) = win_close_ui.upgrade() {
                        let mut st = win_close_state.borrow_mut();
                        close_floating_and_unhide_main(&ui, &mut st, false);
                    }
                    CloseRequestResponse::HideWindow
                });

                state.borrow_mut().floating_player = Some(floating);
            }

            let (phys_w, phys_h, sf) = detect_monitor_metrics(ui.window());
            let mut st = state.borrow_mut();
            let compact = st.floating_compact_horizontal;
            st.floating_player_open = true;
            ui.set_floating_player_open(true);
            let palette = st.current_palette();
            st.sync_floating_player_from_ui(&ui);
            let cover_aspect = st.floating_cover_aspect;
            if let Some(floating) = &st.floating_player {
                apply_floating_window_geometry(floating, compact, phys_w, phys_h, sf, cover_aspect);
                floating.set_marquee_active(true);
                apply_palette_to_floating(floating, &palette);
            }
            let shown = match &st.floating_player {
                Some(floating) => floating.show(),
                None => return,
            };
            match shown {
                Ok(()) => {
                    // Ocultar la principal solo después de mostrar la flotante para mantener vivo el bucle.
                    if let Err(err) = ui.hide() {
                        warn!(%err, "No se pudo ocultar la ventana principal");
                    }
                }
                Err(err) => {
                    warn!(%err, "No se pudo mostrar el reproductor flotante");
                    st.floating_player_open = false;
                    ui.set_floating_player_open(false);
                    if let Some(floating) = &st.floating_player {
                        floating.set_marquee_active(false);
                    }
                }
            }
        });
    }

    {
        let state = Rc::clone(&ctx.state);
        let engine = Arc::clone(&ctx.engine);
        ui.on_taskbar_reattach(move || {
            let mut state = state.borrow_mut();
            let lang = state.lang();
            let current = state.queue.current().cloned();
            if let Some(taskbar_controls) = state.taskbar_controls.as_mut() {
                taskbar_controls.on_taskbar_created(engine.state(), current.as_ref(), lang);
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = Rc::clone(&ctx.state);
        ui.on_track_loaded_synced(move || {
            let mut state = state.borrow_mut();
            state.auto_advancing = false;
            state.consecutive_load_failures = 0;
            let _ = ui_weak;
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = Rc::clone(&ctx.state);
        let engine = Arc::clone(&ctx.engine);
        let scrub = ctx.scrub.clone();
        ui.on_playback_error_received(move |message| {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let mut state = state.borrow_mut();
            if state.auto_advancing {
                let mut failures = state.consecutive_load_failures;
                let next = next_track_after_auto_advance_error(&mut state.queue, &mut failures);
                state.consecutive_load_failures = failures;
                if let Some(next_track) = next {
                    state.pending_resume_position_ms = None;
                    scrub.reset();
                    state.display_track(&ui, &next_track);
                    ui.set_error_message(message);
                    dispatch_engine_command(&engine, PlayerCommand::LoadAndPlay(next_track.path));
                    persist_session(&state, &scrub);
                    drop(state);
                    schedule_queue_sync_and_follow(&ui_weak);
                    return;
                }
                state.auto_advancing = false;
            }
            ui.set_error_message(message);
        });
    }

    {
        let ui_weak = ui.as_weak();
        let library = Rc::clone(&ctx.library);
        let state = Rc::clone(&ctx.state);
        let engine = Arc::clone(&ctx.engine);
        let scrub = ctx.scrub.clone();
        ui.on_os_media_play(move || {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            match engine.state() {
                PlaybackState::Paused => {
                    dispatch_engine_command(&engine, PlayerCommand::Play);
                }
                PlaybackState::Stopped => {
                    let mut state = state.borrow_mut();
                    state.auto_advancing = false;
                    state.consecutive_load_failures = 0;
                    if let Some(current) = state.queue.current().cloned() {
                        start_playback_of_current(&ui, &mut state, &engine, &scrub, current);
                        drop(state);
                        schedule_queue_sync_and_follow(&ui_weak);
                    } else {
                        let mut list = state.models.tracks.tracks_snapshot();
                        if list.is_empty() && ui.get_library_track_count() > 0 {
                            list = library
                                .borrow()
                                .list_tracks_sorted(state.sort_field, state.sort_dir)
                                .unwrap_or_default();
                        }
                        if let Some(track) = state.queue.start_from_list(list).cloned() {
                            state.pending_resume_position_ms = None;
                            start_playback_of_current(&ui, &mut state, &engine, &scrub, track);
                            drop(state);
                            schedule_queue_sync_and_follow(&ui_weak);
                        }
                    }
                }
                PlaybackState::Playing => {}
            }
        });
    }

    {
        let state = Rc::clone(&ctx.state);
        let engine = Arc::clone(&ctx.engine);
        let scrub = ctx.scrub.clone();
        ui.on_os_media_pause(move || {
            dispatch_engine_command(&engine, PlayerCommand::Pause);
            persist_session(&state.borrow(), &scrub);
        });
    }

    {
        let engine = Arc::clone(&ctx.engine);
        ui.on_os_media_stop(move || {
            dispatch_engine_command(&engine, PlayerCommand::Stop);
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = Rc::clone(&ctx.state);
        let engine = Arc::clone(&ctx.engine);
        let scrub = ctx.scrub.clone();
        ui.on_os_media_seek_ms(move |position_ms| {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let target_ms = position_ms.max(0) as u64;
            let duration_ms = scrub.current_duration_ms.load(Ordering::Acquire);
            let clamped_ms = if duration_ms > 0 {
                target_ms.min(duration_ms)
            } else {
                target_ms
            };
            scrub.arm_seek_guard();
            scrub.last_position_ms.store(clamped_ms, Ordering::Release);
            apply_position_to_ui(&ui, clamped_ms, duration_ms);
            let mut state = state.borrow_mut();
            if engine.state() == PlaybackState::Stopped {
                state.pending_resume_position_ms = (clamped_ms > 0).then_some(clamped_ms);
            } else {
                dispatch_engine_command(
                    &engine,
                    PlayerCommand::Seek(Duration::from_millis(clamped_ms)),
                );
            }
            persist_session(&state, &scrub);
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = Rc::clone(&ctx.state);
        let timer = Rc::clone(&ctx.search_debounce_timer);
        ui.on_search_changed(move |_query| {
            let timer_ui_weak = ui_weak.clone();
            let timer_state = Rc::clone(&state);
            timer.start(
                TimerMode::SingleShot,
                Duration::from_millis(SEARCH_DEBOUNCE_MS),
                move || {
                    if let Some(ui) = timer_ui_weak.upgrade() {
                        schedule_active_view_refresh(&ui, &mut timer_state.borrow_mut());
                    }
                },
            );
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = Rc::clone(&ctx.state);
        let timer = Rc::clone(&ctx.search_debounce_timer);
        ui.on_album_search_changed(move |_query| {
            let timer_ui_weak = ui_weak.clone();
            let timer_state = Rc::clone(&state);
            timer.start(
                TimerMode::SingleShot,
                Duration::from_millis(SEARCH_DEBOUNCE_MS),
                move || {
                    if let Some(ui) = timer_ui_weak.upgrade() {
                        schedule_active_view_refresh(&ui, &mut timer_state.borrow_mut());
                    }
                },
            );
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = Rc::clone(&ctx.state);
        let timer = Rc::clone(&ctx.search_debounce_timer);
        ui.on_artist_search_changed(move |_query| {
            let timer_ui_weak = ui_weak.clone();
            let timer_state = Rc::clone(&state);
            timer.start(
                TimerMode::SingleShot,
                Duration::from_millis(SEARCH_DEBOUNCE_MS),
                move || {
                    if let Some(ui) = timer_ui_weak.upgrade() {
                        schedule_active_view_refresh(&ui, &mut timer_state.borrow_mut());
                    }
                },
            );
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = Rc::clone(&ctx.state);
        ui.on_sort_by(move |field_key| {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let mut state = state.borrow_mut();
            let clicked = parse_sort_field(field_key.as_str());
            if state.sort_field == clicked {
                state.sort_dir = state.sort_dir.toggle();
            } else {
                state.sort_field = clicked;
                state.sort_dir = SortDirection::Asc;
            }
            ui.set_sort_field(SharedString::from(sort_field_key(state.sort_field)));
            ui.set_sort_ascending(state.sort_dir == SortDirection::Asc);
            schedule_active_view_refresh(&ui, &mut state);
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = Rc::clone(&ctx.state);
        ui.on_album_selected(move |title| {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let mut state = state.borrow_mut();
            state.detail_album = Some(title.as_str().to_owned());
            schedule_active_view_refresh(&ui, &mut state);
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = Rc::clone(&ctx.state);
        ui.on_artist_selected(move |name| {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let mut state = state.borrow_mut();
            state.detail_artist = Some(name.as_str().to_owned());
            schedule_active_view_refresh(&ui, &mut state);
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = Rc::clone(&ctx.state);
        ui.on_back_from_detail(move || {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let mut state = state.borrow_mut();
            state.detail_album = None;
            state.detail_artist = None;
            schedule_active_view_refresh(&ui, &mut state);
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = Rc::clone(&ctx.state);
        let engine = Arc::clone(&ctx.engine);
        let scrub = ctx.scrub.clone();
        ui.on_play_current_list(move || {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let mut state = state.borrow_mut();
            let list = state.models.tracks.tracks_snapshot();
            if list.is_empty() {
                return;
            }
            state.auto_advancing = false;
            state.consecutive_load_failures = 0;
            state.pending_resume_position_ms = None;
            scrub.reset();
            if let Some(track) = state.queue.start_from_list(list).cloned() {
                state.display_track(&ui, &track);
                dispatch_engine_command(&engine, PlayerCommand::LoadAndPlay(track.path));
                persist_session(&state, &scrub);
            }
            drop(state);
            schedule_queue_sync_and_follow(&ui_weak);
        });
    }

    // ---- Playlists ----
    {
        let ui_weak = ui.as_weak();
        let library = Rc::clone(&ctx.library);
        let state = Rc::clone(&ctx.state);
        ui.on_create_playlist(move |name| {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let trimmed = name.trim();
            if trimmed.is_empty() {
                return;
            }
            let created = library.borrow_mut().create_playlist(trimmed);
            match created {
                Ok(pl) => {
                    let mut state = state.borrow_mut();
                    state.active_playlist_id = Some(pl.id);
                    schedule_active_view_refresh(&ui, &mut state);
                }
                Err(err) => {
                    let lang = state.borrow().lang();
                    ui.set_error_message(SharedString::from(i18n::err_create_playlist(&err, lang)));
                }
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = Rc::clone(&ctx.state);
        ui.on_select_playlist(move |playlist_id| {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let mut state = state.borrow_mut();
            state.active_playlist_id = Some(i64::from(playlist_id));
            schedule_active_view_refresh(&ui, &mut state);
        });
    }

    {
        let ui_weak = ui.as_weak();
        let library = Rc::clone(&ctx.library);
        let state = Rc::clone(&ctx.state);
        ui.on_delete_playlist(move |playlist_id| {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let pid = i64::from(playlist_id);
            if pid == FAVORITES_PLAYLIST_ID {
                return;
            }
            let pl_name = library
                .borrow()
                .list_playlists()
                .ok()
                .and_then(|list| list.into_iter().find(|p| p.id == pid).map(|p| p.name))
                .unwrap_or_default();
            let mut state = state.borrow_mut();
            let (title, message, confirm_label) =
                i18n::confirm_delete_playlist(&pl_name, state.lang());
            open_confirm_dialog(
                &ui,
                &mut state,
                PendingConfirmAction::DeletePlaylist(pid),
                title,
                message,
                confirm_label,
            );
        });
    }

    {
        let ui_weak = ui.as_weak();
        let library = Rc::clone(&ctx.library);
        let state = Rc::clone(&ctx.state);
        let scan_queue = Rc::clone(&ctx.scan_queue);
        ui.on_confirm_dialog_accepted(move || {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let action = state.borrow_mut().pending_confirm.take();
            ui.set_confirm_dialog_open(false);
            let Some(action) = action else {
                return;
            };

            match action {
                PendingConfirmAction::DeletePlaylist(pid) => {
                    if pid == FAVORITES_PLAYLIST_ID {
                        return;
                    }
                    let del_res = library.borrow_mut().delete_playlist(pid);
                    if let Err(err) = del_res {
                        let lang = state.borrow().lang();
                        ui.set_error_message(SharedString::from(i18n::err_delete_playlist(
                            &err, lang,
                        )));
                        return;
                    }
                    let mut state = state.borrow_mut();
                    if state.active_playlist_id == Some(pid) {
                        state.active_playlist_id = Some(FAVORITES_PLAYLIST_ID);
                    }
                    schedule_active_view_refresh(&ui, &mut state);
                }
                PendingConfirmAction::RemoveFolder(folder) => {
                    scan_queue.borrow_mut().cancel_folder(&folder);
                    let state = state.borrow();
                    if let Some(watcher) = state.watcher.as_ref() {
                        watcher.unwatch_folder(folder.clone());
                    }
                    state.library_worker.request_remove_folder(folder);
                }
                PendingConfirmAction::ClearLibrary => {
                    scan_queue.borrow_mut().cancel_all();
                    let folders = library.borrow().list_library_folders().unwrap_or_default();
                    let state = state.borrow();
                    if let Some(watcher) = state.watcher.as_ref() {
                        for folder in folders {
                            watcher.unwatch_folder(folder);
                        }
                    }
                    state.library_worker.request_clear_library();
                }
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = Rc::clone(&ctx.state);
        ui.on_confirm_dialog_cancelled(move || {
            state.borrow_mut().pending_confirm = None;
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_confirm_dialog_open(false);
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let library = Rc::clone(&ctx.library);
        let state = Rc::clone(&ctx.state);
        ui.on_add_track_to_playlist(move |track_id| {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let tid = i64::from(track_id);
            if tid < 0 {
                let lang = state.borrow().lang();
                ui.set_error_message(SharedString::from(i18n::add_folder_first_for_playlist(
                    lang,
                )));
                return;
            }

            let mut state = state.borrow_mut();
            let lang = state.lang();
            let Some(track) = state.models.tracks.track_by_id(tid) else {
                return;
            };
            state.picker_track_id = Some(tid);
            refresh_playlists_list(&ui, &mut state, &library.borrow());
            ui.set_playlist_picker_track_title(SharedString::from(track.title.as_str()));
            ui.set_playlist_picker_track_artist(SharedString::from(i18n::display_track_artist(
                &track, lang,
            )));
            ui.set_playlist_picker_new_name(SharedString::from(""));
            ui.set_playlist_picker_open(true);
        });
    }

    {
        let ui_weak = ui.as_weak();
        let library = Rc::clone(&ctx.library);
        let state = Rc::clone(&ctx.state);
        ui.on_playlist_picker_create(move |name| {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let trimmed = name.trim();
            if trimmed.is_empty() {
                return;
            }
            let created = library.borrow_mut().create_playlist(trimmed);
            match created {
                Ok(_pl) => {
                    let mut state = state.borrow_mut();
                    refresh_playlists_list(&ui, &mut state, &library.borrow());
                }
                Err(err) => {
                    let lang = state.borrow().lang();
                    ui.set_error_message(SharedString::from(i18n::err_create_playlist(&err, lang)));
                }
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let library = Rc::clone(&ctx.library);
        let state = Rc::clone(&ctx.state);
        ui.on_playlist_picker_select(move |playlist_id| {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let pid = i64::from(playlist_id);
            let tid_opt = state.borrow().picker_track_id;
            let Some(tid) = tid_opt else {
                ui.set_playlist_picker_open(false);
                return;
            };

            let lang = state.borrow().lang();
            let chosen_name = if pid == FAVORITES_PLAYLIST_ID {
                let fav_res = library.borrow_mut().set_favorite_track(tid, true);
                if let Err(err) = fav_res {
                    ui.set_error_message(SharedString::from(i18n::err_favorite(&err, lang)));
                    return;
                }
                let state_ref = state.borrow();
                state_ref.models.tracks.set_track_favorite(tid, true);
                if state_ref.active_track_id == Some(tid) {
                    ui.set_current_is_favorite(true);
                }
                i18n::favorites_playlist_name(lang).to_owned()
            } else {
                let pl_name = library
                    .borrow()
                    .list_playlists()
                    .ok()
                    .and_then(|list| list.into_iter().find(|p| p.id == pid).map(|p| p.name))
                    .unwrap_or_default();
                let add_res = library.borrow_mut().add_track_to_playlist(pid, tid);
                if let Err(err) = add_res {
                    ui.set_error_message(SharedString::from(i18n::err_add_track_to_playlist(
                        &err, lang,
                    )));
                    return;
                }
                pl_name
            };

            let mut state = state.borrow_mut();
            state.picker_track_id = None;
            ui.set_playlist_picker_open(false);
            ui.invoke_show_status_toast(SharedString::from(i18n::track_added_to_named_playlist(
                &chosen_name,
                lang,
            )));
            if state.active_section == "playlists" {
                schedule_active_view_refresh(&ui, &mut state);
            } else {
                refresh_playlists_list(&ui, &mut state, &library.borrow());
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = Rc::clone(&ctx.state);
        ui.on_playlist_picker_close(move || {
            state.borrow_mut().picker_track_id = None;
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_playlist_picker_open(false);
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let library = Rc::clone(&ctx.library);
        let state = Rc::clone(&ctx.state);
        ui.on_remove_track_from_playlist(move |track_id| {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let tid = i64::from(track_id);
            let pid_opt = state.borrow().active_playlist_id;
            match pid_opt {
                Some(FAVORITES_PLAYLIST_ID) => {
                    let res = library.borrow_mut().set_favorite_track(tid, false);
                    if let Err(err) = res {
                        let lang = state.borrow().lang();
                        ui.set_error_message(SharedString::from(i18n::err_favorite(&err, lang)));
                        return;
                    }
                    let mut state = state.borrow_mut();
                    state.models.tracks.set_track_favorite(tid, false);
                    if state.active_track_id == Some(tid) {
                        ui.set_current_is_favorite(false);
                    }
                    schedule_active_view_refresh(&ui, &mut state);
                }
                Some(pid) => {
                    let res = library.borrow_mut().remove_track_from_playlist(pid, tid);
                    if let Err(err) = res {
                        let lang = state.borrow().lang();
                        ui.set_error_message(SharedString::from(
                            i18n::err_remove_track_from_playlist(&err, lang),
                        ));
                        return;
                    }
                    let mut state = state.borrow_mut();
                    schedule_active_view_refresh(&ui, &mut state);
                }
                None => {}
            }
        });
    }

    // ---- Favoritos ----
    {
        let ui_weak = ui.as_weak();
        let library = Rc::clone(&ctx.library);
        let state = Rc::clone(&ctx.state);
        ui.on_toggle_track_favorite(move |track_id| {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let tid = i64::from(track_id);
            if tid < 0 {
                return;
            }
            let result = library.borrow_mut().toggle_favorite_track(tid);
            let mut state = state.borrow_mut();
            match result {
                Ok(is_fav) => {
                    state.models.tracks.set_track_favorite(tid, is_fav);
                    if state.active_track_id == Some(tid) {
                        ui.set_current_is_favorite(is_fav);
                    }
                    if state.active_section == "playlists"
                        && state.active_playlist_id == Some(FAVORITES_PLAYLIST_ID)
                    {
                        schedule_active_view_refresh(&ui, &mut state);
                    } else {
                        refresh_playlists_list(&ui, &mut state, &library.borrow());
                    }
                }
                Err(err) => {
                    ui.set_error_message(SharedString::from(i18n::err_favorite(
                        &err,
                        state.lang(),
                    )));
                }
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let library = Rc::clone(&ctx.library);
        let state = Rc::clone(&ctx.state);
        ui.on_toggle_current_favorite(move || {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let Some(tid) = state.borrow().active_track_id.filter(|id| *id >= 0) else {
                return;
            };
            let result = library.borrow_mut().toggle_favorite_track(tid);
            let mut state = state.borrow_mut();
            match result {
                Ok(is_fav) => {
                    state.models.tracks.set_track_favorite(tid, is_fav);
                    ui.set_current_is_favorite(is_fav);
                    if state.active_section == "playlists"
                        && state.active_playlist_id == Some(FAVORITES_PLAYLIST_ID)
                    {
                        schedule_active_view_refresh(&ui, &mut state);
                    } else {
                        refresh_playlists_list(&ui, &mut state, &library.borrow());
                    }
                }
                Err(err) => {
                    ui.set_error_message(SharedString::from(i18n::err_favorite(
                        &err,
                        state.lang(),
                    )));
                }
            }
        });
    }

    // ---- Carpetas y escaneo ----
    {
        let ui_weak = ui.as_weak();
        let state = Rc::clone(&ctx.state);
        ui.on_add_folder_clicked(move || {
            let lang = state.borrow().lang();
            let thread_ui_weak = ui_weak.clone();
            let spawn_result = thread::Builder::new()
                .name("resona-folder-dialog".into())
                .spawn(move || {
                    let selected = rfd::FileDialog::new()
                        .set_title(i18n::folder_dialog_title(lang))
                        .pick_folder();
                    if let Some(folder) = selected {
                        let folder_str = folder.to_string_lossy().into_owned();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = thread_ui_weak.upgrade() {
                                ui.invoke_folder_selected(SharedString::from(folder_str));
                            }
                        });
                    }
                });

            if let Err(err) = spawn_result {
                error!(%err, "No se pudo abrir el selector de carpetas");
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let library_paths = ctx.library_paths.clone();
        let scan_queue = Rc::clone(&ctx.scan_queue);
        let state = Rc::clone(&ctx.state);
        ui.on_scan_finished(move || {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let next = scan_queue.borrow_mut().finish_active();
            if let Some((folder, cancel)) = next {
                let lang = state.borrow().lang();
                spawn_scan_worker_ui(&ui, ui_weak.clone(), &library_paths, lang, folder, cancel);
            } else {
                ui.set_is_scanning(false);
            }
        });
    }

    {
        let state = Rc::clone(&ctx.state);
        ui.on_folder_scan_completed(move |folder_str| {
            state
                .borrow()
                .library_worker
                .request_folder_tracks(PathBuf::from(folder_str.as_str()));
        });
    }

    {
        let ui_weak = ui.as_weak();
        let library = Rc::clone(&ctx.library);
        let library_paths = ctx.library_paths.clone();
        let scan_queue = Rc::clone(&ctx.scan_queue);
        let state = Rc::clone(&ctx.state);
        ui.on_folder_selected(move |folder_str| {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let folder = PathBuf::from(folder_str.as_str());
            let lang = state.borrow().lang();
            if let Some(watcher) = state.borrow().watcher.as_ref() {
                watcher.watch_folder(folder.clone());
            }
            enqueue_folder_scan_ui(
                &ui,
                ui_weak.clone(),
                &library,
                &library_paths,
                &scan_queue,
                lang,
                folder,
            );
            refresh_folders_view(&state.borrow(), &library.borrow());
        });
    }

    {
        let ui_weak = ui.as_weak();
        let library = Rc::clone(&ctx.library);
        let library_paths = ctx.library_paths.clone();
        let scan_queue = Rc::clone(&ctx.scan_queue);
        let state = Rc::clone(&ctx.state);
        ui.on_rescan_folder(move |folder_str| {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let lang = state.borrow().lang();
            enqueue_folder_scan_ui(
                &ui,
                ui_weak.clone(),
                &library,
                &library_paths,
                &scan_queue,
                lang,
                PathBuf::from(folder_str.as_str()),
            );
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = Rc::clone(&ctx.state);
        ui.on_remove_folder(move |folder_str| {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let folder = PathBuf::from(folder_str.as_str());
            let mut state = state.borrow_mut();
            let (title, message, confirm_label) =
                i18n::confirm_remove_folder(folder_str.as_str(), state.lang());
            open_confirm_dialog(
                &ui,
                &mut state,
                PendingConfirmAction::RemoveFolder(folder),
                title,
                message,
                confirm_label,
            );
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = Rc::clone(&ctx.state);
        ui.on_clear_library_clicked(move || {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let mut state = state.borrow_mut();
            let (title, message, confirm_label) = i18n::confirm_clear_library(state.lang());
            open_confirm_dialog(
                &ui,
                &mut state,
                PendingConfirmAction::ClearLibrary,
                title,
                message,
                confirm_label,
            );
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = Rc::clone(&ctx.state);
        ui.on_open_file_clicked(move || {
            let lang = state.borrow().lang();
            let thread_ui_weak = ui_weak.clone();
            let spawn_result = thread::Builder::new()
                .name("resona-file-dialog".into())
                .spawn(move || {
                    let selected = rfd::FileDialog::new()
                        .set_title(i18n::file_dialog_title(lang))
                        .add_filter(
                            "Audio (MP3, FLAC, OGG, OPUS, WAV, M4A, AAC, AIFF, ALAC)",
                            &[
                                "mp3", "flac", "ogg", "opus", "wav", "m4a", "aac", "aiff", "alac",
                            ],
                        )
                        .add_filter(i18n::file_dialog_all_files(lang), &["*"])
                        .pick_file();

                    if let Some(path) = selected {
                        let path_str = path.to_string_lossy().into_owned();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = thread_ui_weak.upgrade() {
                                ui.invoke_local_file_selected(SharedString::from(path_str));
                            }
                        });
                    }
                });

            if let Err(err) = spawn_result {
                error!(%err, "No se pudo abrir el selector de archivos");
            }
        });
    }

    {
        let state = Rc::clone(&ctx.state);
        ui.on_local_file_selected(move |path_str| {
            let state = state.borrow();
            state.library_worker.request_import_single_file(
                PathBuf::from(path_str.as_str()),
                state.sort_field,
                state.sort_dir,
            );
        });
    }

    {
        let ui_weak = ui.as_weak();
        ui.on_dismiss_error(move || {
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_error_message(SharedString::from(""));
            }
        });
    }

    // ---- Selección y cola (actualizaciones de cola diferidas para evitar reentrancia Slint) ----
    {
        let ui_weak = ui.as_weak();
        ui.on_track_clicked(move |track_id| {
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_selected_track_id(track_id);
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = Rc::clone(&ctx.state);
        let engine = Arc::clone(&ctx.engine);
        let scrub = ctx.scrub.clone();
        ui.on_track_double_clicked(move |track_id| {
            if let Some(ui) = ui_weak.upgrade() {
                let mut state = state.borrow_mut();
                let list = state.models.tracks.tracks_snapshot();
                if let Some(idx) = state.models.tracks.index_of_id(i64::from(track_id)) {
                    state.queue.set_tracks(list, Some(idx));
                    state.auto_advancing = false;
                    state.consecutive_load_failures = 0;
                    state.pending_resume_position_ms = None;
                    scrub.reset();
                    if let Some(track) = state.queue.current().cloned() {
                        state.display_track(&ui, &track);
                        dispatch_engine_command(&engine, PlayerCommand::LoadAndPlay(track.path));
                        persist_session(&state, &scrub);
                    }
                    drop(state);
                    schedule_queue_sync_and_follow(&ui_weak);
                }
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = Rc::clone(&ctx.state);
        let engine = Arc::clone(&ctx.engine);
        ui.on_play_next_track(move |track_id| {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let mut state = state.borrow_mut();
            if let Some(track) = state.models.tracks.track_by_id(i64::from(track_id)) {
                let was_empty = state.queue.is_empty();
                let lang = state.lang();
                state.queue.play_next(track.clone());
                ui.invoke_show_status_toast(SharedString::from(i18n::queued_next_text(
                    &track.title,
                    lang,
                )));
                if was_empty && engine.state() == PlaybackState::Stopped {
                    state.display_track(&ui, &track);
                }
                drop(state);
                schedule_queue_sync(&ui_weak);
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = Rc::clone(&ctx.state);
        let engine = Arc::clone(&ctx.engine);
        let scrub = ctx.scrub.clone();
        ui.on_track_ended_received(move || {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let mut state = state.borrow_mut();
            if let Some(next_track) = state.queue.on_track_ended().cloned() {
                state.auto_advancing = true;
                state.consecutive_load_failures = 0;
                state.pending_resume_position_ms = None;
                scrub.reset();
                state.display_track(&ui, &next_track);
                dispatch_engine_command(&engine, PlayerCommand::LoadAndPlay(next_track.path));
                persist_session(&state, &scrub);
            } else {
                state.auto_advancing = false;
            }
            drop(state);
            schedule_queue_sync_and_follow(&ui_weak);
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = Rc::clone(&ctx.state);
        let engine = Arc::clone(&ctx.engine);
        let scrub = ctx.scrub.clone();
        ui.on_queue_jump(move |queue_idx| {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let mut state = state.borrow_mut();
            if queue_idx >= 0
                && let Some(track) = state.queue.jump_to(queue_idx as usize).cloned()
            {
                state.auto_advancing = false;
                state.consecutive_load_failures = 0;
                state.pending_resume_position_ms = None;
                scrub.reset();
                state.display_track(&ui, &track);
                dispatch_engine_command(&engine, PlayerCommand::LoadAndPlay(track.path));
                persist_session(&state, &scrub);
                drop(state);
                schedule_queue_sync_and_follow(&ui_weak);
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = Rc::clone(&ctx.state);
        ui.on_queue_move_up(move |queue_idx| {
            if queue_idx <= 0 {
                return;
            }
            let moved = {
                let mut state = state.borrow_mut();
                let from = queue_idx as usize;
                state.queue.move_item(from, from - 1)
            };
            if moved {
                schedule_queue_sync(&ui_weak);
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = Rc::clone(&ctx.state);
        ui.on_queue_move_down(move |queue_idx| {
            if queue_idx < 0 {
                return;
            }
            let moved = {
                let mut state = state.borrow_mut();
                let from = queue_idx as usize;
                from + 1 < state.queue.len() && state.queue.move_item(from, from + 1)
            };
            if moved {
                schedule_queue_sync(&ui_weak);
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = Rc::clone(&ctx.state);
        ui.on_queue_remove(move |queue_idx| {
            if queue_idx < 0 {
                return;
            }
            let removed = {
                let mut state = state.borrow_mut();
                state.queue.remove_at(queue_idx as usize).is_some()
            };
            if removed {
                schedule_queue_sync(&ui_weak);
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = Rc::clone(&ctx.state);
        ui.on_queue_clear(move || {
            state.borrow_mut().queue.clear();
            schedule_queue_sync(&ui_weak);
        });
    }

    // ---- Controles de reproducción ----
    {
        let ui_weak = ui.as_weak();
        let library = Rc::clone(&ctx.library);
        let state = Rc::clone(&ctx.state);
        let engine = Arc::clone(&ctx.engine);
        let scrub = ctx.scrub.clone();
        ui.on_toggle_play(move || {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let mut state = state.borrow_mut();
            match engine.state() {
                PlaybackState::Playing => {
                    dispatch_engine_command(&engine, PlayerCommand::Pause);
                    persist_session(&state, &scrub);
                }
                PlaybackState::Paused => {
                    dispatch_engine_command(&engine, PlayerCommand::Play);
                }
                PlaybackState::Stopped => {
                    state.auto_advancing = false;
                    state.consecutive_load_failures = 0;
                    if let Some(current) = state.queue.current().cloned() {
                        start_playback_of_current(&ui, &mut state, &engine, &scrub, current);
                        drop(state);
                        schedule_queue_sync_and_follow(&ui_weak);
                    } else {
                        let mut list = state.models.tracks.tracks_snapshot();
                        if list.is_empty() && ui.get_library_track_count() > 0 {
                            list = library
                                .borrow()
                                .list_tracks_sorted(state.sort_field, state.sort_dir)
                                .unwrap_or_default();
                        }
                        if let Some(track) = state.queue.start_from_list(list).cloned() {
                            state.pending_resume_position_ms = None;
                            start_playback_of_current(&ui, &mut state, &engine, &scrub, track);
                            drop(state);
                            schedule_queue_sync_and_follow(&ui_weak);
                        }
                    }
                }
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = Rc::clone(&ctx.state);
        let engine = Arc::clone(&ctx.engine);
        let scrub = ctx.scrub.clone();
        ui.on_previous_track(move || {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let mut state = state.borrow_mut();
            state.auto_advancing = false;
            state.consecutive_load_failures = 0;
            state.pending_resume_position_ms = None;
            scrub.reset();
            if let Some(track) = state.queue.previous_track().cloned() {
                state.display_track(&ui, &track);
                dispatch_engine_command(&engine, PlayerCommand::LoadAndPlay(track.path));
                persist_session(&state, &scrub);
                drop(state);
                schedule_queue_sync_and_follow(&ui_weak);
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = Rc::clone(&ctx.state);
        let engine = Arc::clone(&ctx.engine);
        let scrub = ctx.scrub.clone();
        ui.on_next_track(move || {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let mut state = state.borrow_mut();
            state.auto_advancing = false;
            state.consecutive_load_failures = 0;
            state.pending_resume_position_ms = None;
            scrub.reset();
            if let Some(track) = state.queue.next_track().cloned() {
                state.display_track(&ui, &track);
                dispatch_engine_command(&engine, PlayerCommand::LoadAndPlay(track.path));
                persist_session(&state, &scrub);
                drop(state);
                schedule_queue_sync_and_follow(&ui_weak);
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = Rc::clone(&ctx.state);
        let scrub = ctx.scrub.clone();
        ui.on_toggle_shuffle(move || {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let mut state = state.borrow_mut();
            let next = !state.queue.shuffle();
            state.queue.set_shuffle(next);
            ui.set_shuffle_enabled(next);
            persist_session(&state, &scrub);
            drop(state);
            schedule_queue_sync_and_follow(&ui_weak);
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = Rc::clone(&ctx.state);
        let scrub = ctx.scrub.clone();
        ui.on_toggle_repeat(move || {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let mut state = state.borrow_mut();
            let mode = state.queue.cycle_repeat_mode();
            ui.set_repeat_mode(mode.to_index());
            persist_session(&state, &scrub);
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = Rc::clone(&ctx.state);
        let engine = Arc::clone(&ctx.engine);
        ui.on_toggle_mute(move || {
            if let Some(ui) = ui_weak.upgrade() {
                let mut state = state.borrow_mut();
                state.is_muted = !state.is_muted;
                let effective_volume = if state.is_muted { 0.0 } else { state.volume };
                ui.set_is_muted(state.is_muted);
                dispatch_engine_command(&engine, PlayerCommand::SetVolume(effective_volume));
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let scrub = ctx.scrub.clone();
        ui.on_seek_preview(move |ratio| {
            if let Some(ui) = ui_weak.upgrade() {
                scrub.is_scrubbing.store(true, Ordering::Release);
                let clamped = ratio.clamp(0.0, 1.0);
                let duration_ms = scrub.current_duration_ms.load(Ordering::Acquire);
                if duration_ms > 0 {
                    let target_ms = (duration_ms as f64 * f64::from(clamped)) as u64;
                    ui.set_elapsed_text(SharedString::from(format_duration_ms(target_ms)));
                }
            }
        });
    }

    {
        let scrub = ctx.scrub.clone();
        ui.on_seek_cancelled(move || {
            scrub.is_scrubbing.store(false, Ordering::Release);
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = Rc::clone(&ctx.state);
        let engine = Arc::clone(&ctx.engine);
        let scrub = ctx.scrub.clone();
        ui.on_seek_requested(move |ratio| {
            if let Some(ui) = ui_weak.upgrade() {
                scrub.is_scrubbing.store(false, Ordering::Release);
                let clamped = ratio.clamp(0.0, 1.0);
                let duration_ms = scrub.current_duration_ms.load(Ordering::Acquire);
                if duration_ms > 0 {
                    let target_ms = (duration_ms as f64 * f64::from(clamped)) as u64;
                    scrub.arm_seek_guard();
                    scrub.last_position_ms.store(target_ms, Ordering::Release);
                    ui.set_progress(clamped);
                    ui.set_elapsed_text(SharedString::from(format_duration_ms(target_ms)));
                    let mut state = state.borrow_mut();
                    if engine.state() == PlaybackState::Stopped {
                        state.pending_resume_position_ms = (target_ms > 0).then_some(target_ms);
                    } else {
                        dispatch_engine_command(
                            &engine,
                            PlayerCommand::Seek(Duration::from_millis(target_ms)),
                        );
                    }
                    if let Some(os_media) = state.os_media.as_mut() {
                        os_media.sync_playback(engine.state(), target_ms);
                    }
                    persist_session(&state, &scrub);
                }
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = Rc::clone(&ctx.state);
        let engine = Arc::clone(&ctx.engine);
        let scrub = ctx.scrub.clone();
        ui.on_volume_changed(move |value| {
            if let Some(ui) = ui_weak.upgrade() {
                let clamped = value.clamp(0.0, 1.0);
                let mut state = state.borrow_mut();
                state.volume = clamped;
                state.is_muted = clamped <= 0.001;
                ui.set_volume(clamped);
                ui.set_is_muted(state.is_muted);
                dispatch_engine_command(&engine, PlayerCommand::SetVolume(clamped));
                persist_session(&state, &scrub);
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = Rc::clone(&ctx.state);
        let engine = Arc::clone(&ctx.engine);
        let scrub = ctx.scrub.clone();
        ui.on_volume_step(move |delta| {
            if let Some(ui) = ui_weak.upgrade() {
                let mut state = state.borrow_mut();
                let next = (state.volume + delta).clamp(0.0, 1.0);
                state.volume = next;
                state.is_muted = next <= 0.001;
                ui.set_volume(next);
                ui.set_is_muted(state.is_muted);
                dispatch_engine_command(&engine, PlayerCommand::SetVolume(next));
                persist_session(&state, &scrub);
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = Rc::clone(&ctx.state);
        ui.on_toggle_queue(move || {
            let (next, current_pos) = {
                let mut state = state.borrow_mut();
                state.queue_open = !state.queue_open;
                if state.queue_open {
                    state.now_playing_open = true;
                }
                (state.queue_open, state.queue.current_position())
            };
            let ui_weak = ui_weak.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = ui_weak.upgrade() {
                    if next {
                        ui.set_now_playing_open(true);
                    }
                    ui.set_queue_open(next);
                    if next && let Some(pos) = current_pos {
                        // Diferir un tick adicional para que el layout ya tenga `visible: true` y alto real.
                        let scroll_weak = ui_weak.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = scroll_weak.upgrade() {
                                ui.invoke_scroll_queue_to_row(pos as i32, true);
                            }
                        });
                    }
                }
            });
        });
    }
}

fn attach_os_media(ui: &AppWindow) -> Option<OsMediaController> {
    let os_media_ui_weak = ui.as_weak();
    OsMediaController::new(ui, move |event| {
        let ui_weak = os_media_ui_weak.clone();
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            match event {
                MediaControlEvent::Play => ui.invoke_os_media_play(),
                MediaControlEvent::Pause => ui.invoke_os_media_pause(),
                MediaControlEvent::Toggle => ui.invoke_toggle_play(),
                MediaControlEvent::Next => ui.invoke_next_track(),
                MediaControlEvent::Previous => ui.invoke_previous_track(),
                MediaControlEvent::Stop => ui.invoke_os_media_stop(),
                MediaControlEvent::SetPosition(pos) => {
                    ui.invoke_os_media_seek_ms(pos.0.as_millis() as i32);
                }
                MediaControlEvent::SeekBy(direction, delta) => {
                    let delta_ms = delta.as_millis() as i64;
                    let signed = match direction {
                        SeekDirection::Forward => delta_ms,
                        SeekDirection::Backward => -delta_ms,
                    };
                    debug!(signed, "SeekBy desde teclas multimedia del SO");
                }
                _ => {}
            }
        });
    })
}

const MAX_LOG_FILE_BYTES: u64 = 5 * 1024 * 1024;

struct LogFileWriter {
    file: Arc<std::sync::Mutex<std::fs::File>>,
}

impl std::io::Write for LogFileWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let mut guard = self
            .file
            .lock()
            .map_err(|_| std::io::Error::other("log mutex poisoned"))?;
        let written = guard.write(buf)?;
        #[cfg(debug_assertions)]
        {
            let _ = std::io::stderr().write_all(&buf[..written]);
        }
        Ok(written)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        let mut guard = self
            .file
            .lock()
            .map_err(|_| std::io::Error::other("log mutex poisoned"))?;
        guard.flush()?;
        #[cfg(debug_assertions)]
        {
            let _ = std::io::stderr().flush();
        }
        Ok(())
    }
}

fn init_logging(log_path: Option<&Path>) {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));

    if let Some(path) = log_path {
        if let Ok(meta) = std::fs::metadata(path)
            && meta.len() > MAX_LOG_FILE_BYTES
        {
            let _ = std::fs::OpenOptions::new()
                .write(true)
                .truncate(true)
                .open(path);
        }
        if let Ok(file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
        {
            let shared = Arc::new(std::sync::Mutex::new(file));
            let _ = tracing_subscriber::fmt()
                .with_env_filter(filter)
                .with_ansi(false)
                .with_writer(move || LogFileWriter {
                    file: Arc::clone(&shared),
                })
                .try_init();
            return;
        }
    }

    let _ = tracing_subscriber::fmt().with_env_filter(filter).try_init();
}

fn show_fatal_startup_dialog(err: &anyhow::Error, log_path: Option<&Path>, lang: EffectiveLang) {
    error!(error = %err, "Error fatal durante el inicio");
    let _ = rfd::MessageDialog::new()
        .set_level(rfd::MessageLevel::Error)
        .set_title(i18n::fatal_startup_error_title(lang))
        .set_description(i18n::fatal_startup_error_body(err, log_path, lang))
        .set_buttons(rfd::MessageButtons::Ok)
        .show();
}

fn main() -> Result<()> {
    let startup_lang = i18n::resolve_language(LanguagePref::Auto);
    let library_paths = match LibraryPaths::default_system()
        .context("No se pudieron inicializar las rutas de datos")
    {
        Ok(paths) => paths,
        Err(err) => {
            init_logging(None);
            show_fatal_startup_dialog(&err, None, startup_lang);
            return Err(err);
        }
    };
    let log_path = library_paths.db_path.parent().map(|p| p.join("resona.log"));
    init_logging(log_path.as_deref());

    info!("Iniciando Resona (Fase 7)");

    let _instance_lock = if let Some(lock_path) = library_paths
        .db_path
        .parent()
        .map(|p| p.join("resona.lock"))
    {
        match InstanceLock::acquire(&lock_path) {
            Ok(Some(lock)) => Some(lock),
            Ok(None) => {
                info!(lock = %lock_path.display(), "Otra instancia de Resona ya está abierta");
                let _ = rfd::MessageDialog::new()
                    .set_level(rfd::MessageLevel::Info)
                    .set_title(i18n::already_running_title(startup_lang))
                    .set_description(i18n::already_running_body(startup_lang))
                    .set_buttons(rfd::MessageButtons::Ok)
                    .show();
                return Ok(());
            }
            Err(err) => {
                warn!(%err, lock = %lock_path.display(), "No se pudo adquirir bloqueo de instancia única");
                None
            }
        }
    } else {
        None
    };

    let (library, db_recovery) = match LibraryStore::open_or_recover(&library_paths.db_path)
        .context("No se pudo abrir la base de datos SQLite de la biblioteca")
    {
        Ok(res) => res,
        Err(err) => {
            show_fatal_startup_dialog(&err, log_path.as_deref(), startup_lang);
            return Err(err);
        }
    };
    let artwork_cache = match ArtworkCache::new(library_paths.artwork_dir.clone())
        .context("No se pudo inicializar el caché de carátulas")
    {
        Ok(cache) => cache,
        Err(err) => {
            show_fatal_startup_dialog(&err, log_path.as_deref(), startup_lang);
            return Err(err);
        }
    };

    let initial_folders = library.list_library_folders().unwrap_or_default();
    let initial_favorites = library.list_favorite_track_ids().unwrap_or_default();
    let session = library.load_session_state().unwrap_or_default();
    let language_pref = LanguagePref::from_code(&session.language);
    let initial_lang = i18n::resolve_language(language_pref);
    let effective_lang = Rc::new(Cell::new(initial_lang));
    let stored_tracks = match library
        .list_tracks_sorted(TrackSortField::Title, SortDirection::Asc)
        .context("No se pudo consultar la biblioteca inicial")
    {
        Ok(tracks) => tracks,
        Err(err) => {
            show_fatal_startup_dialog(&err, log_path.as_deref(), initial_lang);
            return Err(err);
        }
    };

    let (engine, event_rx) =
        match RodioAudioEngine::spawn().context("No se pudo iniciar el motor de audio") {
            Ok(pair) => pair,
            Err(err) => {
                show_fatal_startup_dialog(&err, log_path.as_deref(), initial_lang);
                return Err(err);
            }
        };
    let engine = Arc::new(engine);
    dispatch_engine_command(&engine, PlayerCommand::SetVolume(session.volume));

    let ui = match AppWindow::new().context("No se pudo crear la ventana principal de Slint") {
        Ok(ui) => ui,
        Err(err) => {
            show_fatal_startup_dialog(&err, log_path.as_deref(), initial_lang);
            return Err(err);
        }
    };
    if let Err(err) = slint::set_xdg_app_id(APP_XDG_ID) {
        warn!(%err, app_id = APP_XDG_ID, "No se pudo establecer el XDG App ID de Slint");
    }
    UI_WEAK_FOR_ENGINE.with(|slot| {
        *slot.borrow_mut() = Some(ui.as_weak());
    });
    i18n::apply_slint_language(initial_lang);
    ui.set_language_pref(SharedString::from(language_pref.as_code()));
    ui.set_app_version(SharedString::from(env!("CARGO_PKG_VERSION")));
    let (init_title, init_subtitle) = i18n::section_metadata("songs", initial_lang);
    ui.set_section_title(SharedString::from(init_title));
    ui.set_section_subtitle(SharedString::from(init_subtitle));
    ui.set_current_title(SharedString::from(i18n::not_playing(initial_lang)));
    ui.set_current_artist(SharedString::from(i18n::select_a_track(initial_lang)));
    // `winit` crea el HWND nativo al entrar en `ui.run()`, así que SMTC se adjunta luego mediante Timer.
    let os_media: Option<OsMediaController> = None;

    let (watcher, watch_rx) = match LibraryWatcher::spawn(library_paths.clone(), initial_folders) {
        Ok((watcher, rx)) => (Some(watcher), Some(rx)),
        Err(err) => {
            warn!(%err, "Vigilante de carpetas en tiempo real deshabilitado");
            (None, None)
        }
    };

    let watch_bridge_handle = watch_rx.and_then(|rx| {
        let ui_weak = ui.as_weak();
        thread::Builder::new()
            .name("resona-watch-bridge".into())
            .spawn(move || {
                while let Ok(event) = rx.recv() {
                    let ui_weak = ui_weak.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        let Some(ui) = ui_weak.upgrade() else {
                            return;
                        };
                        let lang = i18n::resolve_language(LanguagePref::from_code(
                            ui.get_language_pref().as_str(),
                        ));
                        match event {
                            WatchEvent::LibraryUpdated { indexed, removed } => {
                                ui.invoke_show_status_toast(SharedString::from(
                                    i18n::library_updated_text(indexed, removed, lang),
                                ));
                                ui.invoke_search_changed(ui.get_search_query());
                            }
                            WatchEvent::Error(msg) => {
                                warn!(%msg, "Error del vigilante de carpetas");
                            }
                        }
                    });
                }
                info!("Hilo puente 'resona-watch-bridge' finalizado");
            })
            .ok()
    });

    let (thumb_tx, thumb_rx, thumb_handle) =
        spawn_thumbnail_loader(artwork_cache.clone(), ui.as_weak())?;
    let (theme_tx, theme_rx, theme_handle) =
        spawn_theme_worker(artwork_cache.clone(), ui.as_weak())?;

    let covers = CoverCache::new(thumb_tx);
    let tracks_model = TrackListModel::new(
        stored_tracks.clone(),
        Rc::clone(&covers),
        Rc::clone(&effective_lang),
    );
    tracks_model.set_favorites(initial_favorites);
    let albums_model = AlbumGridModel::new(Rc::clone(&covers), Rc::clone(&effective_lang));
    let artists_model = ArtistListModel::new(Rc::clone(&covers), Rc::clone(&effective_lang));
    let playlists_model = Rc::new(VecModel::default());
    let folders_model = Rc::new(VecModel::default());
    let queue_model = QueueListModel::new(Rc::clone(&covers), Rc::clone(&effective_lang));

    let mut queue = PlaybackQueue::with_seed(runtime_shuffle_seed());
    queue.set_shuffle(session.shuffle);
    queue.set_repeat_mode(session.repeat_mode);

    let last_track = session
        .last_track_path
        .as_deref()
        .and_then(|p| library.find_track_by_path(p).ok().flatten());
    if let Some(ref track) = last_track {
        let start_idx = stored_tracks.iter().position(|t| t.id == track.id);
        queue.set_tracks(stored_tracks, start_idx);
    }

    let initial_count = tracks_model.len() as i32;
    ui.set_tracks(ModelRc::from(Rc::clone(&tracks_model)));
    ui.set_album_rows(ModelRc::from(Rc::clone(&albums_model)));
    ui.set_artists(ModelRc::from(Rc::clone(&artists_model)));
    ui.set_playlists(ModelRc::from(Rc::clone(&playlists_model)));
    ui.set_folders(ModelRc::from(Rc::clone(&folders_model)));
    ui.set_queue_items(ModelRc::from(Rc::clone(&queue_model)));
    ui.set_track_count(initial_count);
    ui.set_library_track_count(initial_count);
    ui.set_volume(session.volume);
    ui.set_is_muted(session.volume <= 0.001);
    ui.set_shuffle_enabled(session.shuffle);
    ui.set_repeat_mode(session.repeat_mode.to_index());
    ui.set_dark_mode(session.dark_mode);
    ui.set_dynamic_color(session.dynamic_color);

    let session_saver = match SessionSaver::spawn(library_paths.db_path.clone())
        .context("No se pudo iniciar el hilo de guardado de sesión")
    {
        Ok(saver) => saver,
        Err(err) => {
            show_fatal_startup_dialog(&err, log_path.as_deref(), initial_lang);
            return Err(err);
        }
    };

    let db_ui_weak = ui.as_weak();
    let (library_worker, db_rx) = match LibraryWorker::spawn(
        library_paths.db_path.clone(),
        artwork_cache.clone(),
        move || {
            let ui_weak = db_ui_weak.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = ui_weak.upgrade() {
                    ui.invoke_drain_library_updates();
                }
            });
        },
    )
    .context("No se pudo iniciar el hilo de consultas de biblioteca")
    {
        Ok(pair) => pair,
        Err(err) => {
            show_fatal_startup_dialog(&err, log_path.as_deref(), initial_lang);
            return Err(err);
        }
    };
    let search_debounce_timer = Rc::new(Timer::default());

    let mut app_state = AppState {
        models: ModelsBundle {
            covers,
            tracks: tracks_model,
            albums: albums_model,
            artists: artists_model,
            playlists: playlists_model,
            folders: folders_model,
            queue: queue_model,
        },
        queue,
        active_section: "songs".to_owned(),
        sort_field: TrackSortField::Title,
        sort_dir: SortDirection::Asc,
        detail_album: None,
        detail_artist: None,
        active_playlist_id: Some(FAVORITES_PLAYLIST_ID),
        picker_track_id: None,
        pending_confirm: None,
        active_track_id: None,
        active_artwork_hash: None,
        extracted_palettes: None,
        theme_tx: Some(theme_tx),
        artwork_cache,
        os_media,
        taskbar_controls: None,
        floating_player: None,
        floating_player_open: false,
        floating_compact_horizontal: false,
        floating_cover_aspect: 1.0,
        watcher,
        session_saver,
        library_worker,
        view_generation: 0,
        dark_mode: session.dark_mode,
        dynamic_color: session.dynamic_color,
        language_pref,
        effective_lang,
        now_playing_open: false,
        volume: session.volume,
        is_muted: session.volume <= 0.001,
        queue_open: false,
        auto_advancing: false,
        consecutive_load_failures: 0,
        pending_resume_position_ms: None,
    };

    app_state.apply_current_theme(&ui);
    app_state.sync_queue_model();
    refresh_folders_view(&app_state, &library);
    // SOLO actualizar la lista lateral de playlists sin sobrescribir `models.tracks` en "songs".
    refresh_playlists_list(&ui, &mut app_state, &library);
    let restored_position_ms = last_track
        .as_ref()
        .map(|track| sanitize_restored_position_ms(session.last_position_ms, track.duration_ms))
        .unwrap_or(0);
    let scrub = ScrubState::new(restored_position_ms);
    if let Some(ref track) = last_track {
        scrub
            .current_duration_ms
            .store(track.duration_ms, Ordering::Release);
        app_state.display_track(&ui, track);
        apply_position_to_ui(&ui, restored_position_ms, track.duration_ms);
        app_state.pending_resume_position_ms =
            (restored_position_ms > 0).then_some(restored_position_ms);
    }
    if let Some(recovery) = db_recovery {
        ui.set_error_message(SharedString::from(i18n::db_recovered_notice(
            &recovery.backup_path,
            initial_lang,
        )));
    }

    let state = Rc::new(RefCell::new(app_state));
    let library = Rc::new(RefCell::new(library));
    let scan_queue = Rc::new(RefCell::new(ScanQueue::new()));

    let bridge_handle = spawn_ui_bridge(ui.as_weak(), event_rx, scrub.clone())?;

    wire_callbacks(
        &ui,
        AppContext {
            state: Rc::clone(&state),
            library: Rc::clone(&library),
            library_paths,
            engine: Arc::clone(&engine),
            scrub: scrub.clone(),
            thumb_rx,
            theme_rx,
            db_rx,
            search_debounce_timer,
            scan_queue,
        },
    );

    let smtc_ui_weak = ui.as_weak();
    let smtc_state = Rc::clone(&state);
    let smtc_engine = Arc::clone(&engine);
    let smtc_scrub = scrub.clone();
    Timer::single_shot(Duration::from_millis(200), move || {
        if let Some(ui) = smtc_ui_weak.upgrade() {
            let pos = smtc_scrub.last_position_ms.load(Ordering::Acquire);
            smtc_state
                .borrow_mut()
                .ensure_os_media(&ui, smtc_engine.state(), pos);
        }
    });

    let close_state = Rc::clone(&state);
    ui.window().on_close_requested(move || {
        let mut st = close_state.borrow_mut();
        st.floating_player_open = false;
        if let Some(floating) = &st.floating_player {
            floating.set_marquee_active(false);
            let _ = floating.hide();
        }
        CloseRequestResponse::HideWindow
    });

    let run_result = ui
        .run()
        .context("Error en el bucle de eventos de la interfaz Slint");

    persist_session(&state.borrow(), &scrub);

    // Cerrar explícitamente canales y recursos antes de `join()`, porque `ui` aún puede retener clones de `state`.
    UI_WEAK_FOR_ENGINE.with(|slot| {
        slot.borrow_mut().take();
    });
    state.borrow_mut().shutdown();
    engine.shutdown();
    drop(ui);
    drop(state);
    drop(engine);

    if bridge_handle.join().is_err() {
        warn!("El hilo puente 'resona-ui-bridge' terminó con pánico");
    }
    if thumb_handle.join().is_err() {
        warn!("El hilo 'resona-thumb-loader' terminó con pánico");
    }
    if theme_handle.join().is_err() {
        warn!("El hilo 'resona-theme-worker' terminó con pánico");
    }
    if let Some(handle) = watch_bridge_handle
        && handle.join().is_err()
    {
        warn!("El hilo puente 'resona-watch-bridge' terminó con pánico");
    }

    info!("Resona finalizado correctamente");
    run_result
}

#[cfg(test)]
mod auto_advance_tests {
    use super::*;

    fn track(id: i64, name: &str) -> Track {
        Track {
            id,
            path: PathBuf::from(format!("C:/music/{name}.flac")),
            title: name.to_owned(),
            artist: None,
            album: None,
            album_artist: None,
            track_number: None,
            duration_ms: 1000,
            artwork_hash: None,
        }
    }

    #[test]
    fn skips_broken_track_in_middle_and_stops_after_one_lap_or_repeat_one() {
        let mut queue = PlaybackQueue::new();
        queue.set_tracks(
            vec![track(1, "ok1"), track(2, "broken"), track(3, "ok2")],
            Some(1),
        );
        let mut failures = 0;
        let next = next_track_after_auto_advance_error(&mut queue, &mut failures)
            .expect("should skip broken track");
        assert_eq!(next.id, 3);

        // Con todas rotas y RepeatMode::All, se detiene tras completar una vuelta.
        let mut all_broken = PlaybackQueue::new();
        all_broken.set_repeat_mode(RepeatMode::All);
        all_broken.set_tracks(
            vec![track(1, "b1"), track(2, "b2"), track(3, "b3")],
            Some(0),
        );
        let mut failures = 0;
        assert!(next_track_after_auto_advance_error(&mut all_broken, &mut failures).is_some());
        assert!(next_track_after_auto_advance_error(&mut all_broken, &mut failures).is_some());
        assert!(
            next_track_after_auto_advance_error(&mut all_broken, &mut failures).is_none(),
            "must stop after one full lap"
        );

        // Con RepeatMode::One, no debe reintentar en bucle.
        let mut repeat_one = PlaybackQueue::new();
        repeat_one.set_repeat_mode(RepeatMode::One);
        repeat_one.set_tracks(vec![track(1, "b1"), track(2, "ok2")], Some(0));
        let mut failures = 0;
        assert!(next_track_after_auto_advance_error(&mut repeat_one, &mut failures).is_none());
    }

    #[test]
    fn sanitize_and_resume_command_handle_bounds_and_zero() {
        assert_eq!(sanitize_restored_position_ms(45_000, 120_000), 45_000);
        assert_eq!(sanitize_restored_position_ms(120_000, 120_000), 0);
        assert_eq!(sanitize_restored_position_ms(180_000, 120_000), 0);
        assert_eq!(sanitize_restored_position_ms(15_000, 0), 15_000);

        let path = PathBuf::from("C:/music/song.flac");
        assert_eq!(
            play_command_for_resume(path.clone(), None),
            PlayerCommand::LoadAndPlay(path.clone())
        );
        assert_eq!(
            play_command_for_resume(path.clone(), Some(0)),
            PlayerCommand::LoadAndPlay(path.clone())
        );
        assert_eq!(
            play_command_for_resume(path.clone(), Some(32_500)),
            PlayerCommand::LoadAndPlayAt {
                path,
                position: Duration::from_millis(32_500),
            }
        );
    }

    #[test]
    fn compute_floating_sizes_adapt_across_resolutions_and_respect_safe_bounds() {
        struct SizeCase {
            phys_w: u32,
            phys_h: u32,
            sf: f32,
            compact: bool,
            aspect: f32,
            expected_max: (f32, f32),
            expected_target: (f32, f32),
        }

        let cases = [
            SizeCase {
                phys_w: 1366,
                phys_h: 768,
                sf: 1.0,
                compact: false,
                aspect: 1.0,
                expected_max: (320.0, 269.0),
                expected_target: (188.0, 264.0),
            },
            SizeCase {
                phys_w: 1366,
                phys_h: 768,
                sf: 1.0,
                compact: true,
                aspect: 1.0,
                expected_max: (460.0, 154.0),
                expected_target: (310.0, 116.0),
            },
            SizeCase {
                phys_w: 1920,
                phys_h: 1080,
                sf: 1.0,
                compact: false,
                aspect: 1.0,
                expected_max: (320.0, 378.0),
                expected_target: (188.0, 264.0),
            },
            SizeCase {
                phys_w: 1920,
                phys_h: 1080,
                sf: 1.0,
                compact: true,
                aspect: 1.0,
                expected_max: (460.0, 180.0),
                expected_target: (310.0, 116.0),
            },
            SizeCase {
                phys_w: 1920,
                phys_h: 1080,
                sf: 1.25,
                compact: false,
                aspect: 1.0,
                expected_max: (320.0, 302.0),
                expected_target: (188.0, 264.0),
            },
            SizeCase {
                phys_w: 1920,
                phys_h: 1080,
                sf: 1.25,
                compact: true,
                aspect: 1.0,
                expected_max: (460.0, 173.0),
                expected_target: (310.0, 116.0),
            },
            SizeCase {
                phys_w: 2558,
                phys_h: 1280,
                sf: 1.0,
                compact: false,
                aspect: 1.0,
                expected_max: (320.0, 380.0),
                expected_target: (188.0, 264.0),
            },
            SizeCase {
                phys_w: 2558,
                phys_h: 1280,
                sf: 1.0,
                compact: false,
                aspect: 500.0 / 433.0,
                expected_max: (320.0, 380.0),
                expected_target: (188.0, 240.0),
            },
            SizeCase {
                phys_w: 2558,
                phys_h: 1280,
                sf: 1.0,
                compact: false,
                aspect: 1.777,
                expected_max: (320.0, 380.0),
                expected_target: (188.0, 204.0),
            },
            SizeCase {
                phys_w: 2558,
                phys_h: 1280,
                sf: 1.0,
                compact: false,
                aspect: 0.75,
                expected_max: (320.0, 380.0),
                expected_target: (188.0, 296.0),
            },
            SizeCase {
                phys_w: 2558,
                phys_h: 1280,
                sf: 1.0,
                compact: false,
                aspect: 0.0,
                expected_max: (320.0, 380.0),
                expected_target: (188.0, 264.0),
            },
            SizeCase {
                phys_w: 2558,
                phys_h: 1280,
                sf: 1.0,
                compact: false,
                aspect: f32::NAN,
                expected_max: (320.0, 380.0),
                expected_target: (188.0, 264.0),
            },
            SizeCase {
                phys_w: 2558,
                phys_h: 1280,
                sf: 1.0,
                compact: true,
                aspect: 1.0,
                expected_max: (460.0, 180.0),
                expected_target: (360.0, 128.0),
            },
            SizeCase {
                phys_w: 3840,
                phys_h: 2160,
                sf: 1.5,
                compact: false,
                aspect: 1.0,
                expected_max: (320.0, 380.0),
                expected_target: (200.0, 276.0),
            },
            SizeCase {
                phys_w: 3840,
                phys_h: 2160,
                sf: 1.5,
                compact: true,
                aspect: 1.0,
                expected_max: (460.0, 180.0),
                expected_target: (360.0, 128.0),
            },
            SizeCase {
                phys_w: 400,
                phys_h: 400,
                sf: 1.0,
                compact: false,
                aspect: 1.0,
                expected_max: (180.0, 200.0),
                expected_target: (180.0, 200.0),
            },
            SizeCase {
                phys_w: 400,
                phys_h: 400,
                sf: 1.0,
                compact: true,
                aspect: 1.0,
                expected_max: (300.0, 114.0),
                expected_target: (300.0, 114.0),
            },
            SizeCase {
                phys_w: 1920,
                phys_h: 1080,
                sf: 0.0,
                compact: false,
                aspect: 1.0,
                expected_max: (320.0, 378.0),
                expected_target: (188.0, 264.0),
            },
        ];

        for c in cases {
            let max = compute_floating_max_logical_size(c.phys_w, c.phys_h, c.sf, c.compact);
            let target =
                compute_floating_target_logical_size(c.phys_w, c.phys_h, c.sf, c.compact, c.aspect);
            let min = floating_min_size(c.compact);

            assert_eq!(
                max, c.expected_max,
                "max mismatch for {}x{}@{} compact={}",
                c.phys_w, c.phys_h, c.sf, c.compact
            );
            assert_eq!(
                target, c.expected_target,
                "target mismatch for {}x{}@{} compact={} aspect={}",
                c.phys_w, c.phys_h, c.sf, c.compact, c.aspect
            );
            assert!(min.0 <= target.0 && target.0 <= max.0);
            assert!(min.1 <= target.1 && target.1 <= max.1);
        }
    }
}
