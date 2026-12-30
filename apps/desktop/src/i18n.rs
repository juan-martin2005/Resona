use resona_core::Track;
use resona_library_db::ScanProgress;
use tracing::warn;

const SENTINEL_UNKNOWN_ARTIST_ES: &str = "Artista desconocido";
const SENTINEL_UNKNOWN_ALBUM_ES: &str = "Álbum desconocido";
const SENTINEL_UNKNOWN_ARTIST_EN: &str = "Unknown artist";
const SENTINEL_UNKNOWN_ALBUM_EN: &str = "Unknown album";

/// Preferencia de idioma persistida en SQLite.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LanguagePref {
    #[default]
    Auto,
    En,
    Es,
}

impl LanguagePref {
    pub fn from_code(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "en" => Self::En,
            "es" => Self::Es,
            _ => Self::Auto,
        }
    }

    pub fn as_code(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::En => "en",
            Self::Es => "es",
        }
    }
}

/// Idioma efectivo resuelto para la sesión actual.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EffectiveLang {
    #[default]
    En,
    Es,
}

pub fn resolve_from_locale_tag(tag: Option<&str>) -> EffectiveLang {
    if let Some(tag) = tag
        && tag.trim().to_ascii_lowercase().starts_with("es")
    {
        EffectiveLang::Es
    } else {
        EffectiveLang::En
    }
}

pub fn resolve_language(pref: LanguagePref) -> EffectiveLang {
    match pref {
        LanguagePref::En => EffectiveLang::En,
        LanguagePref::Es => EffectiveLang::Es,
        LanguagePref::Auto => {
            let locale = sys_locale::get_locale();
            resolve_from_locale_tag(locale.as_deref())
        }
    }
}

pub fn apply_slint_language(lang: EffectiveLang) {
    let code = match lang {
        EffectiveLang::En => "",
        EffectiveLang::Es => "es",
    };
    if let Err(err) = slint::select_bundled_translation(code) {
        warn!(%err, code, "Could not apply bundled Slint translation");
    }
}

pub fn section_metadata(section_id: &str, lang: EffectiveLang) -> (&'static str, &'static str) {
    match (section_id, lang) {
        ("home", EffectiveLang::Es) => ("Inicio", "Acceso rápido a tu biblioteca musical local"),
        ("home", EffectiveLang::En) => ("Home", "Quick access to your local music library"),
        ("albums", EffectiveLang::Es) => ("Álbumes", "Explora tu colección agrupada por álbum"),
        ("albums", EffectiveLang::En) => ("Albums", "Browse your collection grouped by album"),
        ("artists", EffectiveLang::Es) => ("Artistas", "Explora tu colección agrupada por artista"),
        ("artists", EffectiveLang::En) => ("Artists", "Browse your collection grouped by artist"),
        ("playlists", EffectiveLang::Es) => ("Playlists", "Crea y organiza tus listas locales"),
        ("playlists", EffectiveLang::En) => ("Playlists", "Create and organize your local lists"),
        ("settings", EffectiveLang::Es) => {
            ("Ajustes", "Apariencia, idioma, tema dinámico y carpetas")
        }
        ("settings", EffectiveLang::En) => (
            "Settings",
            "Appearance, language, dynamic theme, and folders",
        ),
        (_, EffectiveLang::Es) => ("Canciones", "Explora tus canciones agregadas"),
        (_, EffectiveLang::En) => ("Songs", "Browse your addedd songs"),
    }
}

pub fn not_playing(lang: EffectiveLang) -> &'static str {
    match lang {
        EffectiveLang::Es => "Sin reproducción",
        EffectiveLang::En => "Not playing",
    }
}

pub fn select_a_track(lang: EffectiveLang) -> &'static str {
    match lang {
        EffectiveLang::Es => "Selecciona una pista",
        EffectiveLang::En => "Select a track",
    }
}

pub fn unknown_artist(lang: EffectiveLang) -> &'static str {
    match lang {
        EffectiveLang::Es => SENTINEL_UNKNOWN_ARTIST_ES,
        EffectiveLang::En => SENTINEL_UNKNOWN_ARTIST_EN,
    }
}

pub fn unknown_album(lang: EffectiveLang) -> &'static str {
    match lang {
        EffectiveLang::Es => SENTINEL_UNKNOWN_ALBUM_ES,
        EffectiveLang::En => SENTINEL_UNKNOWN_ALBUM_EN,
    }
}

pub fn display_artist_str(raw: Option<&str>, lang: EffectiveLang) -> String {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        None => unknown_artist(lang).to_owned(),
        Some(SENTINEL_UNKNOWN_ARTIST_ES) | Some(SENTINEL_UNKNOWN_ARTIST_EN) => {
            unknown_artist(lang).to_owned()
        }
        Some(value) => value.to_owned(),
    }
}

pub fn display_album_str(raw: Option<&str>, lang: EffectiveLang) -> String {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        None => unknown_album(lang).to_owned(),
        Some(SENTINEL_UNKNOWN_ALBUM_ES) | Some(SENTINEL_UNKNOWN_ALBUM_EN) => {
            unknown_album(lang).to_owned()
        }
        Some(value) => value.to_owned(),
    }
}

pub fn display_track_artist(track: &Track, lang: EffectiveLang) -> String {
    display_artist_str(track.artist.as_deref(), lang)
}

pub fn display_track_album(track: &Track, lang: EffectiveLang) -> String {
    display_album_str(track.album.as_deref(), lang)
}

pub fn untitled_file(lang: EffectiveLang) -> &'static str {
    match lang {
        EffectiveLang::Es => "Archivo sin título",
        EffectiveLang::En => "Untitled file",
    }
}

pub fn favorites_playlist_name(lang: EffectiveLang) -> &'static str {
    match lang {
        EffectiveLang::Es => "Mis favoritos",
        EffectiveLang::En => "My Favorites",
    }
}

pub fn track_count_label(count: usize, lang: EffectiveLang) -> String {
    match lang {
        EffectiveLang::Es => {
            if count == 1 {
                "1 pista".to_owned()
            } else {
                format!("{count} pistas")
            }
        }
        EffectiveLang::En => {
            if count == 1 {
                "1 track".to_owned()
            } else {
                format!("{count} tracks")
            }
        }
    }
}

pub fn artist_subtitle(album_count: u32, track_count: u32, lang: EffectiveLang) -> String {
    match lang {
        EffectiveLang::Es => format!(
            "{album_count} {} · {track_count} {}",
            if album_count == 1 {
                "álbum"
            } else {
                "álbumes"
            },
            if track_count == 1 { "pista" } else { "pistas" }
        ),
        EffectiveLang::En => format!(
            "{album_count} {} · {track_count} {}",
            if album_count == 1 { "album" } else { "albums" },
            if track_count == 1 { "track" } else { "tracks" }
        ),
    }
}

pub fn scan_already_running(lang: EffectiveLang) -> &'static str {
    match lang {
        EffectiveLang::Es => "Carpeta añadida a la cola de escaneo...",
        EffectiveLang::En => "Folder added to the scan queue...",
    }
}

pub fn scan_preparing(lang: EffectiveLang) -> &'static str {
    match lang {
        EffectiveLang::Es => "Preparando escaneo de carpeta...",
        EffectiveLang::En => "Preparing folder scan...",
    }
}

pub fn scan_progress_text(progress: &ScanProgress, lang: EffectiveLang) -> (f32, String) {
    let ratio = if progress.discovered > 0 {
        (progress.processed as f32 / progress.discovered as f32).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let text = match lang {
        EffectiveLang::Es => format!(
            "Escaneando {}/{} · {} nuevas · {} omitidas · {} errores",
            progress.processed,
            progress.discovered,
            progress.indexed,
            progress.skipped,
            progress.failed
        ),
        EffectiveLang::En => format!(
            "Scanning {}/{} · {} new · {} skipped · {} errors",
            progress.processed,
            progress.discovered,
            progress.indexed,
            progress.skipped,
            progress.failed
        ),
    };
    (ratio, text)
}

pub fn scan_summary_text(progress: &ScanProgress, lang: EffectiveLang) -> String {
    match lang {
        EffectiveLang::Es => format!(
            "Escaneo completado: {} indexadas, {} sin cambios, {} eliminadas, {} errores",
            progress.indexed, progress.skipped, progress.removed, progress.failed
        ),
        EffectiveLang::En => format!(
            "Scan complete: {} indexed, {} unchanged, {} removed, {} errors",
            progress.indexed, progress.skipped, progress.removed, progress.failed
        ),
    }
}

pub fn library_updated_text(indexed: usize, removed: usize, lang: EffectiveLang) -> String {
    match lang {
        EffectiveLang::Es => format!("Biblioteca actualizada: +{indexed} / -{removed}"),
        EffectiveLang::En => format!("Library updated: +{indexed} / -{removed}"),
    }
}

pub fn queued_next_text(title: &str, lang: EffectiveLang) -> String {
    match lang {
        EffectiveLang::Es => format!("En cola a continuación: {title}"),
        EffectiveLang::En => format!("Playing next: {title}"),
    }
}

pub fn track_added_to_named_playlist(name: &str, lang: EffectiveLang) -> String {
    match lang {
        EffectiveLang::Es => format!("Añadida a {name}"),
        EffectiveLang::En => format!("Added to {name}"),
    }
}

pub fn add_folder_first_for_playlist(lang: EffectiveLang) -> &'static str {
    match lang {
        EffectiveLang::Es => "Añade primero la carpeta para guardar esta pista en una playlist",
        EffectiveLang::En => "Add the folder first to save this track to a playlist",
    }
}

pub fn folder_dialog_title(lang: EffectiveLang) -> &'static str {
    match lang {
        EffectiveLang::Es => "Seleccionar carpeta de música",
        EffectiveLang::En => "Select music folder",
    }
}

pub fn file_dialog_title(lang: EffectiveLang) -> &'static str {
    match lang {
        EffectiveLang::Es => "Abrir archivo de audio",
        EffectiveLang::En => "Open audio file",
    }
}

pub fn file_dialog_all_files(lang: EffectiveLang) -> &'static str {
    match lang {
        EffectiveLang::Es => "Todos los archivos",
        EffectiveLang::En => "All files",
    }
}

pub fn err_library(detail: &dyn std::fmt::Display, lang: EffectiveLang) -> String {
    match lang {
        EffectiveLang::Es => format!("Error de biblioteca: {detail}"),
        EffectiveLang::En => format!("Library error: {detail}"),
    }
}

pub fn err_scan_start(detail: &dyn std::fmt::Display, lang: EffectiveLang) -> String {
    match lang {
        EffectiveLang::Es => format!("No se pudo iniciar el escaneo: {detail}"),
        EffectiveLang::En => format!("Could not start scan: {detail}"),
    }
}

pub fn err_scan_failed(detail: &str, lang: EffectiveLang) -> String {
    match lang {
        EffectiveLang::Es => format!("Error durante el escaneo: {detail}"),
        EffectiveLang::En => format!("Error during scan: {detail}"),
    }
}

pub fn err_create_playlist(detail: &dyn std::fmt::Display, lang: EffectiveLang) -> String {
    match lang {
        EffectiveLang::Es => format!("No se pudo crear la playlist: {detail}"),
        EffectiveLang::En => format!("Could not create playlist: {detail}"),
    }
}

pub fn err_delete_playlist(detail: &dyn std::fmt::Display, lang: EffectiveLang) -> String {
    match lang {
        EffectiveLang::Es => format!("No se pudo eliminar la playlist: {detail}"),
        EffectiveLang::En => format!("Could not delete playlist: {detail}"),
    }
}

pub fn err_add_track_to_playlist(detail: &dyn std::fmt::Display, lang: EffectiveLang) -> String {
    match lang {
        EffectiveLang::Es => format!("No se pudo añadir la pista a la playlist: {detail}"),
        EffectiveLang::En => format!("Could not add track to playlist: {detail}"),
    }
}

pub fn err_remove_track_from_playlist(
    detail: &dyn std::fmt::Display,
    lang: EffectiveLang,
) -> String {
    match lang {
        EffectiveLang::Es => format!("No se pudo quitar la pista: {detail}"),
        EffectiveLang::En => format!("Could not remove track: {detail}"),
    }
}

pub fn confirm_delete_playlist(
    name: &str,
    lang: EffectiveLang,
) -> (&'static str, String, &'static str) {
    match lang {
        EffectiveLang::Es => (
            "Eliminar playlist",
            format!(
                "¿Seguro que quieres eliminar la playlist «{name}»?\nTus archivos de audio no se eliminarán."
            ),
            "Eliminar",
        ),
        EffectiveLang::En => (
            "Delete playlist",
            format!(
                "Are you sure you want to delete the playlist \"{name}\"?\nYour audio files will not be deleted."
            ),
            "Delete",
        ),
    }
}

pub fn confirm_remove_folder(
    path: &str,
    lang: EffectiveLang,
) -> (&'static str, String, &'static str) {
    match lang {
        EffectiveLang::Es => (
            "Quitar carpeta de música",
            format!(
                "¿Seguro que quieres quitar «{path}» de la biblioteca?\nSe eliminarán sus pistas del índice, pero tus archivos en disco no se borrarán."
            ),
            "Quitar carpeta",
        ),
        EffectiveLang::En => (
            "Remove music folder",
            format!(
                "Are you sure you want to remove \"{path}\" from the library?\nIts tracks will be removed from the index, but your files on disk will not be deleted."
            ),
            "Remove folder",
        ),
    }
}

pub fn confirm_clear_library(lang: EffectiveLang) -> (&'static str, &'static str, &'static str) {
    match lang {
        EffectiveLang::Es => (
            "Vaciar biblioteca",
            "¿Seguro que quieres quitar todas las carpetas y pistas indexadas?\nTus archivos de audio en disco no se borrarán.",
            "Vaciar",
        ),
        EffectiveLang::En => (
            "Clear library",
            "Are you sure you want to remove all indexed folders and tracks?\nYour audio files on disk will not be deleted.",
            "Clear",
        ),
    }
}

pub fn folder_removed_status(removed_tracks: usize, lang: EffectiveLang) -> String {
    match lang {
        EffectiveLang::Es => {
            format!("Carpeta quitada ({removed_tracks} pistas eliminadas del índice)")
        }
        EffectiveLang::En => {
            format!("Folder removed ({removed_tracks} tracks removed from the index)")
        }
    }
}

pub fn library_cleared_status(removed_tracks: usize, lang: EffectiveLang) -> String {
    match lang {
        EffectiveLang::Es => {
            format!("Biblioteca vaciada ({removed_tracks} pistas eliminadas del índice)")
        }
        EffectiveLang::En => {
            format!("Library cleared ({removed_tracks} tracks removed from the index)")
        }
    }
}

pub fn err_remove_folder(detail: &dyn std::fmt::Display, lang: EffectiveLang) -> String {
    match lang {
        EffectiveLang::Es => format!("No se pudo quitar la carpeta: {detail}"),
        EffectiveLang::En => format!("Could not remove folder: {detail}"),
    }
}

pub fn err_favorite(detail: &dyn std::fmt::Display, lang: EffectiveLang) -> String {
    match lang {
        EffectiveLang::Es => format!("No se pudo actualizar favorito: {detail}"),
        EffectiveLang::En => format!("Could not update favorite: {detail}"),
    }
}

pub fn map_audio_error(raw: &str, lang: EffectiveLang) -> String {
    match lang {
        EffectiveLang::Es => raw.to_owned(),
        EffectiveLang::En => format!("Playback error: {raw}"),
    }
}

pub fn audio_engine_restarted(lang: EffectiveLang) -> &'static str {
    match lang {
        EffectiveLang::Es => "El motor de audio se detuvo inesperadamente y se ha reiniciado.",
        EffectiveLang::En => "The audio engine stopped unexpectedly and has been restarted.",
    }
}

pub fn audio_engine_restart_failed(detail: &dyn std::fmt::Display, lang: EffectiveLang) -> String {
    match lang {
        EffectiveLang::Es => format!("El motor de audio falló y no pudo reiniciarse: {detail}"),
        EffectiveLang::En => {
            format!("The audio engine failed and could not be restarted: {detail}")
        }
    }
}

pub fn db_recovered_notice(backup_path: &std::path::Path, lang: EffectiveLang) -> String {
    let name = backup_path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| backup_path.display().to_string());
    match lang {
        EffectiveLang::Es => {
            format!(
                "La base de datos estaba dañada y se creó una nueva. Copia conservada como: {name}"
            )
        }
        EffectiveLang::En => {
            format!("The database was damaged and a fresh one was created. Backup saved as: {name}")
        }
    }
}

pub fn fatal_startup_error_title(lang: EffectiveLang) -> &'static str {
    match lang {
        EffectiveLang::Es => "Error al iniciar Resona",
        EffectiveLang::En => "Resona Startup Error",
    }
}

pub fn fatal_startup_error_body(
    detail: &dyn std::fmt::Display,
    log_path: Option<&std::path::Path>,
    lang: EffectiveLang,
) -> String {
    match (lang, log_path) {
        (EffectiveLang::Es, Some(path)) => {
            format!(
                "No se pudo iniciar Resona:\n\n{detail}\n\nNo se modificó la base de datos.\nRegistro: {}",
                path.display()
            )
        }
        (EffectiveLang::En, Some(path)) => {
            format!(
                "Resona could not start:\n\n{detail}\n\nThe database was not modified.\nLog file: {}",
                path.display()
            )
        }
        (EffectiveLang::Es, None) => {
            format!("No se pudo iniciar Resona:\n\n{detail}\n\nNo se modificó la base de datos.")
        }
        (EffectiveLang::En, None) => {
            format!("Resona could not start:\n\n{detail}\n\nThe database was not modified.")
        }
    }
}

pub fn already_running_title(lang: EffectiveLang) -> &'static str {
    match lang {
        EffectiveLang::Es => "Resona ya está en ejecución",
        EffectiveLang::En => "Resona Is Already Running",
    }
}

pub fn already_running_body(lang: EffectiveLang) -> &'static str {
    match lang {
        EffectiveLang::Es => {
            "Ya hay otra ventana de Resona abierta. Cierra la instancia actual antes de abrir una nueva."
        }
        EffectiveLang::En => {
            "Another instance of Resona is already open. Please close it before starting a new one."
        }
    }
}

#[cfg(target_os = "windows")]
pub fn taskbar_previous(lang: EffectiveLang) -> &'static str {
    match lang {
        EffectiveLang::Es => "Anterior",
        EffectiveLang::En => "Previous",
    }
}

#[cfg(target_os = "windows")]
pub fn taskbar_play(lang: EffectiveLang) -> &'static str {
    match lang {
        EffectiveLang::Es => "Reproducir",
        EffectiveLang::En => "Play",
    }
}

#[cfg(target_os = "windows")]
pub fn taskbar_pause(lang: EffectiveLang) -> &'static str {
    match lang {
        EffectiveLang::Es => "Pausar",
        EffectiveLang::En => "Pause",
    }
}

#[cfg(target_os = "windows")]
pub fn taskbar_next(lang: EffectiveLang) -> &'static str {
    match lang {
        EffectiveLang::Es => "Siguiente",
        EffectiveLang::En => "Next",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_language_preferences_and_locale_tags() {
        assert_eq!(LanguagePref::from_code("es"), LanguagePref::Es);
        assert_eq!(LanguagePref::from_code("EN"), LanguagePref::En);
        assert_eq!(LanguagePref::from_code("auto"), LanguagePref::Auto);
        assert_eq!(LanguagePref::from_code("fr"), LanguagePref::Auto);

        assert_eq!(resolve_from_locale_tag(Some("es-ES")), EffectiveLang::Es);
        assert_eq!(resolve_from_locale_tag(Some("es_PE")), EffectiveLang::Es);
        assert_eq!(resolve_from_locale_tag(Some("en-US")), EffectiveLang::En);
        assert_eq!(resolve_from_locale_tag(Some("ja-JP")), EffectiveLang::En);
        assert_eq!(resolve_from_locale_tag(None), EffectiveLang::En);
    }

    #[test]
    fn localizes_plurals_and_sentinels() {
        assert_eq!(track_count_label(1, EffectiveLang::En), "1 track");
        assert_eq!(track_count_label(5, EffectiveLang::En), "5 tracks");
        assert_eq!(track_count_label(1, EffectiveLang::Es), "1 pista");
        assert_eq!(track_count_label(5, EffectiveLang::Es), "5 pistas");

        assert_eq!(
            display_album_str(Some(SENTINEL_UNKNOWN_ALBUM_ES), EffectiveLang::En),
            "Unknown album"
        );
        assert_eq!(
            display_artist_str(None, EffectiveLang::Es),
            "Artista desconocido"
        );
        assert_eq!(
            err_library(&"boom", EffectiveLang::En),
            "Library error: boom"
        );
        assert_eq!(
            err_library(&"boom", EffectiveLang::Es),
            "Error de biblioteca: boom"
        );
        assert_eq!(favorites_playlist_name(EffectiveLang::Es), "Mis favoritos");
        assert_eq!(favorites_playlist_name(EffectiveLang::En), "My Favorites");
        assert_eq!(
            track_added_to_named_playlist("Rock", EffectiveLang::Es),
            "Añadida a Rock"
        );
        assert_eq!(
            track_added_to_named_playlist("Rock", EffectiveLang::En),
            "Added to Rock"
        );
        assert_eq!(
            confirm_delete_playlist("Chill", EffectiveLang::Es).0,
            "Eliminar playlist"
        );
        assert_eq!(
            confirm_remove_folder("C:/Music", EffectiveLang::En).2,
            "Remove folder"
        );
        assert_eq!(
            confirm_clear_library(EffectiveLang::Es).0,
            "Vaciar biblioteca"
        );
        assert_eq!(
            folder_removed_status(3, EffectiveLang::Es),
            "Carpeta quitada (3 pistas eliminadas del índice)"
        );
        assert_eq!(
            library_cleared_status(5, EffectiveLang::En),
            "Library cleared (5 tracks removed from the index)"
        );
    }
}
