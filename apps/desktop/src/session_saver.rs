use std::path::PathBuf;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, unbounded};
use resona_core::SessionState;
use resona_library_db::LibraryStore;
use tracing::{debug, warn};

/// Ventana de agrupación para evitar escribir en SQLite en cada movimiento del volumen.
pub const SESSION_SAVE_DEBOUNCE: Duration = Duration::from_millis(500);

const SHUTDOWN_RETRY_BUDGET: Duration = Duration::from_secs(6);
const SHUTDOWN_RETRY_STEP: Duration = Duration::from_millis(100);

enum SessionMsg {
    Save(SessionState),
    FlushAndShutdown,
}

/// Escritor asíncrono en segundo plano para `SessionState`, con debounce y flush garantizado al cerrar.
pub struct SessionSaver {
    tx: Option<Sender<SessionMsg>>,
    worker: Option<JoinHandle<()>>,
}

impl SessionSaver {
    pub fn spawn(db_path: PathBuf) -> std::io::Result<Self> {
        Self::spawn_with_debounce(db_path, SESSION_SAVE_DEBOUNCE)
    }

    pub fn spawn_with_debounce(db_path: PathBuf, debounce: Duration) -> std::io::Result<Self> {
        let (tx, rx) = unbounded::<SessionMsg>();
        let worker = thread::Builder::new()
            .name("resona-session-saver".into())
            .spawn(move || run_saver_loop(db_path, rx, debounce))?;
        Ok(Self {
            tx: Some(tx),
            worker: Some(worker),
        })
    }

    /// Programa un guardado de sesión sin bloquear el hilo de la interfaz.
    pub fn schedule(&self, state: SessionState) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(SessionMsg::Save(state));
        }
    }

    /// Fuerza la escritura del último estado pendiente y espera al cierre del hilo.
    pub fn flush_and_shutdown(&mut self) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(SessionMsg::FlushAndShutdown);
        }
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for SessionSaver {
    fn drop(&mut self) {
        self.flush_and_shutdown();
    }
}

fn try_save_final(store: &mut LibraryStore, state: &SessionState) {
    let deadline = Instant::now() + SHUTDOWN_RETRY_BUDGET;
    loop {
        match store.save_session_state(state) {
            Ok(()) => return,
            Err(err) if err.is_busy_or_locked() && Instant::now() < deadline => {
                thread::sleep(SHUTDOWN_RETRY_STEP);
            }
            Err(err) => {
                warn!(%err, "No se pudo guardar el estado de sesión final");
                return;
            }
        }
    }
}

fn run_saver_loop(db_path: PathBuf, rx: Receiver<SessionMsg>, debounce: Duration) {
    let mut store = match LibraryStore::open(&db_path) {
        Ok(store) => store,
        Err(err) => {
            warn!(%err, "No se pudo abrir conexión de guardado de sesión");
            return;
        }
    };

    let mut pending: Option<SessionState> = None;
    let mut deadline: Option<Instant> = None;

    loop {
        if let (Some(target), Some(_)) = (deadline, pending.as_ref()) {
            let remaining = target.saturating_duration_since(Instant::now());
            match rx.recv_timeout(remaining) {
                Ok(SessionMsg::Save(state)) => {
                    pending = Some(state);
                    deadline = Some(Instant::now() + debounce);
                }
                Ok(SessionMsg::FlushAndShutdown) | Err(RecvTimeoutError::Disconnected) => {
                    if let Some(state) = pending.take() {
                        try_save_final(&mut store, &state);
                    }
                    break;
                }
                Err(RecvTimeoutError::Timeout) => {
                    if let Some(state) = pending.take() {
                        match store.save_session_state(&state) {
                            Ok(()) => {
                                deadline = None;
                            }
                            Err(err) if err.is_busy_or_locked() => {
                                debug!(%err, "Base ocupada guardando sesión; reintentando");
                                pending = Some(state);
                                deadline = Some(Instant::now() + debounce);
                            }
                            Err(err) => {
                                warn!(%err, "No se pudo guardar el estado de sesión");
                                deadline = None;
                            }
                        }
                    } else {
                        deadline = None;
                    }
                }
            }
        } else {
            match rx.recv() {
                Ok(SessionMsg::Save(state)) => {
                    pending = Some(state);
                    deadline = Some(Instant::now() + debounce);
                }
                Ok(SessionMsg::FlushAndShutdown) | Err(_) => {
                    if let Some(state) = pending.take() {
                        try_save_final(&mut store, &state);
                    }
                    break;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;

    #[test]
    fn session_saver_debounces_and_persists_final_volume_without_blocking() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("resona_session_saver_{nanos}"));
        fs::create_dir_all(&dir).expect("create temp dir");
        let db_path = dir.join("library.db");
        {
            let _ = LibraryStore::open(&db_path).expect("init db");
        }

        let mut saver =
            SessionSaver::spawn_with_debounce(db_path.clone(), Duration::from_millis(60))
                .expect("spawn saver");

        let start = Instant::now();
        for i in 0..25 {
            saver.schedule(SessionState {
                volume: (i as f32) / 100.0,
                ..SessionState::default()
            });
        }
        saver.schedule(SessionState {
            volume: 0.73,
            ..SessionState::default()
        });
        assert!(
            start.elapsed() < Duration::from_millis(50),
            "schedule must be non-blocking"
        );

        saver.flush_and_shutdown();
        let store = LibraryStore::open(&db_path).expect("reopen db");
        let loaded = store.load_session_state().expect("load session");
        assert!(
            (loaded.volume - 0.73).abs() < 0.001,
            "expected final volume 0.73, got {}",
            loaded.volume
        );

        let _ = fs::remove_dir_all(dir);
    }
}
