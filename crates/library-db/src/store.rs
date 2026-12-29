use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use resona_core::{
    Album, ArtistSummary, Playlist, RepeatMode, SessionState, SortDirection, Track, TrackSortField,
};
use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};

use crate::LibraryError;
use crate::schema::{configure_connection, migrate, read_user_version};

const UNKNOWN_ALBUM: &str = "Álbum desconocido";
const UNKNOWN_ARTIST: &str = "Artista desconocido";

const KEY_VOLUME: &str = "session.volume";
const KEY_SHUFFLE: &str = "session.shuffle";
const KEY_REPEAT: &str = "session.repeat_mode";
const KEY_LAST_TRACK: &str = "session.last_track_path";
const KEY_LAST_POS_MS: &str = "session.last_position_ms";
const KEY_DARK_MODE: &str = "session.dark_mode";
const KEY_DYNAMIC_COLOR: &str = "session.dynamic_color";
const KEY_LANGUAGE: &str = "session.language";

/// Marca temporal y tamaño usados para omitir archivos sin cambios en reescaneos.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileStamp {
    pub file_size: u64,
    pub modified_at: i64,
}

/// Pista extraída lista para persistir en lote.
#[derive(Debug, Clone)]
pub struct ScannedTrack {
    pub file_path: String,
    pub file_size: u64,
    pub modified_at: i64,
    pub title: String,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub album_artist: Option<String>,
    pub track_number: Option<u32>,
    pub duration_ms: u64,
    pub artwork_hash: Option<String>,
}

/// Almacén persistente SQLite (modo WAL + FTS5) para la biblioteca musical local.
pub struct LibraryStore {
    conn: Connection,
}

impl LibraryStore {
    pub fn open(path: &Path) -> Result<Self, LibraryError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut conn = Connection::open(path)?;
        configure_connection(&conn)?;
        migrate(&mut conn)?;
        Ok(Self { conn })
    }

    /// Abre una base SQLite en memoria con los mismos pragmas, migraciones y FTS5.
    pub fn open_in_memory() -> Result<Self, LibraryError> {
        let mut conn = Connection::open_in_memory()?;
        configure_connection(&conn)?;
        migrate(&mut conn)?;
        Ok(Self { conn })
    }

    pub fn user_version(&self) -> Result<i32, LibraryError> {
        read_user_version(&self.conn)
    }

    pub fn list_tracks(&self) -> Result<Vec<Track>, LibraryError> {
        self.list_tracks_sorted(TrackSortField::Title, SortDirection::Asc)
    }

    /// Lista todas las pistas ordenadas usando consultas estáticas seguras.
    pub fn list_tracks_sorted(
        &self,
        sort: TrackSortField,
        direction: SortDirection,
    ) -> Result<Vec<Track>, LibraryError> {
        let sql = match (sort, direction) {
            (TrackSortField::Title, SortDirection::Asc) => {
                "SELECT id, file_path, title, artist, album, album_artist,
                        track_number, duration_ms, artwork_hash
                 FROM tracks
                 ORDER BY title COLLATE NOCASE ASC, id ASC"
            }
            (TrackSortField::Title, SortDirection::Desc) => {
                "SELECT id, file_path, title, artist, album, album_artist,
                        track_number, duration_ms, artwork_hash
                 FROM tracks
                 ORDER BY title COLLATE NOCASE DESC, id DESC"
            }
            (TrackSortField::Artist, SortDirection::Asc) => {
                "SELECT id, file_path, title, artist, album, album_artist,
                        track_number, duration_ms, artwork_hash
                 FROM tracks
                 ORDER BY COALESCE(artist, '') COLLATE NOCASE ASC, title COLLATE NOCASE ASC"
            }
            (TrackSortField::Artist, SortDirection::Desc) => {
                "SELECT id, file_path, title, artist, album, album_artist,
                        track_number, duration_ms, artwork_hash
                 FROM tracks
                 ORDER BY COALESCE(artist, '') COLLATE NOCASE DESC, title COLLATE NOCASE ASC"
            }
            (TrackSortField::Album, SortDirection::Asc) => {
                "SELECT id, file_path, title, artist, album, album_artist,
                        track_number, duration_ms, artwork_hash
                 FROM tracks
                 ORDER BY COALESCE(album, '') COLLATE NOCASE ASC,
                          COALESCE(track_number, 999999) ASC,
                          title COLLATE NOCASE ASC"
            }
            (TrackSortField::Album, SortDirection::Desc) => {
                "SELECT id, file_path, title, artist, album, album_artist,
                        track_number, duration_ms, artwork_hash
                 FROM tracks
                 ORDER BY COALESCE(album, '') COLLATE NOCASE DESC,
                          COALESCE(track_number, 999999) ASC,
                          title COLLATE NOCASE ASC"
            }
            (TrackSortField::Duration, SortDirection::Asc) => {
                "SELECT id, file_path, title, artist, album, album_artist,
                        track_number, duration_ms, artwork_hash
                 FROM tracks
                 ORDER BY duration_ms ASC, title COLLATE NOCASE ASC"
            }
            (TrackSortField::Duration, SortDirection::Desc) => {
                "SELECT id, file_path, title, artist, album, album_artist,
                        track_number, duration_ms, artwork_hash
                 FROM tracks
                 ORDER BY duration_ms DESC, title COLLATE NOCASE ASC"
            }
        };

        let mut stmt = self.conn.prepare(sql)?;
        let rows = stmt.query_map([], map_track_row)?;
        let mut tracks = Vec::new();
        for row in rows {
            tracks.push(row?);
        }
        Ok(tracks)
    }

    pub fn find_track_by_path(&self, path: &Path) -> Result<Option<Track>, LibraryError> {
        let path_str = path.to_string_lossy().into_owned();
        let track = self
            .conn
            .query_row(
                "SELECT id, file_path, title, artist, album, album_artist,
                        track_number, duration_ms, artwork_hash
                 FROM tracks
                 WHERE file_path = ?1
                 LIMIT 1",
                params![path_str],
                map_track_row,
            )
            .optional()?;
        Ok(track)
    }

    /// Búsqueda instantánea por prefijo sobre `tracks_fts` (título, artista, álbum y album_artist).
    pub fn search_tracks(&self, raw_query: &str) -> Result<Vec<Track>, LibraryError> {
        let Some(fts_query) = build_fts_query(raw_query) else {
            return self.list_tracks();
        };

        let mut stmt = self.conn.prepare(
            "SELECT t.id, t.file_path, t.title, t.artist, t.album, t.album_artist,
                    t.track_number, t.duration_ms, t.artwork_hash
             FROM tracks_fts
             JOIN tracks t ON t.id = tracks_fts.rowid
             WHERE tracks_fts MATCH ?1
             ORDER BY bm25(tracks_fts), t.title COLLATE NOCASE ASC",
        )?;

        let rows = stmt.query_map(params![fts_query], map_track_row)?;
        let mut tracks = Vec::new();
        for row in rows {
            tracks.push(row?);
        }
        Ok(tracks)
    }

    /// Agrupa la biblioteca por álbum para la vista de cuadrícula.
    pub fn list_albums(&self) -> Result<Vec<Album>, LibraryError> {
        let mut stmt = self.conn.prepare(
            "SELECT COALESCE(NULLIF(TRIM(album), ''), ?1) AS album_name,
                    MAX(COALESCE(NULLIF(TRIM(album_artist), ''), NULLIF(TRIM(artist), ''))) AS artist_name,
                    COUNT(*) AS track_count,
                    MAX(artwork_hash) AS artwork_hash
             FROM tracks
             GROUP BY album_name COLLATE NOCASE
             ORDER BY album_name COLLATE NOCASE ASC",
        )?;

        let rows = stmt.query_map(params![UNKNOWN_ALBUM], |row| {
            let track_count: i64 = row.get(2)?;
            Ok(Album {
                title: row.get(0)?,
                artist: row.get(1)?,
                track_count: track_count.max(0) as u32,
                artwork_hash: row.get(3)?,
            })
        })?;

        let mut albums = Vec::new();
        for row in rows {
            albums.push(row?);
        }
        Ok(albums)
    }

    pub fn list_tracks_by_album(&self, album_title: &str) -> Result<Vec<Track>, LibraryError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, file_path, title, artist, album, album_artist,
                    track_number, duration_ms, artwork_hash
             FROM tracks
             WHERE COALESCE(NULLIF(TRIM(album), ''), ?1) = ?2 COLLATE NOCASE
             ORDER BY COALESCE(track_number, 999999) ASC, title COLLATE NOCASE ASC",
        )?;

        let rows = stmt.query_map(params![UNKNOWN_ALBUM, album_title], map_track_row)?;
        let mut tracks = Vec::new();
        for row in rows {
            tracks.push(row?);
        }
        Ok(tracks)
    }

    /// Agrupa la biblioteca por artista.
    pub fn list_artists(&self) -> Result<Vec<ArtistSummary>, LibraryError> {
        let mut stmt = self.conn.prepare(
            "SELECT COALESCE(NULLIF(TRIM(artist), ''), ?1) AS artist_name,
                    COUNT(*) AS track_count,
                    COUNT(DISTINCT COALESCE(NULLIF(TRIM(album), ''), ?2) COLLATE NOCASE) AS album_count,
                    MAX(artwork_hash) AS artwork_hash
             FROM tracks
             GROUP BY artist_name COLLATE NOCASE
             ORDER BY artist_name COLLATE NOCASE ASC",
        )?;

        let rows = stmt.query_map(params![UNKNOWN_ARTIST, UNKNOWN_ALBUM], |row| {
            let track_count: i64 = row.get(1)?;
            let album_count: i64 = row.get(2)?;
            Ok(ArtistSummary {
                name: row.get(0)?,
                track_count: track_count.max(0) as u32,
                album_count: album_count.max(0) as u32,
                artwork_hash: row.get(3)?,
            })
        })?;

        let mut artists = Vec::new();
        for row in rows {
            artists.push(row?);
        }
        Ok(artists)
    }

    pub fn list_tracks_by_artist(&self, artist_name: &str) -> Result<Vec<Track>, LibraryError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, file_path, title, artist, album, album_artist,
                    track_number, duration_ms, artwork_hash
             FROM tracks
             WHERE COALESCE(NULLIF(TRIM(artist), ''), ?1) = ?2 COLLATE NOCASE
             ORDER BY COALESCE(album, '') COLLATE NOCASE ASC,
                      COALESCE(track_number, 999999) ASC,
                      title COLLATE NOCASE ASC",
        )?;

        let rows = stmt.query_map(params![UNKNOWN_ARTIST, artist_name], map_track_row)?;
        let mut tracks = Vec::new();
        for row in rows {
            tracks.push(row?);
        }
        Ok(tracks)
    }

    /// Mapa en memoria `(ruta -> tamaño, fecha_modificación)` para escaneo incremental O(1).
    pub fn file_index_map(&self) -> Result<HashMap<String, FileStamp>, LibraryError> {
        let mut stmt = self
            .conn
            .prepare("SELECT file_path, file_size, modified_at FROM tracks")?;

        let rows = stmt.query_map([], |row| {
            let path: String = row.get(0)?;
            let size: i64 = row.get(1)?;
            let modified_at: i64 = row.get(2)?;
            Ok((
                path,
                FileStamp {
                    file_size: size.max(0) as u64,
                    modified_at,
                },
            ))
        })?;

        let mut map = HashMap::new();
        for entry in rows {
            let (path, stamp) = entry?;
            map.insert(path, stamp);
        }
        Ok(map)
    }

    /// Inserta o actualiza un lote completo dentro de una única transacción `IMMEDIATE`.
    pub fn upsert_batch(&mut self, records: &[ScannedTrack]) -> Result<usize, LibraryError> {
        if records.is_empty() {
            return Ok(0);
        }

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        {
            let mut stmt = tx.prepare(
                "INSERT INTO tracks (
                    file_path, file_size, modified_at, title, artist,
                    album, album_artist, track_number, duration_ms, artwork_hash
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                 ON CONFLICT(file_path) DO UPDATE SET
                    file_size    = excluded.file_size,
                    modified_at  = excluded.modified_at,
                    title        = excluded.title,
                    artist       = excluded.artist,
                    album        = excluded.album,
                    album_artist = excluded.album_artist,
                    track_number = excluded.track_number,
                    duration_ms  = excluded.duration_ms,
                    artwork_hash = excluded.artwork_hash",
            )?;

            for record in records {
                stmt.execute(params![
                    record.file_path,
                    record.file_size as i64,
                    record.modified_at,
                    record.title,
                    record.artist,
                    record.album,
                    record.album_artist,
                    record.track_number.map(i64::from),
                    record.duration_ms as i64,
                    record.artwork_hash,
                ])?;
            }
        }
        tx.commit()?;
        Ok(records.len())
    }

    /// Elimina registros bajo `root_folder` cuyos archivos ya no existen en disco.
    pub fn remove_missing_in_folder(
        &mut self,
        root_folder: &Path,
        seen_paths: &HashSet<String>,
    ) -> Result<usize, LibraryError> {
        let prefix = normalize_for_prefix(root_folder);
        let prefix_with_sep = if prefix.ends_with('/') {
            prefix
        } else {
            format!("{prefix}/")
        };

        let existing_ids: Vec<(i64, String)> = {
            let mut stmt = self.conn.prepare("SELECT id, file_path FROM tracks")?;
            let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
            let mut items = Vec::new();
            for row in rows {
                items.push(row?);
            }
            items
        };

        let to_delete: Vec<i64> = existing_ids
            .into_iter()
            .filter_map(|(id, path)| {
                let normalized = normalize_for_prefix(Path::new(&path));
                if normalized.starts_with(&prefix_with_sep) && !seen_paths.contains(&path) {
                    Some(id)
                } else {
                    None
                }
            })
            .collect();

        if to_delete.is_empty() {
            return Ok(0);
        }

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        {
            let mut stmt = tx.prepare("DELETE FROM tracks WHERE id = ?1")?;
            for id in &to_delete {
                stmt.execute(params![id])?;
            }
        }
        tx.commit()?;

        Ok(to_delete.len())
    }

    /// Elimina pistas por ruta exacta dentro de una única transacción `IMMEDIATE`.
    pub fn delete_tracks_by_paths(&mut self, paths: &[String]) -> Result<usize, LibraryError> {
        if paths.is_empty() {
            return Ok(0);
        }

        let mut deleted = 0usize;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        {
            let mut stmt = tx.prepare("DELETE FROM tracks WHERE file_path = ?1")?;
            for path in paths {
                deleted += stmt.execute(params![path])?;
            }
        }
        tx.commit()?;
        Ok(deleted)
    }

    // ---- Carpetas persistidas ----

    pub fn add_library_folder(&mut self, folder: &Path) -> Result<(), LibraryError> {
        let path_str = folder.to_string_lossy().into_owned();
        let now = unix_now_secs();
        self.conn.execute(
            "INSERT OR IGNORE INTO library_folders (path, added_at) VALUES (?1, ?2)",
            params![path_str, now],
        )?;
        Ok(())
    }

    pub fn list_library_folders(&self) -> Result<Vec<PathBuf>, LibraryError> {
        let mut stmt = self
            .conn
            .prepare("SELECT path FROM library_folders ORDER BY added_at ASC, id ASC")?;
        let rows = stmt.query_map([], |row| {
            let path: String = row.get(0)?;
            Ok(PathBuf::from(path))
        })?;
        let mut folders = Vec::new();
        for row in rows {
            folders.push(row?);
        }
        Ok(folders)
    }

    /// Elimina una carpeta de biblioteca junto con sus pistas asociadas que no pertenezcan
    /// a ninguna otra carpeta aún registrada. Devuelve la cantidad de pistas eliminadas.
    pub fn remove_library_folder(&mut self, folder: &Path) -> Result<usize, LibraryError> {
        let path_str = folder.to_string_lossy().into_owned();
        let target_prefix = folder_prefix(folder);

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "DELETE FROM library_folders WHERE path = ?1",
            params![path_str],
        )?;

        let remaining_prefixes: Vec<String> = {
            let mut stmt = tx.prepare("SELECT path FROM library_folders")?;
            let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
            let mut prefixes = Vec::new();
            for row in rows {
                prefixes.push(folder_prefix(Path::new(&row?)));
            }
            prefixes
        };

        let existing_tracks: Vec<(i64, String)> = {
            let mut stmt = tx.prepare("SELECT id, file_path FROM tracks")?;
            let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
            let mut items = Vec::new();
            for row in rows {
                items.push(row?);
            }
            items
        };

        let to_delete: Vec<i64> = existing_tracks
            .into_iter()
            .filter_map(|(id, file_path)| {
                let normalized = normalize_for_prefix(Path::new(&file_path));
                if normalized.starts_with(&target_prefix)
                    && !remaining_prefixes
                        .iter()
                        .any(|prefix| normalized.starts_with(prefix))
                {
                    Some(id)
                } else {
                    None
                }
            })
            .collect();

        let removed = to_delete.len();
        if !to_delete.is_empty() {
            let mut stmt = tx.prepare("DELETE FROM tracks WHERE id = ?1")?;
            for id in &to_delete {
                stmt.execute(params![id])?;
            }
        }

        tx.commit()?;
        Ok(removed)
    }

    /// Elimina todas las carpetas registradas y todas las pistas de la biblioteca.
    pub fn clear_library(&mut self) -> Result<usize, LibraryError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute("DELETE FROM library_folders", [])?;
        let removed = tx.execute("DELETE FROM tracks", [])?;
        tx.commit()?;
        Ok(removed)
    }

    // ---- Playlists locales ----

    pub fn create_playlist(&mut self, raw_name: &str) -> Result<Playlist, LibraryError> {
        let name = raw_name.trim();
        if name.is_empty() {
            return Err(LibraryError::Storage(
                "El nombre de la playlist no puede estar vacío".into(),
            ));
        }

        let now = unix_now_secs();
        self.conn.execute(
            "INSERT INTO playlists (name, created_at) VALUES (?1, ?2)",
            params![name, now],
        )?;
        let id = self.conn.last_insert_rowid();
        Ok(Playlist {
            id,
            name: name.to_owned(),
            track_count: 0,
        })
    }

    pub fn delete_playlist(&mut self, playlist_id: i64) -> Result<(), LibraryError> {
        self.conn
            .execute("DELETE FROM playlists WHERE id = ?1", params![playlist_id])?;
        Ok(())
    }

    pub fn list_playlists(&self) -> Result<Vec<Playlist>, LibraryError> {
        let mut stmt = self.conn.prepare(
            "SELECT p.id, p.name, COUNT(pt.track_id) AS track_count
             FROM playlists p
             LEFT JOIN playlist_tracks pt ON pt.playlist_id = p.id
             GROUP BY p.id
             ORDER BY p.name COLLATE NOCASE ASC",
        )?;

        let rows = stmt.query_map([], |row| {
            let count: i64 = row.get(2)?;
            Ok(Playlist {
                id: row.get(0)?,
                name: row.get(1)?,
                track_count: count.max(0) as u32,
            })
        })?;

        let mut playlists = Vec::new();
        for row in rows {
            playlists.push(row?);
        }
        Ok(playlists)
    }

    pub fn add_track_to_playlist(
        &mut self,
        playlist_id: i64,
        track_id: i64,
    ) -> Result<(), LibraryError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let already_present: Option<i64> = tx
            .query_row(
                "SELECT 1 FROM playlist_tracks WHERE playlist_id = ?1 AND track_id = ?2 LIMIT 1",
                params![playlist_id, track_id],
                |row| row.get(0),
            )
            .optional()?;
        if already_present.is_some() {
            tx.commit()?;
            return Ok(());
        }
        let next_pos: i64 = tx.query_row(
            "SELECT COALESCE(MAX(position), -1) + 1 FROM playlist_tracks WHERE playlist_id = ?1",
            params![playlist_id],
            |row| row.get(0),
        )?;
        tx.execute(
            "INSERT INTO playlist_tracks (playlist_id, position, track_id) VALUES (?1, ?2, ?3)",
            params![playlist_id, next_pos, track_id],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn remove_track_from_playlist(
        &mut self,
        playlist_id: i64,
        track_id: i64,
    ) -> Result<(), LibraryError> {
        self.conn.execute(
            "DELETE FROM playlist_tracks WHERE playlist_id = ?1 AND track_id = ?2",
            params![playlist_id, track_id],
        )?;
        Ok(())
    }

    pub fn list_playlist_tracks(&self, playlist_id: i64) -> Result<Vec<Track>, LibraryError> {
        let mut stmt = self.conn.prepare(
            "SELECT t.id, t.file_path, t.title, t.artist, t.album, t.album_artist,
                    t.track_number, t.duration_ms, t.artwork_hash
             FROM playlist_tracks pt
             JOIN tracks t ON t.id = pt.track_id
             WHERE pt.playlist_id = ?1
             ORDER BY pt.position ASC",
        )?;

        let rows = stmt.query_map(params![playlist_id], map_track_row)?;
        let mut tracks = Vec::new();
        for row in rows {
            tracks.push(row?);
        }
        Ok(tracks)
    }

    // ---- Favoritos ----

    pub fn list_favorite_track_ids(&self) -> Result<HashSet<i64>, LibraryError> {
        let mut stmt = self.conn.prepare("SELECT track_id FROM favorite_tracks")?;
        let rows = stmt.query_map([], |row| row.get::<_, i64>(0))?;
        let mut ids = HashSet::new();
        for row in rows {
            ids.insert(row?);
        }
        Ok(ids)
    }

    pub fn list_favorite_tracks(&self) -> Result<Vec<Track>, LibraryError> {
        let mut stmt = self.conn.prepare(
            "SELECT t.id, t.file_path, t.title, t.artist, t.album, t.album_artist,
                    t.track_number, t.duration_ms, t.artwork_hash
             FROM favorite_tracks f
             JOIN tracks t ON t.id = f.track_id
             ORDER BY t.title COLLATE NOCASE ASC, t.id ASC",
        )?;
        let rows = stmt.query_map([], map_track_row)?;
        let mut tracks = Vec::new();
        for row in rows {
            tracks.push(row?);
        }
        Ok(tracks)
    }

    pub fn set_favorite_track(
        &mut self,
        track_id: i64,
        favorite: bool,
    ) -> Result<(), LibraryError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if favorite {
            tx.execute(
                "INSERT OR IGNORE INTO favorite_tracks (track_id) VALUES (?1)",
                params![track_id],
            )?;
        } else {
            tx.execute(
                "DELETE FROM favorite_tracks WHERE track_id = ?1",
                params![track_id],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn toggle_favorite_track(&mut self, track_id: i64) -> Result<bool, LibraryError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let exists: Option<i64> = tx
            .query_row(
                "SELECT track_id FROM favorite_tracks WHERE track_id = ?1",
                params![track_id],
                |row| row.get(0),
            )
            .optional()?;
        let is_favorite = if exists.is_some() {
            tx.execute(
                "DELETE FROM favorite_tracks WHERE track_id = ?1",
                params![track_id],
            )?;
            false
        } else {
            tx.execute(
                "INSERT INTO favorite_tracks (track_id) VALUES (?1)",
                params![track_id],
            )?;
            true
        };
        tx.commit()?;
        Ok(is_favorite)
    }

    // ---- Estado de sesión ----

    pub fn save_session_state(&mut self, state: &SessionState) -> Result<(), LibraryError> {
        let volume = state.volume.clamp(0.0, 1.0).to_string();
        let shuffle = if state.shuffle { "1" } else { "0" };
        let repeat = state.repeat_mode.to_index().to_string();
        let last_track = state
            .last_track_path
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        let last_pos = state.last_position_ms.to_string();
        let dark_mode = if state.dark_mode { "1" } else { "0" };
        let dynamic_color = if state.dynamic_color { "1" } else { "0" };
        let language = match state.language.as_str() {
            "en" => "en",
            "es" => "es",
            _ => "auto",
        };

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        {
            let mut stmt = tx.prepare(
                "INSERT INTO app_settings (key, value) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            )?;
            stmt.execute(params![KEY_VOLUME, volume])?;
            stmt.execute(params![KEY_SHUFFLE, shuffle])?;
            stmt.execute(params![KEY_REPEAT, repeat])?;
            stmt.execute(params![KEY_LAST_TRACK, last_track])?;
            stmt.execute(params![KEY_LAST_POS_MS, last_pos])?;
            stmt.execute(params![KEY_DARK_MODE, dark_mode])?;
            stmt.execute(params![KEY_DYNAMIC_COLOR, dynamic_color])?;
            stmt.execute(params![KEY_LANGUAGE, language])?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn load_session_state(&self) -> Result<SessionState, LibraryError> {
        let mut state = SessionState::default();
        let mut stmt = self.conn.prepare("SELECT key, value FROM app_settings")?;
        let rows = stmt.query_map([], |row| {
            let key: String = row.get(0)?;
            let value: String = row.get(1)?;
            Ok((key, value))
        })?;

        for row in rows {
            let (key, value) = row?;
            match key.as_str() {
                KEY_VOLUME => {
                    if let Ok(vol) = value.parse::<f32>()
                        && vol.is_finite()
                    {
                        state.volume = vol.clamp(0.0, 1.0);
                    }
                }
                KEY_SHUFFLE => {
                    state.shuffle = value == "1" || value.eq_ignore_ascii_case("true");
                }
                KEY_REPEAT => {
                    if let Ok(raw) = value.parse::<i32>() {
                        state.repeat_mode = RepeatMode::from_index(raw);
                    }
                }
                KEY_LAST_TRACK => {
                    if !value.trim().is_empty() {
                        state.last_track_path = Some(PathBuf::from(value));
                    }
                }
                KEY_LAST_POS_MS => {
                    if let Ok(ms) = value.parse::<u64>() {
                        state.last_position_ms = ms;
                    }
                }
                KEY_DARK_MODE => {
                    state.dark_mode = value == "1" || value.eq_ignore_ascii_case("true");
                }
                KEY_DYNAMIC_COLOR => {
                    state.dynamic_color = value == "1" || value.eq_ignore_ascii_case("true");
                }
                KEY_LANGUAGE => {
                    state.language = match value.as_str() {
                        "en" => "en".to_owned(),
                        "es" => "es".to_owned(),
                        _ => "auto".to_owned(),
                    };
                }
                _ => {}
            }
        }

        Ok(state)
    }
}

fn map_track_row(row: &Row<'_>) -> rusqlite::Result<Track> {
    let path: String = row.get(1)?;
    let track_number: Option<i64> = row.get(6)?;
    let duration_ms: i64 = row.get(7)?;

    Ok(Track {
        id: row.get(0)?,
        path: PathBuf::from(path),
        title: row.get(2)?,
        artist: row.get(3)?,
        album: row.get(4)?,
        album_artist: row.get(5)?,
        track_number: track_number.and_then(|n| u32::try_from(n).ok()),
        duration_ms: duration_ms.max(0) as u64,
        artwork_hash: row.get(8)?,
    })
}

fn build_fts_query(raw: &str) -> Option<String> {
    let tokens: Vec<String> = raw
        .split_whitespace()
        .map(|part| part.replace(['"', '*'], ""))
        .filter(|token| !token.is_empty())
        .map(|token| format!("\"{token}\"*"))
        .collect();

    if tokens.is_empty() {
        None
    } else {
        Some(tokens.join(" AND "))
    }
}

fn normalize_for_prefix(path: &Path) -> String {
    let raw = path.to_string_lossy().replace('\\', "/");
    if cfg!(windows) {
        raw.to_ascii_lowercase()
    } else {
        raw
    }
}

fn folder_prefix(folder: &Path) -> String {
    let normalized = normalize_for_prefix(folder);
    if normalized.ends_with('/') {
        normalized
    } else {
        format!("{normalized}/")
    }
}

fn unix_now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}
