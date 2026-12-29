use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::rc::Rc;
use std::thread::{self, JoinHandle};

use anyhow::{Context, Result};
use crossbeam_channel::{Receiver, Sender, unbounded};
use resona_core::{Album, ArtistSummary, Track};
use resona_library_db::ArtworkCache;
use slint::{
    Image, Model, ModelNotify, ModelTracker, Rgba8Pixel, SharedPixelBuffer, SharedString, Weak,
};
use tracing::debug;

use crate::i18n::{self, EffectiveLang};
use crate::{AlbumCardItem, AlbumRowItem, AppWindow, ArtistItem, TrackItem};

const MAX_CACHED_COVERS: usize = 256;
const ALBUMS_PER_ROW: usize = 4;

/// Miniatura RGBA decodificada en hilo de fondo, lista para materializarse como `slint::Image`.
pub struct DecodedThumb {
    pub hash: String,
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

pub enum ThumbResult {
    Ready(DecodedThumb),
    Missing(String),
}

/// Caché acotada en memoria de portadas compartida entre las vistas virtualizadas.
pub struct CoverCache {
    cache: HashMap<String, Image>,
    order: VecDeque<String>,
    in_flight: HashSet<String>,
    missing: HashSet<String>,
    thumb_tx: Option<Sender<String>>,
}

impl CoverCache {
    pub fn new(thumb_tx: Sender<String>) -> Rc<RefCell<Self>> {
        Rc::new(RefCell::new(Self {
            cache: HashMap::new(),
            order: VecDeque::new(),
            in_flight: HashSet::new(),
            missing: HashSet::new(),
            thumb_tx: Some(thumb_tx),
        }))
    }

    pub fn close(&mut self) {
        self.thumb_tx = None;
    }

    pub fn get_or_request(&mut self, hash: &str) -> Option<Image> {
        if let Some(image) = self.cache.get(hash) {
            return Some(image.clone());
        }
        if !self.in_flight.contains(hash)
            && !self.missing.contains(hash)
            && let Some(tx) = &self.thumb_tx
        {
            self.in_flight.insert(hash.to_owned());
            let _ = tx.send(hash.to_owned());
        }
        None
    }

    pub fn insert(&mut self, hash: String, image: Image) {
        self.in_flight.remove(&hash);
        if self.cache.contains_key(&hash) {
            return;
        }
        if self.cache.len() >= MAX_CACHED_COVERS
            && let Some(oldest) = self.order.pop_front()
        {
            self.cache.remove(&oldest);
        }
        self.order.push_back(hash.clone());
        self.cache.insert(hash, image);
    }

    pub fn mark_missing(&mut self, hash: &str) {
        self.in_flight.remove(hash);
        self.missing.insert(hash.to_owned());
    }
}

struct TrackModelInner {
    tracks: Vec<Track>,
    index_by_id: HashMap<i64, usize>,
    active_track_id: Option<i64>,
    favorite_ids: HashSet<i64>,
    next_temp_id: i64,
}

impl TrackModelInner {
    fn rebuild_index(&mut self) {
        self.index_by_id.clear();
        for (idx, track) in self.tracks.iter().enumerate() {
            self.index_by_id.insert(track.id, idx);
        }
    }
}

/// Modelo virtualizado de pistas (`ListView`) sin I/O ni decodificación en el hilo de UI.
pub struct TrackListModel {
    inner: RefCell<TrackModelInner>,
    covers: Rc<RefCell<CoverCache>>,
    lang: Rc<Cell<EffectiveLang>>,
    notify: ModelNotify,
}

impl TrackListModel {
    pub fn new(
        tracks: Vec<Track>,
        covers: Rc<RefCell<CoverCache>>,
        lang: Rc<Cell<EffectiveLang>>,
    ) -> Rc<Self> {
        let mut inner = TrackModelInner {
            tracks,
            index_by_id: HashMap::new(),
            active_track_id: None,
            favorite_ids: HashSet::new(),
            next_temp_id: -1,
        };
        inner.rebuild_index();

        Rc::new(Self {
            inner: RefCell::new(inner),
            covers,
            lang,
            notify: ModelNotify::default(),
        })
    }

    pub fn len(&self) -> usize {
        self.inner.borrow().tracks.len()
    }

    pub fn tracks_snapshot(&self) -> Vec<Track> {
        self.inner.borrow().tracks.clone()
    }

    pub fn set_tracks(&self, tracks: Vec<Track>) {
        {
            let mut inner = self.inner.borrow_mut();
            inner.tracks = tracks;
            inner.rebuild_index();
        }
        self.notify.reset();
    }

    pub fn set_favorites(&self, favorites: HashSet<i64>) {
        self.inner.borrow_mut().favorite_ids = favorites;
        self.notify.reset();
    }

    pub fn set_track_favorite(&self, track_id: i64, is_favorite: bool) {
        let row = {
            let mut inner = self.inner.borrow_mut();
            if is_favorite {
                inner.favorite_ids.insert(track_id);
            } else {
                inner.favorite_ids.remove(&track_id);
            }
            inner.index_by_id.get(&track_id).copied()
        };
        if let Some(row) = row {
            self.notify.row_changed(row);
        }
    }

    pub fn is_favorite(&self, track_id: i64) -> bool {
        self.inner.borrow().favorite_ids.contains(&track_id)
    }

    pub fn refresh_language(&self) {
        self.notify.reset();
    }

    pub fn set_active_track_id(&self, new_id: Option<i64>) {
        let (old_row, new_row) = {
            let mut inner = self.inner.borrow_mut();
            let old_row = inner
                .active_track_id
                .and_then(|id| inner.index_by_id.get(&id).copied());
            inner.active_track_id = new_id;
            let new_row = new_id.and_then(|id| inner.index_by_id.get(&id).copied());
            (old_row, new_row)
        };

        if let Some(row) = old_row {
            self.notify.row_changed(row);
        }
        if let Some(row) = new_row
            && Some(row) != old_row
        {
            self.notify.row_changed(row);
        }
    }

    pub fn track_by_id(&self, id: i64) -> Option<Track> {
        let inner = self.inner.borrow();
        let idx = *inner.index_by_id.get(&id)?;
        inner.tracks.get(idx).cloned()
    }

    pub fn index_of_id(&self, id: i64) -> Option<usize> {
        self.inner.borrow().index_by_id.get(&id).copied()
    }

    pub fn upsert_local_file(&self, path: PathBuf) -> Track {
        let lang = self.lang.get();
        let (track, inserted_at) = {
            let mut inner = self.inner.borrow_mut();
            if let Some(existing) = inner.tracks.iter().find(|t| t.path == path).cloned() {
                (existing, None)
            } else {
                let title = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| i18n::untitled_file(lang))
                    .to_owned();
                let id = inner.next_temp_id;
                inner.next_temp_id -= 1;
                let track = Track {
                    id,
                    path,
                    title,
                    artist: Some(i18n::local_file_artist(lang).to_owned()),
                    album: Some(i18n::current_session_album(lang).to_owned()),
                    album_artist: None,
                    track_number: None,
                    duration_ms: 0,
                    artwork_hash: None,
                };
                let idx = inner.tracks.len();
                inner.tracks.push(track.clone());
                inner.index_by_id.insert(track.id, idx);
                (track, Some(idx))
            }
        };

        if let Some(idx) = inserted_at {
            self.notify.row_added(idx, 1);
        }
        track
    }

    pub fn notify_cover_ready(&self, hash: &str) {
        let changed: Vec<usize> = self
            .inner
            .borrow()
            .tracks
            .iter()
            .enumerate()
            .filter_map(|(idx, t)| (t.artwork_hash.as_deref() == Some(hash)).then_some(idx))
            .collect();
        for row in changed {
            self.notify.row_changed(row);
        }
    }
}

impl Model for TrackListModel {
    type Data = TrackItem;

    fn row_count(&self) -> usize {
        self.inner.borrow().tracks.len()
    }

    fn row_data(&self, row: usize) -> Option<Self::Data> {
        let lang = self.lang.get();
        let (id, title, artist, album, duration, is_active, is_favorite, artwork_hash) = {
            let inner = self.inner.borrow();
            let track = inner.tracks.get(row)?;
            (
                track.id as i32,
                track.title.clone(),
                i18n::display_track_artist(track, lang),
                i18n::display_track_album(track, lang),
                track.formatted_duration(),
                inner.active_track_id == Some(track.id),
                inner.favorite_ids.contains(&track.id),
                track.artwork_hash.clone(),
            )
        };

        let cover = artwork_hash
            .as_deref()
            .and_then(|hash| self.covers.borrow_mut().get_or_request(hash));
        let (has_cover, cover_image) = match cover {
            Some(img) => (true, img),
            None => (false, Image::default()),
        };

        Some(TrackItem {
            id,
            index_label: SharedString::from(format!("{}", row + 1)),
            title: SharedString::from(title),
            artist: SharedString::from(artist),
            album: SharedString::from(album),
            duration: SharedString::from(duration),
            is_active,
            is_favorite,
            has_cover,
            cover_image,
        })
    }

    fn model_tracker(&self) -> &dyn ModelTracker {
        &self.notify
    }
}

/// Modelo virtualizado de cuadrícula de álbumes (4 tarjetas por fila).
pub struct AlbumGridModel {
    albums: RefCell<Vec<Album>>,
    covers: Rc<RefCell<CoverCache>>,
    lang: Rc<Cell<EffectiveLang>>,
    notify: ModelNotify,
}

impl AlbumGridModel {
    pub fn new(covers: Rc<RefCell<CoverCache>>, lang: Rc<Cell<EffectiveLang>>) -> Rc<Self> {
        Rc::new(Self {
            albums: RefCell::new(Vec::new()),
            covers,
            lang,
            notify: ModelNotify::default(),
        })
    }

    pub fn set_albums(&self, albums: Vec<Album>) {
        *self.albums.borrow_mut() = albums;
        self.notify.reset();
    }

    pub fn refresh_language(&self) {
        self.notify.reset();
    }

    pub fn notify_cover_ready(&self, hash: &str) {
        let changed: Vec<usize> = {
            let albums = self.albums.borrow();
            let mut rows = HashSet::new();
            for (idx, album) in albums.iter().enumerate() {
                if album.artwork_hash.as_deref() == Some(hash) {
                    rows.insert(idx / ALBUMS_PER_ROW);
                }
            }
            rows.into_iter().collect()
        };
        for row in changed {
            self.notify.row_changed(row);
        }
    }

    fn card_at(&self, index: usize) -> (bool, AlbumCardItem) {
        let album_opt = self.albums.borrow().get(index).cloned();
        let Some(album) = album_opt else {
            return (
                false,
                AlbumCardItem {
                    key: SharedString::default(),
                    title: SharedString::default(),
                    artist: SharedString::default(),
                    track_count_label: SharedString::default(),
                    has_cover: false,
                    cover_image: Image::default(),
                },
            );
        };

        let lang = self.lang.get();
        let cover = album
            .artwork_hash
            .as_deref()
            .and_then(|hash| self.covers.borrow_mut().get_or_request(hash));
        let (has_cover, cover_image) = match cover {
            Some(img) => (true, img),
            None => (false, Image::default()),
        };

        (
            true,
            AlbumCardItem {
                key: SharedString::from(album.title.as_str()),
                title: SharedString::from(i18n::display_album_str(
                    Some(album.title.as_str()),
                    lang,
                )),
                artist: SharedString::from(i18n::display_artist_str(album.artist.as_deref(), lang)),
                track_count_label: SharedString::from(i18n::track_count_label(
                    album.track_count as usize,
                    lang,
                )),
                has_cover,
                cover_image,
            },
        )
    }
}

impl Model for AlbumGridModel {
    type Data = AlbumRowItem;

    fn row_count(&self) -> usize {
        let len = self.albums.borrow().len();
        len.div_ceil(ALBUMS_PER_ROW)
    }

    fn row_data(&self, row: usize) -> Option<Self::Data> {
        if row >= self.row_count() {
            return None;
        }
        let base = row * ALBUMS_PER_ROW;
        let (has_0, c0) = self.card_at(base);
        let (has_1, c1) = self.card_at(base + 1);
        let (has_2, c2) = self.card_at(base + 2);
        let (has_3, c3) = self.card_at(base + 3);
        Some(AlbumRowItem {
            has_0,
            c0,
            has_1,
            c1,
            has_2,
            c2,
            has_3,
            c3,
        })
    }

    fn model_tracker(&self) -> &dyn ModelTracker {
        &self.notify
    }
}

/// Modelo virtualizado de lista de artistas.
pub struct ArtistListModel {
    artists: RefCell<Vec<ArtistSummary>>,
    covers: Rc<RefCell<CoverCache>>,
    lang: Rc<Cell<EffectiveLang>>,
    notify: ModelNotify,
}

impl ArtistListModel {
    pub fn new(covers: Rc<RefCell<CoverCache>>, lang: Rc<Cell<EffectiveLang>>) -> Rc<Self> {
        Rc::new(Self {
            artists: RefCell::new(Vec::new()),
            covers,
            lang,
            notify: ModelNotify::default(),
        })
    }

    pub fn set_artists(&self, artists: Vec<ArtistSummary>) {
        *self.artists.borrow_mut() = artists;
        self.notify.reset();
    }

    pub fn refresh_language(&self) {
        self.notify.reset();
    }

    pub fn notify_cover_ready(&self, hash: &str) {
        let changed: Vec<usize> = self
            .artists
            .borrow()
            .iter()
            .enumerate()
            .filter_map(|(idx, a)| (a.artwork_hash.as_deref() == Some(hash)).then_some(idx))
            .collect();
        for row in changed {
            self.notify.row_changed(row);
        }
    }
}

impl Model for ArtistListModel {
    type Data = ArtistItem;

    fn row_count(&self) -> usize {
        self.artists.borrow().len()
    }

    fn row_data(&self, row: usize) -> Option<Self::Data> {
        let artist = self.artists.borrow().get(row).cloned()?;
        let lang = self.lang.get();
        let cover = artist
            .artwork_hash
            .as_deref()
            .and_then(|hash| self.covers.borrow_mut().get_or_request(hash));
        let (has_cover, cover_image) = match cover {
            Some(img) => (true, img),
            None => (false, Image::default()),
        };

        Some(ArtistItem {
            key: SharedString::from(artist.name.as_str()),
            name: SharedString::from(i18n::display_artist_str(Some(artist.name.as_str()), lang)),
            subtitle: SharedString::from(i18n::artist_subtitle(
                artist.album_count,
                artist.track_count,
                lang,
            )),
            has_cover,
            cover_image,
        })
    }

    fn model_tracker(&self) -> &dyn ModelTracker {
        &self.notify
    }
}

/// Materializa una miniatura decodificada en `slint::Image` (solo en el hilo de UI).
pub fn decode_to_slint_image(thumb: &DecodedThumb) -> Option<Image> {
    let expected_len = (thumb.width as usize)
        .saturating_mul(thumb.height as usize)
        .saturating_mul(4);
    if thumb.width == 0 || thumb.height == 0 || thumb.rgba.len() != expected_len {
        return None;
    }
    let buffer =
        SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(&thumb.rgba, thumb.width, thumb.height);
    Some(Image::from_rgba8(buffer))
}

/// Arranca un hilo dedicado para decodificar miniaturas cacheadas sin bloquear la UI.
pub fn spawn_thumbnail_loader(
    artwork_cache: ArtworkCache,
    ui_weak: Weak<AppWindow>,
) -> Result<(Sender<String>, Receiver<ThumbResult>, JoinHandle<()>)> {
    let (req_tx, req_rx) = unbounded::<String>();
    let (res_tx, res_rx) = unbounded::<ThumbResult>();

    let handle = thread::Builder::new()
        .name("resona-thumb-loader".into())
        .spawn(move || {
            while let Ok(hash) = req_rx.recv() {
                match artwork_cache.load_rgba(&hash) {
                    Ok((width, height, rgba)) => {
                        let _ = res_tx.send(ThumbResult::Ready(DecodedThumb {
                            hash,
                            width,
                            height,
                            rgba,
                        }));
                    }
                    Err(err) => {
                        debug!(%hash, %err, "No se pudo cargar miniatura cacheada");
                        let _ = res_tx.send(ThumbResult::Missing(hash));
                    }
                }

                if res_tx.len() == 1 || req_rx.is_empty() {
                    let ui_weak = ui_weak.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = ui_weak.upgrade() {
                            ui.invoke_drain_thumbnails();
                        }
                    });
                }
            }
        })
        .context("No se pudo iniciar el hilo de carga de miniaturas")?;

    Ok((req_tx, res_rx, handle))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cover_cache_close_disconnects_sender() {
        let (tx, rx) = unbounded::<String>();
        let cache = CoverCache::new(tx);
        cache.borrow_mut().close();
        assert!(
            rx.recv_timeout(std::time::Duration::from_millis(50))
                .is_err()
        );
    }
}
