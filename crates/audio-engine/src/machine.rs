use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::{Duration, Instant};

use resona_core::{PlaybackState, PlayerCommand, PlayerEvent};
use tracing::{debug, error, warn};

use crate::backend::AudioBackend;

pub(crate) const STATE_STOPPED: u8 = 0;
pub(crate) const STATE_PLAYING: u8 = 1;
pub(crate) const STATE_PAUSED: u8 = 2;

/// Cadencia de emisión de `PlayerEvent::Progress` durante reproducción activa.
pub(crate) const PROGRESS_INTERVAL: Duration = Duration::from_millis(220);

pub(crate) fn encode_state(state: PlaybackState) -> u8 {
    match state {
        PlaybackState::Stopped => STATE_STOPPED,
        PlaybackState::Playing => STATE_PLAYING,
        PlaybackState::Paused => STATE_PAUSED,
    }
}

pub(crate) fn decode_state(raw: u8) -> PlaybackState {
    match raw {
        STATE_PLAYING => PlaybackState::Playing,
        STATE_PAUSED => PlaybackState::Paused,
        _ => PlaybackState::Stopped,
    }
}

pub(crate) struct PlaybackMachine<B: AudioBackend> {
    backend: B,
    state: PlaybackState,
    shared_state: Arc<AtomicU8>,
    current_path: Option<PathBuf>,
    duration_ms: u64,
    volume: f32,
    last_progress_emit: Instant,
}

impl<B: AudioBackend> PlaybackMachine<B> {
    pub(crate) fn new(backend: B, shared_state: Arc<AtomicU8>, now: Instant) -> Self {
        shared_state.store(STATE_STOPPED, Ordering::Release);
        Self {
            backend,
            state: PlaybackState::Stopped,
            shared_state,
            current_path: None,
            duration_ms: 0,
            volume: 1.0,
            last_progress_emit: now,
        }
    }

    pub(crate) fn state(&self) -> PlaybackState {
        self.state
    }

    fn set_state(&mut self, next: PlaybackState, events: &mut Vec<PlayerEvent>) {
        if self.state != next {
            self.state = next;
            self.shared_state
                .store(encode_state(next), Ordering::Release);
            events.push(PlayerEvent::StateChanged(next));
        }
    }

    fn load_track_at(
        &mut self,
        path: PathBuf,
        start_position: Duration,
        now: Instant,
        events: &mut Vec<PlayerEvent>,
    ) {
        match self
            .backend
            .load_and_play_at(&path, self.volume, start_position)
        {
            Ok((duration_ms, start_ms)) => {
                debug!(path = %path.display(), duration_ms, start_ms, "Pista cargada y reproduciendo");
                self.current_path = Some(path.clone());
                self.duration_ms = duration_ms;
                self.last_progress_emit = now;
                events.push(PlayerEvent::TrackLoaded { path, duration_ms });
                events.push(PlayerEvent::Progress {
                    position_ms: start_ms,
                    duration_ms,
                });
                self.set_state(PlaybackState::Playing, events);
            }
            Err(err) => {
                error!(path = %path.display(), error = %err, "Error cargando pista");
                self.backend.stop();
                self.duration_ms = 0;
                events.push(PlayerEvent::Error(err.to_string()));
                self.set_state(PlaybackState::Stopped, events);
            }
        }
    }

    pub(crate) fn handle_command(
        &mut self,
        command: PlayerCommand,
        now: Instant,
    ) -> (Vec<PlayerEvent>, bool) {
        let mut events = Vec::new();
        let mut should_shutdown = false;

        match command {
            PlayerCommand::LoadAndPlay(path) => {
                self.load_track_at(path, Duration::ZERO, now, &mut events);
            }
            PlayerCommand::LoadAndPlayAt { path, position } => {
                self.load_track_at(path, position, now, &mut events);
            }
            PlayerCommand::Play => match self.state {
                PlaybackState::Paused => {
                    self.backend.play();
                    self.last_progress_emit = now;
                    self.set_state(PlaybackState::Playing, &mut events);
                }
                PlaybackState::Stopped => {
                    if let Some(path) = self.current_path.clone() {
                        self.load_track_at(path, Duration::ZERO, now, &mut events);
                    }
                }
                PlaybackState::Playing => {}
            },
            PlayerCommand::Pause => {
                if self.state == PlaybackState::Playing {
                    self.backend.pause();
                    self.set_state(PlaybackState::Paused, &mut events);
                }
            }
            PlayerCommand::Stop => {
                self.backend.stop();
                let was_stopped = self.state == PlaybackState::Stopped;
                if !was_stopped {
                    events.push(PlayerEvent::Progress {
                        position_ms: 0,
                        duration_ms: self.duration_ms,
                    });
                    self.set_state(PlaybackState::Stopped, &mut events);
                }
            }
            PlayerCommand::Seek(position) => {
                if matches!(self.state, PlaybackState::Playing | PlaybackState::Paused) {
                    let target = if self.duration_ms > 0 {
                        position.min(Duration::from_millis(self.duration_ms))
                    } else {
                        position
                    };
                    match self.backend.try_seek(target) {
                        Ok(()) => {
                            self.last_progress_emit = now;
                            events.push(PlayerEvent::Progress {
                                position_ms: target.as_millis() as u64,
                                duration_ms: self.duration_ms,
                            });
                        }
                        Err(err) => {
                            warn!(error = %err, "No se pudo realizar seek en la pista actual");
                            events.push(PlayerEvent::Error(err.to_string()));
                        }
                    }
                }
            }
            PlayerCommand::SetVolume(raw_volume) => {
                let clamped = if raw_volume.is_finite() {
                    raw_volume.clamp(0.0, 1.0)
                } else {
                    self.volume
                };
                self.volume = clamped;
                self.backend.set_volume(clamped);
                events.push(PlayerEvent::VolumeChanged(clamped));
            }
            PlayerCommand::Shutdown => {
                self.backend.shutdown();
                self.set_state(PlaybackState::Stopped, &mut events);
                should_shutdown = true;
            }
        }

        (events, should_shutdown)
    }

    pub(crate) fn poll_tick(&mut self, now: Instant) -> Vec<PlayerEvent> {
        let mut events = Vec::new();
        if self.state != PlaybackState::Playing {
            return events;
        }

        if self.backend.is_output_lost() {
            error!("Se perdió el dispositivo de salida de audio; liberando stream");
            self.backend.shutdown();
            events.push(PlayerEvent::Error(
                "Se perdió la salida de audio; vuelve a reproducir cuando el dispositivo esté disponible"
                    .into(),
            ));
            self.set_state(PlaybackState::Stopped, &mut events);
            return events;
        }

        if let Some(err_msg) = self.backend.take_runtime_error() {
            error!(error = %err_msg, "Fallo en tiempo de reproducción del decodificador");
            self.backend.stop();
            events.push(PlayerEvent::Error(err_msg));
            self.set_state(PlaybackState::Stopped, &mut events);
            return events;
        }

        if self.backend.is_finished() {
            debug!("La pista actual llegó al final");
            self.backend.stop();
            if self.duration_ms > 0 {
                events.push(PlayerEvent::Progress {
                    position_ms: self.duration_ms,
                    duration_ms: self.duration_ms,
                });
            }
            self.set_state(PlaybackState::Stopped, &mut events);
            events.push(PlayerEvent::TrackEnded);
        } else if now.saturating_duration_since(self.last_progress_emit) >= PROGRESS_INTERVAL {
            let mut pos_ms = self.backend.position().as_millis() as u64;
            if self.duration_ms > 0 {
                pos_ms = pos_ms.min(self.duration_ms);
            }
            self.last_progress_emit = now;
            events.push(PlayerEvent::Progress {
                position_ms: pos_ms,
                duration_ms: self.duration_ms,
            });
        }

        events
    }

    #[cfg(test)]
    pub(crate) fn set_backend_finished_for_test(&mut self)
    where
        B: BackendTestExt,
    {
        self.backend.mark_finished();
    }
}

#[cfg(test)]
pub(crate) trait BackendTestExt {
    fn mark_finished(&mut self);
}
