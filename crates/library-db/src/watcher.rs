use std::collections::HashSet;
use std::path::PathBuf;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, unbounded};
use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};
use tracing::{debug, info, warn};
use walkdir::WalkDir;

use crate::LibraryError;
use crate::artwork::ArtworkCache;
use crate::paths::LibraryPaths;
use crate::scanner::{file_stamp, is_supported_audio, scan_single_file};
use crate::store::LibraryStore;

/// Ventana de debounce antes de aplicar cambios detectados en disco.
pub const WATCH_DEBOUNCE: Duration = Duration::from_millis(800);

const DEBOUNCE_TICK: Duration = Duration::from_millis(150);

/// Eventos emitidos por el vigilante de carpetas en tiempo real.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatchEvent {
    LibraryUpdated { indexed: usize, removed: usize },
    Error(String),
}

enum WatcherCommand {
    Watch(PathBuf),
    Unwatch(PathBuf),
    Shutdown,
}

/// Vigilante de carpetas en segundo plano con `notify` y debounce.
///
/// Detecta archivos añadidos, renombrados o eliminados sin reescanear toda la biblioteca.
pub struct LibraryWatcher {
    cmd_tx: Sender<WatcherCommand>,
    worker: Option<JoinHandle<()>>,
}

impl LibraryWatcher {
    pub fn spawn(
        paths: LibraryPaths,
        initial_folders: Vec<PathBuf>,
    ) -> Result<(Self, Receiver<WatchEvent>), LibraryError> {
        let (cmd_tx, cmd_rx) = unbounded::<WatcherCommand>();
        let (event_tx, event_rx) = unbounded::<WatchEvent>();
        let (ready_tx, ready_rx) = crossbeam_channel::bounded::<Result<(), String>>(1);

        let handle = thread::Builder::new()
            .name("resona-fs-watcher".into())
            .spawn(move || run_watcher_loop(paths, initial_folders, cmd_rx, event_tx, ready_tx))?;

        match ready_rx.recv() {
            Ok(Ok(())) => Ok((
                Self {
                    cmd_tx,
                    worker: Some(handle),
                },
                event_rx,
            )),
            Ok(Err(msg)) => {
                let _ = handle.join();
                Err(LibraryError::Storage(msg))
            }
            Err(_) => {
                let _ = handle.join();
                Err(LibraryError::Storage(
                    "El hilo vigilante terminó antes de inicializarse".into(),
                ))
            }
        }
    }

    pub fn watch_folder(&self, folder: PathBuf) {
        let _ = self.cmd_tx.send(WatcherCommand::Watch(folder));
    }

    pub fn unwatch_folder(&self, folder: PathBuf) {
        let _ = self.cmd_tx.send(WatcherCommand::Unwatch(folder));
    }

    pub fn shutdown(&mut self) {
        let _ = self.cmd_tx.send(WatcherCommand::Shutdown);
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for LibraryWatcher {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn process_pending_paths(
    paths: &LibraryPaths,
    pending: &HashSet<PathBuf>,
) -> Result<(usize, usize), LibraryError> {
    let mut store = LibraryStore::open(&paths.db_path)?;
    let artwork_cache = ArtworkCache::new(paths.artwork_dir.clone())?;
    let existing = store.file_index_map()?;

    let mut to_upsert = Vec::new();
    let mut to_delete = Vec::new();
    let mut expanded_files = HashSet::new();

    for path in pending {
        if path.is_dir() {
            for entry in WalkDir::new(path).follow_links(false).into_iter().flatten() {
                if entry.file_type().is_file() && is_supported_audio(entry.path()) {
                    expanded_files.insert(entry.path().to_path_buf());
                }
            }
        } else if is_supported_audio(path) {
            expanded_files.insert(path.clone());
        }
    }

    for path in expanded_files {
        let path_str = path.to_string_lossy().into_owned();
        if path.exists() {
            let (file_size, modified_at) = match file_stamp(&path) {
                Ok(stamp) => stamp,
                Err(err) => {
                    warn!(path = %path.display(), %err, "No se pudo leer stat tras evento FS");
                    continue;
                }
            };

            if let Some(known) = existing.get(&path_str)
                && known.file_size == file_size
                && known.modified_at == modified_at
            {
                continue;
            }

            match scan_single_file(&path, &artwork_cache) {
                Ok((record, _, _)) => {
                    to_upsert.push(record);
                }
                Err(err) => {
                    warn!(path = %path.display(), %err, "Archivo añadido/modificado no legible aún; se omite");
                }
            }
        } else if existing.contains_key(&path_str) {
            to_delete.push(path_str);
        }
    }

    let indexed = store.upsert_batch(&to_upsert)?;
    let removed = store.delete_tracks_by_paths(&to_delete)?;
    Ok((indexed, removed))
}

fn run_watcher_loop(
    paths: LibraryPaths,
    initial_folders: Vec<PathBuf>,
    cmd_rx: Receiver<WatcherCommand>,
    event_tx: Sender<WatchEvent>,
    ready_tx: Sender<Result<(), String>>,
) {
    let (fs_tx, fs_rx) = unbounded::<notify::Result<Event>>();
    let mut watcher: RecommendedWatcher = match notify::recommended_watcher(move |res| {
        let _ = fs_tx.send(res);
    }) {
        Ok(w) => w,
        Err(err) => {
            let msg = format!("No se pudo inicializar el vigilante de carpetas: {err}");
            let _ = ready_tx.send(Err(msg.clone()));
            let _ = event_tx.send(WatchEvent::Error(msg));
            return;
        }
    };

    for folder in initial_folders {
        if folder.exists()
            && let Err(err) = watcher.watch(&folder, RecursiveMode::Recursive)
        {
            warn!(folder = %folder.display(), %err, "No se pudo vigilar carpeta inicial");
        }
    }

    let _ = ready_tx.send(Ok(()));
    info!("Hilo vigilante 'resona-fs-watcher' iniciado");
    let mut pending: HashSet<PathBuf> = HashSet::new();
    let mut last_event_at: Option<Instant> = None;

    loop {
        if let Some(last_at) = last_event_at {
            // Esperar cambios adicionales o expirar la ventana de debounce.
            match fs_rx.recv_timeout(DEBOUNCE_TICK) {
                Ok(Ok(event)) => {
                    for p in event.paths {
                        pending.insert(p);
                    }
                    last_event_at = Some(Instant::now());
                }
                Ok(Err(err)) => {
                    warn!(%err, "Error del vigilante de sistema de archivos");
                }
                Err(RecvTimeoutError::Timeout) => {
                    if last_at.elapsed() >= WATCH_DEBOUNCE {
                        let batch = std::mem::take(&mut pending);
                        last_event_at = None;
                        match process_pending_paths(&paths, &batch) {
                            Ok((indexed, removed)) if indexed > 0 || removed > 0 => {
                                debug!(indexed, removed, "Biblioteca actualizada automáticamente");
                                let _ =
                                    event_tx.send(WatchEvent::LibraryUpdated { indexed, removed });
                            }
                            Ok(_) => {}
                            Err(err) => {
                                warn!(%err, "Error procesando cambios detectados");
                                let _ = event_tx.send(WatchEvent::Error(err.to_string()));
                            }
                        }
                    }
                }
                Err(RecvTimeoutError::Disconnected) => break,
            }

            // Procesar comandos pendientes sin bloquear.
            while let Ok(cmd) = cmd_rx.try_recv() {
                match cmd {
                    WatcherCommand::Watch(folder) => {
                        if folder.exists()
                            && let Err(err) = watcher.watch(&folder, RecursiveMode::Recursive)
                        {
                            warn!(folder = %folder.display(), %err, "No se pudo vigilar carpeta");
                        }
                    }
                    WatcherCommand::Unwatch(folder) => {
                        let _ = watcher.unwatch(&folder);
                    }
                    WatcherCommand::Shutdown => {
                        info!("Hilo vigilante 'resona-fs-watcher' finalizado");
                        return;
                    }
                }
            }
        } else {
            // En reposo: bloqueo eficiente con 0% de CPU.
            crossbeam_channel::select! {
                recv(cmd_rx) -> msg => match msg {
                    Ok(WatcherCommand::Watch(folder)) => {
                        if folder.exists()
                            && let Err(err) = watcher.watch(&folder, RecursiveMode::Recursive)
                        {
                            warn!(folder = %folder.display(), %err, "No se pudo vigilar carpeta");
                        }
                    }
                    Ok(WatcherCommand::Unwatch(folder)) => {
                        let _ = watcher.unwatch(&folder);
                    }
                    Ok(WatcherCommand::Shutdown) | Err(_) => break,
                },
                recv(fs_rx) -> msg => match msg {
                    Ok(Ok(event)) => {
                        for p in event.paths {
                            pending.insert(p);
                        }
                        if !pending.is_empty() {
                            last_event_at = Some(Instant::now());
                        }
                    }
                    Ok(Err(err)) => {
                        warn!(%err, "Error del vigilante de sistema de archivos");
                    }
                    Err(_) => break,
                }
            }
        }
    }

    info!("Hilo vigilante 'resona-fs-watcher' finalizado");
}
