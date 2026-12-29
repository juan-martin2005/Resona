#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod i18n;
mod library_model;
mod os_media;
mod theme_engine;

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use crossbeam_channel::{Receiver, Sender};
use i18n::{EffectiveLang, LanguagePref};
use library_model::{
    AlbumGridModel, ArtistListModel, CoverCache, ThumbResult, TrackListModel,
    decode_to_slint_image, spawn_thumbnail_loader,
};
use os_media::OsMediaController;
use resona_audio_engine::RodioAudioEngine;
use resona_core::{
    AudioEngine, PlaybackQueue, PlaybackState, PlayerCommand, PlayerEvent, SessionState,
    SortDirection, Track, TrackSortField, format_duration_ms,
};
use resona_library_db::{
    ArtworkCache, LibraryPaths, LibraryStore, LibraryWatcher, ScanEvent, ScanProgress, WatchEvent,
    spawn_folder_scan,
};
use slint::{Image, ModelRc, Rgba8Pixel, SharedPixelBuffer, SharedString, Timer, VecModel, Weak};
use souvlaki::{MediaControlEvent, SeekDirection};
use theme_engine::{
    ResonaPalette, ThemeRequest, ThemeUpdate, apply_palette, base_palette, spawn_theme_worker,
};
use tracing::{debug, error, info, warn};
use tracing_subscriber::EnvFilter;

slint::include_modules!();

const SEEK_GUARD_MS: u64 = 250;
const FAVORITES_PLAYLIST_ID: i64 = 0;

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
        self.is_scrubbing.store(false, Ordering::Release);
        self.seek_guard_until_ms.store(0, Ordering::Release);
        self.last_position_ms.store(0, Ordering::Release);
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
    queue: Rc<VecModel<QueueItem>>,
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
    watcher: Option<LibraryWatcher>,
    dark_mode: bool,
    dynamic_color: bool,
    language_pref: LanguagePref,
    effective_lang: Rc<Cell<EffectiveLang>>,
    now_playing_open: bool,
    volume: f32,
    is_muted: bool,
    queue_open: bool,
}

impl AppState {
    fn lang(&self) -> EffectiveLang {
        self.effective_lang.get()
    }

    fn sync_queue_model(&self) {
        let lang = self.lang();
        let current_pos = self.queue.current_position();
        let items: Vec<QueueItem> = self
            .queue
            .ordered_tracks()
            .into_iter()
            .enumerate()
            .map(|(idx, track)| QueueItem {
                queue_index: idx as i32,
                title: SharedString::from(track.title.as_str()),
                artist: SharedString::from(i18n::display_track_artist(track, lang)),
                duration: SharedString::from(track.formatted_duration()),
                is_current: current_pos == Some(idx),
            })
            .collect();
        self.models.queue.set_vec(items);
    }

    fn apply_current_theme(&self, ui: &AppWindow) {
        let palette = if self.dynamic_color
            && let Some((dark, light)) = self.extracted_palettes
        {
            if self.dark_mode { dark } else { light }
        } else {
            base_palette(self.dark_mode)
        };
        apply_palette(ui, &palette);
    }

    fn ensure_os_media(&mut self, ui: &AppWindow, playback_state: PlaybackState, pos_ms: u64) {
        if self.os_media.is_none()
            && let Some(mut controller) = attach_os_media(ui)
        {
            if let Some(track) = self.queue.current() {
                let cover_path = track
                    .artwork_hash
                    .as_deref()
                    .map(|hash| self.artwork_cache.thumbnail_path(hash));
                controller.sync_metadata(track, cover_path.as_deref());
            }
            controller.sync_playback(playback_state, pos_ms);
            self.os_media = Some(controller);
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
                .map(|hash| self.artwork_cache.thumbnail_path(hash));
            os_media.sync_metadata(track, cover_path.as_deref());
        }
    }

    fn shutdown(&mut self) {
        self.os_media.take();
        if let Some(mut watcher) = self.watcher.take() {
            watcher.shutdown();
        }
        self.theme_tx.take();
        self.models.covers.borrow_mut().close();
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
            ui.invoke_sync_queue_ui();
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

fn refresh_songs_view(ui: &AppWindow, state: &AppState, library: &LibraryStore) {
    let query = ui.get_search_query();
    let result = if query.trim().is_empty() {
        library.list_tracks_sorted(state.sort_field, state.sort_dir)
    } else {
        library.search_tracks(query.as_str())
    };
    match result {
        Ok(tracks) => {
            let count = tracks.len() as i32;
            state.models.tracks.set_tracks(tracks);
            ui.set_track_count(count);
        }
        Err(err) => {
            error!(%err, "Error cargando lista de canciones");
            ui.set_error_message(SharedString::from(i18n::err_library(&err, state.lang())));
        }
    }
}

fn refresh_library_count(ui: &AppWindow, library: &LibraryStore) {
    if let Ok(all) = library.list_tracks() {
        ui.set_library_track_count(all.len() as i32);
    }
}

fn refresh_albums_view(ui: &AppWindow, state: &AppState, library: &LibraryStore) {
    let lang = state.lang();
    if let Some(ref album_key) = state.detail_album {
        match library.list_tracks_by_album(album_key) {
            Ok(tracks) => {
                let count = tracks.len();
                state.models.tracks.set_tracks(tracks);
                ui.set_in_detail_view(true);
                ui.set_detail_title(SharedString::from(i18n::display_album_str(
                    Some(album_key.as_str()),
                    lang,
                )));
                ui.set_detail_subtitle(SharedString::from(i18n::track_count_label(count, lang)));
                ui.set_track_count(count as i32);
            }
            Err(err) => error!(%err, "Error cargando pistas del álbum"),
        }
    } else {
        ui.set_in_detail_view(false);
        match library.list_albums() {
            Ok(albums) => state.models.albums.set_albums(albums),
            Err(err) => error!(%err, "Error cargando álbumes"),
        }
    }
}

fn refresh_artists_view(ui: &AppWindow, state: &AppState, library: &LibraryStore) {
    let lang = state.lang();
    if let Some(ref artist_key) = state.detail_artist {
        match library.list_tracks_by_artist(artist_key) {
            Ok(tracks) => {
                let count = tracks.len();
                state.models.tracks.set_tracks(tracks);
                ui.set_in_detail_view(true);
                ui.set_detail_title(SharedString::from(i18n::display_artist_str(
                    Some(artist_key.as_str()),
                    lang,
                )));
                ui.set_detail_subtitle(SharedString::from(i18n::track_count_label(count, lang)));
                ui.set_track_count(count as i32);
            }
            Err(err) => error!(%err, "Error cargando pistas del artista"),
        }
    } else {
        ui.set_in_detail_view(false);
        match library.list_artists() {
            Ok(artists) => state.models.artists.set_artists(artists),
            Err(err) => error!(%err, "Error cargando artistas"),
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
    let lang = state.lang();
    let favorites_count = library
        .list_favorite_track_ids()
        .map(|s| s.len())
        .unwrap_or(0);
    let favorites_name = i18n::favorites_playlist_name(lang);

    match library.list_playlists() {
        Ok(playlists) => {
            let valid_user_selection = state.active_playlist_id.is_some_and(|id| {
                id == FAVORITES_PLAYLIST_ID || playlists.iter().any(|p| p.id == id)
            });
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
                track_count_label: SharedString::from(i18n::track_count_label(
                    favorites_count,
                    lang,
                )),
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
        Err(err) => {
            error!(%err, "Error cargando playlists");
            None
        }
    }
}

fn refresh_playlists_view(ui: &AppWindow, state: &mut AppState, library: &LibraryStore) {
    let active_name = refresh_playlists_list(ui, state, library).unwrap_or_default();
    match state.active_playlist_id {
        Some(FAVORITES_PLAYLIST_ID) => {
            ui.set_detail_title(SharedString::from(active_name));
            if let Ok(tracks) = library.list_favorite_tracks() {
                ui.set_track_count(tracks.len() as i32);
                state.models.tracks.set_tracks(tracks);
            }
        }
        Some(pid) => {
            ui.set_detail_title(SharedString::from(active_name));
            if let Ok(tracks) = library.list_playlist_tracks(pid) {
                ui.set_track_count(tracks.len() as i32);
                state.models.tracks.set_tracks(tracks);
            }
        }
        None => {
            ui.set_detail_title(SharedString::from(""));
            state.models.tracks.set_tracks(Vec::new());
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

fn refresh_active_view(ui: &AppWindow, state: &mut AppState, library: &LibraryStore) {
    refresh_library_count(ui, library);
    match state.active_section.as_str() {
        "albums" => refresh_albums_view(ui, state, library),
        "artists" => refresh_artists_view(ui, state, library),
        "playlists" => refresh_playlists_view(ui, state, library),
        "settings" => refresh_folders_view(state, library),
        _ => refresh_songs_view(ui, state, library),
    }
}

fn persist_session(state: &AppState, library: &RefCell<LibraryStore>, scrub: &ScrubState) {
    let snapshot = state.snapshot_session(scrub.last_position_ms.load(Ordering::Acquire));
    if let Err(err) = library.borrow_mut().save_session_state(&snapshot) {
        warn!(%err, "No se pudo guardar el estado de sesión");
    }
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

fn sync_after_library_removal(
    ui: &AppWindow,
    ui_weak: &Weak<AppWindow>,
    state: &mut AppState,
    library: &RefCell<LibraryStore>,
    engine: &RodioAudioEngine,
    scrub: &ScrubState,
) {
    let lang = state.lang();
    let (remaining_tracks, remaining_favorites) = {
        let lib = library.borrow();
        (
            lib.list_tracks().unwrap_or_default(),
            lib.list_favorite_track_ids().unwrap_or_default(),
        )
    };
    let remaining_ids: std::collections::HashSet<i64> =
        remaining_tracks.iter().map(|t| t.id).collect();
    state.models.tracks.set_favorites(remaining_favorites);

    let active_removed = state
        .active_track_id
        .is_some_and(|id| !remaining_ids.contains(&id));
    if active_removed || remaining_ids.is_empty() {
        dispatch_engine_command(engine, PlayerCommand::Stop);
        scrub.reset();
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
    {
        let lib = library.borrow();
        refresh_folders_view(state, &lib);
        refresh_playlists_list(ui, state, &lib);
        refresh_active_view(ui, state, &lib);
    }
    persist_session(state, library, scrub);
    schedule_queue_sync(ui_weak);
}

fn format_scan_progress(progress: &ScanProgress, lang: EffectiveLang) -> (f32, String) {
    i18n::scan_progress_text(progress, lang)
}

fn format_scan_summary(progress: &ScanProgress, lang: EffectiveLang) -> String {
    i18n::scan_summary_text(progress, lang)
}

fn dispatch_engine_command(engine: &RodioAudioEngine, command: PlayerCommand) {
    if let Err(err) = engine.send_command(command) {
        error!(%err, "No se pudo enviar comando al motor de audio");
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
                            scrub.reset();
                            scrub
                                .current_duration_ms
                                .store(duration_ms, Ordering::Release);
                            if ui.get_current_title().is_empty() {
                                ui.set_current_title(SharedString::from(title_from_path(
                                    &path, lang,
                                )));
                            }
                            ui.set_elapsed_text(SharedString::from("0:00"));
                            ui.set_duration_text(SharedString::from(format_duration_ms(
                                duration_ms,
                            )));
                            ui.set_progress(0.0);
                            ui.set_error_message(SharedString::from(""));
                            ui.invoke_playback_state_synced(1);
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
                            } else {
                                ui.set_progress(0.0);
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
                            ui.set_error_message(SharedString::from(i18n::map_audio_error(
                                &message, lang,
                            )));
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
    scanning: Arc<AtomicBool>,
}

fn start_folder_scan_ui(
    ui: &AppWindow,
    ui_weak: Weak<AppWindow>,
    library: &Rc<RefCell<LibraryStore>>,
    library_paths: &LibraryPaths,
    scanning: &Arc<AtomicBool>,
    lang: EffectiveLang,
    folder: PathBuf,
) {
    if scanning
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        ui.set_scan_status(SharedString::from(i18n::scan_already_running(lang)));
        return;
    }

    if let Err(err) = library.borrow_mut().add_library_folder(&folder) {
        warn!(%err, "No se pudo persistir carpeta de biblioteca");
    }

    ui.set_is_scanning(true);
    ui.set_scan_progress(0.0);
    ui.set_scan_status(SharedString::from(i18n::scan_preparing(lang)));

    let scan_rx = match spawn_folder_scan(library_paths.clone(), folder) {
        Ok(rx) => rx,
        Err(err) => {
            scanning.store(false, Ordering::Release);
            ui.set_is_scanning(false);
            ui.set_scan_status(SharedString::from(""));
            ui.set_error_message(SharedString::from(i18n::err_scan_start(&err, lang)));
            return;
        }
    };

    let observer_scanning = Arc::clone(scanning);
    let _ = thread::Builder::new()
        .name("resona-scan-observer".into())
        .spawn(move || {
            let mut last_refresh_indexed: usize = 0;
            while let Ok(event) = scan_rx.recv() {
                match event {
                    ScanEvent::Progress(progress) => {
                        let should_refresh =
                            progress.indexed.saturating_sub(last_refresh_indexed) >= 100;
                        if should_refresh {
                            last_refresh_indexed = progress.indexed;
                        }
                        let (ratio, text) = format_scan_progress(&progress, lang);
                        let ui_weak = ui_weak.clone();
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
                        observer_scanning.store(false, Ordering::Release);
                        let text = format_scan_summary(&summary, lang);
                        let ui_weak = ui_weak.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = ui_weak.upgrade() {
                                ui.set_is_scanning(false);
                                ui.set_scan_progress(1.0);
                                ui.set_scan_status(SharedString::from(text));
                                ui.invoke_search_changed(ui.get_search_query());
                            }
                        });
                        break;
                    }
                    ScanEvent::Failed(message) => {
                        observer_scanning.store(false, Ordering::Release);
                        let error_text = i18n::err_scan_failed(&message, lang);
                        let ui_weak = ui_weak.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = ui_weak.upgrade() {
                                ui.set_is_scanning(false);
                                ui.set_scan_progress(0.0);
                                ui.set_scan_status(SharedString::from(""));
                                ui.set_error_message(SharedString::from(error_text));
                            }
                        });
                        break;
                    }
                }
            }
            observer_scanning.store(false, Ordering::Release);
        });
}

fn wire_callbacks(ui: &AppWindow, ctx: AppContext) {
    {
        let ui_weak = ui.as_weak();
        let state = Rc::clone(&ctx.state);
        let library = Rc::clone(&ctx.library);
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
            refresh_active_view(&ui, &mut state, &library.borrow());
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
            let state = state.borrow();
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
                            if state.active_artwork_hash.as_deref() == Some(hash.as_str()) {
                                ui.set_has_current_cover(true);
                                ui.set_current_cover(image);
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
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = Rc::clone(&ctx.state);
        let library = Rc::clone(&ctx.library);
        let scrub = ctx.scrub.clone();
        ui.on_toggle_dark_mode(move || {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let mut state = state.borrow_mut();
            state.dark_mode = !state.dark_mode;
            ui.set_dark_mode(state.dark_mode);
            state.apply_current_theme(&ui);
            persist_session(&state, &library, &scrub);
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = Rc::clone(&ctx.state);
        let library = Rc::clone(&ctx.library);
        let scrub = ctx.scrub.clone();
        ui.on_toggle_dynamic_color(move || {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let mut state = state.borrow_mut();
            state.dynamic_color = !state.dynamic_color;
            ui.set_dynamic_color(state.dynamic_color);
            state.apply_current_theme(&ui);
            persist_session(&state, &library, &scrub);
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
            let lib = library.borrow();
            refresh_playlists_list(&ui, &mut state, &lib);
            refresh_active_view(&ui, &mut state, &lib);
            state.sync_queue_model();
            drop(lib);
            persist_session(&state, &library, &scrub);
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
        let state = Rc::clone(&ctx.state);
        ui.on_sync_queue_ui(move || {
            state.borrow().sync_queue_model();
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
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = Rc::clone(&ctx.state);
        let library = Rc::clone(&ctx.library);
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
                    if let Some(current) = state.queue.current().cloned() {
                        state.display_track(&ui, &current);
                        dispatch_engine_command(&engine, PlayerCommand::LoadAndPlay(current.path));
                        persist_session(&state, &library, &scrub);
                    }
                }
                PlaybackState::Playing => {}
            }
        });
    }

    {
        let engine = Arc::clone(&ctx.engine);
        ui.on_os_media_pause(move || {
            dispatch_engine_command(&engine, PlayerCommand::Pause);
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
            if duration_ms > 0 {
                let ratio = (clamped_ms as f64 / duration_ms as f64).clamp(0.0, 1.0) as f32;
                ui.set_progress(ratio);
            }
            ui.set_elapsed_text(SharedString::from(format_duration_ms(clamped_ms)));
            dispatch_engine_command(
                &engine,
                PlayerCommand::Seek(Duration::from_millis(clamped_ms)),
            );
        });
    }

    {
        let ui_weak = ui.as_weak();
        let library = Rc::clone(&ctx.library);
        let state = Rc::clone(&ctx.state);
        ui.on_search_changed(move |_query| {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let mut state = state.borrow_mut();
            refresh_active_view(&ui, &mut state, &library.borrow());
        });
    }

    {
        let ui_weak = ui.as_weak();
        let library = Rc::clone(&ctx.library);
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
            refresh_songs_view(&ui, &state, &library.borrow());
        });
    }

    {
        let ui_weak = ui.as_weak();
        let library = Rc::clone(&ctx.library);
        let state = Rc::clone(&ctx.state);
        ui.on_album_selected(move |title| {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let mut state = state.borrow_mut();
            state.detail_album = Some(title.as_str().to_owned());
            refresh_albums_view(&ui, &state, &library.borrow());
        });
    }

    {
        let ui_weak = ui.as_weak();
        let library = Rc::clone(&ctx.library);
        let state = Rc::clone(&ctx.state);
        ui.on_artist_selected(move |name| {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let mut state = state.borrow_mut();
            state.detail_artist = Some(name.as_str().to_owned());
            refresh_artists_view(&ui, &state, &library.borrow());
        });
    }

    {
        let ui_weak = ui.as_weak();
        let library = Rc::clone(&ctx.library);
        let state = Rc::clone(&ctx.state);
        ui.on_back_from_detail(move || {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let mut state = state.borrow_mut();
            state.detail_album = None;
            state.detail_artist = None;
            refresh_active_view(&ui, &mut state, &library.borrow());
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = Rc::clone(&ctx.state);
        let library = Rc::clone(&ctx.library);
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
            state.queue.set_tracks(list, Some(0));
            if let Some(track) = state.queue.current().cloned() {
                state.display_track(&ui, &track);
                dispatch_engine_command(&engine, PlayerCommand::LoadAndPlay(track.path));
                persist_session(&state, &library, &scrub);
            }
            drop(state);
            schedule_queue_sync(&ui_weak);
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
                    refresh_playlists_view(&ui, &mut state, &library.borrow());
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
        ui.on_select_playlist(move |playlist_id| {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let mut state = state.borrow_mut();
            state.active_playlist_id = Some(i64::from(playlist_id));
            refresh_playlists_view(&ui, &mut state, &library.borrow());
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
        let engine = Arc::clone(&ctx.engine);
        let scrub = ctx.scrub.clone();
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
                    refresh_playlists_view(&ui, &mut state, &library.borrow());
                }
                PendingConfirmAction::RemoveFolder(folder) => {
                    if let Some(watcher) = state.borrow().watcher.as_ref() {
                        watcher.unwatch_folder(folder.clone());
                    }
                    let res = library.borrow_mut().remove_library_folder(&folder);
                    let mut state = state.borrow_mut();
                    let lang = state.lang();
                    match res {
                        Ok(removed) => {
                            ui.set_scan_status(SharedString::from(i18n::folder_removed_status(
                                removed, lang,
                            )));
                            sync_after_library_removal(
                                &ui, &ui_weak, &mut state, &library, &engine, &scrub,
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
                PendingConfirmAction::ClearLibrary => {
                    let folders = library.borrow().list_library_folders().unwrap_or_default();
                    if let Some(watcher) = state.borrow().watcher.as_ref() {
                        for folder in folders {
                            watcher.unwatch_folder(folder);
                        }
                    }
                    let res = library.borrow_mut().clear_library();
                    let mut state = state.borrow_mut();
                    let lang = state.lang();
                    match res {
                        Ok(removed) => {
                            ui.set_scan_status(SharedString::from(i18n::library_cleared_status(
                                removed, lang,
                            )));
                            sync_after_library_removal(
                                &ui, &ui_weak, &mut state, &library, &engine, &scrub,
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
            ui.set_scan_status(SharedString::from(i18n::track_added_to_named_playlist(
                &chosen_name,
                lang,
            )));
            if state.active_section == "playlists" {
                refresh_playlists_view(&ui, &mut state, &library.borrow());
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
                    refresh_playlists_view(&ui, &mut state, &library.borrow());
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
                    refresh_playlists_view(&ui, &mut state, &library.borrow());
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
                        refresh_playlists_view(&ui, &mut state, &library.borrow());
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
                        refresh_playlists_view(&ui, &mut state, &library.borrow());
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
        let library = Rc::clone(&ctx.library);
        let library_paths = ctx.library_paths.clone();
        let scanning = Arc::clone(&ctx.scanning);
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
            start_folder_scan_ui(
                &ui,
                ui_weak.clone(),
                &library,
                &library_paths,
                &scanning,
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
        let scanning = Arc::clone(&ctx.scanning);
        let state = Rc::clone(&ctx.state);
        ui.on_rescan_folder(move |folder_str| {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let lang = state.borrow().lang();
            start_folder_scan_ui(
                &ui,
                ui_weak.clone(),
                &library,
                &library_paths,
                &scanning,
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
                            "Audio (MP3, FLAC, OGG, WAV)",
                            &["mp3", "flac", "ogg", "wav", "m4a", "aac", "opus"],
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
        let ui_weak = ui.as_weak();
        let state = Rc::clone(&ctx.state);
        let library = Rc::clone(&ctx.library);
        let engine = Arc::clone(&ctx.engine);
        let scrub = ctx.scrub.clone();
        ui.on_local_file_selected(move |path_str| {
            if let Some(ui) = ui_weak.upgrade() {
                let path = PathBuf::from(path_str.as_str());
                let mut state = state.borrow_mut();
                let track = state.models.tracks.upsert_local_file(path.clone());
                let list = state.models.tracks.tracks_snapshot();
                let start_idx = state.models.tracks.index_of_id(track.id);
                state.queue.set_tracks(list, start_idx);
                ui.set_track_count(state.models.tracks.len() as i32);
                state.display_track(&ui, &track);
                dispatch_engine_command(&engine, PlayerCommand::LoadAndPlay(path));
                persist_session(&state, &library, &scrub);
                drop(state);
                schedule_queue_sync(&ui_weak);
            }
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
        let library = Rc::clone(&ctx.library);
        let engine = Arc::clone(&ctx.engine);
        let scrub = ctx.scrub.clone();
        ui.on_track_double_clicked(move |track_id| {
            if let Some(ui) = ui_weak.upgrade() {
                let mut state = state.borrow_mut();
                let list = state.models.tracks.tracks_snapshot();
                if let Some(idx) = state.models.tracks.index_of_id(i64::from(track_id)) {
                    state.queue.set_tracks(list, Some(idx));
                    if let Some(track) = state.queue.current().cloned() {
                        state.display_track(&ui, &track);
                        dispatch_engine_command(&engine, PlayerCommand::LoadAndPlay(track.path));
                        persist_session(&state, &library, &scrub);
                    }
                    drop(state);
                    schedule_queue_sync(&ui_weak);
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
                ui.set_scan_status(SharedString::from(i18n::queued_next_text(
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
        let library = Rc::clone(&ctx.library);
        let engine = Arc::clone(&ctx.engine);
        let scrub = ctx.scrub.clone();
        ui.on_track_ended_received(move || {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let mut state = state.borrow_mut();
            if let Some(next_track) = state.queue.on_track_ended().cloned() {
                state.display_track(&ui, &next_track);
                dispatch_engine_command(&engine, PlayerCommand::LoadAndPlay(next_track.path));
                persist_session(&state, &library, &scrub);
            }
            drop(state);
            schedule_queue_sync(&ui_weak);
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = Rc::clone(&ctx.state);
        let library = Rc::clone(&ctx.library);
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
                state.display_track(&ui, &track);
                dispatch_engine_command(&engine, PlayerCommand::LoadAndPlay(track.path));
                persist_session(&state, &library, &scrub);
                drop(state);
                schedule_queue_sync(&ui_weak);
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
        let state = Rc::clone(&ctx.state);
        let library = Rc::clone(&ctx.library);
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
                }
                PlaybackState::Paused => {
                    dispatch_engine_command(&engine, PlayerCommand::Play);
                }
                PlaybackState::Stopped => {
                    if let Some(current) = state.queue.current().cloned() {
                        state.display_track(&ui, &current);
                        dispatch_engine_command(&engine, PlayerCommand::LoadAndPlay(current.path));
                        persist_session(&state, &library, &scrub);
                    } else {
                        let list = state.models.tracks.tracks_snapshot();
                        if !list.is_empty() {
                            state.queue.set_tracks(list, Some(0));
                            if let Some(track) = state.queue.current().cloned() {
                                state.display_track(&ui, &track);
                                dispatch_engine_command(
                                    &engine,
                                    PlayerCommand::LoadAndPlay(track.path),
                                );
                                persist_session(&state, &library, &scrub);
                            }
                            drop(state);
                            schedule_queue_sync(&ui_weak);
                        }
                    }
                }
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = Rc::clone(&ctx.state);
        let library = Rc::clone(&ctx.library);
        let engine = Arc::clone(&ctx.engine);
        let scrub = ctx.scrub.clone();
        ui.on_previous_track(move || {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let mut state = state.borrow_mut();
            if let Some(track) = state.queue.previous_track().cloned() {
                state.display_track(&ui, &track);
                dispatch_engine_command(&engine, PlayerCommand::LoadAndPlay(track.path));
                persist_session(&state, &library, &scrub);
                drop(state);
                schedule_queue_sync(&ui_weak);
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = Rc::clone(&ctx.state);
        let library = Rc::clone(&ctx.library);
        let engine = Arc::clone(&ctx.engine);
        let scrub = ctx.scrub.clone();
        ui.on_next_track(move || {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let mut state = state.borrow_mut();
            if let Some(track) = state.queue.next_track().cloned() {
                state.display_track(&ui, &track);
                dispatch_engine_command(&engine, PlayerCommand::LoadAndPlay(track.path));
                persist_session(&state, &library, &scrub);
                drop(state);
                schedule_queue_sync(&ui_weak);
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = Rc::clone(&ctx.state);
        let library = Rc::clone(&ctx.library);
        let scrub = ctx.scrub.clone();
        ui.on_toggle_shuffle(move || {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let mut state = state.borrow_mut();
            let next = !state.queue.shuffle();
            state.queue.set_shuffle(next);
            ui.set_shuffle_enabled(next);
            persist_session(&state, &library, &scrub);
            drop(state);
            schedule_queue_sync(&ui_weak);
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = Rc::clone(&ctx.state);
        let library = Rc::clone(&ctx.library);
        let scrub = ctx.scrub.clone();
        ui.on_toggle_repeat(move || {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let mut state = state.borrow_mut();
            let mode = state.queue.cycle_repeat_mode();
            ui.set_repeat_mode(mode.to_index());
            persist_session(&state, &library, &scrub);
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
                    dispatch_engine_command(
                        &engine,
                        PlayerCommand::Seek(Duration::from_millis(target_ms)),
                    );
                    if let Some(os_media) = state.borrow_mut().os_media.as_mut() {
                        os_media.sync_playback(engine.state(), target_ms);
                    }
                }
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = Rc::clone(&ctx.state);
        let library = Rc::clone(&ctx.library);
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
                persist_session(&state, &library, &scrub);
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = Rc::clone(&ctx.state);
        let library = Rc::clone(&ctx.library);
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
                persist_session(&state, &library, &scrub);
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = Rc::clone(&ctx.state);
        ui.on_toggle_queue(move || {
            let next = {
                let mut state = state.borrow_mut();
                state.queue_open = !state.queue_open;
                state.queue_open
            };
            let ui_weak = ui_weak.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = ui_weak.upgrade() {
                    ui.set_queue_open(next);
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

fn main() -> Result<()> {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt().with_env_filter(filter).init();

    info!("Iniciando Resona (Fase 7)");

    let library_paths =
        LibraryPaths::default_system().context("No se pudieron inicializar las rutas de datos")?;
    let library = LibraryStore::open(&library_paths.db_path)
        .context("No se pudo abrir la base de datos SQLite de la biblioteca")?;
    let artwork_cache = ArtworkCache::new(library_paths.artwork_dir.clone())
        .context("No se pudo inicializar el caché de carátulas")?;

    let initial_folders = library.list_library_folders().unwrap_or_default();
    let initial_favorites = library.list_favorite_track_ids().unwrap_or_default();
    let session = library.load_session_state().unwrap_or_default();
    let language_pref = LanguagePref::from_code(&session.language);
    let initial_lang = i18n::resolve_language(language_pref);
    let effective_lang = Rc::new(Cell::new(initial_lang));
    let stored_tracks = library
        .list_tracks_sorted(TrackSortField::Title, SortDirection::Asc)
        .context("No se pudo consultar la biblioteca inicial")?;

    let (engine, event_rx) =
        RodioAudioEngine::spawn().context("No se pudo iniciar el motor de audio")?;
    let engine = Arc::new(engine);
    dispatch_engine_command(&engine, PlayerCommand::SetVolume(session.volume));

    let ui = AppWindow::new().context("No se pudo crear la ventana principal de Slint")?;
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
                                ui.set_scan_status(SharedString::from(i18n::library_updated_text(
                                    indexed, removed, lang,
                                )));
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
    let queue_model = Rc::new(VecModel::default());

    let mut queue = PlaybackQueue::new();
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
        watcher,
        dark_mode: session.dark_mode,
        dynamic_color: session.dynamic_color,
        language_pref,
        effective_lang,
        now_playing_open: false,
        volume: session.volume,
        is_muted: session.volume <= 0.001,
        queue_open: false,
    };

    app_state.apply_current_theme(&ui);
    app_state.sync_queue_model();
    refresh_folders_view(&app_state, &library);
    // SOLO actualizar la lista lateral de playlists sin sobrescribir `models.tracks` en "songs".
    refresh_playlists_list(&ui, &mut app_state, &library);
    if let Some(ref track) = last_track {
        app_state.display_track(&ui, track);
    }

    let state = Rc::new(RefCell::new(app_state));
    let library = Rc::new(RefCell::new(library));
    let scrub = ScrubState::new(session.last_position_ms);
    let scanning = Arc::new(AtomicBool::new(false));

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
            scanning,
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

    let run_result = ui
        .run()
        .context("Error en el bucle de eventos de la interfaz Slint");

    persist_session(&state.borrow(), &library, &scrub);

    // Cerrar explícitamente canales y recursos antes de `join()`, porque `ui` aún puede retener clones de `state`.
    state.borrow_mut().shutdown();
    engine.shutdown();
    drop(ui);
    drop(state);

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
