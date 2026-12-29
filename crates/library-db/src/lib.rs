mod artwork;
mod paths;
mod scanner;
mod schema;
mod store;
mod watcher;

use thiserror::Error;

pub use artwork::{ArtworkCache, THUMBNAIL_MAX_DIM, load_hi_res_cover_rgba};
pub use paths::LibraryPaths;
pub use scanner::{SCAN_BATCH_SIZE, ScanEvent, ScanProgress, scan_folder, spawn_folder_scan};
pub use store::{FileStamp, LibraryStore, ScannedTrack};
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
    #[error("Error de almacenamiento: {0}")]
    Storage(String),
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

        let saved_path = cache.thumbnail_path(&hash_one);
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
}
