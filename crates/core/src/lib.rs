mod queue;

use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use thiserror::Error;

pub use queue::{PlaybackQueue, RepeatMode};

/// Errores de dominio compartidos en `resona-core`.
#[derive(Debug, Error)]
pub enum CoreError {
    #[error("Error del motor de audio: {0}")]
    AudioEngine(String),
    #[error("Error de biblioteca: {0}")]
    Library(String),
    #[error("Pista inválida: {0}")]
    InvalidTrack(String),
}

/// Representación de una pista musical en el dominio.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Track {
    pub id: i64,
    pub path: PathBuf,
    pub title: String,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub album_artist: Option<String>,
    pub track_number: Option<u32>,
    pub duration_ms: u64,
    pub artwork_hash: Option<String>,
}

impl Track {
    /// Nombre visible del artista con valor por defecto legible.
    pub fn display_artist(&self) -> &str {
        self.artist
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("Artista desconocido")
    }

    /// Nombre visible del álbum con valor por defecto legible.
    pub fn display_album(&self) -> &str {
        self.album
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("Álbum desconocido")
    }

    /// Duración formateada como `M:SS` o `H:MM:SS`.
    pub fn formatted_duration(&self) -> String {
        format_duration_ms(self.duration_ms)
    }
}

/// Resumen de un álbum agrupado en la biblioteca.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Album {
    pub title: String,
    pub artist: Option<String>,
    pub track_count: u32,
    pub artwork_hash: Option<String>,
}

/// Resumen de un artista agrupado en la biblioteca.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtistSummary {
    pub name: String,
    pub track_count: u32,
    pub album_count: u32,
    pub artwork_hash: Option<String>,
}

/// Playlist local creada por el usuario.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Playlist {
    pub id: i64,
    pub name: String,
    pub track_count: u32,
}

/// Campos soportados para ordenar la lista de canciones.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum TrackSortField {
    #[default]
    Title,
    Artist,
    Album,
    Duration,
}

/// Dirección de ordenamiento.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum SortDirection {
    #[default]
    Asc,
    Desc,
}

impl SortDirection {
    pub fn toggle(self) -> Self {
        match self {
            Self::Asc => Self::Desc,
            Self::Desc => Self::Asc,
        }
    }
}

/// Estado persistente de la última sesión del usuario.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionState {
    pub volume: f32,
    pub shuffle: bool,
    pub repeat_mode: RepeatMode,
    pub last_track_path: Option<PathBuf>,
    pub last_position_ms: u64,
    pub dark_mode: bool,
    pub dynamic_color: bool,
    pub language: String,
}

impl Default for SessionState {
    fn default() -> Self {
        Self {
            volume: 0.75,
            shuffle: false,
            repeat_mode: RepeatMode::Off,
            last_track_path: None,
            last_position_ms: 0,
            dark_mode: true,
            dynamic_color: true,
            language: "auto".to_owned(),
        }
    }
}

/// Estado observable del reproductor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum PlaybackState {
    #[default]
    Stopped,
    Playing,
    Paused,
}

/// Comandos enviados hacia el motor de audio.
#[derive(Debug, Clone, PartialEq)]
pub enum PlayerCommand {
    LoadAndPlay(PathBuf),
    LoadAndPlayAt { path: PathBuf, position: Duration },
    Play,
    Pause,
    Stop,
    Seek(Duration),
    SetVolume(f32),
    Shutdown,
}

/// Eventos emitidos desde el motor de audio hacia la aplicación.
#[derive(Debug, Clone, PartialEq)]
pub enum PlayerEvent {
    StateChanged(PlaybackState),
    TrackLoaded { path: PathBuf, duration_ms: u64 },
    Progress { position_ms: u64, duration_ms: u64 },
    TrackEnded,
    VolumeChanged(f32),
    Error(String),
}

/// Puerto abstracto para desacoplar la implementación del motor de audio.
pub trait AudioEngine: Send {
    type Error: std::error::Error + Send + Sync + 'static;

    fn send_command(&self, command: PlayerCommand) -> Result<(), Self::Error>;
    fn state(&self) -> PlaybackState;
}

/// Formatea milisegundos en `M:SS` o `H:MM:SS`.
pub fn format_duration_ms(duration_ms: u64) -> String {
    let total_seconds = duration_ms / 1_000;
    let hours = total_seconds / 3_600;
    let minutes = (total_seconds % 3_600) / 60;
    let seconds = total_seconds % 60;

    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_durations_correctly() {
        assert_eq!(format_duration_ms(0), "0:00");
        assert_eq!(format_duration_ms(9_500), "0:09");
        assert_eq!(format_duration_ms(225_000), "3:45");
        assert_eq!(format_duration_ms(3_725_000), "1:02:05");
    }

    #[test]
    fn track_display_fallbacks_handle_missing_or_blank_fields() {
        let track = Track {
            id: 1,
            path: PathBuf::from("demo.flac"),
            title: "Pista".to_owned(),
            artist: Some("   ".to_owned()),
            album: None,
            album_artist: None,
            track_number: Some(1),
            duration_ms: 185_000,
            artwork_hash: None,
        };

        assert_eq!(track.display_artist(), "Artista desconocido");
        assert_eq!(track.display_album(), "Álbum desconocido");
        assert_eq!(track.formatted_duration(), "3:05");
    }

    #[test]
    fn playback_state_defaults_to_stopped() {
        assert_eq!(PlaybackState::default(), PlaybackState::Stopped);
    }
}
