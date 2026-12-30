use rusqlite::{Connection, TransactionBehavior};

use crate::LibraryError;

pub(crate) const CURRENT_SCHEMA_VERSION: i32 = 4;

pub(crate) fn configure_connection(conn: &Connection) -> Result<(), LibraryError> {
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         PRAGMA foreign_keys = ON;
         PRAGMA busy_timeout = 5000;",
    )?;
    Ok(())
}

pub(crate) fn read_user_version(conn: &Connection) -> Result<i32, LibraryError> {
    let version = conn.query_row("PRAGMA user_version;", [], |row| row.get(0))?;
    Ok(version)
}

pub(crate) fn migrate(conn: &mut Connection) -> Result<(), LibraryError> {
    let version = read_user_version(conn)?;
    if version > CURRENT_SCHEMA_VERSION {
        return Err(LibraryError::UnsupportedSchemaVersion {
            found: version,
            supported: CURRENT_SCHEMA_VERSION,
        });
    }
    if version < 1 {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS tracks (
                id           INTEGER PRIMARY KEY AUTOINCREMENT,
                file_path    TEXT    NOT NULL UNIQUE,
                file_size    INTEGER NOT NULL,
                modified_at  INTEGER NOT NULL,
                title        TEXT    NOT NULL,
                artist       TEXT,
                album        TEXT,
                album_artist TEXT,
                track_number INTEGER,
                duration_ms  INTEGER NOT NULL DEFAULT 0,
                artwork_hash TEXT
            );

            CREATE INDEX IF NOT EXISTS idx_tracks_title  ON tracks (title COLLATE NOCASE);
            CREATE INDEX IF NOT EXISTS idx_tracks_artist ON tracks (artist COLLATE NOCASE);
            CREATE INDEX IF NOT EXISTS idx_tracks_album  ON tracks (album COLLATE NOCASE);

            CREATE VIRTUAL TABLE IF NOT EXISTS tracks_fts USING fts5(
                title,
                artist,
                album,
                album_artist,
                content='tracks',
                content_rowid='id',
                tokenize='unicode61 remove_diacritics 2'
            );

            CREATE TRIGGER IF NOT EXISTS tracks_ai AFTER INSERT ON tracks BEGIN
                INSERT INTO tracks_fts(rowid, title, artist, album, album_artist)
                VALUES (
                    new.id,
                    COALESCE(new.title, ''),
                    COALESCE(new.artist, ''),
                    COALESCE(new.album, ''),
                    COALESCE(new.album_artist, '')
                );
            END;

            CREATE TRIGGER IF NOT EXISTS tracks_ad AFTER DELETE ON tracks BEGIN
                INSERT INTO tracks_fts(tracks_fts, rowid, title, artist, album, album_artist)
                VALUES (
                    'delete',
                    old.id,
                    COALESCE(old.title, ''),
                    COALESCE(old.artist, ''),
                    COALESCE(old.album, ''),
                    COALESCE(old.album_artist, '')
                );
            END;

            CREATE TRIGGER IF NOT EXISTS tracks_au AFTER UPDATE ON tracks BEGIN
                INSERT INTO tracks_fts(tracks_fts, rowid, title, artist, album, album_artist)
                VALUES (
                    'delete',
                    old.id,
                    COALESCE(old.title, ''),
                    COALESCE(old.artist, ''),
                    COALESCE(old.album, ''),
                    COALESCE(old.album_artist, '')
                );
                INSERT INTO tracks_fts(rowid, title, artist, album, album_artist)
                VALUES (
                    new.id,
                    COALESCE(new.title, ''),
                    COALESCE(new.artist, ''),
                    COALESCE(new.album, ''),
                    COALESCE(new.album_artist, '')
                );
            END;

            PRAGMA user_version = 1;",
        )?;
        tx.commit()?;
    }

    let version = read_user_version(conn)?;
    if version < 2 {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS library_folders (
                id       INTEGER PRIMARY KEY AUTOINCREMENT,
                path     TEXT    NOT NULL UNIQUE,
                added_at INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS playlists (
                id         INTEGER PRIMARY KEY AUTOINCREMENT,
                name       TEXT    NOT NULL UNIQUE,
                created_at INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS playlist_tracks (
                playlist_id INTEGER NOT NULL REFERENCES playlists(id) ON DELETE CASCADE,
                position    INTEGER NOT NULL,
                track_id    INTEGER NOT NULL REFERENCES tracks(id) ON DELETE CASCADE,
                PRIMARY KEY (playlist_id, position)
            );

            CREATE INDEX IF NOT EXISTS idx_playlist_tracks_track ON playlist_tracks(track_id);

            CREATE TABLE IF NOT EXISTS app_settings (
                key   TEXT PRIMARY KEY,
                value TEXT NOT NULL
            );

            PRAGMA user_version = 2;",
        )?;
        tx.commit()?;
    }

    let version = read_user_version(conn)?;
    if version < 3 {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS favorite_tracks (
                track_id INTEGER PRIMARY KEY REFERENCES tracks(id) ON DELETE CASCADE
            );

            PRAGMA user_version = 3;",
        )?;
        tx.commit()?;
    }

    let version = read_user_version(conn)?;
    if version < CURRENT_SCHEMA_VERSION {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch(
            "INSERT OR IGNORE INTO favorite_tracks (track_id)
             SELECT pt.track_id
             FROM playlist_tracks pt
             JOIN playlists p ON p.id = pt.playlist_id
             WHERE LOWER(TRIM(p.name)) IN ('favoritas', 'favoritos', 'favorites');

             DELETE FROM playlists
             WHERE LOWER(TRIM(name)) IN ('favoritas', 'favoritos', 'favorites');

             PRAGMA user_version = 4;",
        )?;
        tx.commit()?;
    }

    Ok(())
}
