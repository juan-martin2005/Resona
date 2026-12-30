use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread::{self, JoinHandle};

use crossbeam_channel::{Receiver, Sender, unbounded};
use resona_core::{Album, ArtistSummary, Playlist, SortDirection, Track, TrackSortField};
use resona_library_db::{ArtworkCache, LibraryError, LibraryStore, import_single_file};
use tracing::{error, warn};

const FAVORITES_PLAYLIST_ID: i64 = 0;

#[derive(Debug, Clone)]
pub enum ViewQuery {
    Songs {
        query: String,
        sort_field: TrackSortField,
        sort_dir: SortDirection,
    },
    Albums {
        query: String,
        detail_album: Option<String>,
    },
    Artists {
        query: String,
        detail_artist: Option<String>,
    },
    Playlists {
        active_playlist_id: Option<i64>,
    },
    Settings,
}

#[derive(Debug, Clone)]
pub enum ViewPayload {
    Songs(Vec<Track>),
    Albums(Vec<Album>),
    AlbumDetail {
        title_key: String,
        tracks: Vec<Track>,
    },
    Artists(Vec<ArtistSummary>),
    ArtistDetail {
        name_key: String,
        tracks: Vec<Track>,
    },
    Playlists {
        playlists: Vec<Playlist>,
        favorites_count: usize,
        active_playlist_id: Option<i64>,
        tracks: Vec<Track>,
    },
    Settings {
        folders: Vec<PathBuf>,
    },
}

#[derive(Debug, Clone)]
pub struct RemovalSnapshot {
    pub removed: usize,
    pub remaining_ids: HashSet<i64>,
    pub remaining_favorites: HashSet<i64>,
    pub folders: Vec<PathBuf>,
    pub playlists: Vec<Playlist>,
    pub favorites_count: usize,
}

#[derive(Debug, Clone)]
pub struct SingleFileImportSnapshot {
    pub track: Track,
    pub total_library_count: usize,
    pub sorted_tracks: Vec<Track>,
}

#[derive(Debug, Clone)]
pub enum DbResult {
    ViewLoaded {
        generation: u64,
        total_library_count: usize,
        payload: ViewPayload,
    },
    SingleFileImported {
        result: Result<SingleFileImportSnapshot, String>,
    },
    FolderTracksLoaded {
        total_library_count: usize,
        tracks: Vec<Track>,
    },
    FolderRemoved {
        result: Result<RemovalSnapshot, String>,
    },
    LibraryCleared {
        result: Result<RemovalSnapshot, String>,
    },
    Error {
        generation: u64,
        message: String,
    },
}

enum DbJob {
    QueryActiveView {
        generation: u64,
        query: ViewQuery,
    },
    ImportSingleFile {
        path: PathBuf,
        sort_field: TrackSortField,
        sort_dir: SortDirection,
    },
    ListFolderTracks {
        folder: PathBuf,
    },
    RemoveFolder {
        folder: PathBuf,
    },
    ClearLibrary,
    Shutdown,
}

/// Hilo de trabajo dedicado para consultas pesadas y borrados de carpetas sin bloquear la UI.
pub struct LibraryWorker {
    tx: Option<Sender<DbJob>>,
    latest_generation: Arc<AtomicU64>,
    worker: Option<JoinHandle<()>>,
}

impl LibraryWorker {
    pub fn spawn<F>(
        db_path: PathBuf,
        artwork_cache: ArtworkCache,
        on_ready: F,
    ) -> Result<(Self, Receiver<DbResult>), LibraryError>
    where
        F: Fn() + Send + 'static,
    {
        let (job_tx, job_rx) = unbounded::<DbJob>();
        let (res_tx, res_rx) = unbounded::<DbResult>();
        let latest_generation = Arc::new(AtomicU64::new(0));
        let worker_gen = Arc::clone(&latest_generation);

        let worker = thread::Builder::new()
            .name("resona-db-worker".into())
            .spawn(move || {
                run_db_worker(db_path, artwork_cache, job_rx, res_tx, worker_gen, on_ready)
            })?;

        Ok((
            Self {
                tx: Some(job_tx),
                latest_generation,
                worker: Some(worker),
            },
            res_rx,
        ))
    }

    /// Programa la consulta de la vista activa descartando automáticamente generaciones obsoletas.
    pub fn request_view(&self, query: ViewQuery) -> u64 {
        let generation = self.latest_generation.fetch_add(1, Ordering::AcqRel) + 1;
        if let Some(tx) = &self.tx {
            let _ = tx.send(DbJob::QueryActiveView { generation, query });
        }
        generation
    }

    /// Extrae metadatos, guarda la portada y persiste un único archivo en SQLite en segundo plano.
    pub fn request_import_single_file(
        &self,
        path: PathBuf,
        sort_field: TrackSortField,
        sort_dir: SortDirection,
    ) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(DbJob::ImportSingleFile {
                path,
                sort_field,
                sort_dir,
            });
        }
    }

    /// Solicita las pistas indexadas dentro de una carpeta para integrarlas a la cola activa.
    pub fn request_folder_tracks(&self, folder: PathBuf) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(DbJob::ListFolderTracks { folder });
        }
    }

    /// Solicita eliminar una carpeta y sus pistas en segundo plano.
    pub fn request_remove_folder(&self, folder: PathBuf) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(DbJob::RemoveFolder { folder });
        }
    }

    /// Solicita vaciar toda la biblioteca en segundo plano.
    pub fn request_clear_library(&self) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(DbJob::ClearLibrary);
        }
    }

    pub fn shutdown(&mut self) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(DbJob::Shutdown);
        }
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for LibraryWorker {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn build_removal_snapshot(
    store: &LibraryStore,
    removed: usize,
) -> Result<RemovalSnapshot, LibraryError> {
    let remaining_favorites = store.list_favorite_track_ids()?;
    let favorites_count = remaining_favorites.len();
    let remaining_tracks = store.list_tracks()?;
    let remaining_ids = remaining_tracks.into_iter().map(|t| t.id).collect();
    let folders = store.list_library_folders()?;
    let playlists = store.list_playlists()?;
    Ok(RemovalSnapshot {
        removed,
        remaining_ids,
        remaining_favorites,
        folders,
        playlists,
        favorites_count,
    })
}

fn execute_view_query(store: &LibraryStore, query: ViewQuery) -> Result<ViewPayload, LibraryError> {
    match query {
        ViewQuery::Songs {
            query,
            sort_field,
            sort_dir,
        } => {
            let tracks = if query.trim().is_empty() {
                store.list_tracks_sorted(sort_field, sort_dir)?
            } else {
                store.search_tracks(&query)?
            };
            Ok(ViewPayload::Songs(tracks))
        }
        ViewQuery::Albums {
            query,
            detail_album,
        } => {
            if let Some(title_key) = detail_album {
                let tracks = store.list_tracks_by_album(&title_key)?;
                Ok(ViewPayload::AlbumDetail { title_key, tracks })
            } else if query.trim().is_empty() {
                Ok(ViewPayload::Albums(store.list_albums()?))
            } else {
                Ok(ViewPayload::Albums(store.search_albums(&query)?))
            }
        }
        ViewQuery::Artists {
            query,
            detail_artist,
        } => {
            if let Some(name_key) = detail_artist {
                let tracks = store.list_tracks_by_artist(&name_key)?;
                Ok(ViewPayload::ArtistDetail { name_key, tracks })
            } else if query.trim().is_empty() {
                Ok(ViewPayload::Artists(store.list_artists()?))
            } else {
                Ok(ViewPayload::Artists(store.search_artists(&query)?))
            }
        }
        ViewQuery::Playlists { active_playlist_id } => {
            let playlists = store.list_playlists()?;
            let favorites_count = store
                .list_favorite_track_ids()
                .map(|s| s.len())
                .unwrap_or(0);
            let resolved_id = match active_playlist_id {
                Some(FAVORITES_PLAYLIST_ID) => Some(FAVORITES_PLAYLIST_ID),
                Some(id) if playlists.iter().any(|p| p.id == id) => Some(id),
                _ => Some(FAVORITES_PLAYLIST_ID),
            };
            let tracks = match resolved_id {
                Some(FAVORITES_PLAYLIST_ID) => store.list_favorite_tracks()?,
                Some(pid) => store.list_playlist_tracks(pid)?,
                None => Vec::new(),
            };
            Ok(ViewPayload::Playlists {
                playlists,
                favorites_count,
                active_playlist_id: resolved_id,
                tracks,
            })
        }
        ViewQuery::Settings => Ok(ViewPayload::Settings {
            folders: store.list_library_folders()?,
        }),
    }
}

fn is_stale(generation: u64, latest_generation: &AtomicU64) -> bool {
    generation < latest_generation.load(Ordering::Acquire)
}

fn run_db_worker<F>(
    db_path: PathBuf,
    artwork_cache: ArtworkCache,
    job_rx: Receiver<DbJob>,
    res_tx: Sender<DbResult>,
    latest_generation: Arc<AtomicU64>,
    on_ready: F,
) where
    F: Fn() + Send + 'static,
{
    let mut store = match LibraryStore::open(&db_path) {
        Ok(store) => store,
        Err(err) => {
            error!(%err, "No se pudo abrir la conexión del hilo de consultas");
            let _ = res_tx.send(DbResult::Error {
                generation: 0,
                message: err.to_string(),
            });
            on_ready();
            return;
        }
    };

    while let Ok(job) = job_rx.recv() {
        match job {
            DbJob::QueryActiveView { generation, query } => {
                if is_stale(generation, &latest_generation) {
                    continue;
                }
                let result = (|| -> Result<(usize, ViewPayload), LibraryError> {
                    let total_library_count = store.count_tracks()?;
                    let payload = execute_view_query(&store, query)?;
                    Ok((total_library_count, payload))
                })();

                if is_stale(generation, &latest_generation) {
                    continue;
                }

                match result {
                    Ok((total_library_count, payload)) => {
                        let _ = res_tx.send(DbResult::ViewLoaded {
                            generation,
                            total_library_count,
                            payload,
                        });
                        on_ready();
                    }
                    Err(err) => {
                        warn!(%err, "Error ejecutando consulta de vista en segundo plano");
                        let _ = res_tx.send(DbResult::Error {
                            generation,
                            message: err.to_string(),
                        });
                        on_ready();
                    }
                }
            }
            DbJob::ImportSingleFile {
                path,
                sort_field,
                sort_dir,
            } => {
                let res =
                    import_single_file_job(&mut store, &artwork_cache, &path, sort_field, sort_dir);
                let _ = res_tx.send(DbResult::SingleFileImported { result: res });
                on_ready();
            }
            DbJob::ListFolderTracks { folder } => {
                let result = (|| -> Result<(usize, Vec<Track>), LibraryError> {
                    let total_library_count = store.count_tracks()?;
                    let tracks = store.list_tracks_in_folder(&folder)?;
                    Ok((total_library_count, tracks))
                })();
                match result {
                    Ok((total_library_count, tracks)) => {
                        let _ = res_tx.send(DbResult::FolderTracksLoaded {
                            total_library_count,
                            tracks,
                        });
                    }
                    Err(err) => {
                        warn!(%err, "Error listando pistas de la carpeta escaneada");
                        let _ = res_tx.send(DbResult::Error {
                            generation: 0,
                            message: err.to_string(),
                        });
                    }
                }
                on_ready();
            }
            DbJob::RemoveFolder { folder } => {
                let res = remove_folder_job(&mut store, &folder);
                let _ = res_tx.send(DbResult::FolderRemoved { result: res });
                on_ready();
            }
            DbJob::ClearLibrary => {
                let res = clear_library_job(&mut store);
                let _ = res_tx.send(DbResult::LibraryCleared { result: res });
                on_ready();
            }
            DbJob::Shutdown => break,
        }
    }
}

fn import_single_file_job(
    store: &mut LibraryStore,
    artwork_cache: &ArtworkCache,
    path: &Path,
    sort_field: TrackSortField,
    sort_dir: SortDirection,
) -> Result<SingleFileImportSnapshot, String> {
    let track = import_single_file(store, artwork_cache, path).map_err(|err| err.to_string())?;
    let total_library_count = store.count_tracks().map_err(|err| err.to_string())?;
    let sorted_tracks = store
        .list_tracks_sorted(sort_field, sort_dir)
        .map_err(|err| err.to_string())?;
    Ok(SingleFileImportSnapshot {
        track,
        total_library_count,
        sorted_tracks,
    })
}

fn remove_folder_job(store: &mut LibraryStore, folder: &Path) -> Result<RemovalSnapshot, String> {
    let removed = store
        .remove_library_folder(folder)
        .map_err(|err| err.to_string())?;
    build_removal_snapshot(store, removed).map_err(|err| err.to_string())
}

fn clear_library_job(store: &mut LibraryStore) -> Result<RemovalSnapshot, String> {
    let removed = store.clear_library().map_err(|err| err.to_string())?;
    build_removal_snapshot(store, removed).map_err(|err| err.to_string())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    use resona_library_db::ScannedTrack;

    use super::*;

    #[test]
    fn library_worker_discards_stale_generations_and_removes_folder_asynchronously() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("resona_lib_worker_{nanos}"));
        fs::create_dir_all(&dir).expect("create temp dir");
        let db_path = dir.join("library.db");
        let rock_dir = PathBuf::from("C:/music/rock");
        let jazz_dir = PathBuf::from("C:/music/jazz");

        {
            let mut store = LibraryStore::open(&db_path).expect("init db");
            store.add_library_folder(&rock_dir).expect("add rock");
            store.add_library_folder(&jazz_dir).expect("add jazz");
            store
                .upsert_batch(&[
                    ScannedTrack {
                        file_path: "C:/music/rock/anthem.wav".into(),
                        file_size: 100,
                        modified_at: 1,
                        title: "Rock Anthem".into(),
                        artist: Some("Rocker".into()),
                        album: Some("Loud".into()),
                        album_artist: None,
                        track_number: Some(1),
                        duration_ms: 1000,
                        artwork_hash: None,
                    },
                    ScannedTrack {
                        file_path: "C:/music/jazz/blue.wav".into(),
                        file_size: 100,
                        modified_at: 1,
                        title: "Blue Note".into(),
                        artist: Some("Jazzer".into()),
                        album: Some("Smooth".into()),
                        album_artist: None,
                        track_number: Some(1),
                        duration_ms: 2000,
                        artwork_hash: None,
                    },
                ])
                .expect("seed tracks");
        }

        let artwork_cache = ArtworkCache::new(dir.join("cache")).expect("create artwork cache");
        let (mut worker, rx) =
            LibraryWorker::spawn(db_path, artwork_cache, || {}).expect("spawn worker");
        let _gen1 = worker.request_view(ViewQuery::Songs {
            query: "Rock".into(),
            sort_field: TrackSortField::Title,
            sort_dir: SortDirection::Asc,
        });
        let gen2 = worker.request_view(ViewQuery::Songs {
            query: "Blue".into(),
            sort_field: TrackSortField::Title,
            sort_dir: SortDirection::Asc,
        });

        let mut latest_seen = None;
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if let Ok(DbResult::ViewLoaded {
                generation,
                total_library_count,
                payload,
            }) = rx.recv_timeout(Duration::from_millis(200))
            {
                assert_eq!(total_library_count, 2);
                latest_seen = Some((generation, payload));
                if generation == gen2 {
                    break;
                }
            }
        }
        let (seen_gen, payload) = latest_seen.expect("expected gen2 view loaded");
        assert_eq!(seen_gen, gen2);
        match payload {
            ViewPayload::Songs(tracks) => {
                assert_eq!(tracks.len(), 1);
                assert_eq!(tracks[0].title, "Blue Note");
            }
            other => panic!("unexpected payload: {other:?}"),
        }

        let album_gen = worker.request_view(ViewQuery::Albums {
            query: "Smoo".into(),
            detail_album: None,
        });
        let album_ev = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("expected filtered Albums view loaded");
        match album_ev {
            DbResult::ViewLoaded {
                generation,
                payload: ViewPayload::Albums(albums),
                ..
            } => {
                assert_eq!(generation, album_gen);
                assert_eq!(albums.len(), 1);
                assert_eq!(albums[0].title, "Smooth");
            }
            other => panic!("expected ViewPayload::Albums, got {other:?}"),
        }

        let artist_gen = worker.request_view(ViewQuery::Artists {
            query: "Jaz".into(),
            detail_artist: None,
        });
        let artist_ev = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("expected filtered Artists view loaded");
        match artist_ev {
            DbResult::ViewLoaded {
                generation,
                payload: ViewPayload::Artists(artists),
                ..
            } => {
                assert_eq!(generation, artist_gen);
                assert_eq!(artists.len(), 1);
                assert_eq!(artists[0].name, "Jazzer");
            }
            other => panic!("expected ViewPayload::Artists, got {other:?}"),
        }

        worker.request_folder_tracks(jazz_dir.clone());
        let folder_ev = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("expected FolderTracksLoaded result");
        match folder_ev {
            DbResult::FolderTracksLoaded {
                total_library_count,
                tracks,
            } => {
                assert_eq!(total_library_count, 2);
                assert_eq!(tracks.len(), 1);
                assert_eq!(tracks[0].title, "Blue Note");
            }
            other => panic!("expected FolderTracksLoaded, got {other:?}"),
        }

        let start = Instant::now();
        worker.request_remove_folder(rock_dir);
        assert!(start.elapsed() < Duration::from_millis(50));

        let removed_ev = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("expected FolderRemoved result");
        match removed_ev {
            DbResult::FolderRemoved { result } => {
                let snap = result.expect("remove ok");
                assert_eq!(snap.removed, 1);
                assert_eq!(snap.remaining_ids.len(), 1);
                assert_eq!(snap.folders, vec![jazz_dir]);
            }
            other => panic!("expected FolderRemoved, got {other:?}"),
        }

        let wav_path = dir.join("single.wav");
        let sample_rate: u32 = 8_000;
        let data_size: u32 = 800;
        let mut wav = Vec::with_capacity((44 + data_size) as usize);
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data_size).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&sample_rate.to_le_bytes());
        wav.extend_from_slice(&(sample_rate * 2).to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data_size.to_le_bytes());
        wav.resize((44 + data_size) as usize, 0);
        fs::write(&wav_path, wav).expect("write wav");

        worker.request_import_single_file(wav_path, TrackSortField::Title, SortDirection::Asc);
        let imported_ev = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("expected SingleFileImported result");
        match imported_ev {
            DbResult::SingleFileImported { result } => {
                let snap = result.expect("import ok");
                assert_eq!(snap.track.title, "single");
                assert_eq!(snap.total_library_count, 2);
                assert_eq!(snap.sorted_tracks.len(), 2);
            }
            other => panic!("expected SingleFileImported, got {other:?}"),
        }

        worker.shutdown();
        let _ = fs::remove_dir_all(dir);
    }
}
