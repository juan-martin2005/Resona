use std::ffi::c_void;
use std::path::Path;
use std::time::Duration;

use resona_core::{PlaybackState, Track};
use souvlaki::{
    MediaControlEvent, MediaControls, MediaMetadata, MediaPlayback, MediaPosition, PlatformConfig,
};
use tracing::{info, warn};

use crate::AppWindow;

/// Adaptador seguro para controles multimedia nativos del SO (`souvlaki`):
/// SMTC en Windows, MPRIS en Linux y MediaPlayer en macOS.
pub struct OsMediaController {
    controls: MediaControls,
}

#[cfg(target_os = "windows")]
fn extract_hwnd(ui: &AppWindow) -> Option<*mut c_void> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use slint::ComponentHandle;

    let handle = ui.window().window_handle();
    let raw = handle.window_handle().ok()?;
    match raw.as_raw() {
        RawWindowHandle::Win32(win32) => Some(win32.hwnd.get() as *mut c_void),
        _ => None,
    }
}

#[cfg(not(target_os = "windows"))]
fn extract_hwnd(_ui: &AppWindow) -> Option<*mut c_void> {
    None
}

fn cover_file_url(path: &Path) -> String {
    #[cfg(target_os = "windows")]
    {
        let raw = path.to_string_lossy();
        let cleaned = raw.strip_prefix(r"\\?\").unwrap_or(&raw).replace('/', "\\");
        format!("file://{cleaned}")
    }
    #[cfg(not(target_os = "windows"))]
    {
        format!("file://{}", path.display())
    }
}

impl OsMediaController {
    pub fn new(
        ui: &AppWindow,
        on_event: impl Fn(MediaControlEvent) + Send + 'static,
    ) -> Option<Self> {
        let hwnd = extract_hwnd(ui);
        #[cfg(target_os = "windows")]
        hwnd?;

        let config = PlatformConfig {
            dbus_name: "resona",
            display_name: "Resona",
            hwnd,
        };

        let mut controls = match MediaControls::new(config) {
            Ok(controls) => controls,
            Err(err) => {
                warn!(%err, "No se pudieron inicializar los controles multimedia del SO");
                return None;
            }
        };

        if let Err(err) = controls.attach(on_event) {
            warn!(%err, "No se pudo enlazar el manejador de teclas multimedia");
            return None;
        }

        info!("Controles multimedia nativos del SO (SMTC/MPRIS) habilitados");
        Some(Self { controls })
    }

    pub fn sync_metadata(&mut self, track: &Track, cover_path: Option<&Path>) {
        let cover_url = cover_path.filter(|p| p.exists()).map(cover_file_url);
        let duration = (track.duration_ms > 0).then(|| Duration::from_millis(track.duration_ms));

        let metadata = MediaMetadata {
            title: Some(track.title.as_str()),
            album: track.album.as_deref(),
            artist: Some(track.display_artist()),
            cover_url: cover_url.as_deref(),
            duration,
        };

        if let Err(err) = self.controls.set_metadata(metadata) {
            if cover_url.is_some() {
                warn!(%err, "Fallo SMTC con carátula; reintentando metadatos sin portada");
                let fallback = MediaMetadata {
                    title: Some(track.title.as_str()),
                    album: track.album.as_deref(),
                    artist: Some(track.display_artist()),
                    cover_url: None,
                    duration,
                };
                if let Err(retry_err) = self.controls.set_metadata(fallback) {
                    warn!(%retry_err, "No se pudieron actualizar metadatos multimedia del SO");
                }
            } else {
                warn!(%err, "No se pudieron actualizar metadatos multimedia del SO");
            }
        }
    }

    pub fn sync_playback(&mut self, state: PlaybackState, position_ms: u64) {
        let progress = Some(MediaPosition(Duration::from_millis(position_ms)));
        let playback = match state {
            PlaybackState::Playing => MediaPlayback::Playing { progress },
            PlaybackState::Paused => MediaPlayback::Paused { progress },
            PlaybackState::Stopped => MediaPlayback::Stopped,
        };

        if let Err(err) = self.controls.set_playback(playback) {
            warn!(%err, "No se pudo actualizar estado multimedia del SO");
        }
    }
}
