mod backend;
mod machine;

use std::path::PathBuf;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use backend::RodioBackend;
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, unbounded};
use machine::{PlaybackMachine, STATE_STOPPED, decode_state};
use resona_core::{AudioEngine, PlaybackState, PlayerCommand, PlayerEvent};
use thiserror::Error;
use tracing::{debug, info};

const PLAYING_POLL_TIMEOUT: Duration = Duration::from_millis(50);

/// Errores propios del motor de audio.
#[derive(Debug, Error)]
pub enum AudioEngineError {
    #[error("No se pudo iniciar el hilo de audio: {0}")]
    ThreadSpawn(#[from] std::io::Error),
    #[error("El canal de comunicación del motor está cerrado")]
    ChannelClosed,
    #[error("No se pudo abrir el dispositivo de audio: {0}")]
    DeviceInit(String),
    #[error("No se pudo abrir '{path}': {source}")]
    OpenFile {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("No se pudo decodificar '{path}': {message}")]
    Decode { path: PathBuf, message: String },
    #[error("No se pudo posicionar la reproducción: {0}")]
    Seek(String),
}

/// Motor de audio basado en `rodio` ejecutado en un hilo dedicado del SO.
///
/// Toda comunicación ocurre mediante `crossbeam-channel`, sin exponer tipos de `rodio`
/// fuera de este crate.
pub struct RodioAudioEngine {
    cmd_tx: Sender<PlayerCommand>,
    state: Arc<AtomicU8>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl RodioAudioEngine {
    /// Arranca el hilo dedicado `"resona-audio"` y devuelve el controlador junto al receptor de eventos.
    pub fn spawn() -> Result<(Self, Receiver<PlayerEvent>), AudioEngineError> {
        let (cmd_tx, cmd_rx) = unbounded::<PlayerCommand>();
        let (event_tx, event_rx) = unbounded::<PlayerEvent>();
        let shared_state = Arc::new(AtomicU8::new(STATE_STOPPED));
        let worker_state = Arc::clone(&shared_state);

        let handle = thread::Builder::new()
            .name("resona-audio".into())
            .spawn(move || run_audio_loop(cmd_rx, event_tx, worker_state))?;

        Ok((
            Self {
                cmd_tx,
                state: shared_state,
                worker: Mutex::new(Some(handle)),
            },
            event_rx,
        ))
    }

    /// Solicita el cierre ordenado del hilo de audio y espera su finalización.
    pub fn shutdown(&self) {
        let _ = self.cmd_tx.send(PlayerCommand::Shutdown);
        if let Ok(mut guard) = self.worker.lock()
            && let Some(handle) = guard.take()
        {
            let _ = handle.join();
        }
    }
}

impl Drop for RodioAudioEngine {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl AudioEngine for RodioAudioEngine {
    type Error = AudioEngineError;

    fn send_command(&self, command: PlayerCommand) -> Result<(), Self::Error> {
        self.cmd_tx
            .send(command)
            .map_err(|_| AudioEngineError::ChannelClosed)
    }

    fn state(&self) -> PlaybackState {
        decode_state(self.state.load(Ordering::Acquire))
    }
}

fn emit_all(event_tx: &Sender<PlayerEvent>, events: Vec<PlayerEvent>) {
    for event in events {
        if event_tx.send(event).is_err() {
            debug!("Canal de eventos cerrado; deteniendo envío");
            break;
        }
    }
}

fn run_audio_loop(
    cmd_rx: Receiver<PlayerCommand>,
    event_tx: Sender<PlayerEvent>,
    shared_state: Arc<AtomicU8>,
) {
    info!("Hilo de audio 'resona-audio' iniciado");
    let backend = RodioBackend::new();
    let mut machine = PlaybackMachine::new(backend, shared_state, Instant::now());

    loop {
        if machine.state() == PlaybackState::Playing {
            match cmd_rx.recv_timeout(PLAYING_POLL_TIMEOUT) {
                Ok(cmd) => {
                    let (events, should_shutdown) = machine.handle_command(cmd, Instant::now());
                    emit_all(&event_tx, events);
                    if should_shutdown {
                        break;
                    }
                    let tick_events = machine.poll_tick(Instant::now());
                    emit_all(&event_tx, tick_events);
                }
                Err(RecvTimeoutError::Timeout) => {
                    let tick_events = machine.poll_tick(Instant::now());
                    emit_all(&event_tx, tick_events);
                }
                Err(RecvTimeoutError::Disconnected) => break,
            }
        } else {
            match cmd_rx.recv() {
                Ok(cmd) => {
                    let (events, should_shutdown) = machine.handle_command(cmd, Instant::now());
                    emit_all(&event_tx, events);
                    if should_shutdown {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    }

    let (events, _) = machine.handle_command(PlayerCommand::Shutdown, Instant::now());
    emit_all(&event_tx, events);
    info!("Hilo de audio 'resona-audio' finalizado");
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;
    use crate::backend::AudioBackend;
    use crate::machine::PROGRESS_INTERVAL;

    struct MockBackend {
        duration_ms: u64,
        volume: f32,
        position: Duration,
        finished: bool,
        load_error: Option<String>,
        seek_error: Option<String>,
        shutdown_called: bool,
        load_calls: usize,
    }

    impl Default for MockBackend {
        fn default() -> Self {
            Self {
                duration_ms: 120_000,
                volume: 1.0,
                position: Duration::ZERO,
                finished: false,
                load_error: None,
                seek_error: None,
                shutdown_called: false,
                load_calls: 0,
            }
        }
    }

    impl AudioBackend for MockBackend {
        fn load_and_play(&mut self, path: &Path, volume: f32) -> Result<u64, AudioEngineError> {
            self.load_calls += 1;
            if let Some(msg) = &self.load_error {
                return Err(AudioEngineError::Decode {
                    path: path.to_path_buf(),
                    message: msg.clone(),
                });
            }
            self.volume = volume;
            self.position = Duration::ZERO;
            self.finished = false;
            Ok(self.duration_ms)
        }

        fn play(&mut self) {}
        fn pause(&mut self) {}
        fn stop(&mut self) {}

        fn try_seek(&mut self, position: Duration) -> Result<(), AudioEngineError> {
            if let Some(msg) = &self.seek_error {
                return Err(AudioEngineError::Seek(msg.clone()));
            }
            self.position = position;
            Ok(())
        }

        fn set_volume(&mut self, volume: f32) {
            self.volume = volume;
        }

        fn position(&self) -> Duration {
            self.position
        }

        fn is_finished(&self) -> bool {
            self.finished
        }

        fn shutdown(&mut self) {
            self.shutdown_called = true;
        }
    }

    impl crate::machine::BackendTestExt for MockBackend {
        fn mark_finished(&mut self) {
            self.finished = true;
        }
    }

    fn make_machine(
        backend: MockBackend,
    ) -> (PlaybackMachine<MockBackend>, Arc<AtomicU8>, Instant) {
        let shared = Arc::new(AtomicU8::new(STATE_STOPPED));
        let now = Instant::now();
        let machine = PlaybackMachine::new(backend, Arc::clone(&shared), now);
        (machine, shared, now)
    }

    #[test]
    fn machine_handles_core_state_transitions() {
        let (mut machine, shared, start) = make_machine(MockBackend::default());
        assert_eq!(machine.state(), PlaybackState::Stopped);

        let path = PathBuf::from("demo.flac");
        let (events, shutdown) =
            machine.handle_command(PlayerCommand::LoadAndPlay(path.clone()), start);
        assert!(!shutdown);
        assert_eq!(machine.state(), PlaybackState::Playing);
        assert_eq!(
            decode_state(shared.load(Ordering::Acquire)),
            PlaybackState::Playing
        );
        assert!(events.contains(&PlayerEvent::TrackLoaded {
            path,
            duration_ms: 120_000,
        }));
        assert!(events.contains(&PlayerEvent::StateChanged(PlaybackState::Playing)));

        let (events, _) = machine.handle_command(PlayerCommand::Pause, start);
        assert_eq!(machine.state(), PlaybackState::Paused);
        assert_eq!(
            events,
            vec![PlayerEvent::StateChanged(PlaybackState::Paused)]
        );

        let (events, _) = machine.handle_command(PlayerCommand::Play, start);
        assert_eq!(machine.state(), PlaybackState::Playing);
        assert_eq!(
            events,
            vec![PlayerEvent::StateChanged(PlaybackState::Playing)]
        );

        let (events, _) = machine.handle_command(PlayerCommand::Stop, start);
        assert_eq!(machine.state(), PlaybackState::Stopped);
        assert!(events.contains(&PlayerEvent::StateChanged(PlaybackState::Stopped)));

        // Reproducir tras Stop debe recargar la última pista
        let (events, _) = machine.handle_command(PlayerCommand::Play, start);
        assert_eq!(machine.state(), PlaybackState::Playing);
        assert!(events.contains(&PlayerEvent::StateChanged(PlaybackState::Playing)));

        let (_, shutdown) = machine.handle_command(PlayerCommand::Shutdown, start);
        assert!(shutdown);
        assert_eq!(machine.state(), PlaybackState::Stopped);
    }

    #[test]
    fn machine_clamps_volume_and_seek_and_reports_errors() {
        let backend = MockBackend {
            seek_error: Some("no soportado".into()),
            ..Default::default()
        };
        let (mut machine, _, start) = make_machine(backend);

        let (events, _) = machine.handle_command(PlayerCommand::SetVolume(1.8), start);
        assert_eq!(events, vec![PlayerEvent::VolumeChanged(1.0)]);

        let (events, _) = machine.handle_command(PlayerCommand::SetVolume(-0.4), start);
        assert_eq!(events, vec![PlayerEvent::VolumeChanged(0.0)]);

        let _ = machine.handle_command(PlayerCommand::LoadAndPlay(PathBuf::from("a.mp3")), start);
        let (events, _) =
            machine.handle_command(PlayerCommand::Seek(Duration::from_secs(30)), start);
        assert!(matches!(events.as_slice(), [PlayerEvent::Error(_)]));

        let (mut ok_machine, _, start) = make_machine(MockBackend::default());
        let _ =
            ok_machine.handle_command(PlayerCommand::LoadAndPlay(PathBuf::from("b.mp3")), start);
        let (events, _) =
            ok_machine.handle_command(PlayerCommand::Seek(Duration::from_secs(500)), start);
        assert_eq!(
            events,
            vec![PlayerEvent::Progress {
                position_ms: 120_000,
                duration_ms: 120_000,
            }]
        );
    }

    #[test]
    fn machine_throttles_progress_and_emits_track_ended() {
        let (mut machine, _, start) = make_machine(MockBackend::default());
        let _ = machine.handle_command(PlayerCommand::LoadAndPlay(PathBuf::from("c.ogg")), start);

        // Antes del intervalo no debe emitir progreso
        assert!(
            machine
                .poll_tick(start + Duration::from_millis(100))
                .is_empty()
        );

        // Al alcanzar el intervalo debe emitir exactamente un Progress
        let events = machine.poll_tick(start + PROGRESS_INTERVAL);
        assert_eq!(
            events,
            vec![PlayerEvent::Progress {
                position_ms: 0,
                duration_ms: 120_000,
            }]
        );

        // En pausa no debe emitir eventos
        let _ = machine.handle_command(PlayerCommand::Pause, start + PROGRESS_INTERVAL);
        assert!(machine.poll_tick(start + PROGRESS_INTERVAL * 3).is_empty());

        // Al reanudar y finalizar el backend debe emitir Progress final, Stopped y TrackEnded
        let _ = machine.handle_command(PlayerCommand::Play, start + PROGRESS_INTERVAL * 3);
        machine.set_backend_finished_for_test();
        let events = machine.poll_tick(start + PROGRESS_INTERVAL * 4);
        assert_eq!(
            events,
            vec![
                PlayerEvent::Progress {
                    position_ms: 120_000,
                    duration_ms: 120_000,
                },
                PlayerEvent::StateChanged(PlaybackState::Stopped),
                PlayerEvent::TrackEnded,
            ]
        );
        assert_eq!(machine.state(), PlaybackState::Stopped);
    }

    #[test]
    fn engine_survives_load_error_and_shuts_down_cleanly() {
        let (engine, event_rx) = RodioAudioEngine::spawn().expect("spawn audio engine");
        let missing = PathBuf::from("C:/resona_nonexistent_audio_123456.flac");

        assert!(
            engine
                .send_command(PlayerCommand::LoadAndPlay(missing))
                .is_ok()
        );

        let event = event_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("expected error event for missing file");
        assert!(matches!(event, PlayerEvent::Error(_)));
        assert_eq!(engine.state(), PlaybackState::Stopped);

        // El hilo debe seguir aceptando comandos tras un error
        assert!(engine.send_command(PlayerCommand::SetVolume(0.5)).is_ok());
        let vol_event = event_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("expected volume event");
        assert_eq!(vol_event, PlayerEvent::VolumeChanged(0.5));

        engine.shutdown();
    }

    #[test]
    fn rodio_backend_rejects_corrupt_file_without_panicking() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let temp_path = std::env::temp_dir().join(format!("resona_corrupt_{unique}.mp3"));
        fs::write(&temp_path, b"not a real mp3 stream 0123456789").expect("write temp file");

        let mut backend = RodioBackend::new();
        let result = backend.load_and_play(&temp_path, 0.5);
        let _ = fs::remove_file(&temp_path);

        assert!(matches!(result, Err(AudioEngineError::Decode { .. })));
    }
}
