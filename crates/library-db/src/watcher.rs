use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, tick, unbounded};
use notify::event::{ModifyKind, RenameMode};
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use tracing::{debug, info, warn};
use walkdir::WalkDir;

use crate::LibraryError;
use crate::artwork::ArtworkCache;
use crate::paths::LibraryPaths;
use crate::scanner::{file_stamp, is_supported_audio, scan_single_file};
use crate::store::{
    FileStamp, LibraryStore, folder_prefix, match_unique_renames, normalize_for_prefix,
};

/// Ventana de debounce antes de aplicar cambios detectados en disco.
pub const WATCH_DEBOUNCE: Duration = Duration::from_millis(800);

/// Espera máxima desde el primer evento pendiente para evitar inanición ante escrituras continuas.
pub const WATCH_MAX_WAIT: Duration = Duration::from_secs(5);

const DEBOUNCE_TICK: Duration = Duration::from_millis(150);
const RETRY_UNAVAILABLE_INTERVAL: Duration = Duration::from_secs(30);

type WatchedState = Arc<(Mutex<HashSet<PathBuf>>, Condvar)>;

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
    watched_state: WatchedState,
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
        let watched_state: WatchedState = Arc::new((Mutex::new(HashSet::new()), Condvar::new()));
        let worker_watched = Arc::clone(&watched_state);

        let handle = thread::Builder::new()
            .name("resona-fs-watcher".into())
            .spawn(move || {
                run_watcher_loop(
                    paths,
                    initial_folders,
                    cmd_rx,
                    event_tx,
                    ready_tx,
                    worker_watched,
                )
            })?;

        match ready_rx.recv() {
            Ok(Ok(())) => Ok((
                Self {
                    cmd_tx,
                    watched_state,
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

    /// Espera hasta que `folder` quede activamente vigilada o venza `timeout`.
    pub fn wait_until_watching(&self, folder: &Path, timeout: Duration) -> bool {
        let (lock, cvar) = &*self.watched_state;
        let deadline = Instant::now() + timeout;
        let Ok(mut guard) = lock.lock() else {
            return false;
        };
        while !guard.contains(folder) {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            if remaining.is_zero() {
                return false;
            }
            let Ok((next_guard, wait_res)) = cvar.wait_timeout(guard, remaining) else {
                return false;
            };
            guard = next_guard;
            if wait_res.timed_out() && !guard.contains(folder) {
                return false;
            }
        }
        true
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

fn is_relevant_fs_path(path: &Path) -> bool {
    // Conservar rutas inexistentes para detectar eliminaciones y renombrados de subcarpetas (Fallo 7).
    if !path.exists() {
        return true;
    }
    path.is_dir() || is_supported_audio(path)
}

fn record_fs_event(
    event: Event,
    pending: &mut HashSet<PathBuf>,
    pending_renames: &mut Vec<(PathBuf, PathBuf)>,
    last_rename_from: &mut Option<PathBuf>,
) -> bool {
    let mut relevant = false;
    if let EventKind::Modify(ModifyKind::Name(mode)) = event.kind {
        match mode {
            RenameMode::Both if event.paths.len() >= 2 => {
                if is_relevant_fs_path(&event.paths[0]) || is_relevant_fs_path(&event.paths[1]) {
                    pending_renames.push((event.paths[0].clone(), event.paths[1].clone()));
                    relevant = true;
                }
            }
            RenameMode::From if event.paths.len() == 1 => {
                if is_relevant_fs_path(&event.paths[0]) {
                    *last_rename_from = Some(event.paths[0].clone());
                    relevant = true;
                }
            }
            RenameMode::To if event.paths.len() == 1 => {
                if let Some(from) = last_rename_from.take() {
                    pending_renames.push((from, event.paths[0].clone()));
                    relevant = true;
                } else if is_relevant_fs_path(&event.paths[0]) {
                    relevant = true;
                }
            }
            _ => {}
        }
    }
    for p in event.paths {
        if is_relevant_fs_path(&p) {
            pending.insert(p);
            relevant = true;
        }
    }
    relevant
}

fn is_under_accessible_root(path: &Path, watched_roots: &[PathBuf]) -> bool {
    let normalized = normalize_for_prefix(path);
    watched_roots.iter().any(|root| {
        let root_prefix = folder_prefix(root);
        normalized.starts_with(&root_prefix) && std::fs::read_dir(root).is_ok()
    })
}

fn process_pending_paths(
    paths: &LibraryPaths,
    watched_roots: &[PathBuf],
    pending: &HashSet<PathBuf>,
    pending_renames: &[(PathBuf, PathBuf)],
) -> Result<(usize, usize), LibraryError> {
    let mut store = LibraryStore::open(&paths.db_path)?;
    let artwork_cache = ArtworkCache::new(paths.artwork_dir.clone())?;
    let mut existing = store.file_index_map()?;

    let mut renames: Vec<(String, String)> = Vec::new();
    let mut claimed_old: HashSet<String> = HashSet::new();
    let mut claimed_new: HashSet<String> = HashSet::new();

    for (from, to) in pending_renames {
        let from_str = from.to_string_lossy().into_owned();
        let to_str = to.to_string_lossy().into_owned();
        if from_str == to_str {
            continue;
        }
        if !from.exists() && to.is_dir() && is_under_accessible_root(from, watched_roots) {
            let from_prefix = folder_prefix(from);
            let old_keys: Vec<String> = existing
                .keys()
                .filter(|k| {
                    !claimed_old.contains(*k)
                        && normalize_for_prefix(Path::new(k)).starts_with(&from_prefix)
                })
                .cloned()
                .collect();
            for old_key in old_keys {
                let Ok(rel) = Path::new(&old_key).strip_prefix(from) else {
                    continue;
                };
                let new_path = to.join(rel);
                let new_str = new_path.to_string_lossy().into_owned();
                if claimed_new.contains(&new_str)
                    || existing.contains_key(&new_str)
                    || !new_path.is_file()
                {
                    continue;
                }
                renames.push((old_key.clone(), new_str.clone()));
                claimed_old.insert(old_key.clone());
                claimed_new.insert(new_str.clone());
                if let Some(stamp) = existing.remove(&old_key) {
                    existing.insert(new_str, stamp);
                }
            }
            continue;
        }
        if claimed_old.contains(&from_str) || claimed_new.contains(&to_str) {
            continue;
        }
        if existing.contains_key(&from_str)
            && !existing.contains_key(&to_str)
            && to.is_file()
            && is_supported_audio(to)
        {
            renames.push((from_str.clone(), to_str.clone()));
            claimed_old.insert(from_str.clone());
            claimed_new.insert(to_str.clone());
            if let Some(stamp) = existing.remove(&from_str) {
                existing.insert(to_str, stamp);
            }
        }
    }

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
        } else if path.exists() {
            if is_supported_audio(path) {
                expanded_files.insert(path.clone());
            }
        } else {
            if is_supported_audio(path) {
                expanded_files.insert(path.clone());
            }
            if is_under_accessible_root(path, watched_roots) {
                let dir_prefix = folder_prefix(path);
                for key in existing.keys() {
                    if normalize_for_prefix(Path::new(key)).starts_with(&dir_prefix) {
                        expanded_files.insert(PathBuf::from(key));
                    }
                }
            }
        }
    }

    let mut missing_existing: Vec<(String, FileStamp)> = Vec::new();
    let mut added_candidates: Vec<(PathBuf, String, FileStamp)> = Vec::new();
    let mut modified_existing: Vec<(PathBuf, String, FileStamp)> = Vec::new();

    for path in expanded_files {
        let path_str = path.to_string_lossy().into_owned();
        if path.exists() {
            if claimed_new.contains(&path_str) {
                continue;
            }
            let (file_size, modified_at) = match file_stamp(&path) {
                Ok(stamp) => stamp,
                Err(err) => {
                    warn!(path = %path.display(), %err, "No se pudo leer stat tras evento FS");
                    continue;
                }
            };
            let stamp = FileStamp {
                file_size,
                modified_at,
            };

            if let Some(known) = existing.get(&path_str) {
                if known.file_size == file_size && known.modified_at == modified_at {
                    continue;
                }
                modified_existing.push((path, path_str, stamp));
            } else {
                added_candidates.push((path, path_str, stamp));
            }
        } else if !claimed_old.contains(&path_str)
            && let Some(stamp) = existing.get(&path_str)
        {
            missing_existing.push((path_str, stamp.clone()));
        }
    }

    let added_stamps: Vec<(String, FileStamp)> = added_candidates
        .iter()
        .map(|(_, path_str, stamp)| (path_str.clone(), stamp.clone()))
        .collect();
    let inferred_renames = match_unique_renames(&missing_existing, &added_stamps);
    let mut matched_old: HashSet<String> = HashSet::new();
    let mut matched_new: HashSet<String> = HashSet::new();
    for (old_path, new_path) in inferred_renames {
        matched_old.insert(old_path.clone());
        matched_new.insert(new_path.clone());
        renames.push((old_path, new_path));
    }

    for (path, path_str, _) in modified_existing.into_iter().chain(added_candidates) {
        if matched_new.contains(&path_str) {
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
    }

    for (path_str, _) in missing_existing {
        if !matched_old.contains(&path_str) {
            to_delete.push(path_str);
        }
    }

    let renamed = store.rename_track_paths(&renames)?;
    let indexed = store.upsert_batch(&to_upsert)?;
    let removed = store.delete_tracks_by_paths(&to_delete)?;
    Ok((indexed + renamed, removed))
}

fn prune_pending_for_folder(
    folder: &Path,
    pending: &mut HashSet<PathBuf>,
    pending_renames: &mut Vec<(PathBuf, PathBuf)>,
    last_rename_from: &mut Option<PathBuf>,
    first_event_at: &mut Option<Instant>,
    last_event_at: &mut Option<Instant>,
) {
    let exact = normalize_for_prefix(folder);
    let prefix = folder_prefix(folder);
    let is_inside = |p: &Path| {
        let norm = normalize_for_prefix(p);
        norm == exact || norm.starts_with(&prefix)
    };
    pending.retain(|p| !is_inside(p));
    pending_renames.retain(|(from, to)| !is_inside(from) && !is_inside(to));
    if last_rename_from.as_deref().is_some_and(is_inside) {
        *last_rename_from = None;
    }
    if pending.is_empty() {
        *first_event_at = None;
        *last_event_at = None;
    }
}

fn launch_folder_probe(
    folder: PathBuf,
    in_flight: &mut HashSet<PathBuf>,
    probe_tx: &Sender<(PathBuf, bool)>,
) {
    if !in_flight.insert(folder.clone()) {
        return;
    }
    let tx = probe_tx.clone();
    if let Err(err) = thread::Builder::new()
        .name("resona-fs-probe".into())
        .spawn(move || {
            let reachable = std::fs::read_dir(&folder).is_ok();
            let _ = tx.send((folder, reachable));
        })
    {
        warn!(%err, "No se pudo lanzar hilo de verificación de carpeta");
    }
}

fn mark_watched(watched_state: &WatchedState, folder: &Path, active: bool) {
    let (lock, cvar) = &**watched_state;
    if let Ok(mut guard) = lock.lock() {
        if active {
            guard.insert(folder.to_path_buf());
        } else {
            guard.remove(folder);
        }
        cvar.notify_all();
    }
}

fn handle_probe_result(
    watcher: &mut RecommendedWatcher,
    desired: &HashSet<PathBuf>,
    watched: &mut HashSet<PathBuf>,
    in_flight: &mut HashSet<PathBuf>,
    watched_state: &WatchedState,
    folder: PathBuf,
    reachable: bool,
) {
    in_flight.remove(&folder);
    if !reachable {
        debug!(folder = %folder.display(), "Carpeta no disponible por ahora; se reintentará");
        return;
    }
    if !desired.contains(&folder) || watched.contains(&folder) {
        return;
    }
    match watcher.watch(&folder, RecursiveMode::Recursive) {
        Ok(()) => {
            watched.insert(folder.clone());
            mark_watched(watched_state, &folder, true);
            debug!(folder = %folder.display(), "Carpeta añadida al vigilante en tiempo real");
        }
        Err(err) => {
            warn!(folder = %folder.display(), %err, "No se pudo vigilar carpeta");
        }
    }
}

fn run_watcher_loop(
    paths: LibraryPaths,
    initial_folders: Vec<PathBuf>,
    cmd_rx: Receiver<WatcherCommand>,
    event_tx: Sender<WatchEvent>,
    ready_tx: Sender<Result<(), String>>,
    watched_state: WatchedState,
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

    // Confirmar arranque antes de tocar carpetas para no bloquear el inicio en rutas de red caídas.
    let _ = ready_tx.send(Ok(()));
    info!("Hilo vigilante 'resona-fs-watcher' iniciado");

    let (probe_tx, probe_rx) = unbounded::<(PathBuf, bool)>();
    let retry_tick = tick(RETRY_UNAVAILABLE_INTERVAL);

    let mut desired: HashSet<PathBuf> = HashSet::new();
    let mut watched: HashSet<PathBuf> = HashSet::new();
    let mut in_flight: HashSet<PathBuf> = HashSet::new();

    for folder in initial_folders {
        desired.insert(folder.clone());
        launch_folder_probe(folder, &mut in_flight, &probe_tx);
    }

    let mut pending: HashSet<PathBuf> = HashSet::new();
    let mut pending_renames: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut last_rename_from: Option<PathBuf> = None;
    let mut first_event_at: Option<Instant> = None;
    let mut last_event_at: Option<Instant> = None;

    loop {
        if let Some(last_at) = last_event_at {
            // Esperar cambios adicionales o expirar la ventana de debounce / espera máxima.
            let mut should_flush = false;
            match fs_rx.recv_timeout(DEBOUNCE_TICK) {
                Ok(Ok(event)) => {
                    if record_fs_event(
                        event,
                        &mut pending,
                        &mut pending_renames,
                        &mut last_rename_from,
                    ) {
                        let now = Instant::now();
                        first_event_at.get_or_insert(now);
                        last_event_at = Some(now);
                    }
                    if first_event_at.is_some_and(|first| first.elapsed() >= WATCH_MAX_WAIT) {
                        should_flush = true;
                    }
                }
                Ok(Err(err)) => {
                    warn!(%err, "Error del vigilante de sistema de archivos");
                }
                Err(RecvTimeoutError::Timeout) => {
                    if last_at.elapsed() >= WATCH_DEBOUNCE
                        || first_event_at.is_some_and(|first| first.elapsed() >= WATCH_MAX_WAIT)
                    {
                        should_flush = true;
                    }
                }
                Err(RecvTimeoutError::Disconnected) => break,
            }

            if should_flush && !pending.is_empty() {
                let batch = std::mem::take(&mut pending);
                let renames_batch = std::mem::take(&mut pending_renames);
                last_rename_from = None;
                first_event_at = None;
                last_event_at = None;
                let roots_snapshot: Vec<PathBuf> = watched.iter().cloned().collect();
                match process_pending_paths(&paths, &roots_snapshot, &batch, &renames_batch) {
                    Ok((indexed, removed)) if indexed > 0 || removed > 0 => {
                        debug!(indexed, removed, "Biblioteca actualizada automáticamente");
                        let _ = event_tx.send(WatchEvent::LibraryUpdated { indexed, removed });
                    }
                    Ok(_) => {}
                    Err(err) => {
                        warn!(%err, "Error procesando cambios detectados");
                        let _ = event_tx.send(WatchEvent::Error(err.to_string()));
                    }
                }
            }

            while let Ok((folder, reachable)) = probe_rx.try_recv() {
                handle_probe_result(
                    &mut watcher,
                    &desired,
                    &mut watched,
                    &mut in_flight,
                    &watched_state,
                    folder,
                    reachable,
                );
            }

            if retry_tick.try_recv().is_ok() {
                for folder in &desired {
                    if !watched.contains(folder) {
                        launch_folder_probe(folder.clone(), &mut in_flight, &probe_tx);
                    }
                }
            }

            // Procesar comandos pendientes sin bloquear.
            while let Ok(cmd) = cmd_rx.try_recv() {
                match cmd {
                    WatcherCommand::Watch(folder) => {
                        desired.insert(folder.clone());
                        if !watched.contains(&folder) {
                            launch_folder_probe(folder, &mut in_flight, &probe_tx);
                        }
                    }
                    WatcherCommand::Unwatch(folder) => {
                        desired.remove(&folder);
                        watched.remove(&folder);
                        prune_pending_for_folder(
                            &folder,
                            &mut pending,
                            &mut pending_renames,
                            &mut last_rename_from,
                            &mut first_event_at,
                            &mut last_event_at,
                        );
                        mark_watched(&watched_state, &folder, false);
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
                        desired.insert(folder.clone());
                        if !watched.contains(&folder) {
                            launch_folder_probe(folder, &mut in_flight, &probe_tx);
                        }
                    }
                    Ok(WatcherCommand::Unwatch(folder)) => {
                        desired.remove(&folder);
                        watched.remove(&folder);
                        prune_pending_for_folder(
                            &folder,
                            &mut pending,
                            &mut pending_renames,
                            &mut last_rename_from,
                            &mut first_event_at,
                            &mut last_event_at,
                        );
                        mark_watched(&watched_state, &folder, false);
                        let _ = watcher.unwatch(&folder);
                    }
                    Ok(WatcherCommand::Shutdown) | Err(_) => break,
                },
                recv(probe_rx) -> msg => {
                    if let Ok((folder, reachable)) = msg {
                        handle_probe_result(
                            &mut watcher,
                            &desired,
                            &mut watched,
                            &mut in_flight,
                            &watched_state,
                            folder,
                            reachable,
                        );
                    }
                },
                recv(retry_tick) -> _ => {
                    for folder in &desired {
                        if !watched.contains(folder) {
                            launch_folder_probe(folder.clone(), &mut in_flight, &probe_tx);
                        }
                    }
                },
                recv(fs_rx) -> msg => match msg {
                    Ok(Ok(event)) => {
                        if record_fs_event(
                            event,
                            &mut pending,
                            &mut pending_renames,
                            &mut last_rename_from,
                        ) && !pending.is_empty()
                        {
                            let now = Instant::now();
                            first_event_at = Some(now);
                            last_event_at = Some(now);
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
