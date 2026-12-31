mod backend;
mod machine;
mod opus_source;
mod sanitize;

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use backend::{RodioBackend, panic_payload_message};
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, unbounded};
use machine::{PlaybackMachine, STATE_STOPPED, decode_state};
use resona_core::{AudioEngine, PlaybackState, PlayerCommand, PlayerEvent};
use thiserror::Error;
use tracing::{debug, error, info, warn};

const PLAYING_POLL_TIMEOUT: Duration = Duration::from_millis(50);
const SHUTDOWN_JOIN_TIMEOUT: Duration = Duration::from_secs(2);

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

type WorkerFinishedSignal = Arc<(Mutex<bool>, Condvar)>;

struct FinishSignalGuard(WorkerFinishedSignal);

impl Drop for FinishSignalGuard {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.0;
        if let Ok(mut done) = lock.lock() {
            *done = true;
            cvar.notify_all();
        }
    }
}

struct EngineWorker {
    cmd_tx: Sender<PlayerCommand>,
    event_tx: Option<Sender<PlayerEvent>>,
    worker: Option<JoinHandle<()>>,
    finished: WorkerFinishedSignal,
    is_shutdown: bool,
}

/// Motor de audio basado en `rodio` ejecutado en un hilo dedicado del SO.
///
/// Toda comunicación ocurre mediante `crossbeam-channel`, sin exponer tipos de `rodio`
/// fuera de este crate.
pub struct RodioAudioEngine {
    inner: Mutex<EngineWorker>,
    state: Arc<AtomicU8>,
}

impl RodioAudioEngine {
    fn spawn_worker(
        event_tx: Sender<PlayerEvent>,
        shared_state: Arc<AtomicU8>,
    ) -> Result<(Sender<PlayerCommand>, JoinHandle<()>, WorkerFinishedSignal), AudioEngineError>
    {
        let (cmd_tx, cmd_rx) = unbounded::<PlayerCommand>();
        let finished: WorkerFinishedSignal = Arc::new((Mutex::new(false), Condvar::new()));
        let worker_finished = Arc::clone(&finished);
        let handle = thread::Builder::new()
            .name("resona-audio".into())
            .spawn(move || {
                let _guard = FinishSignalGuard(worker_finished);
                run_audio_loop(cmd_rx, event_tx, shared_state);
            })?;
        Ok((cmd_tx, handle, finished))
    }

    /// Arranca el hilo dedicado `"resona-audio"` y devuelve el controlador junto al receptor de eventos.
    pub fn spawn() -> Result<(Self, Receiver<PlayerEvent>), AudioEngineError> {
        let (event_tx, event_rx) = unbounded::<PlayerEvent>();
        let shared_state = Arc::new(AtomicU8::new(STATE_STOPPED));
        let (cmd_tx, handle, finished) =
            Self::spawn_worker(event_tx.clone(), Arc::clone(&shared_state))?;

        Ok((
            Self {
                inner: Mutex::new(EngineWorker {
                    cmd_tx,
                    event_tx: Some(event_tx),
                    worker: Some(handle),
                    finished,
                    is_shutdown: false,
                }),
                state: shared_state,
            },
            event_rx,
        ))
    }

    #[cfg(test)]
    pub(crate) fn spawn_headless() -> Result<(Self, Receiver<PlayerEvent>), AudioEngineError> {
        let (event_tx, event_rx) = unbounded::<PlayerEvent>();
        let shared_state = Arc::new(AtomicU8::new(STATE_STOPPED));
        let (cmd_tx, cmd_rx) = unbounded::<PlayerCommand>();
        let finished: WorkerFinishedSignal = Arc::new((Mutex::new(false), Condvar::new()));
        let worker_finished = Arc::clone(&finished);
        let worker_events = event_tx.clone();
        let worker_state = Arc::clone(&shared_state);
        let handle = thread::Builder::new()
            .name("resona-audio-headless".into())
            .spawn(move || {
                let _guard = FinishSignalGuard(worker_finished);
                run_audio_loop_with_backend(
                    cmd_rx,
                    worker_events,
                    worker_state,
                    RodioBackend::new_headless(),
                );
            })?;

        Ok((
            Self {
                inner: Mutex::new(EngineWorker {
                    cmd_tx,
                    event_tx: Some(event_tx),
                    worker: Some(handle),
                    finished,
                    is_shutdown: false,
                }),
                state: shared_state,
            },
            event_rx,
        ))
    }

    /// Relanza el hilo de audio reutilizando el mismo canal de eventos si murió inesperadamente.
    pub fn restart(&self) -> Result<(), AudioEngineError> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| AudioEngineError::ChannelClosed)?;
        if guard.is_shutdown {
            return Err(AudioEngineError::ChannelClosed);
        }
        let event_tx = guard
            .event_tx
            .as_ref()
            .ok_or(AudioEngineError::ChannelClosed)?
            .clone();
        if let Some(handle) = guard.worker.take() {
            let _ = handle.join();
        }
        let (cmd_tx, handle, finished) = Self::spawn_worker(event_tx, Arc::clone(&self.state))?;
        guard.cmd_tx = cmd_tx;
        guard.worker = Some(handle);
        guard.finished = finished;
        Ok(())
    }

    /// Solicita el cierre ordenado del hilo de audio con tiempo límite acotado.
    pub fn shutdown(&self) {
        let (handle, finished) = {
            let Ok(mut guard) = self.inner.lock() else {
                return;
            };
            guard.is_shutdown = true;
            let _ = guard.cmd_tx.send(PlayerCommand::Shutdown);
            // Soltar `event_tx` cierra `event_rx` aunque el handle siga vivo en `main`.
            guard.event_tx.take();
            (guard.worker.take(), Arc::clone(&guard.finished))
        };
        let Some(handle) = handle else {
            return;
        };

        let (lock, cvar) = &*finished;
        let deadline = Instant::now() + SHUTDOWN_JOIN_TIMEOUT;
        let exited = lock.lock().ok().is_some_and(|mut done| {
            while !*done {
                let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                    return false;
                };
                if remaining.is_zero() {
                    return false;
                }
                let Ok((next, res)) = cvar.wait_timeout(done, remaining) else {
                    return false;
                };
                done = next;
                if res.timed_out() && !*done {
                    return false;
                }
            }
            true
        });

        if exited {
            let _ = handle.join();
        } else {
            warn!("El hilo 'resona-audio' no respondió a Shutdown en el tiempo límite");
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
        let guard = self
            .inner
            .lock()
            .map_err(|_| AudioEngineError::ChannelClosed)?;
        guard
            .cmd_tx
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

fn handle_loop_panic(
    machine: &mut PlaybackMachine<RodioBackend>,
    shared_state: &Arc<AtomicU8>,
    event_tx: &Sender<PlayerEvent>,
    payload: Box<dyn std::any::Any + Send>,
) {
    let msg = panic_payload_message(payload);
    error!(error = %msg, "Pánico inesperado en el bucle de audio; reiniciando estado");
    shared_state.store(STATE_STOPPED, Ordering::Release);
    *machine = PlaybackMachine::new(
        RodioBackend::new(),
        Arc::clone(shared_state),
        Instant::now(),
    );
    emit_all(
        event_tx,
        vec![
            PlayerEvent::Error(format!("Error interno del motor de audio: {msg}")),
            PlayerEvent::StateChanged(PlaybackState::Stopped),
        ],
    );
}

fn run_audio_loop(
    cmd_rx: Receiver<PlayerCommand>,
    event_tx: Sender<PlayerEvent>,
    shared_state: Arc<AtomicU8>,
) {
    run_audio_loop_with_backend(cmd_rx, event_tx, shared_state, RodioBackend::new());
}

fn run_audio_loop_with_backend(
    cmd_rx: Receiver<PlayerCommand>,
    event_tx: Sender<PlayerEvent>,
    shared_state: Arc<AtomicU8>,
    backend: RodioBackend,
) {
    info!("Hilo de audio 'resona-audio' iniciado");
    let mut machine = PlaybackMachine::new(backend, Arc::clone(&shared_state), Instant::now());

    loop {
        if machine.state() == PlaybackState::Playing {
            match cmd_rx.recv_timeout(PLAYING_POLL_TIMEOUT) {
                Ok(cmd) => {
                    let result = catch_unwind(AssertUnwindSafe(|| {
                        machine.handle_command(cmd, Instant::now())
                    }));
                    match result {
                        Ok((events, should_shutdown)) => {
                            emit_all(&event_tx, events);
                            if should_shutdown {
                                break;
                            }
                        }
                        Err(payload) => {
                            handle_loop_panic(&mut machine, &shared_state, &event_tx, payload);
                            continue;
                        }
                    }

                    match catch_unwind(AssertUnwindSafe(|| machine.poll_tick(Instant::now()))) {
                        Ok(tick_events) => emit_all(&event_tx, tick_events),
                        Err(payload) => {
                            handle_loop_panic(&mut machine, &shared_state, &event_tx, payload);
                        }
                    }
                }
                Err(RecvTimeoutError::Timeout) => {
                    match catch_unwind(AssertUnwindSafe(|| machine.poll_tick(Instant::now()))) {
                        Ok(tick_events) => emit_all(&event_tx, tick_events),
                        Err(payload) => {
                            handle_loop_panic(&mut machine, &shared_state, &event_tx, payload);
                        }
                    }
                }
                Err(RecvTimeoutError::Disconnected) => break,
            }
        } else {
            match cmd_rx.recv() {
                Ok(cmd) => {
                    let result = catch_unwind(AssertUnwindSafe(|| {
                        machine.handle_command(cmd, Instant::now())
                    }));
                    match result {
                        Ok((events, should_shutdown)) => {
                            emit_all(&event_tx, events);
                            if should_shutdown {
                                break;
                            }
                        }
                        Err(payload) => {
                            handle_loop_panic(&mut machine, &shared_state, &event_tx, payload);
                        }
                    }
                }
                Err(_) => break,
            }
        }
    }

    let _ = catch_unwind(AssertUnwindSafe(|| {
        let (events, _) = machine.handle_command(PlayerCommand::Shutdown, Instant::now());
        emit_all(&event_tx, events);
    }));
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

    use std::alloc::{GlobalAlloc, Layout, System};
    use std::cell::Cell;

    struct TrackingAlloc;

    thread_local! {
        static THREAD_MAX_ALLOC: Cell<usize> = const { Cell::new(0) };
    }

    // SAFETY: delegates all allocation/deallocation directly to `std::alloc::System`.
    unsafe impl GlobalAlloc for TrackingAlloc {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            let size = layout.size();
            // Avoid touching TLS during recursion or tiny allocations
            if size >= 1024 * 1024 {
                let _ = THREAD_MAX_ALLOC.try_with(|c| {
                    if size > c.get() {
                        c.set(size);
                    }
                });
            }
            unsafe { System.alloc(layout) }
        }

        unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
            let size = layout.size();
            if size >= 1024 * 1024 {
                let _ = THREAD_MAX_ALLOC.try_with(|c| {
                    if size > c.get() {
                        c.set(size);
                    }
                });
            }
            unsafe { System.alloc_zeroed(layout) }
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            unsafe { System.dealloc(ptr, layout) }
        }

        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
            if new_size >= 1024 * 1024 {
                let _ = THREAD_MAX_ALLOC.try_with(|c| {
                    if new_size > c.get() {
                        c.set(new_size);
                    }
                });
            }
            unsafe { System.realloc(ptr, layout, new_size) }
        }
    }

    #[global_allocator]
    static GLOBAL_TEST_ALLOC: TrackingAlloc = TrackingAlloc;

    fn reset_thread_max_alloc() {
        THREAD_MAX_ALLOC.with(|c| c.set(0));
    }

    fn thread_max_alloc() -> usize {
        THREAD_MAX_ALLOC.with(Cell::get)
    }

    struct MockBackend {
        duration_ms: u64,
        volume: f32,
        position: Duration,
        finished: bool,
        load_error: Option<String>,
        fail_path_contains: Option<String>,
        seek_error: Option<String>,
        shutdown_called: bool,
        load_calls: usize,
        stop_calls: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl Default for MockBackend {
        fn default() -> Self {
            Self {
                duration_ms: 120_000,
                volume: 1.0,
                position: Duration::ZERO,
                finished: false,
                load_error: None,
                fail_path_contains: None,
                seek_error: None,
                shutdown_called: false,
                load_calls: 0,
                stop_calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            }
        }
    }

    impl AudioBackend for MockBackend {
        fn load_and_play(&mut self, path: &Path, volume: f32) -> Result<u64, AudioEngineError> {
            self.load_calls += 1;
            if let Some(msg) = &self.load_error {
                let matches_target = self
                    .fail_path_contains
                    .as_deref()
                    .is_none_or(|needle| path.to_string_lossy().contains(needle));
                if matches_target {
                    return Err(AudioEngineError::Decode {
                        path: path.to_path_buf(),
                        message: msg.clone(),
                    });
                }
            }
            self.volume = volume;
            self.position = Duration::ZERO;
            self.finished = false;
            Ok(self.duration_ms)
        }

        fn play(&mut self) {}
        fn pause(&mut self) {}
        fn stop(&mut self) {
            self.stop_calls.fetch_add(1, Ordering::AcqRel);
        }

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
    fn machine_load_and_play_at_seeks_and_clamps_initial_position() {
        let (mut machine, _, start) = make_machine(MockBackend::default());
        let path = PathBuf::from("resume.flac");

        let (events, _) = machine.handle_command(
            PlayerCommand::LoadAndPlayAt {
                path: path.clone(),
                position: Duration::from_secs(45),
            },
            start,
        );
        assert_eq!(machine.state(), PlaybackState::Playing);
        assert_eq!(
            events,
            vec![
                PlayerEvent::TrackLoaded {
                    path: path.clone(),
                    duration_ms: 120_000,
                },
                PlayerEvent::Progress {
                    position_ms: 45_000,
                    duration_ms: 120_000,
                },
                PlayerEvent::StateChanged(PlaybackState::Playing),
            ]
        );

        let (events, _) = machine.handle_command(
            PlayerCommand::LoadAndPlayAt {
                path: path.clone(),
                position: Duration::from_secs(300),
            },
            start,
        );
        assert_eq!(
            events,
            vec![
                PlayerEvent::TrackLoaded {
                    path,
                    duration_ms: 120_000,
                },
                PlayerEvent::Progress {
                    position_ms: 120_000,
                    duration_ms: 120_000,
                },
            ]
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

    fn aiff_rate_zero() -> Vec<u8> {
        let mut comm = Vec::new();
        comm.extend(1i16.to_be_bytes()); // canales
        comm.extend(100u32.to_be_bytes()); // frames
        comm.extend(16i16.to_be_bytes()); // bits
        comm.extend([0u8; 10]); // frecuencia de 80 bits = 0

        let mut body = b"AIFF".to_vec();
        body.extend(b"COMM");
        body.extend((comm.len() as u32).to_be_bytes());
        body.extend(&comm);
        body.extend(b"SSND");
        body.extend(208u32.to_be_bytes());
        body.extend([0u8; 208]);

        let mut out = b"FORM".to_vec();
        out.extend((body.len() as u32).to_be_bytes());
        out.extend(body);
        out
    }

    fn decode_base64(input: &str) -> Vec<u8> {
        const TABLE: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut lookup = [255u8; 256];
        for (i, &b) in TABLE.iter().enumerate() {
            lookup[b as usize] = i as u8;
        }
        let mut out = Vec::new();
        let mut buf = 0u32;
        let mut bits = 0u32;
        for byte in input.bytes() {
            if byte.is_ascii_whitespace() || byte == b'=' {
                continue;
            }
            let val = lookup[byte as usize];
            assert_ne!(val, 255, "invalid base64 byte");
            buf = (buf << 6) | u32::from(val);
            bits += 6;
            if bits >= 8 {
                bits -= 8;
                out.push((buf >> bits) as u8);
            }
        }
        out
    }

    fn truncated_mp3_sample_b() -> Vec<u8> {
        decode_base64(
            "SUQzAwAAAAACHlRJVDIAAAADAAAAVABUU1NFAAAADwAAAExhdmY2My4xNi4xMDAAQVBJQwAAAOQAAABpbWFnZS9wbmcAAACJUE5H\
             DQoaCgAAAA1JSERSAAAAQAAAAEAIAgAAACUL5okAAAAJcEhZcwAAAAEAAAABAE8lxNYAAACJSURBVHic7c/BCQAxAITAHNh/xwcp\
             Yh8ScCrQ7z9v4+3804AOvWDUgA07YNWADTtg1YANO2DVgA07YNWADTtg1YANO2DVgA07YNWADTtg1YANO2DVgA07YNWADTtg1YAN\
             O2DVgA07YNWADTtg1YANO2DVgA07YNWADTtg1YANO2DVgA07YNWA7QLSbAH7XrvPZwAAAABJRU5ErkJgggAAAAAAAAAAAAD/+0DE\
             AAAAAAAAAAAAAAAAAAAAAABJbmZvAAAADwAAACgAACFdAAsLEREYGBgeHiQkJCsrMTExNzc9PT1EREpKSlBQVlZWXV1jY2NpaW9v\
             b3Z2fHx8goKIiIiPj5WVlZuboqKiqKiurq60tLu7u8HBx8fHzc3U1NTa2uDg4Obm7e3t8/P5+fn//wAAAABMYXZjNjMuMjQAAAAA\
             AAAAAAAAAAAkBXwAAAAAAAAhXQS5ST8AAAAAAP/7UMQAAAosQy5VlIABgRVmIzrQAAeqw44zhdNk8aHBCBxYH14fGBxGBB6J5bMu\
             Wg+oOxNr8PhgUBQEAwKCRAxOaNGjbB94gBAEMTg/wQdOdPnOX85y/u6fdy4Pg+D4fBAMSgDB/SABCAABBAAYajoYe3EIAEMU5GRo\
             MbTKNbiFAIHG+wdKdnMwOKJmJYTGEYSLe6/WwR0B0+A5RJgtX4Wodowolv+O4YYS4kR6/+SJkXi8Yl3/8umReLyJdLs=",
        )
    }

    fn write_valid_wav(path: &Path, duration_samples: u32) {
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
        buf.extend_from_slice(&1u16.to_le_bytes());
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
    fn engine_survives_malformed_samples_a_and_b_and_plays_valid_track() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("resona_redteam_f2_{unique}"));
        fs::create_dir_all(&dir).expect("create temp dir");

        let sample_a = dir.join("sample_a.aiff");
        let sample_b = dir.join("sample_b.mp3");
        let valid_wav = dir.join("valid.wav");
        fs::write(&sample_a, aiff_rate_zero()).expect("write sample A");
        fs::write(&sample_b, truncated_mp3_sample_b()).expect("write sample B");
        write_valid_wav(&valid_wav, 8_000);

        let (engine, event_rx) =
            RodioAudioEngine::spawn_headless().expect("spawn headless audio engine");

        assert!(
            engine
                .send_command(PlayerCommand::LoadAndPlay(sample_a))
                .is_ok(),
            "send sample A"
        );
        let ev_a = event_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("expected error event for sample A");
        assert!(
            matches!(ev_a, PlayerEvent::Error(_)),
            "expected PlayerEvent::Error for sample A, got {ev_a:?}"
        );

        assert!(
            engine
                .send_command(PlayerCommand::LoadAndPlay(sample_b))
                .is_ok(),
            "audio thread must survive sample A"
        );
        let ev_b = event_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("expected error event for sample B");
        assert!(
            matches!(ev_b, PlayerEvent::Error(_)),
            "expected PlayerEvent::Error for sample B, got {ev_b:?}"
        );

        assert!(
            engine
                .send_command(PlayerCommand::LoadAndPlay(valid_wav.clone()))
                .is_ok(),
            "audio thread must survive sample B"
        );
        let ev_valid = event_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("expected event for valid wav");
        assert!(
            matches!(ev_valid, PlayerEvent::TrackLoaded { .. }),
            "expected TrackLoaded for valid wav, got {ev_valid:?}"
        );

        assert!(
            engine.send_command(PlayerCommand::SetVolume(0.4)).is_ok(),
            "audio thread must stay alive"
        );
        let mut saw_vol = false;
        for _ in 0..5 {
            if let Ok(ev) = event_rx.recv_timeout(Duration::from_secs(2))
                && ev == PlayerEvent::VolumeChanged(0.4)
            {
                saw_vol = true;
                break;
            }
        }
        assert!(saw_vol, "expected VolumeChanged(0.4)");

        engine.shutdown();
        let _ = fs::remove_dir_all(&dir);
    }

    struct PanickingSource {
        yielded: usize,
        panic_on_next: bool,
    }

    impl Iterator for PanickingSource {
        type Item = rodio::Sample;

        fn next(&mut self) -> Option<Self::Item> {
            self.yielded += 1;
            if self.panic_on_next && self.yielded >= 2 {
                panic!("simulated decoder panic in next");
            }
            Some(0.0)
        }
    }

    impl rodio::Source for PanickingSource {
        fn current_span_len(&self) -> Option<usize> {
            None
        }

        fn channels(&self) -> rodio::ChannelCount {
            std::num::NonZeroU16::new(2).expect("nonzero channels")
        }

        fn sample_rate(&self) -> rodio::SampleRate {
            std::num::NonZeroU32::new(44_100).expect("nonzero rate")
        }

        fn total_duration(&self) -> Option<Duration> {
            None
        }

        fn try_seek(&mut self, _pos: Duration) -> Result<(), rodio::source::SeekError> {
            panic!("simulated decoder panic in seek");
        }
    }

    #[test]
    fn catch_unwind_source_survives_next_and_seek_panics() {
        use rodio::Source;

        let err_slot = Arc::new(Mutex::new(None));
        let mut src = crate::backend::CatchUnwindSource::new(
            PanickingSource {
                yielded: 0,
                panic_on_next: true,
            },
            Arc::clone(&err_slot),
        )
        .expect("prime succeeds on first sample");

        assert_eq!(src.next(), Some(0.0));
        assert_eq!(src.next(), None);
        assert!(err_slot.lock().expect("lock").is_some());
        assert!(src.try_seek(Duration::from_secs(1)).is_err());

        let err_slot_seek = Arc::new(Mutex::new(None));
        let mut src_seek = crate::backend::CatchUnwindSource::new(
            PanickingSource {
                yielded: 0,
                panic_on_next: false,
            },
            Arc::clone(&err_slot_seek),
        )
        .expect("prime succeeds");
        assert!(src_seek.try_seek(Duration::from_secs(1)).is_err());
        assert!(err_slot_seek.lock().expect("lock").is_some());
        assert_eq!(src_seek.next(), None);
    }

    fn id3_huge_frame() -> Vec<u8> {
        let mut out = b"ID3\x03\x00\x00\x00\x00\x02\x1e".to_vec(); // ID3v2.3, etiqueta de 286 bytes
        out.extend(b"TIT2");
        out.extend([0xff, 0x00, 0x00, 0x03]); // tamaño del frame, big-endian: 0xFF000003
        out.extend([0x00, 0x00]);
        out.resize(64, 0);
        out
    }

    fn flac_huge_metadata_block() -> Vec<u8> {
        let mut out = b"fLaC".to_vec();
        // Bloque VORBIS_COMMENT (type 4), is_last = 1, length = 12 bytes
        out.extend([0x84, 0x00, 0x00, 0x0c]);
        // vendor_len = 0xFFFFFFFF (mucho mayor que el bloque)
        out.extend([0xff, 0xff, 0xff, 0xff]);
        out.extend([0u8; 8]);
        // Datos mínimos después del bloque para que parezca tener audio
        out.extend([0u8; 16]);
        out
    }

    #[test]
    fn rodio_backend_rejects_sample_c_id3_huge_frame_quickly_without_huge_allocation() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let temp_path = std::env::temp_dir().join(format!("resona_sample_c_{unique}.mp3"));
        fs::write(&temp_path, id3_huge_frame()).expect("write sample C");

        let start = Instant::now();
        reset_thread_max_alloc();
        let mut backend = RodioBackend::new();
        let result = backend.load_and_play(&temp_path, 0.5);
        let max_alloc = thread_max_alloc();
        let elapsed = start.elapsed();
        let _ = fs::remove_file(&temp_path);

        assert!(
            matches!(result, Err(AudioEngineError::Decode { .. })),
            "expected Decode error for sample C, got {result:?}"
        );
        assert!(
            max_alloc < 16 * 1024 * 1024,
            "sample C allocated {max_alloc} bytes in a single allocation (expected < 16 MB)"
        );
        assert!(
            elapsed < Duration::from_millis(500),
            "sample C took too long ({elapsed:?}), likely hit symphonia allocation bug"
        );
    }

    #[test]
    fn rodio_backend_rejects_flac_huge_metadata_block_quickly() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let temp_path = std::env::temp_dir().join(format!("resona_flac_huge_{unique}.flac"));
        fs::write(&temp_path, flac_huge_metadata_block()).expect("write huge flac");

        let start = Instant::now();
        reset_thread_max_alloc();
        let mut backend = RodioBackend::new();
        let result = backend.load_and_play(&temp_path, 0.5);
        let max_alloc = thread_max_alloc();
        let elapsed = start.elapsed();
        let _ = fs::remove_file(&temp_path);

        assert!(
            matches!(result, Err(AudioEngineError::Decode { .. })),
            "expected Decode error for huge FLAC block, got {result:?}"
        );
        assert!(
            max_alloc < 16 * 1024 * 1024,
            "huge FLAC allocated {max_alloc} bytes in a single allocation (expected < 16 MB)"
        );
        assert!(
            elapsed < Duration::from_millis(500),
            "huge FLAC took too long ({elapsed:?})"
        );
    }

    fn build_valid_mp3_with_id3v2_and_cover() -> Vec<u8> {
        let mut tag_body = Vec::new();
        // TIT2 frame: "Hi"
        tag_body.extend_from_slice(b"TIT2");
        tag_body.extend_from_slice(&3u32.to_be_bytes());
        tag_body.extend_from_slice(&[0x00, 0x00, 0x00, b'H', b'i']);
        // APIC frame con payload PNG simulado
        let mut apic = Vec::new();
        apic.push(0x00); // ISO-8859-1
        apic.extend_from_slice(b"image/png\0");
        apic.push(0x03); // CoverFront
        apic.push(0x00); // empty description
        apic.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        apic.extend([0u8; 32]);
        tag_body.extend_from_slice(b"APIC");
        tag_body.extend_from_slice(&(apic.len() as u32).to_be_bytes());
        tag_body.extend_from_slice(&[0x00, 0x00]);
        tag_body.extend(apic);

        let size = tag_body.len() as u32;
        let synchsafe = [
            ((size >> 21) & 0x7f) as u8,
            ((size >> 14) & 0x7f) as u8,
            ((size >> 7) & 0x7f) as u8,
            (size & 0x7f) as u8,
        ];

        let mut out = Vec::new();
        out.extend_from_slice(b"ID3\x03\x00\x00");
        out.extend_from_slice(&synchsafe);
        out.extend(tag_body);

        // 25 frames MPEG-1 Layer III, 128 kbps, 44100 Hz, mono (417 bytes/frame, ~653 ms)
        // Cabecera: 0xFF 0xFB 0x90 0xC4 (sin CRC, 128kbps, 44.1kHz, mono)
        for _ in 0..25 {
            let mut frame = vec![0u8; 417];
            frame[0] = 0xff;
            frame[1] = 0xfb;
            frame[2] = 0x90;
            frame[3] = 0xc4;
            out.extend(frame);
        }
        out
    }

    fn crc8_flac(data: &[u8]) -> u8 {
        let mut crc = 0u8;
        for &byte in data {
            crc ^= byte;
            for _ in 0..8 {
                if crc & 0x80 != 0 {
                    crc = (crc << 1) ^ 0x07;
                } else {
                    crc <<= 1;
                }
            }
        }
        crc
    }

    fn crc16_flac(data: &[u8]) -> u16 {
        let mut crc = 0u16;
        for &byte in data {
            crc ^= u16::from(byte) << 8;
            for _ in 0..8 {
                if crc & 0x8000 != 0 {
                    crc = (crc << 1) ^ 0x8005;
                } else {
                    crc <<= 1;
                }
            }
        }
        crc
    }

    fn build_valid_flac_with_metadata() -> Vec<u8> {
        let sample_rate: u32 = 8_000;
        let block_size: u16 = 1_024;
        let total_frames: u32 = 4;
        let total_samples: u64 = u64::from(block_size) * u64::from(total_frames);

        let mut out = b"fLaC".to_vec();

        // STREAMINFO (type 0, not last, 34 bytes)
        out.extend_from_slice(&[0x00, 0x00, 0x00, 34]);
        let mut si = [0u8; 34];
        si[0..2].copy_from_slice(&block_size.to_be_bytes());
        si[2..4].copy_from_slice(&block_size.to_be_bytes());
        // bits 0..20 = sample_rate, 20..23 = channels-1 (0 -> mono), 23..28 = bps-1 (15 -> 16-bit), 28..64 = total_samples
        let sr_ch_bps_ts: u64 = (u64::from(sample_rate) << 44) | (15u64 << 36) | total_samples;
        si[10..18].copy_from_slice(&sr_ch_bps_ts.to_be_bytes());
        out.extend_from_slice(&si);

        // VORBIS_COMMENT (type 4, not last)
        let mut vc = Vec::new();
        let vendor = b"resona";
        vc.extend_from_slice(&(vendor.len() as u32).to_le_bytes());
        vc.extend_from_slice(vendor);
        vc.extend_from_slice(&1u32.to_le_bytes());
        let comment = b"TITLE=Test";
        vc.extend_from_slice(&(comment.len() as u32).to_le_bytes());
        vc.extend_from_slice(comment);
        out.push(0x04);
        out.push(((vc.len() >> 16) & 0xff) as u8);
        out.push(((vc.len() >> 8) & 0xff) as u8);
        out.push((vc.len() & 0xff) as u8);
        out.extend(vc);

        // PICTURE (type 6, is_last)
        let mut pic = Vec::new();
        pic.extend_from_slice(&3u32.to_be_bytes()); // CoverFront
        let mime = b"image/png";
        pic.extend_from_slice(&(mime.len() as u32).to_be_bytes());
        pic.extend_from_slice(mime);
        pic.extend_from_slice(&0u32.to_be_bytes()); // desc len
        pic.extend_from_slice(&1u32.to_be_bytes()); // width
        pic.extend_from_slice(&1u32.to_be_bytes()); // height
        pic.extend_from_slice(&24u32.to_be_bytes()); // depth
        pic.extend_from_slice(&0u32.to_be_bytes()); // colors
        let img = b"\x89PNG\r\n\x1a\n";
        pic.extend_from_slice(&(img.len() as u32).to_be_bytes());
        pic.extend_from_slice(img);
        out.push(0x86);
        out.push(((pic.len() >> 16) & 0xff) as u8);
        out.push(((pic.len() >> 8) & 0xff) as u8);
        out.push((pic.len() & 0xff) as u8);
        out.extend(pic);

        // Frames de audio constantes silenciosos (mono, 16-bit, 1024 muestras)
        for frame_idx in 0..total_frames {
            let mut frame = Vec::new();
            frame.extend_from_slice(&[0xff, 0xf8]); // fixed block size sync
            frame.push(0xa0); // block size=1024 (1010), sample rate from STREAMINFO (0000)
            frame.push(0x08); // mono (0000), 16-bit (100), reserved (0)
            frame.push(frame_idx as u8); // UTF-8 coded frame number (< 128)
            let crc8 = crc8_flac(&frame);
            frame.push(crc8);
            // Subframe header: constant (000000), no wasted bits (0) => 0x00, 16-bit sample 0
            frame.extend_from_slice(&[0x00, 0x00, 0x00]);
            let crc16 = crc16_flac(&frame);
            frame.extend_from_slice(&crc16.to_be_bytes());
            out.extend(frame);
        }

        out
    }

    #[test]
    fn valid_mp3_with_id3v2_and_cover_decodes_duration_and_seeks() {
        use rodio::Source;

        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let temp_path = std::env::temp_dir().join(format!("resona_valid_id3_{unique}.mp3"));
        fs::write(&temp_path, build_valid_mp3_with_id3v2_and_cover()).expect("write valid mp3");

        let (engine, event_rx) =
            RodioAudioEngine::spawn_headless().expect("spawn headless audio engine");
        assert!(
            engine
                .send_command(PlayerCommand::LoadAndPlay(temp_path.clone()))
                .is_ok()
        );
        let ev = event_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("expected track loaded");
        match ev {
            PlayerEvent::TrackLoaded { duration_ms, .. } => {
                assert!(
                    duration_ms > 100,
                    "expected duration > 100ms, got {duration_ms}"
                );
            }
            other => panic!("expected TrackLoaded, got {other:?}"),
        }
        assert!(
            engine
                .send_command(PlayerCommand::Seek(Duration::from_millis(100)))
                .is_ok()
        );
        engine.shutdown();

        let err_slot = Arc::new(Mutex::new(None));
        let (mut source, duration_ms) =
            RodioBackend::decode_for_test(&temp_path, err_slot).expect("decode valid mp3");
        let _ = fs::remove_file(&temp_path);
        assert!(duration_ms > 100);
        assert!(source.try_seek(Duration::from_millis(100)).is_ok());
        assert!(source.next().is_some());
    }

    #[test]
    fn valid_flac_with_metadata_decodes_duration_and_seeks() {
        use rodio::Source;

        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let temp_path = std::env::temp_dir().join(format!("resona_valid_meta_{unique}.flac"));
        fs::write(&temp_path, build_valid_flac_with_metadata()).expect("write valid flac");

        let err_slot = Arc::new(Mutex::new(None));
        let (mut source, duration_ms) =
            RodioBackend::decode_for_test(&temp_path, err_slot).expect("decode valid flac");
        let _ = fs::remove_file(&temp_path);
        assert_eq!(duration_ms, 512);
        assert!(source.try_seek(Duration::from_millis(128)).is_ok());
        assert!(source.next().is_some());
    }

    #[test]
    fn flac_with_huge_picture_length_is_rejected_without_huge_allocation() {
        let mut buf = build_valid_flac_with_metadata();
        // Replace PICTURE block with a malformed block claiming huge image length
        let pic_pos = buf
            .windows(9)
            .position(|w| w == b"image/png")
            .expect("find mime");
        // data_len sits 20 bytes after mime end + desc_len(4)
        let data_len_pos = pic_pos + 9 + 4 + 16;
        buf[data_len_pos..data_len_pos + 4].copy_from_slice(&0x7fff_ffffu32.to_be_bytes());

        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let temp_path = std::env::temp_dir().join(format!("resona_flac_pic_{unique}.flac"));
        fs::write(&temp_path, buf).expect("write malformed flac pic");

        reset_thread_max_alloc();
        let mut backend = RodioBackend::new();
        let result = backend.load_and_play(&temp_path, 0.5);
        let max_alloc = thread_max_alloc();
        let _ = fs::remove_file(&temp_path);

        assert!(matches!(result, Err(AudioEngineError::Decode { .. })));
        assert!(max_alloc < 16 * 1024 * 1024);
    }

    #[test]
    fn dead_mixer_try_seek_times_out_without_hanging() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let temp_path = std::env::temp_dir().join(format!("resona_dead_mixer_{unique}.wav"));
        write_valid_wav(&temp_path, 16_000);

        let err_slot = Arc::new(Mutex::new(None));
        let (source, _) =
            RodioBackend::decode_for_test(&temp_path, err_slot).expect("decode valid wav");
        let _ = fs::remove_file(&temp_path);

        let (mixer, _unused_output) = rodio::mixer::mixer(
            std::num::NonZeroU16::new(2).expect("nonzero ch"),
            std::num::NonZeroU32::new(44_100).expect("nonzero rate"),
        );
        let player = Arc::new(rodio::Player::connect_new(&mixer));
        player.append(source);
        player.play();

        let mut backend = RodioBackend::from_test_player(player, Duration::from_millis(300));
        let start = Instant::now();
        let outcome = backend.try_seek(Duration::from_millis(200));
        assert!(
            matches!(outcome, Err(AudioEngineError::Seek(_))),
            "expected Seek timeout error, got {outcome:?}"
        );
        assert!(
            start.elapsed() < Duration::from_millis(1_200),
            "try_seek exceeded bounded timeout"
        );
        assert!(backend.is_output_lost());
    }

    #[test]
    fn machine_stops_previous_track_and_emits_stopped_when_next_load_fails() {
        let stop_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let backend = MockBackend {
            load_error: Some("corrupt".into()),
            fail_path_contains: Some("broken".into()),
            stop_calls: Arc::clone(&stop_calls),
            ..Default::default()
        };
        let (mut machine, shared, start) = make_machine(backend);

        let _ = machine.handle_command(PlayerCommand::LoadAndPlay(PathBuf::from("ok.flac")), start);
        assert_eq!(machine.state(), PlaybackState::Playing);

        let (events, _) = machine.handle_command(
            PlayerCommand::LoadAndPlay(PathBuf::from("broken.flac")),
            start,
        );
        assert_eq!(machine.state(), PlaybackState::Stopped);
        assert_eq!(
            decode_state(shared.load(Ordering::Acquire)),
            PlaybackState::Stopped
        );
        assert!(
            events.iter().any(|e| matches!(e, PlayerEvent::Error(_))),
            "expected Error event, got {events:?}"
        );
        assert!(
            events.contains(&PlayerEvent::StateChanged(PlaybackState::Stopped)),
            "expected StateChanged(Stopped), got {events:?}"
        );
        assert_eq!(stop_calls.load(Ordering::Acquire), 1);
    }

    fn write_test_opus_file(path: &std::path::Path, duration_secs: usize) {
        use std::f32::consts::PI;

        use ogg::{PacketWriteEndInfo, PacketWriter};

        let sample_rate = 48_000usize;
        let frame_per_ch = 960usize; // 20 ms
        let channels = 2usize;
        let pre_skip: u16 = 312;

        let mut encoder = opus::Encoder::new(
            sample_rate as u32,
            opus::Channels::Stereo,
            opus::Application::Audio,
        )
        .expect("create opus encoder");

        let mut file = fs::File::create(path).expect("create opus test file");
        let mut writer = PacketWriter::new(&mut file);
        let serial = 0x5245_534F;

        let mut head = Vec::with_capacity(19);
        head.extend_from_slice(b"OpusHead");
        head.push(1); // version
        head.push(channels as u8);
        head.extend_from_slice(&pre_skip.to_le_bytes());
        head.extend_from_slice(&(sample_rate as u32).to_le_bytes());
        head.extend_from_slice(&0i16.to_le_bytes()); // output gain
        head.push(0); // mapping family
        writer
            .write_packet(head, serial, PacketWriteEndInfo::EndPage, 0)
            .expect("write OpusHead");

        let mut tags = Vec::new();
        tags.extend_from_slice(b"OpusTags");
        let vendor = b"resona-test";
        tags.extend_from_slice(&(vendor.len() as u32).to_le_bytes());
        tags.extend_from_slice(vendor);
        tags.extend_from_slice(&0u32.to_le_bytes());
        writer
            .write_packet(tags, serial, PacketWriteEndInfo::EndPage, 0)
            .expect("write OpusTags");

        let total_frames = (duration_secs * sample_rate) / frame_per_ch;
        let mut pcm = vec![0.0f32; frame_per_ch * channels];
        let mut encoded = vec![0u8; 4000];
        let mut absgp = u64::from(pre_skip);

        for frame_idx in 0..total_frames {
            for s in 0..frame_per_ch {
                let t = (frame_idx * frame_per_ch + s) as f32 / sample_rate as f32;
                let sample = (2.0 * PI * 440.0 * t).sin() * 0.4;
                pcm[s * channels] = sample;
                pcm[s * channels + 1] = sample;
            }
            let n = encoder
                .encode_float(&pcm, &mut encoded)
                .expect("encode opus frame");
            absgp += frame_per_ch as u64;
            let end_info = if frame_idx + 1 == total_frames {
                PacketWriteEndInfo::EndStream
            } else {
                PacketWriteEndInfo::NormalPacket
            };
            writer
                .write_packet(encoded[..n].to_vec(), serial, end_info, absgp)
                .expect("write opus packet");
        }
    }

    fn write_raw_ogg_opus_head(path: &std::path::Path, head_bytes: Vec<u8>) {
        use ogg::{PacketWriteEndInfo, PacketWriter};

        let mut file = fs::File::create(path).expect("create malformed opus");
        let mut writer = PacketWriter::new(&mut file);
        let serial = 0x1122_3344;
        writer
            .write_packet(head_bytes, serial, PacketWriteEndInfo::EndPage, 0)
            .expect("write head");
        writer
            .write_packet(
                b"OpusTags\x00\x00\x00\x00\x00\x00\x00\x00".to_vec(),
                serial,
                PacketWriteEndInfo::EndStream,
                0,
            )
            .expect("write tags");
    }

    #[test]
    fn valid_opus_decodes_duration_samples_and_seeks() {
        use rodio::Source;

        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);

        for ext in ["opus", "ogg"] {
            let temp_path = std::env::temp_dir().join(format!("resona_valid_{unique}.{ext}"));
            write_test_opus_file(&temp_path, 1);

            let err_slot = Arc::new(Mutex::new(None));
            let (mut source, duration_ms) =
                RodioBackend::decode_for_test(&temp_path, err_slot).expect("decode opus");
            let _ = fs::remove_file(&temp_path);

            assert_eq!(source.sample_rate().get(), 48_000);
            assert_eq!(source.channels().get(), 2);
            assert!(
                (950..=1_050).contains(&duration_ms),
                "unexpected opus duration {duration_ms} ms for .{ext}"
            );

            let initial: Vec<f32> = source.by_ref().take(4_800).collect();
            assert_eq!(initial.len(), 4_800);
            assert!(
                initial.iter().any(|s| s.abs() > 0.01),
                "expected non-silent decoded opus samples for .{ext}"
            );

            source
                .try_seek(Duration::from_millis(500))
                .expect("seek opus to 500ms");
            let after_mid: Vec<f32> = source.by_ref().take(4_800).collect();
            assert_eq!(after_mid.len(), 4_800);
            assert!(
                after_mid.iter().any(|s| s.abs() > 0.01),
                "expected non-silent opus samples after seek for .{ext}"
            );

            source
                .try_seek(Duration::ZERO)
                .expect("seek opus back to 0ms");
            let after_zero: Vec<f32> = source.by_ref().take(1_024).collect();
            assert_eq!(after_zero.len(), 1_024);
        }
    }

    #[test]
    fn malformed_opus_is_rejected_without_panicking() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);

        let truncated = std::env::temp_dir().join(format!("resona_opus_trunc_{unique}.opus"));
        write_raw_ogg_opus_head(&truncated, b"OpusHead\x01\x02".to_vec());
        let res = RodioBackend::decode_for_test(&truncated, Arc::new(Mutex::new(None)));
        let _ = fs::remove_file(&truncated);
        assert!(matches!(res, Err(AudioEngineError::Decode { .. })));

        let bad_ver = std::env::temp_dir().join(format!("resona_opus_ver_{unique}.opus"));
        let mut ver_head = b"OpusHead".to_vec();
        ver_head.extend_from_slice(&[0x10, 2, 0, 0, 0x80, 0xbb, 0, 0, 0, 0, 0]);
        write_raw_ogg_opus_head(&bad_ver, ver_head);
        let res = RodioBackend::decode_for_test(&bad_ver, Arc::new(Mutex::new(None)));
        let _ = fs::remove_file(&bad_ver);
        assert!(matches!(res, Err(AudioEngineError::Decode { .. })));

        let zero_ch = std::env::temp_dir().join(format!("resona_opus_ch0_{unique}.opus"));
        let mut ch0_head = b"OpusHead".to_vec();
        ch0_head.extend_from_slice(&[1, 0, 0, 0, 0x80, 0xbb, 0, 0, 0, 0, 0]);
        write_raw_ogg_opus_head(&zero_ch, ch0_head);
        let res = RodioBackend::decode_for_test(&zero_ch, Arc::new(Mutex::new(None)));
        let _ = fs::remove_file(&zero_ch);
        assert!(matches!(res, Err(AudioEngineError::Decode { .. })));

        let garbage = std::env::temp_dir().join(format!("resona_opus_garbage_{unique}.opus"));
        fs::write(&garbage, b"not an ogg opus file").expect("write garbage opus");
        let res = RodioBackend::decode_for_test(&garbage, Arc::new(Mutex::new(None)));
        let _ = fs::remove_file(&garbage);
        assert!(matches!(res, Err(AudioEngineError::Decode { .. })));
    }

    #[test]
    fn stream_error_tracker_ignores_transient_errors_and_flags_fatal_or_bursts() {
        use crate::backend::{StreamErrorAction, StreamErrorTracker};
        use rodio::CpalErrorKind;

        let t0 = Instant::now();

        let mut tracker = StreamErrorTracker::default();
        assert_eq!(
            tracker.on_error(CpalErrorKind::Xrun, t0),
            StreamErrorAction::LogWarn
        );
        assert_eq!(
            tracker.on_error(CpalErrorKind::Xrun, t0 + Duration::from_millis(100)),
            StreamErrorAction::Ignore
        );
        assert_eq!(
            tracker.on_error(CpalErrorKind::Xrun, t0 + Duration::from_millis(600)),
            StreamErrorAction::LogWarn
        );

        assert_eq!(
            tracker.on_error(CpalErrorKind::DeviceChanged, t0),
            StreamErrorAction::LogInfo
        );
        assert_eq!(
            tracker.on_error(
                CpalErrorKind::DeviceChanged,
                t0 + Duration::from_millis(100)
            ),
            StreamErrorAction::Ignore
        );
        assert_eq!(
            tracker.on_error(
                CpalErrorKind::DeviceChanged,
                t0 + Duration::from_millis(600)
            ),
            StreamErrorAction::LogInfo
        );

        assert_eq!(
            tracker.on_error(CpalErrorKind::RealtimeDenied, t0),
            StreamErrorAction::LogDebug
        );
        assert_eq!(
            tracker.on_error(CpalErrorKind::RealtimeDenied, t0 + Duration::from_secs(5)),
            StreamErrorAction::Ignore
        );

        // Cada error fatal dispara una única vez y activa el latch silencioso.
        for fatal in [
            CpalErrorKind::DeviceNotAvailable,
            CpalErrorKind::StreamInvalidated,
            CpalErrorKind::HostUnavailable,
            CpalErrorKind::PermissionDenied,
        ] {
            let mut f = StreamErrorTracker::default();
            assert_eq!(f.on_error(fatal, t0), StreamErrorAction::MarkOutputLost);
            assert_eq!(
                f.on_error(fatal, t0 + Duration::from_secs(10)),
                StreamErrorAction::Ignore
            );
            assert_eq!(
                f.on_error(CpalErrorKind::BackendError, t0 + Duration::from_secs(10)),
                StreamErrorAction::Ignore
            );
        }

        // Errores espaciados >= 1.1 s reinician la ventana sin marcar pérdida.
        let mut spaced = StreamErrorTracker::default();
        for i in 0..40u64 {
            let action = spaced.on_error(
                CpalErrorKind::BackendError,
                t0 + Duration::from_millis(i * 1_100),
            );
            assert_eq!(action, StreamErrorAction::LogWarn);
        }

        // Ráfaga de 31 no marca pérdida; el 32 dentro de < 1 s sí dispara MarkOutputLost.
        let mut burst = StreamErrorTracker::default();
        for i in 0..31u64 {
            let action = burst.on_error(
                CpalErrorKind::BackendError,
                t0 + Duration::from_millis(i * 10),
            );
            assert_ne!(action, StreamErrorAction::MarkOutputLost);
        }
        assert_eq!(
            burst.on_error(CpalErrorKind::BackendError, t0 + Duration::from_millis(400)),
            StreamErrorAction::MarkOutputLost
        );
        assert_eq!(
            burst.on_error(CpalErrorKind::BackendError, t0 + Duration::from_millis(410)),
            StreamErrorAction::Ignore
        );
    }

    #[test]
    fn shutdown_closes_event_channel_even_while_engine_handle_is_alive() {
        let (engine, event_rx) =
            RodioAudioEngine::spawn_headless().expect("spawn headless audio engine");
        engine.shutdown();

        let deadline = Instant::now() + Duration::from_secs(2);
        let mut disconnected = false;
        while Instant::now() < deadline {
            match event_rx.recv_timeout(Duration::from_millis(200)) {
                Err(RecvTimeoutError::Disconnected) => {
                    disconnected = true;
                    break;
                }
                Ok(_) => continue,
                Err(RecvTimeoutError::Timeout) => continue,
            }
        }
        assert!(
            disconnected,
            "event_rx must disconnect after shutdown even while engine handle stays alive"
        );
        drop(engine);
    }
}
