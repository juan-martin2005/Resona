mod artwork;
mod paths;
mod scanner;
mod schema;
mod store;
mod watcher;

use thiserror::Error;

pub use artwork::{ArtworkCache, THUMBNAIL_MAX_DIM, load_hi_res_cover_rgba};
pub use paths::LibraryPaths;
pub use scanner::{
    SCAN_BATCH_SIZE, ScanEvent, ScanProgress, import_single_file, scan_folder,
    scan_folder_cancellable, spawn_folder_scan, spawn_folder_scan_cancellable,
};
pub use store::{DatabaseRecovery, FileStamp, LibraryStore, ScannedTrack};
pub use watcher::{LibraryWatcher, WATCH_DEBOUNCE, WatchEvent};

/// Errores de acceso, migración o indexación de la biblioteca local.
#[derive(Debug, Error)]
pub enum LibraryError {
    #[error("Error de SQLite: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("Error de entrada/salida: {0}")]
    Io(#[from] std::io::Error),
    #[error("Error leyendo metadatos de audio: {0}")]
    Metadata(String),
    #[error("Error procesando carátula: {0}")]
    Artwork(String),
    #[error("Versión de esquema no soportada: encontrada {found}, soportada hasta {supported}")]
    UnsupportedSchemaVersion { found: i32, supported: i32 },
    #[error("Error de almacenamiento: {0}")]
    Storage(String),
}

impl LibraryError {
    /// Indica si el error corresponde a corrupción del archivo SQLite
    /// (a diferencia de permisos, disco lleno, bloqueo o versión futura).
    pub fn is_corrupt_database(&self) -> bool {
        matches!(
            self,
            Self::Sqlite(rusqlite::Error::SqliteFailure(err, _))
                if matches!(
                    err.code,
                    rusqlite::ErrorCode::NotADatabase | rusqlite::ErrorCode::DatabaseCorrupt
                )
        )
    }

    /// Indica si SQLite está temporalmente ocupado o bloqueado por otra conexión.
    pub fn is_busy_or_locked(&self) -> bool {
        matches!(
            self,
            Self::Sqlite(rusqlite::Error::SqliteFailure(err, _))
                if matches!(
                    err.code,
                    rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
                )
        )
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    use image::{ImageBuffer, ImageFormat, Rgb};

    use super::*;

    fn unique_temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("resona_lib_test_{label}_{nanos}"));
        fs::create_dir_all(&dir).expect("create temp test dir");
        dir
    }

    fn write_minimal_wav(path: &std::path::Path, duration_samples: u32) {
        let sample_rate: u32 = 8_000;
        let channels: u16 = 1;
        let bits_per_sample: u16 = 16;
        let byte_rate = sample_rate * u32::from(channels) * u32::from(bits_per_sample / 8);
        let block_align = channels * (bits_per_sample / 8);
        let data_size = duration_samples * u32::from(block_align);
        let riff_size = 36 + data_size;

        let mut buf = Vec::with_capacity((44 + data_size) as usize);
        buf.extend_from_slice(b"RIFF");
        buf.extend_from_slice(&riff_size.to_le_bytes());
        buf.extend_from_slice(b"WAVE");
        buf.extend_from_slice(b"fmt ");
        buf.extend_from_slice(&16u32.to_le_bytes());
        buf.extend_from_slice(&1u16.to_le_bytes()); // PCM
        buf.extend_from_slice(&channels.to_le_bytes());
        buf.extend_from_slice(&sample_rate.to_le_bytes());
        buf.extend_from_slice(&byte_rate.to_le_bytes());
        buf.extend_from_slice(&block_align.to_le_bytes());
        buf.extend_from_slice(&bits_per_sample.to_le_bytes());
        buf.extend_from_slice(b"data");
        buf.extend_from_slice(&data_size.to_le_bytes());
        buf.resize((44 + data_size) as usize, 0);

        fs::write(path, buf).expect("write minimal wav");
    }

    #[test]
    fn migrations_are_idempotent_and_set_user_version() {
        let store = LibraryStore::open_in_memory().expect("open in-memory store");
        assert_eq!(
            store.user_version().expect("read version"),
            schema::CURRENT_SCHEMA_VERSION
        );
        assert!(store.list_tracks().expect("list tracks").is_empty());

        let dir = unique_temp_dir("migrations");
        let db_path = dir.join("library.db");
        {
            let first = LibraryStore::open(&db_path).expect("first open");
            assert_eq!(
                first.user_version().expect("latest"),
                schema::CURRENT_SCHEMA_VERSION
            );
        }
        {
            let second = LibraryStore::open(&db_path).expect("second open");
            assert_eq!(
                second.user_version().expect("latest still"),
                schema::CURRENT_SCHEMA_VERSION
            );
        }
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn migration_v4_moves_legacy_favorites_playlist_into_favorite_tracks() {
        let dir = unique_temp_dir("migration_v4");
        let db_path = dir.join("library.db");

        let track_id = {
            let mut store = LibraryStore::open(&db_path).expect("open db");
            store
                .upsert_batch(&[ScannedTrack {
                    file_path: "C:/music/fav.flac".into(),
                    file_size: 123,
                    modified_at: 1,
                    title: "Legacy Fav".into(),
                    artist: Some("Artist".into()),
                    album: Some("Album".into()),
                    album_artist: None,
                    track_number: Some(1),
                    duration_ms: 180_000,
                    artwork_hash: None,
                }])
                .expect("insert track");
            store.list_tracks().expect("list")[0].id
        };

        // Simular estado v3 con una playlist heredada "Favoritas"
        {
            let conn = rusqlite::Connection::open(&db_path).expect("open raw conn");
            conn.execute_batch(
                "INSERT INTO playlists (name, created_at) VALUES ('Favoritas', 1);
                 PRAGMA user_version = 3;",
            )
            .expect("seed legacy playlist");
            let pl_id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO playlist_tracks (playlist_id, position, track_id) VALUES (?1, 0, ?2)",
                rusqlite::params![pl_id, track_id],
            )
            .expect("link track to legacy playlist");
        }

        let reopened = LibraryStore::open(&db_path).expect("reopen migrated db");
        assert_eq!(reopened.user_version().expect("version 4"), 4);
        assert!(reopened.list_playlists().expect("playlists").is_empty());
        let favs = reopened.list_favorite_tracks().expect("favorite tracks");
        assert_eq!(favs.len(), 1);
        assert_eq!(favs[0].id, track_id);

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn removing_library_folder_removes_its_tracks_and_clear_library_empties_all() {
        let mut store = LibraryStore::open_in_memory().expect("open store");
        let main_dir = std::path::Path::new("C:/music/main");
        let other_dir = std::path::Path::new("C:/music/other");
        store.add_library_folder(main_dir).expect("add main");
        store.add_library_folder(other_dir).expect("add other");

        store
            .upsert_batch(&[
                ScannedTrack {
                    file_path: "C:/music/main/uno.flac".into(),
                    file_size: 100,
                    modified_at: 1,
                    title: "Principal Uno".into(),
                    artist: Some("Artista A".into()),
                    album: Some("Álbum A".into()),
                    album_artist: None,
                    track_number: Some(1),
                    duration_ms: 150_000,
                    artwork_hash: None,
                },
                ScannedTrack {
                    file_path: "C:/music/other/dos.flac".into(),
                    file_size: 100,
                    modified_at: 1,
                    title: "Otra Dos".into(),
                    artist: Some("Artista B".into()),
                    album: Some("Álbum B".into()),
                    album_artist: None,
                    track_number: Some(1),
                    duration_ms: 180_000,
                    artwork_hash: None,
                },
            ])
            .expect("insert tracks");

        let main_track = store
            .find_track_by_path(std::path::Path::new("C:/music/main/uno.flac"))
            .expect("find main")
            .expect("main exists");
        store
            .set_favorite_track(main_track.id, true)
            .expect("favorite main");

        let removed = store
            .remove_library_folder(main_dir)
            .expect("remove main folder");
        assert_eq!(removed, 1);
        assert_eq!(
            store.list_library_folders().expect("remaining folders"),
            vec![PathBuf::from("C:/music/other")]
        );
        assert_eq!(store.list_tracks().expect("remaining tracks").len(), 1);
        assert!(
            store
                .search_tracks("Principal")
                .expect("fts cleaned")
                .is_empty()
        );
        assert!(
            store
                .list_favorite_tracks()
                .expect("favorites cascaded")
                .is_empty()
        );

        let cleared = store.clear_library().expect("clear library");
        assert_eq!(cleared, 1);
        assert!(store.list_library_folders().expect("no folders").is_empty());
        assert!(store.list_tracks().expect("no tracks").is_empty());
        assert!(store.search_tracks("Otra").expect("fts empty").is_empty());
    }

    #[test]
    fn sorting_albums_and_artists_queries_work() {
        let mut store = LibraryStore::open_in_memory().expect("open store");
        let batch = vec![
            ScannedTrack {
                file_path: "C:/m/1.flac".into(),
                file_size: 10,
                modified_at: 1,
                title: "Zafiro".into(),
                artist: Some("Alba".into()),
                album: Some("Norte".into()),
                album_artist: Some("Alba".into()),
                track_number: Some(2),
                duration_ms: 120_000,
                artwork_hash: Some("hash_norte".into()),
            },
            ScannedTrack {
                file_path: "C:/m/2.flac".into(),
                file_size: 20,
                modified_at: 2,
                title: "Ámbar".into(),
                artist: Some("Alba".into()),
                album: Some("Norte".into()),
                album_artist: Some("Alba".into()),
                track_number: Some(1),
                duration_ms: 300_000,
                artwork_hash: None,
            },
            ScannedTrack {
                file_path: "C:/m/3.flac".into(),
                file_size: 30,
                modified_at: 3,
                title: "Bruma".into(),
                artist: Some("Vega".into()),
                album: None,
                album_artist: None,
                track_number: None,
                duration_ms: 200_000,
                artwork_hash: None,
            },
        ];
        store.upsert_batch(&batch).expect("insert batch");

        let by_dur_desc = store
            .list_tracks_sorted(
                resona_core::TrackSortField::Duration,
                resona_core::SortDirection::Desc,
            )
            .expect("sort dur desc");
        assert_eq!(by_dur_desc[0].duration_ms, 300_000);
        assert_eq!(by_dur_desc[2].duration_ms, 120_000);

        let albums = store.list_albums().expect("list albums");
        assert_eq!(albums.len(), 2);
        let norte = albums
            .iter()
            .find(|a| a.title == "Norte")
            .expect("norte album");
        assert_eq!(norte.track_count, 2);
        assert_eq!(norte.artwork_hash.as_deref(), Some("hash_norte"));

        let norte_tracks = store.list_tracks_by_album("Norte").expect("album tracks");
        assert_eq!(norte_tracks.len(), 2);
        assert_eq!(norte_tracks[0].track_number, Some(1));
        assert_eq!(norte_tracks[1].track_number, Some(2));

        let artists = store.list_artists().expect("list artists");
        assert_eq!(artists.len(), 2);
        assert_eq!(
            store
                .list_tracks_by_artist("Vega")
                .expect("vega tracks")
                .len(),
            1
        );
    }

    #[test]
    fn folders_playlists_and_session_state_persist() {
        let mut store = LibraryStore::open_in_memory().expect("open store");
        let folder = std::path::Path::new("C:/music/library");
        store.add_library_folder(folder).expect("add folder");
        store
            .add_library_folder(folder)
            .expect("add folder idempotent");
        assert_eq!(store.list_library_folders().expect("folders").len(), 1);
        store.remove_library_folder(folder).expect("remove folder");
        assert!(
            store
                .list_library_folders()
                .expect("folders empty")
                .is_empty()
        );

        store
            .upsert_batch(&[ScannedTrack {
                file_path: "C:/music/a.flac".into(),
                file_size: 100,
                modified_at: 1,
                title: "Canción A".into(),
                artist: Some("A".into()),
                album: Some("B".into()),
                album_artist: None,
                track_number: Some(1),
                duration_ms: 150_000,
                artwork_hash: None,
            }])
            .expect("insert track");
        let track = store.list_tracks().expect("list")[0].clone();

        let pl = store.create_playlist("Favoritas").expect("create playlist");
        store
            .add_track_to_playlist(pl.id, track.id)
            .expect("add to playlist");
        store
            .add_track_to_playlist(pl.id, track.id)
            .expect("add duplicate idempotent");
        assert_eq!(
            store.list_playlist_tracks(pl.id).expect("pl tracks").len(),
            1
        );
        assert_eq!(store.list_playlists().expect("playlists")[0].track_count, 1);

        store
            .remove_track_from_playlist(pl.id, track.id)
            .expect("rm from pl");
        assert!(
            store
                .list_playlist_tracks(pl.id)
                .expect("pl empty")
                .is_empty()
        );

        store.delete_playlist(pl.id).expect("delete playlist");
        assert!(store.list_playlists().expect("no playlists").is_empty());

        // Favoritos persistentes
        assert!(
            store
                .list_favorite_track_ids()
                .expect("favorites initially empty")
                .is_empty()
        );
        assert!(
            store
                .toggle_favorite_track(track.id)
                .expect("mark favorite")
        );
        assert!(
            store
                .list_favorite_track_ids()
                .expect("favorites with track")
                .contains(&track.id)
        );
        assert!(
            !store
                .toggle_favorite_track(track.id)
                .expect("unmark favorite")
        );
        assert!(
            store
                .list_favorite_track_ids()
                .expect("favorites empty again")
                .is_empty()
        );
        store
            .set_favorite_track(track.id, true)
            .expect("set favorite true");
        store
            .set_favorite_track(track.id, true)
            .expect("set favorite true idempotent");
        let fav_tracks = store.list_favorite_tracks().expect("list favorite tracks");
        assert_eq!(fav_tracks.len(), 1);
        assert_eq!(fav_tracks[0].id, track.id);
        store
            .set_favorite_track(track.id, false)
            .expect("set favorite false");
        assert!(
            store
                .list_favorite_tracks()
                .expect("favorites cleared")
                .is_empty()
        );

        let session = resona_core::SessionState {
            volume: 0.42,
            shuffle: true,
            repeat_mode: resona_core::RepeatMode::One,
            last_track_path: Some(PathBuf::from("C:/music/a.flac")),
            last_position_ms: 33_000,
            dark_mode: false,
            dynamic_color: false,
            language: "es".to_owned(),
        };
        store.save_session_state(&session).expect("save session");
        let loaded = store.load_session_state().expect("load session");
        assert_eq!(loaded, session);
    }

    #[test]
    fn fts5_search_filters_by_title_artist_album_and_stays_synced() {
        let mut store = LibraryStore::open_in_memory().expect("open in-memory store");
        let batch = vec![
            ScannedTrack {
                file_path: "C:/music/uno.flac".into(),
                file_size: 100,
                modified_at: 10,
                title: "Horizonte de Cobre".into(),
                artist: Some("Vega Nocturna".into()),
                album: Some("Frecuencias Bajas".into()),
                album_artist: Some("Vega Nocturna".into()),
                track_number: Some(1),
                duration_ms: 210_000,
                artwork_hash: None,
            },
            ScannedTrack {
                file_path: "C:/music/dos.flac".into(),
                file_size: 200,
                modified_at: 20,
                title: "Órbita Calma".into(),
                artist: None,
                album: Some("Lluvia Sintética".into()),
                album_artist: None,
                track_number: Some(2),
                duration_ms: 185_000,
                artwork_hash: None,
            },
        ];

        assert_eq!(store.upsert_batch(&batch).expect("insert batch"), 2);

        // Coincidencia por título, artista y álbum (incluyendo insensibilidad a diacríticos)
        assert_eq!(store.search_tracks("horiz").expect("title search").len(), 1);
        assert_eq!(store.search_tracks("vega").expect("artist search").len(), 1);
        assert_eq!(
            store
                .search_tracks("orbita")
                .expect("diacritic search")
                .len(),
            1
        );
        assert_eq!(
            store.search_tracks("sintet").expect("album search").len(),
            1
        );
        assert_eq!(
            store.search_tracks("   ").expect("blank returns all").len(),
            2
        );

        // Actualización debe mantener FTS5 sincronizado sin filas huérfanas
        let mut updated = batch[0].clone();
        updated.title = "Faro Solar".into();
        store.upsert_batch(&[updated]).expect("update batch");
        assert!(
            store
                .search_tracks("horizonte")
                .expect("old title gone")
                .is_empty()
        );
        assert_eq!(
            store.search_tracks("faro").expect("new title found").len(),
            1
        );

        // Borrado debe limpiar FTS5 también (incluso con columnas NULL)
        let mut keep = std::collections::HashSet::new();
        keep.insert("C:/music/uno.flac".into());
        let removed = store
            .remove_missing_in_folder(std::path::Path::new("C:/music"), &keep)
            .expect("remove missing");
        assert_eq!(removed, 1);
        assert!(
            store
                .search_tracks("orbita")
                .expect("deleted gone")
                .is_empty()
        );
    }

    #[test]
    fn incremental_scan_skips_unchanged_tolerates_corrupt_and_removes_deleted() {
        let dir = unique_temp_dir("scan");
        let artwork_dir = dir.join("artwork");
        let music_dir = dir.join("music");
        fs::create_dir_all(&music_dir).expect("create music dir");

        let wav_a = music_dir.join("alpha.wav");
        let wav_b = music_dir.join("beta.wav");
        let corrupt = music_dir.join("broken.mp3");
        write_minimal_wav(&wav_a, 8000);
        write_minimal_wav(&wav_b, 4000);
        fs::write(&corrupt, b"corrupt mp3 header data").expect("write corrupt file");

        let mut store = LibraryStore::open_in_memory().expect("open store");
        let cache = ArtworkCache::new(artwork_dir).expect("create artwork cache");

        let first = scan_folder(&mut store, &cache, &music_dir, |_| {}).expect("first scan");
        assert_eq!(first.discovered, 3);
        assert_eq!(first.indexed, 2);
        assert_eq!(first.failed, 1);
        assert_eq!(first.skipped, 0);
        assert_eq!(first.removed, 0);
        assert_eq!(store.list_tracks().expect("list after first").len(), 2);

        // Reescaneo inmediato: omite los 2 archivos válidos sin cambios
        let second = scan_folder(&mut store, &cache, &music_dir, |_| {}).expect("second scan");
        assert_eq!(second.indexed, 0);
        assert_eq!(second.skipped, 2);
        assert_eq!(second.failed, 1);

        // Eliminar un archivo y volver a escanear lo limpia de SQLite
        fs::remove_file(&wav_b).expect("remove wav_b");
        let third = scan_folder(&mut store, &cache, &music_dir, |_| {}).expect("third scan");
        assert_eq!(third.removed, 1);
        assert_eq!(store.list_tracks().expect("list after delete").len(), 1);

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn artwork_cache_deduplicates_and_resizes_to_max_300px() {
        let dir = unique_temp_dir("artwork");
        let cache = ArtworkCache::new(dir.clone()).expect("create cache");

        let img: ImageBuffer<Rgb<u8>, Vec<u8>> = ImageBuffer::from_fn(600, 400, |x, y| {
            Rgb([(x % 256) as u8, (y % 256) as u8, 128])
        });
        let mut encoded = Vec::new();
        img.write_to(&mut std::io::Cursor::new(&mut encoded), ImageFormat::Png)
            .expect("encode png");

        let hash_one = cache
            .store_from_bytes(&encoded)
            .expect("store artwork first");
        let hash_two = cache
            .store_from_bytes(&encoded)
            .expect("store artwork dedup");
        assert_eq!(hash_one, hash_two);

        let saved_path = cache.thumbnail_path(&hash_one).expect("valid artwork hash");
        assert!(saved_path.exists());

        let (width, height, rgba) = cache.load_rgba(&hash_one).expect("load rgba");
        assert!(width <= THUMBNAIL_MAX_DIM);
        assert!(height <= THUMBNAIL_MAX_DIM);
        assert_eq!(width, 300);
        assert_eq!(height, 200);
        assert_eq!(rgba.len(), (width * height * 4) as usize);

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn watcher_detects_added_and_deleted_audio_files_with_debounce() {
        let dir = unique_temp_dir("watcher");
        let music_dir = dir.join("music");
        let artwork_dir = dir.join("artwork");
        let db_path = dir.join("library.db");
        fs::create_dir_all(&music_dir).expect("create music dir");

        let paths = LibraryPaths::from_dirs(db_path.clone(), artwork_dir);
        let _ = LibraryStore::open(&db_path).expect("init db");

        let (mut watcher, rx) =
            LibraryWatcher::spawn(paths, vec![music_dir.clone()]).expect("spawn watcher");
        assert!(
            watcher.wait_until_watching(&music_dir, std::time::Duration::from_secs(2)),
            "expected local music dir to become watched"
        );

        // Crear un archivo WAV nuevo y esperar la actualización debounced
        let wav_path = music_dir.join("nuevo.wav");
        write_minimal_wav(&wav_path, 8_000);

        let added_event = rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("expected library updated on add");
        assert_eq!(
            added_event,
            WatchEvent::LibraryUpdated {
                indexed: 1,
                removed: 0,
            }
        );

        let store = LibraryStore::open(&db_path).expect("reopen db");
        assert_eq!(store.list_tracks().expect("list after add").len(), 1);
        drop(store);

        // Borrar el archivo y esperar la eliminación automática
        fs::remove_file(&wav_path).expect("remove wav");
        let removed_event = rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("expected library updated on delete");
        assert_eq!(
            removed_event,
            WatchEvent::LibraryUpdated {
                indexed: 0,
                removed: 1,
            }
        );

        let store = LibraryStore::open(&db_path).expect("reopen db after delete");
        assert!(store.list_tracks().expect("list after delete").is_empty());

        watcher.shutdown();
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn scan_folder_missing_root_returns_error_and_preserves_tracks_favorites_and_playlists() {
        let dir = unique_temp_dir("missing_root");
        let music_dir = dir.join("music");
        let moved_dir = dir.join("music_moved");
        let artwork_dir = dir.join("artwork");
        fs::create_dir_all(&music_dir).expect("create music dir");

        for i in 0..5 {
            write_minimal_wav(&music_dir.join(format!("track_{i}.wav")), 8_000);
        }

        let mut store = LibraryStore::open_in_memory().expect("open store");
        let cache = ArtworkCache::new(artwork_dir).expect("create artwork cache");
        let first = scan_folder(&mut store, &cache, &music_dir, |_| {}).expect("initial scan");
        assert_eq!(first.indexed, 5);

        let playlist = store.create_playlist("Mix").expect("create playlist");
        let tracks = store.list_tracks().expect("list tracks");
        assert_eq!(tracks.len(), 5);
        for track in &tracks {
            store
                .set_favorite_track(track.id, true)
                .expect("set favorite");
            store
                .add_track_to_playlist(playlist.id, track.id)
                .expect("add to playlist");
        }

        fs::rename(&music_dir, &moved_dir).expect("rename music dir");
        let missing_res = scan_folder(&mut store, &cache, &music_dir, |_| {});
        assert!(
            missing_res.is_err(),
            "scan_folder should fail when root folder is missing"
        );
        assert_eq!(store.list_tracks().expect("tracks preserved").len(), 5);
        assert_eq!(
            store
                .list_favorite_tracks()
                .expect("favorites preserved")
                .len(),
            5
        );
        assert_eq!(
            store
                .list_playlist_tracks(playlist.id)
                .expect("playlist tracks preserved")
                .len(),
            5
        );

        fs::rename(&moved_dir, &music_dir).expect("restore music dir");
        let restored = scan_folder(&mut store, &cache, &music_dir, |_| {}).expect("restored scan");
        assert_eq!(restored.removed, 0);
        assert_eq!(store.list_tracks().expect("tracks after restore").len(), 5);
        assert_eq!(
            store
                .list_favorite_tracks()
                .expect("favorites after restore")
                .len(),
            5
        );
        assert_eq!(
            store
                .list_playlist_tracks(playlist.id)
                .expect("playlist after restore")
                .len(),
            5
        );

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn scan_folder_empty_existing_root_does_not_purge_existing_tracks() {
        let dir = unique_temp_dir("empty_root");
        let music_dir = dir.join("music");
        let backup_dir = dir.join("backup");
        let artwork_dir = dir.join("artwork");
        fs::create_dir_all(&music_dir).expect("create music dir");
        fs::create_dir_all(&backup_dir).expect("create backup dir");

        let wav_a = music_dir.join("a.wav");
        let wav_b = music_dir.join("b.wav");
        write_minimal_wav(&wav_a, 8_000);
        write_minimal_wav(&wav_b, 8_000);

        let mut store = LibraryStore::open_in_memory().expect("open store");
        let cache = ArtworkCache::new(artwork_dir).expect("create artwork cache");
        let first = scan_folder(&mut store, &cache, &music_dir, |_| {}).expect("initial scan");
        assert_eq!(first.indexed, 2);

        let tracks = store.list_tracks().expect("list tracks");
        store
            .set_favorite_track(tracks[0].id, true)
            .expect("mark favorite");

        fs::rename(&wav_a, backup_dir.join("a.wav")).expect("move a");
        fs::rename(&wav_b, backup_dir.join("b.wav")).expect("move b");

        let rescan = scan_folder(&mut store, &cache, &music_dir, |_| {}).expect("rescan empty");
        assert_eq!(rescan.removed, 0);
        assert_eq!(store.list_tracks().expect("tracks preserved").len(), 2);
        assert_eq!(
            store
                .list_favorite_tracks()
                .expect("favorites preserved")
                .len(),
            1
        );

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn remove_missing_in_folder_excluding_preserves_protected_subdirectory() {
        let mut store = LibraryStore::open_in_memory().expect("open store");
        store
            .upsert_batch(&[
                ScannedTrack {
                    file_path: "C:/music/ok/a.wav".into(),
                    file_size: 10,
                    modified_at: 1,
                    title: "A".into(),
                    artist: None,
                    album: None,
                    album_artist: None,
                    track_number: None,
                    duration_ms: 1000,
                    artwork_hash: None,
                },
                ScannedTrack {
                    file_path: "C:/music/ok/b.wav".into(),
                    file_size: 10,
                    modified_at: 1,
                    title: "B".into(),
                    artist: None,
                    album: None,
                    album_artist: None,
                    track_number: None,
                    duration_ms: 1000,
                    artwork_hash: None,
                },
                ScannedTrack {
                    file_path: "C:/music/unreadable/c.wav".into(),
                    file_size: 10,
                    modified_at: 1,
                    title: "C".into(),
                    artist: None,
                    album: None,
                    album_artist: None,
                    track_number: None,
                    duration_ms: 1000,
                    artwork_hash: None,
                },
            ])
            .expect("insert tracks");

        let mut seen = std::collections::HashSet::new();
        seen.insert("C:/music/ok/a.wav".to_owned());

        let removed = store
            .remove_missing_in_folder_excluding(
                std::path::Path::new("C:/music"),
                &seen,
                &[PathBuf::from("C:/music/unreadable")],
            )
            .expect("remove missing excluding");
        assert_eq!(removed, 1);

        let remaining: Vec<String> = store
            .list_tracks()
            .expect("list remaining")
            .into_iter()
            .map(|t| t.title)
            .collect();
        assert_eq!(remaining, vec!["A", "C"]);
    }

    #[test]
    fn open_rejects_future_schema_version() {
        let dir = unique_temp_dir("future_schema");
        let db_path = dir.join("library.db");
        {
            let _ = LibraryStore::open(&db_path).expect("init db");
            let conn = rusqlite::Connection::open(&db_path).expect("raw open");
            conn.execute_batch("PRAGMA user_version = 99;")
                .expect("set future version");
        }

        let res = LibraryStore::open(&db_path);
        let _ = fs::remove_dir_all(dir);
        assert!(res.is_err(), "future schema version must be rejected");
    }

    #[test]
    fn list_tracks_skips_corrupt_row_and_returns_valid_tracks() {
        let dir = unique_temp_dir("corrupt_row");
        let db_path = dir.join("library.db");
        {
            let mut store = LibraryStore::open(&db_path).expect("init db");
            store
                .upsert_batch(&[
                    ScannedTrack {
                        file_path: "C:/music/bad.wav".into(),
                        file_size: 10,
                        modified_at: 1,
                        title: "Bad".into(),
                        artist: None,
                        album: None,
                        album_artist: None,
                        track_number: None,
                        duration_ms: 1000,
                        artwork_hash: None,
                    },
                    ScannedTrack {
                        file_path: "C:/music/good.wav".into(),
                        file_size: 10,
                        modified_at: 1,
                        title: "Good".into(),
                        artist: None,
                        album: None,
                        album_artist: None,
                        track_number: None,
                        duration_ms: 1000,
                        artwork_hash: None,
                    },
                ])
                .expect("insert tracks");
        }
        {
            let conn = rusqlite::Connection::open(&db_path).expect("raw open");
            conn.execute("UPDATE tracks SET title = x'ff00' WHERE id = 1", [])
                .expect("corrupt row title");
        }

        let store = LibraryStore::open(&db_path).expect("reopen db");
        let tracks = store
            .list_tracks_sorted(
                resona_core::TrackSortField::Title,
                resona_core::SortDirection::Asc,
            )
            .expect("list should skip corrupt row");
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].title, "Good");

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn open_or_recover_backs_up_corrupt_db_and_sidecars_and_creates_fresh_db() {
        let dir = unique_temp_dir("recover_corrupt");
        let db_path = dir.join("library.db");
        let wal_path = dir.join("library.db-wal");
        let shm_path = dir.join("library.db-shm");
        fs::write(&db_path, b"not a sqlite database").expect("write garbage db");
        fs::write(&wal_path, b"stale wal").expect("write wal");
        fs::write(&shm_path, b"stale shm").expect("write shm");

        let (store, recovery) =
            LibraryStore::open_or_recover(&db_path).expect("recover corrupt db");
        let recovery = recovery.expect("expected recovery info");
        assert!(recovery.backup_path.exists(), "backup db must exist");
        assert_eq!(
            fs::read(&recovery.backup_path).expect("read backup"),
            b"not a sqlite database"
        );
        let mut backup_wal_name = std::ffi::OsString::from(recovery.backup_path.as_os_str());
        backup_wal_name.push("-wal");
        let mut backup_shm_name = std::ffi::OsString::from(recovery.backup_path.as_os_str());
        backup_shm_name.push("-shm");
        assert_eq!(
            fs::read(PathBuf::from(backup_wal_name)).expect("read backed up wal"),
            b"stale wal"
        );
        assert_eq!(
            fs::read(PathBuf::from(backup_shm_name)).expect("read backed up shm"),
            b"stale shm"
        );
        assert!(store.list_tracks().expect("fresh db list").is_empty());
        drop(store);

        // También debe detectar y recuperar una base SQLite truncada.
        let trunc_dir = unique_temp_dir("recover_truncated");
        let trunc_db = trunc_dir.join("library.db");
        {
            let mut store = LibraryStore::open(&trunc_db).expect("init trunc db");
            for i in 0..50 {
                store
                    .upsert_batch(&[ScannedTrack {
                        file_path: format!("C:/music/t_{i}.wav"),
                        file_size: 100,
                        modified_at: 1,
                        title: format!("Track {i} with enough text to span pages"),
                        artist: Some("Artist Name".into()),
                        album: Some("Album Name".into()),
                        album_artist: None,
                        track_number: Some(i),
                        duration_ms: 120_000,
                        artwork_hash: None,
                    }])
                    .expect("seed track");
            }
        }
        let len = fs::metadata(&trunc_db).expect("db meta").len();
        let file = fs::OpenOptions::new()
            .write(true)
            .open(&trunc_db)
            .expect("open for truncate");
        file.set_len(len / 2).expect("truncate db");
        drop(file);

        let (fresh, recovery2) =
            LibraryStore::open_or_recover(&trunc_db).expect("recover truncated db");
        let recovery2 = recovery2.expect("expected recovery info for truncated db");
        assert!(recovery2.backup_path.exists());
        assert!(
            fresh
                .list_tracks()
                .expect("fresh truncated list")
                .is_empty()
        );

        let _ = fs::remove_dir_all(dir);
        let _ = fs::remove_dir_all(trunc_dir);
    }

    #[test]
    fn open_or_recover_does_not_rename_on_non_corrupt_error() {
        // Caso 1: versión de esquema futura.
        let dir = unique_temp_dir("non_corrupt_future");
        let db_path = dir.join("library.db");
        {
            let _ = LibraryStore::open(&db_path).expect("init db");
            let conn = rusqlite::Connection::open(&db_path).expect("raw open");
            conn.execute_batch("PRAGMA user_version = 99;")
                .expect("set version 99");
        }
        let err = match LibraryStore::open_or_recover(&db_path) {
            Ok(_) => panic!("future schema must fail"),
            Err(err) => err,
        };
        assert!(matches!(
            err,
            LibraryError::UnsupportedSchemaVersion {
                found: 99,
                supported: schema::CURRENT_SCHEMA_VERSION
            }
        ));
        assert!(db_path.exists(), "db must not be renamed on future version");
        let bak_count = fs::read_dir(&dir)
            .expect("read dir")
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(".bak"))
            .count();
        assert_eq!(bak_count, 0, "no backup must be created for future version");
        let _ = fs::remove_dir_all(dir);

        // Caso 2: la ruta es un directorio (no corrupción SQLite).
        let dir2 = unique_temp_dir("non_corrupt_dir");
        let dir_as_db = dir2.join("library.db");
        fs::create_dir_all(&dir_as_db).expect("create dir at db path");
        assert!(LibraryStore::open_or_recover(&dir_as_db).is_err());
        assert!(dir_as_db.is_dir(), "directory must remain untouched");
        let _ = fs::remove_dir_all(dir2);
    }

    #[test]
    fn watcher_spawn_and_shutdown_do_not_block_on_unreachable_network_folder() {
        let dir = unique_temp_dir("watcher_net");
        let music_dir = dir.join("music");
        let artwork_dir = dir.join("artwork");
        let db_path = dir.join("library.db");
        fs::create_dir_all(&music_dir).expect("create music dir");

        let paths = LibraryPaths::from_dirs(db_path.clone(), artwork_dir);
        let _ = LibraryStore::open(&db_path).expect("init db");

        let start = std::time::Instant::now();
        let (mut watcher, rx) = LibraryWatcher::spawn(
            paths,
            vec![PathBuf::from(r"\\192.0.2.1\musica"), music_dir.clone()],
        )
        .expect("spawn watcher");
        let spawn_elapsed = start.elapsed();

        assert!(
            spawn_elapsed < std::time::Duration::from_secs(1),
            "LibraryWatcher::spawn blocked for {spawn_elapsed:?} on unreachable network share"
        );
        assert!(
            watcher.wait_until_watching(&music_dir, std::time::Duration::from_secs(2)),
            "expected local music dir to become watched despite unreachable share"
        );

        let wav_path = music_dir.join("local.wav");
        write_minimal_wav(&wav_path, 8_000);
        let added = rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("expected local folder event without waiting for dead share");
        assert_eq!(
            added,
            WatchEvent::LibraryUpdated {
                indexed: 1,
                removed: 0,
            }
        );

        let shutdown_start = std::time::Instant::now();
        watcher.shutdown();
        let shutdown_elapsed = shutdown_start.elapsed();
        assert!(
            shutdown_elapsed < std::time::Duration::from_secs(1),
            "LibraryWatcher::shutdown blocked for {shutdown_elapsed:?}"
        );

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn watcher_rename_file_preserves_id_favorite_and_playlist_position() {
        let dir = unique_temp_dir("watcher_rename_file");
        let music_dir = dir.join("music");
        let artwork_dir = dir.join("artwork");
        let db_path = dir.join("library.db");
        fs::create_dir_all(&music_dir).expect("create music dir");

        let paths_wav: Vec<PathBuf> = [4_000u32, 6_000, 8_000, 10_000]
            .into_iter()
            .enumerate()
            .map(|(idx, samples)| {
                let p = music_dir.join(format!("track_{idx}.wav"));
                write_minimal_wav(&p, samples);
                p
            })
            .collect();

        let paths = LibraryPaths::from_dirs(db_path.clone(), artwork_dir.clone());
        let cache = ArtworkCache::new(artwork_dir).expect("create artwork cache");
        let (playlist_id, expected_ids, renamed_old_id) = {
            let mut store = LibraryStore::open(&db_path).expect("init db");
            scan_folder(&mut store, &cache, &music_dir, |_| {}).expect("initial scan");
            let playlist = store.create_playlist("Mix").expect("create playlist");
            let mut ids = Vec::new();
            for p in &paths_wav {
                let t = store
                    .find_track_by_path(p)
                    .expect("find track")
                    .expect("track exists");
                store.set_favorite_track(t.id, true).expect("set favorite");
                store
                    .add_track_to_playlist(playlist.id, t.id)
                    .expect("add to playlist");
                ids.push(t.id);
            }
            (playlist.id, ids.clone(), ids[1])
        };

        let (mut watcher, rx) =
            LibraryWatcher::spawn(paths, vec![music_dir.clone()]).expect("spawn watcher");
        assert!(
            watcher.wait_until_watching(&music_dir, std::time::Duration::from_secs(2)),
            "expected music dir watched"
        );

        let renamed_path = music_dir.join("track_1_renamed.wav");
        fs::rename(&paths_wav[1], &renamed_path).expect("rename wav");

        let _ev = rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("expected watcher update on rename");

        watcher.shutdown();

        let store = LibraryStore::open(&db_path).expect("reopen db");
        assert_eq!(store.list_tracks().expect("list tracks").len(), 4);
        assert_eq!(
            store.list_favorite_tracks().expect("list favorites").len(),
            4
        );
        let pl_tracks = store
            .list_playlist_tracks(playlist_id)
            .expect("list playlist tracks");
        let actual_ids: Vec<i64> = pl_tracks.iter().map(|t| t.id).collect();
        assert_eq!(actual_ids, expected_ids);
        assert_eq!(pl_tracks[1].id, renamed_old_id);
        assert_eq!(pl_tracks[1].path, renamed_path);

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn scan_folder_rename_file_preserves_id_favorite_and_playlist_position() {
        let dir = unique_temp_dir("scan_rename_file");
        let music_dir = dir.join("music");
        let artwork_dir = dir.join("artwork");
        fs::create_dir_all(&music_dir).expect("create music dir");

        let paths_wav: Vec<PathBuf> = [4_000u32, 6_000, 8_000, 10_000]
            .into_iter()
            .enumerate()
            .map(|(idx, samples)| {
                let p = music_dir.join(format!("track_{idx}.wav"));
                write_minimal_wav(&p, samples);
                p
            })
            .collect();

        let mut store = LibraryStore::open_in_memory().expect("open store");
        let cache = ArtworkCache::new(artwork_dir).expect("create artwork cache");
        scan_folder(&mut store, &cache, &music_dir, |_| {}).expect("initial scan");

        let playlist = store.create_playlist("Mix").expect("create playlist");
        let mut expected_ids = Vec::new();
        for p in &paths_wav {
            let t = store
                .find_track_by_path(p)
                .expect("find track")
                .expect("track exists");
            store.set_favorite_track(t.id, true).expect("set favorite");
            store
                .add_track_to_playlist(playlist.id, t.id)
                .expect("add to playlist");
            expected_ids.push(t.id);
        }

        let renamed_path = music_dir.join("track_1_renamed.wav");
        fs::rename(&paths_wav[1], &renamed_path).expect("rename wav");
        scan_folder(&mut store, &cache, &music_dir, |_| {}).expect("rescan after rename");

        assert_eq!(store.list_tracks().expect("list tracks").len(), 4);
        assert_eq!(
            store.list_favorite_tracks().expect("list favorites").len(),
            4
        );
        let pl_tracks = store
            .list_playlist_tracks(playlist.id)
            .expect("list playlist tracks");
        let actual_ids: Vec<i64> = pl_tracks.iter().map(|t| t.id).collect();
        assert_eq!(actual_ids, expected_ids);
        assert_eq!(pl_tracks[1].path, renamed_path);

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn match_unique_renames_does_not_confuse_identical_copies() {
        let same = FileStamp {
            file_size: 4096,
            modified_at: 1_700_000_000,
        };
        let unique = FileStamp {
            file_size: 8192,
            modified_at: 1_700_000_001,
        };

        let missing = vec![
            ("C:/music/copy_a.wav".to_owned(), same.clone()),
            ("C:/music/copy_b.wav".to_owned(), same.clone()),
            ("C:/music/unique_old.wav".to_owned(), unique.clone()),
        ];
        let added = vec![
            ("C:/music/copy_x.wav".to_owned(), same.clone()),
            ("C:/music/copy_y.wav".to_owned(), same),
            ("C:/music/unique_new.wav".to_owned(), unique),
        ];

        let pairs = store::match_unique_renames(&missing, &added);
        assert_eq!(
            pairs,
            vec![(
                "C:/music/unique_old.wav".to_owned(),
                "C:/music/unique_new.wav".to_owned()
            )]
        );
    }

    #[test]
    fn watcher_rename_subfolder_updates_paths_without_duplicates_or_affecting_sibling_prefix() {
        let dir = unique_temp_dir("watcher_rename_dir");
        let music_dir = dir.join("music");
        let rock_dir = music_dir.join("Rock");
        let rock2_dir = music_dir.join("Rock 2");
        let jazz_dir = music_dir.join("Jazz");
        let artwork_dir = dir.join("artwork");
        let db_path = dir.join("library.db");
        fs::create_dir_all(&rock_dir).expect("create Rock");
        fs::create_dir_all(&rock2_dir).expect("create Rock 2");

        let mut rock_paths = Vec::new();
        for (i, samples) in [4_000u32, 6_000, 8_000, 10_000].into_iter().enumerate() {
            let p = rock_dir.join(format!("r_{i}.wav"));
            write_minimal_wav(&p, samples);
            rock_paths.push(p);
        }
        let mut rock2_paths = Vec::new();
        for (i, samples) in [12_000u32, 14_000].into_iter().enumerate() {
            let p = rock2_dir.join(format!("r2_{i}.wav"));
            write_minimal_wav(&p, samples);
            rock2_paths.push(p);
        }

        let paths = LibraryPaths::from_dirs(db_path.clone(), artwork_dir.clone());
        let cache = ArtworkCache::new(artwork_dir).expect("create artwork cache");
        let (rock_ids, rock2_ids) = {
            let mut store = LibraryStore::open(&db_path).expect("init db");
            scan_folder(&mut store, &cache, &music_dir, |_| {}).expect("initial scan");
            let mut r_ids = Vec::new();
            for p in &rock_paths {
                let t = store
                    .find_track_by_path(p)
                    .expect("find rock")
                    .expect("rock exists");
                store.set_favorite_track(t.id, true).expect("fav rock");
                r_ids.push((p.file_name().expect("name").to_owned(), t.id));
            }
            let mut r2_ids = Vec::new();
            for p in &rock2_paths {
                let t = store
                    .find_track_by_path(p)
                    .expect("find rock2")
                    .expect("rock2 exists");
                store.set_favorite_track(t.id, true).expect("fav rock2");
                r2_ids.push((p.clone(), t.id));
            }
            (r_ids, r2_ids)
        };

        let (mut watcher, rx) =
            LibraryWatcher::spawn(paths, vec![music_dir.clone()]).expect("spawn watcher");
        assert!(
            watcher.wait_until_watching(&music_dir, std::time::Duration::from_secs(2)),
            "expected music dir watched"
        );

        fs::rename(&rock_dir, &jazz_dir).expect("rename Rock to Jazz");
        let _ev = rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("expected watcher update on folder rename");
        watcher.shutdown();

        let store = LibraryStore::open(&db_path).expect("reopen db");
        let all_tracks = store.list_tracks().expect("list tracks");
        assert_eq!(
            all_tracks.len(),
            6,
            "expected 6 tracks without duplicates or ghosts, got {all_tracks:?}"
        );
        for track in &all_tracks {
            assert!(
                track.path.exists(),
                "ghost path remained: {}",
                track.path.display()
            );
        }
        assert_eq!(store.list_favorite_tracks().expect("favorites").len(), 6);
        for (name, id) in rock_ids {
            let expected_path = jazz_dir.join(name);
            let t = store
                .find_track_by_path(&expected_path)
                .expect("find moved rock")
                .expect("moved rock exists");
            assert_eq!(t.id, id);
        }
        for (path, id) in rock2_ids {
            let t = store
                .find_track_by_path(&path)
                .expect("find rock2")
                .expect("rock2 untouched");
            assert_eq!(t.id, id);
        }

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn clearing_or_removing_folder_mid_scan_leaves_zero_orphan_tracks() {
        let dir = unique_temp_dir("clear_mid_scan");
        let music_dir = dir.join("music");
        let artwork_dir = dir.join("artwork");
        let db_path = dir.join("library.db");
        fs::create_dir_all(&music_dir).expect("create music dir");

        for i in 0..700 {
            write_minimal_wav(&music_dir.join(format!("t_{i:04}.wav")), 160);
        }

        let paths = LibraryPaths::from_dirs(db_path.clone(), artwork_dir);
        let mut store = LibraryStore::open(&db_path).expect("init db");
        store
            .add_library_folder(&music_dir)
            .expect("register folder");

        let rx = spawn_folder_scan(paths, music_dir.clone()).expect("spawn scan");
        let mut cleared = false;
        while let Ok(ev) = rx.recv_timeout(std::time::Duration::from_secs(15)) {
            if !cleared
                && let ScanEvent::Progress(p) = &ev
                && p.indexed >= SCAN_BATCH_SIZE
            {
                store.clear_library().expect("clear library mid-scan");
                cleared = true;
            }
        }
        assert!(cleared, "expected to clear library after first batch");
        assert!(
            store.list_library_folders().expect("folders").is_empty(),
            "expected 0 folders"
        );
        let remaining = store.list_tracks().expect("tracks").len();
        assert_eq!(remaining, 0, "orphan tracks remained after clear_library");

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn count_tracks_matches_inserted_rows() {
        let mut store = LibraryStore::open_in_memory().expect("open store");
        assert_eq!(store.count_tracks().expect("empty count"), 0);

        store
            .upsert_batch(&[
                ScannedTrack {
                    file_path: "C:/music/1.wav".into(),
                    file_size: 10,
                    modified_at: 1,
                    title: "One".into(),
                    artist: None,
                    album: None,
                    album_artist: None,
                    track_number: None,
                    duration_ms: 1000,
                    artwork_hash: None,
                },
                ScannedTrack {
                    file_path: "C:/music/2.wav".into(),
                    file_size: 10,
                    modified_at: 1,
                    title: "Two".into(),
                    artist: None,
                    album: None,
                    album_artist: None,
                    track_number: None,
                    duration_ms: 1000,
                    artwork_hash: None,
                },
                ScannedTrack {
                    file_path: "C:/music/3.wav".into(),
                    file_size: 10,
                    modified_at: 1,
                    title: "Three".into(),
                    artist: None,
                    album: None,
                    album_artist: None,
                    track_number: None,
                    duration_ms: 1000,
                    artwork_hash: None,
                },
            ])
            .expect("insert 3");
        assert_eq!(store.count_tracks().expect("count 3"), 3);

        store
            .delete_tracks_by_paths(&["C:/music/2.wav".to_owned()])
            .expect("delete 1");
        assert_eq!(store.count_tracks().expect("count 2"), 2);
    }

    #[test]
    fn watcher_detects_new_audio_despite_continuous_non_audio_writes() {
        let dir = unique_temp_dir("watcher_noise");
        let music_dir = dir.join("music");
        let artwork_dir = dir.join("artwork");
        let db_path = dir.join("library.db");
        fs::create_dir_all(&music_dir).expect("create music dir");

        let paths = LibraryPaths::from_dirs(db_path.clone(), artwork_dir);
        let _ = LibraryStore::open(&db_path).expect("init db");

        let (mut watcher, rx) =
            LibraryWatcher::spawn(paths, vec![music_dir.clone()]).expect("spawn watcher");
        assert!(
            watcher.wait_until_watching(&music_dir, std::time::Duration::from_secs(2)),
            "expected music dir watched"
        );

        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_writer = std::sync::Arc::clone(&stop);
        let noise_file = music_dir.join("descarga.part");
        let writer_handle = std::thread::spawn(move || {
            let mut n = 0u64;
            while !stop_writer.load(std::sync::atomic::Ordering::Acquire) {
                let _ = fs::write(&noise_file, n.to_le_bytes());
                n += 1;
                std::thread::sleep(std::time::Duration::from_millis(150));
            }
        });

        std::thread::sleep(std::time::Duration::from_millis(250));
        write_minimal_wav(&music_dir.join("nueva.wav"), 8_000);

        let ev = rx.recv_timeout(std::time::Duration::from_secs(6));
        stop.store(true, std::sync::atomic::Ordering::Release);
        let _ = writer_handle.join();
        watcher.shutdown();
        let _ = fs::remove_dir_all(dir);

        let ev = ev.expect("expected new wav event despite continuous .part writes");
        assert_eq!(
            ev,
            WatchEvent::LibraryUpdated {
                indexed: 1,
                removed: 0,
            }
        );
    }

    #[test]
    fn scanner_indexes_valid_opus_and_tolerates_corrupt_opus() {
        use ogg::{PacketWriteEndInfo, PacketWriter};

        let dir = unique_temp_dir("index_opus");
        let music_dir = dir.join("music");
        let artwork_dir = dir.join("artwork");
        fs::create_dir_all(&music_dir).expect("create music dir");

        let valid_opus_path = music_dir.join("song.opus");
        {
            let mut file = fs::File::create(&valid_opus_path).expect("create valid opus");
            let mut writer = PacketWriter::new(&mut file);
            let serial = 0x1020_3040;

            let mut head = Vec::with_capacity(19);
            head.extend_from_slice(b"OpusHead");
            head.push(1); // version
            head.push(2); // stereo
            head.extend_from_slice(&312u16.to_le_bytes()); // pre_skip
            head.extend_from_slice(&48_000u32.to_le_bytes()); // input sample rate
            head.extend_from_slice(&0i16.to_le_bytes()); // output gain
            head.push(0); // mapping family
            writer
                .write_packet(head, serial, PacketWriteEndInfo::EndPage, 0)
                .expect("write OpusHead");

            let comments = ["TITLE=Opus Song", "ARTIST=Opus Artist", "ALBUM=Opus Album"];
            let mut tags = Vec::new();
            tags.extend_from_slice(b"OpusTags");
            let vendor = b"resona-test";
            tags.extend_from_slice(&(vendor.len() as u32).to_le_bytes());
            tags.extend_from_slice(vendor);
            tags.extend_from_slice(&(comments.len() as u32).to_le_bytes());
            for c in comments {
                tags.extend_from_slice(&(c.len() as u32).to_le_bytes());
                tags.extend_from_slice(c.as_bytes());
            }
            writer
                .write_packet(tags, serial, PacketWriteEndInfo::EndPage, 0)
                .expect("write OpusTags");

            // Silencio Opus mínimo válido (TOC 0xFC + payload mínimo) con duración ~1 s (48_000 samples).
            let final_granule = 48_000u64 + 312;
            writer
                .write_packet(
                    vec![0xFC, 0xFF, 0xFE],
                    serial,
                    PacketWriteEndInfo::EndStream,
                    final_granule,
                )
                .expect("write audio packet");
        }

        fs::write(music_dir.join("corrupt.opus"), b"not an opus file").expect("write corrupt opus");

        let mut store = LibraryStore::open_in_memory().expect("open store");
        let cache = ArtworkCache::new(artwork_dir).expect("create artwork cache");

        let summary = scan_folder(&mut store, &cache, &music_dir, |_| {}).expect("scan music dir");
        assert_eq!(summary.discovered, 2);
        assert_eq!(summary.indexed, 1);
        assert_eq!(summary.failed, 1);

        let tracks = store.list_tracks().expect("list tracks");
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].title, "Opus Song");
        assert_eq!(tracks[0].artist.as_deref(), Some("Opus Artist"));
        assert_eq!(tracks[0].album.as_deref(), Some("Opus Album"));
        assert!(
            tracks[0].duration_ms >= 900,
            "expected ~1000ms duration, got {}",
            tracks[0].duration_ms
        );

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn artwork_cache_rejects_oversized_dimensions_and_allows_4096px() {
        use image::Rgba;
        use lofty::config::WriteOptions;
        use lofty::picture::{MimeType, Picture, PictureType};
        use lofty::tag::{Tag, TagExt, TagType};

        fn crc32_ieee(data: &[u8]) -> u32 {
            let mut crc: u32 = 0xFFFF_FFFF;
            for &byte in data {
                crc ^= u32::from(byte);
                for _ in 0..8 {
                    let mask = (crc & 1).wrapping_neg();
                    crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
                }
            }
            !crc
        }

        fn push_png_chunk(buf: &mut Vec<u8>, chunk_type: &[u8; 4], data: &[u8]) {
            buf.extend_from_slice(&(data.len() as u32).to_be_bytes());
            let crc_start = buf.len();
            buf.extend_from_slice(chunk_type);
            buf.extend_from_slice(data);
            let crc = crc32_ieee(&buf[crc_start..]);
            buf.extend_from_slice(&crc.to_be_bytes());
        }

        fn crafted_png_header(width: u32, height: u32, color_type: u8) -> Vec<u8> {
            let mut buf = Vec::with_capacity(57);
            buf.extend_from_slice(b"\x89PNG\r\n\x1a\n");
            let mut ihdr = [0u8; 13];
            ihdr[0..4].copy_from_slice(&width.to_be_bytes());
            ihdr[4..8].copy_from_slice(&height.to_be_bytes());
            ihdr[8] = 8; // bit depth
            ihdr[9] = color_type; // 6 = RGBA
            push_png_chunk(&mut buf, b"IHDR", &ihdr);
            push_png_chunk(&mut buf, b"IEND", &[]);
            buf
        }

        fn write_mp3_with_cover(path: &std::path::Path, png_bytes: Vec<u8>) {
            // 4 tramas MPEG1 Layer3 (128 kbps, 44.1 kHz, 417 bytes c/u) para que lofty valide la sincronía.
            let mut mp3 = Vec::with_capacity(417 * 4);
            for _ in 0..4 {
                mp3.extend_from_slice(&[0xFF, 0xFB, 0x90, 0x00]);
                mp3.extend(std::iter::repeat_n(0u8, 413));
            }
            fs::write(path, mp3).expect("write minimal mp3");

            let mut tag = Tag::new(TagType::Id3v2);
            tag.push_picture(
                Picture::unchecked(png_bytes)
                    .pic_type(PictureType::CoverFront)
                    .mime_type(MimeType::Png)
                    .build(),
            );
            tag.save_to_path(path, WriteOptions::default())
                .expect("save id3v2 cover tag");
        }

        let dir = unique_temp_dir("artwork_limits");
        let cache = ArtworkCache::new(dir.join("cache")).expect("create cache");

        let encode_solid_rgb_png = |w: u32, h: u32| -> Vec<u8> {
            let img: ImageBuffer<Rgb<u8>, Vec<u8>> =
                ImageBuffer::from_pixel(w, h, Rgb([40, 80, 120]));
            let mut buf = Vec::new();
            img.write_to(&mut std::io::Cursor::new(&mut buf), ImageFormat::Png)
                .expect("encode rgb png");
            buf
        };

        let encode_solid_rgba_png = |w: u32, h: u32| -> Vec<u8> {
            let img: ImageBuffer<Rgba<u8>, Vec<u8>> =
                ImageBuffer::from_pixel(w, h, Rgba([40, 80, 120, 255]));
            let mut buf = Vec::new();
            img.write_to(&mut std::io::Cursor::new(&mut buf), ImageFormat::Png)
                .expect("encode rgba png");
            buf
        };

        // 1) Dimensiones por encima de 4096 px deben rechazarse antes de decodificar.
        let wide = encode_solid_rgb_png(4_097, 16);
        assert!(
            matches!(cache.store_from_bytes(&wide), Err(LibraryError::Artwork(_))),
            "4097x16 image must be rejected"
        );

        let tall = encode_solid_rgb_png(16, 4_097);
        assert!(
            matches!(cache.store_from_bytes(&tall), Err(LibraryError::Artwork(_))),
            "16x4097 image must be rejected"
        );

        // 2) Cabecera 13000x13000 RGBA rechazada sin reservar el búfer de ~484-676 MB.
        let png_13k = crafted_png_header(13_000, 13_000, 6);
        assert!(
            matches!(
                cache.store_from_bytes(&png_13k),
                Err(LibraryError::Artwork(_))
            ),
            "13000x13000 PNG must be rejected before allocation"
        );

        // 3) Escaneo y reproducción comparten los mismos límites ante 13000x13000.
        let bad_dir = dir.join("music_bad");
        fs::create_dir_all(&bad_dir).expect("create bad music dir");
        let bad_mp3 = bad_dir.join("bomb.mp3");
        write_mp3_with_cover(&bad_mp3, png_13k);

        let mut store = LibraryStore::open_in_memory().expect("open store");
        let summary = scan_folder(&mut store, &cache, &bad_dir, |_| {}).expect("scan bad folder");
        assert_eq!(
            summary.indexed, 1,
            "track with oversized cover must still be indexed"
        );
        assert_eq!(
            summary.failed, 0,
            "oversized cover must be skipped without fatal error"
        );
        let tracks = store.list_tracks().expect("list tracks");
        assert_eq!(tracks.len(), 1);
        assert!(
            tracks[0].artwork_hash.is_none(),
            "oversized cover must be skipped so artwork_hash is None"
        );
        assert!(
            load_hi_res_cover_rgba(&bad_mp3, &cache, None, 600).is_none(),
            "playback hi-res cover loader must also reject 13000x13000"
        );

        // 4) Carátulas válidas hasta 3000x3000 RGB y 4096x4096 RGBA se decodifican y almacenan.
        let ok_3k = encode_solid_rgb_png(3_000, 3_000);
        let hash_3k = cache
            .store_from_bytes(&ok_3k)
            .expect("3000x3000 RGB image must succeed");
        let (w3, h3, _) = cache.load_rgba(&hash_3k).expect("load 3k thumbnail");
        assert_eq!((w3, h3), (300, 300));

        let ok_4k = encode_solid_rgba_png(4_096, 4_096);
        let hash_4k = cache
            .store_from_bytes(&ok_4k)
            .expect("4096x4096 RGBA image must succeed");
        let (w4, h4, _) = cache.load_rgba(&hash_4k).expect("load 4k thumbnail");
        assert_eq!((w4, h4), (300, 300));

        let ok_dir = dir.join("music_ok");
        fs::create_dir_all(&ok_dir).expect("create ok music dir");
        let ok_mp3 = ok_dir.join("valid_4k.mp3");
        write_mp3_with_cover(&ok_mp3, ok_4k);
        let hi_res = load_hi_res_cover_rgba(&ok_mp3, &cache, None, 600)
            .expect("4096x4096 RGBA cover must load in playback hi-res loader");
        assert_eq!((hi_res.0, hi_res.1), (600, 600));

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn artwork_cache_rejects_path_traversal_and_invalid_hashes() {
        let dir = unique_temp_dir("artwork_traversal");
        let cache_dir = dir.join("artwork");
        let outside_dir = dir.join("fuera");
        fs::create_dir_all(&outside_dir).expect("create outside dir");

        let secret_img: ImageBuffer<Rgb<u8>, Vec<u8>> =
            ImageBuffer::from_pixel(4, 4, Rgb([255, 0, 0]));
        secret_img
            .save_with_format(outside_dir.join("secreta.jpg"), ImageFormat::Jpeg)
            .expect("write outside secret jpeg");

        let cache = ArtworkCache::new(cache_dir).expect("create cache");
        for bad in [
            r"..\fuera\secreta",
            "../fuera/secreta",
            r"C:\x",
            r"\\srv\x",
            "ABCDEF0123456789ABCDEF0123456789",
            "short",
        ] {
            assert!(
                cache.thumbnail_path(bad).is_none(),
                "thumbnail_path must return None for invalid hash: {bad}"
            );
            assert!(
                cache.load_rgba(bad).is_err(),
                "invalid artwork hash must be rejected: {bad}"
            );
        }

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn artwork_cache_load_rgba_deletes_corrupt_cached_file_so_store_regenerates_it() {
        let dir = unique_temp_dir("artwork_corrupt_regen");
        let cache = ArtworkCache::new(dir.clone()).expect("create cache");

        let img: ImageBuffer<Rgb<u8>, Vec<u8>> =
            ImageBuffer::from_pixel(32, 32, Rgb([10, 120, 200]));
        let mut png = Vec::new();
        img.write_to(&mut std::io::Cursor::new(&mut png), ImageFormat::Png)
            .expect("encode png");

        let hash = cache.store_from_bytes(&png).expect("store valid artwork");
        let dest = cache.thumbnail_path(&hash).expect("valid hash");
        assert!(dest.exists());

        // Simular miniatura truncada en disco.
        fs::write(&dest, b"\xff\xd8\xff").expect("write truncated jpg");
        assert!(
            cache.load_rgba(&hash).is_err(),
            "truncated jpg must fail to decode"
        );
        assert!(
            !dest.exists(),
            "corrupt cached thumbnail must be deleted so it can regenerate"
        );

        let hash2 = cache
            .store_from_bytes(&png)
            .expect("regenerate after deleting corrupt jpg");
        assert_eq!(hash, hash2);
        assert!(
            cache.load_rgba(&hash).is_ok(),
            "regenerated thumbnail must decode cleanly"
        );

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn write_jpeg_checked_propagates_flush_error() {
        struct FailFlushWriter {
            buf: std::io::Cursor<Vec<u8>>,
        }

        impl std::io::Write for FailFlushWriter {
            fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
                self.buf.write(data)
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Err(std::io::Error::other("simulated disk full on flush"))
            }
        }

        impl std::io::Seek for FailFlushWriter {
            fn seek(&mut self, pos: std::io::SeekFrom) -> std::io::Result<u64> {
                self.buf.seek(pos)
            }
        }

        let img: ImageBuffer<Rgb<u8>, Vec<u8>> = ImageBuffer::from_pixel(8, 8, Rgb([1, 2, 3]));
        let writer = FailFlushWriter {
            buf: std::io::Cursor::new(Vec::new()),
        };
        let res = artwork::write_jpeg_checked(&img, writer);
        assert!(
            matches!(res, Err(LibraryError::Io(_))),
            "flush error must be propagated, got {res:?}"
        );
    }

    #[test]
    fn import_single_file_extracts_metadata_artwork_and_persists_across_reopen() {
        use lofty::config::WriteOptions;
        use lofty::picture::{MimeType, Picture, PictureType};
        use lofty::tag::{Accessor, Tag, TagExt, TagType};

        let dir = unique_temp_dir("import_single");
        let db_path = dir.join("library.db");
        let cache = ArtworkCache::new(dir.join("cache")).expect("create cache");
        let mp3_path = dir.join("solo.mp3");

        // 4 tramas MPEG1 Layer3 (128 kbps, 44.1 kHz, 417 bytes c/u) para sincronía válida en lofty.
        let mut mp3 = Vec::with_capacity(417 * 4);
        for _ in 0..4 {
            mp3.extend_from_slice(&[0xFF, 0xFB, 0x90, 0x00]);
            mp3.extend(std::iter::repeat_n(0u8, 413));
        }
        fs::write(&mp3_path, mp3).expect("write minimal mp3");

        let img: ImageBuffer<Rgb<u8>, Vec<u8>> =
            ImageBuffer::from_pixel(64, 64, Rgb([20, 140, 220]));
        let mut png = Vec::new();
        img.write_to(&mut std::io::Cursor::new(&mut png), ImageFormat::Png)
            .expect("encode cover png");

        let mut tag = Tag::new(TagType::Id3v2);
        tag.set_title("Canción Solitaria".to_owned());
        tag.set_artist("Artista Real".to_owned());
        tag.set_album("Álbum Real".to_owned());
        tag.push_picture(
            Picture::unchecked(png)
                .pic_type(PictureType::CoverFront)
                .mime_type(MimeType::Png)
                .build(),
        );
        tag.save_to_path(&mp3_path, WriteOptions::default())
            .expect("save id3v2 tag");

        let imported = {
            let mut store = LibraryStore::open(&db_path).expect("open db");
            let track = import_single_file(&mut store, &cache, &mp3_path).expect("import file");
            assert!(track.id > 0);
            assert_eq!(track.title, "Canción Solitaria");
            assert_eq!(track.artist.as_deref(), Some("Artista Real"));
            assert_eq!(track.album.as_deref(), Some("Álbum Real"));
            let hash = track.artwork_hash.as_deref().expect("artwork hash stored");
            assert!(cache.load_rgba(hash).is_ok());

            let hits = store.search_tracks("Solitaria").expect("search fts5");
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0].id, track.id);
            track
        };

        let reopened = LibraryStore::open(&db_path).expect("reopen db");
        let tracks = reopened.list_tracks().expect("list persisted tracks");
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].id, imported.id);
        assert_eq!(tracks[0].title, "Canción Solitaria");
        assert_eq!(tracks[0].artwork_hash, imported.artwork_hash);

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn list_tracks_in_folder_returns_only_matching_folder_and_subfolders() {
        let mut store = LibraryStore::open_in_memory().expect("open memory store");
        store
            .upsert_batch(&[
                ScannedTrack {
                    file_path: "C:/music/rock/a.wav".into(),
                    file_size: 10,
                    modified_at: 1,
                    title: "A".into(),
                    artist: None,
                    album: None,
                    album_artist: None,
                    track_number: None,
                    duration_ms: 1000,
                    artwork_hash: None,
                },
                ScannedTrack {
                    file_path: "C:/music/rock/sub/b.wav".into(),
                    file_size: 10,
                    modified_at: 1,
                    title: "B".into(),
                    artist: None,
                    album: None,
                    album_artist: None,
                    track_number: None,
                    duration_ms: 1000,
                    artwork_hash: None,
                },
                ScannedTrack {
                    file_path: "C:/music/rock 2/c.wav".into(),
                    file_size: 10,
                    modified_at: 1,
                    title: "C".into(),
                    artist: None,
                    album: None,
                    album_artist: None,
                    track_number: None,
                    duration_ms: 1000,
                    artwork_hash: None,
                },
            ])
            .expect("seed tracks");

        let matched = store
            .list_tracks_in_folder(std::path::Path::new("C:/music/rock"))
            .expect("list folder tracks");
        let titles: Vec<&str> = matched.iter().map(|t| t.title.as_str()).collect();
        assert_eq!(titles, vec!["A", "B"]);
    }

    #[test]
    fn search_albums_filters_by_album_or_artist_with_full_track_count() {
        let mut store = LibraryStore::open_in_memory().expect("open memory store");
        store
            .upsert_batch(&[
                ScannedTrack {
                    file_path: "C:/music/acustico_1.flac".into(),
                    file_size: 100,
                    modified_at: 1,
                    title: "Tema Uno".into(),
                    artist: Some("Invitado".into()),
                    album: Some("Noche Acústico".into()),
                    album_artist: Some("Soda Stereo".into()),
                    track_number: Some(1),
                    duration_ms: 180_000,
                    artwork_hash: None,
                },
                ScannedTrack {
                    file_path: "C:/music/acustico_2.flac".into(),
                    file_size: 100,
                    modified_at: 1,
                    title: "Tema Dos".into(),
                    artist: Some("Soda Stereo".into()),
                    album: Some("Noche Acústico".into()),
                    album_artist: Some("Soda Stereo".into()),
                    track_number: Some(2),
                    duration_ms: 200_000,
                    artwork_hash: None,
                },
                ScannedTrack {
                    file_path: "C:/music/other.flac".into(),
                    file_size: 100,
                    modified_at: 1,
                    title: "Otra Canción".into(),
                    artist: Some("Otro Artista".into()),
                    album: Some("Distinto".into()),
                    album_artist: None,
                    track_number: Some(1),
                    duration_ms: 150_000,
                    artwork_hash: None,
                },
            ])
            .expect("seed albums");

        // Consulta vacía devuelve todos los álbumes.
        assert_eq!(store.search_albums("   ").expect("blank search").len(), 2);

        // Prefijo sin tilde coincide con "Acústico" y conserva las 2 pistas.
        let by_album = store.search_albums("acust").expect("search by album");
        assert_eq!(by_album.len(), 1);
        assert_eq!(by_album[0].title, "Noche Acústico");
        assert_eq!(by_album[0].track_count, 2);

        // Coincidencia por artista en una sola pista sigue devolviendo el conteo total del álbum.
        let by_artist = store.search_albums("Invit").expect("search by artist");
        assert_eq!(by_artist.len(), 1);
        assert_eq!(by_artist[0].title, "Noche Acústico");
        assert_eq!(by_artist[0].track_count, 2);

        // Sin coincidencias devuelve lista vacía.
        assert!(
            store
                .search_albums("NoExiste")
                .expect("unmatched search")
                .is_empty()
        );
    }

    #[test]
    fn search_artists_filters_by_artist_with_full_counts() {
        let mut store = LibraryStore::open_in_memory().expect("open memory store");
        store
            .upsert_batch(&[
                ScannedTrack {
                    file_path: "C:/music/josé_1.flac".into(),
                    file_size: 100,
                    modified_at: 1,
                    title: "Primera".into(),
                    artist: Some("José González".into()),
                    album: Some("Veneer".into()),
                    album_artist: None,
                    track_number: Some(1),
                    duration_ms: 180_000,
                    artwork_hash: None,
                },
                ScannedTrack {
                    file_path: "C:/music/josé_2.flac".into(),
                    file_size: 100,
                    modified_at: 1,
                    title: "Segunda".into(),
                    artist: Some("José González".into()),
                    album: Some("In Our Nature".into()),
                    album_artist: None,
                    track_number: Some(1),
                    duration_ms: 200_000,
                    artwork_hash: None,
                },
                ScannedTrack {
                    file_path: "C:/music/other.flac".into(),
                    file_size: 100,
                    modified_at: 1,
                    title: "Otra".into(),
                    artist: Some("Banda Aparte".into()),
                    album: Some("Single".into()),
                    album_artist: None,
                    track_number: Some(1),
                    duration_ms: 150_000,
                    artwork_hash: None,
                },
            ])
            .expect("seed artists");

        assert_eq!(store.search_artists("  ").expect("blank search").len(), 2);

        let hits = store.search_artists("jose gonz").expect("search artist");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].name, "José González");
        assert_eq!(hits[0].track_count, 2);
        assert_eq!(hits[0].album_count, 2);

        assert!(
            store
                .search_artists("Inexistente")
                .expect("unmatched search")
                .is_empty()
        );
    }
}
