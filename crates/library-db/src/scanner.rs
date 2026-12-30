use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

use crossbeam_channel::{Receiver, unbounded};
use lofty::file::{AudioFile, TaggedFileExt};
use lofty::picture::PictureType;
use lofty::probe::Probe;
use lofty::tag::{Accessor, ItemKey};
use resona_core::Track;
use tracing::{debug, info, warn};
use walkdir::WalkDir;

use crate::LibraryError;
use crate::artwork::ArtworkCache;
use crate::paths::LibraryPaths;
use crate::store::{
    FileStamp, LibraryStore, ScannedTrack, folder_prefix, match_unique_renames,
    normalize_for_prefix,
};

/// Tamaño de transacción por lote al indexar carpetas grandes.
pub const SCAN_BATCH_SIZE: usize = 300;

const SUPPORTED_EXTENSIONS: &[&str] = &[
    "mp3", "flac", "ogg", "opus", "wav", "m4a", "aac", "aiff", "alac",
];

/// Estadísticas incrementales de un escaneo de carpeta.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScanProgress {
    pub discovered: usize,
    pub processed: usize,
    pub indexed: usize,
    pub skipped: usize,
    pub failed: usize,
    pub removed: usize,
}

/// Eventos emitidos por el escáner en segundo plano.
#[derive(Debug, Clone)]
pub enum ScanEvent {
    Progress(ScanProgress),
    Completed(ScanProgress),
    Cancelled(ScanProgress),
    Failed(String),
}

pub(crate) fn is_supported_audio(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| SUPPORTED_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str()))
        .unwrap_or(false)
}

fn non_blank(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

fn fallback_title(path: &Path) -> String {
    path.file_stem()
        .and_then(|s| s.to_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Sin título")
        .to_owned()
}

fn modified_timestamp(metadata: &std::fs::Metadata) -> i64 {
    metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|dur| dur.as_secs() as i64)
        .or_else(|| {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .ok()
                .map(|dur| dur.as_secs() as i64)
        })
        .unwrap_or(0)
}

fn extract_track(
    path: &Path,
    file_path: String,
    file_size: u64,
    modified_at: i64,
    artwork_cache: &ArtworkCache,
) -> Result<ScannedTrack, LibraryError> {
    let tagged = Probe::open(path)
        .map_err(|err| LibraryError::Metadata(err.to_string()))?
        .guess_file_type()
        .map_err(|err| LibraryError::Metadata(err.to_string()))?
        .read()
        .map_err(|err| LibraryError::Metadata(err.to_string()))?;

    let duration_ms = tagged.properties().duration().as_millis() as u64;
    let tag = tagged.primary_tag().or_else(|| tagged.first_tag());

    let title = tag
        .and_then(|t| t.title().as_deref().and_then(|s| non_blank(Some(s))))
        .unwrap_or_else(|| fallback_title(path));

    let artist = tag.and_then(|t| t.artist().as_deref().and_then(|s| non_blank(Some(s))));
    let album = tag.and_then(|t| t.album().as_deref().and_then(|s| non_blank(Some(s))));
    let album_artist = tag.and_then(|t| non_blank(t.get_string(ItemKey::AlbumArtist)));
    let track_number = tag.and_then(Accessor::track);

    let artwork_hash = tag
        .and_then(|t| {
            t.pictures()
                .iter()
                .find(|p| p.pic_type() == PictureType::CoverFront)
                .or_else(|| t.pictures().first())
        })
        .and_then(|pic| match artwork_cache.store_from_bytes(pic.data()) {
            Ok(hash) => Some(hash),
            Err(err) => {
                warn!(path = %path.display(), %err, "Carátula corrupta o no soportada; se omite");
                None
            }
        });

    Ok(ScannedTrack {
        file_path,
        file_size,
        modified_at,
        title,
        artist,
        album,
        album_artist,
        track_number,
        duration_ms,
        artwork_hash,
    })
}

/// Extrae metadatos y portada de un único archivo de audio y lo persiste en SQLite.
pub fn import_single_file(
    store: &mut LibraryStore,
    artwork_cache: &ArtworkCache,
    path: &Path,
) -> Result<Track, LibraryError> {
    let (record, _, _) = scan_single_file(path, artwork_cache)?;
    store.upsert_batch(&[record])?;
    store
        .find_track_by_path(path)?
        .ok_or_else(|| LibraryError::Storage("Pista no encontrada tras importarla".into()))
}

/// Extrae los metadatos de un único archivo de audio para actualizaciones incrementales del watcher.
pub(crate) fn scan_single_file(
    path: &Path,
    artwork_cache: &ArtworkCache,
) -> Result<(ScannedTrack, u64, i64), LibraryError> {
    let metadata = std::fs::metadata(path)?;
    let file_size = metadata.len();
    let modified_at = modified_timestamp(&metadata);
    let file_path = path.to_string_lossy().into_owned();
    let record = extract_track(path, file_path, file_size, modified_at, artwork_cache)?;
    Ok((record, file_size, modified_at))
}

pub(crate) fn file_stamp(path: &Path) -> Result<(u64, i64), LibraryError> {
    let metadata = std::fs::metadata(path)?;
    Ok((metadata.len(), modified_timestamp(&metadata)))
}

/// Escanea una carpeta de forma incremental y guarda metadatos en lotes transaccionales.
pub fn scan_folder<F>(
    store: &mut LibraryStore,
    artwork_cache: &ArtworkCache,
    folder: &Path,
    on_progress: F,
) -> Result<ScanProgress, LibraryError>
where
    F: FnMut(ScanProgress),
{
    let cancel = AtomicBool::new(false);
    let (progress, _) =
        scan_folder_cancellable(store, artwork_cache, folder, &cancel, false, on_progress)?;
    Ok(progress)
}

/// Escanea una carpeta comprobando cancelación cooperativa y (opcionalmente) que la carpeta
/// siga registrada en `library_folders` dentro de cada transacción de lote.
/// Devuelve `(resumen, fue_cancelado)`.
pub fn scan_folder_cancellable<F>(
    store: &mut LibraryStore,
    artwork_cache: &ArtworkCache,
    folder: &Path,
    cancel: &AtomicBool,
    require_registered: bool,
    mut on_progress: F,
) -> Result<(ScanProgress, bool), LibraryError>
where
    F: FnMut(ScanProgress),
{
    if cancel.load(Ordering::Acquire) {
        return Ok((ScanProgress::default(), true));
    }
    if require_registered && !store.is_folder_registered(folder)? {
        return Ok((ScanProgress::default(), true));
    }

    std::fs::read_dir(folder)?;

    let mut existing = store.file_index_map()?;
    let mut progress = ScanProgress::default();
    let mut candidates = Vec::new();
    let mut failed_paths: Vec<PathBuf> = Vec::new();
    let mut has_unlocated_walk_error = false;

    for entry in WalkDir::new(folder).follow_links(false) {
        if cancel.load(Ordering::Acquire) {
            return Ok((progress, true));
        }
        let entry = match entry {
            Ok(entry) => entry,
            Err(err) => {
                warn!(%err, "No se pudo leer entrada durante el escaneo");
                if let Some(path) = err.path() {
                    failed_paths.push(path.to_path_buf());
                } else {
                    has_unlocated_walk_error = true;
                }
                continue;
            }
        };

        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        if !is_supported_audio(path) {
            continue;
        }
        candidates.push(path.to_path_buf());
    }

    progress.discovered = candidates.len();
    on_progress(progress.clone());

    let mut seen_paths = HashSet::with_capacity(candidates.len());
    for path in &candidates {
        seen_paths.insert(path.to_string_lossy().into_owned());
    }

    let root_prefix = folder_prefix(folder);
    let had_existing_in_folder = existing.keys().any(|p| {
        let path = Path::new(p);
        normalize_for_prefix(path).starts_with(&root_prefix) && is_supported_audio(path)
    });

    let safe_to_match_missing =
        !has_unlocated_walk_error && !(progress.discovered == 0 && had_existing_in_folder);
    if safe_to_match_missing {
        let protected: Vec<(String, String)> = failed_paths
            .iter()
            .map(|p| (normalize_for_prefix(p), folder_prefix(p)))
            .collect();
        let missing_in_folder: Vec<(String, FileStamp)> = existing
            .iter()
            .filter_map(|(path, stamp)| {
                let normalized = normalize_for_prefix(Path::new(path));
                let is_protected = protected
                    .iter()
                    .any(|(exact, prefix)| normalized == *exact || normalized.starts_with(prefix));
                if normalized.starts_with(&root_prefix)
                    && !seen_paths.contains(path)
                    && !is_protected
                {
                    Some((path.clone(), stamp.clone()))
                } else {
                    None
                }
            })
            .collect();

        let added_in_folder: Vec<(String, FileStamp)> = candidates
            .iter()
            .filter_map(|path| {
                let file_path = path.to_string_lossy().into_owned();
                if existing.contains_key(&file_path) {
                    return None;
                }
                let metadata = std::fs::metadata(path).ok()?;
                Some((
                    file_path,
                    FileStamp {
                        file_size: metadata.len(),
                        modified_at: modified_timestamp(&metadata),
                    },
                ))
            })
            .collect();

        let renames = match_unique_renames(&missing_in_folder, &added_in_folder);
        if !renames.is_empty() && (!require_registered || store.is_folder_registered(folder)?) {
            let renamed_count = store.rename_track_paths(&renames)?;
            progress.indexed += renamed_count;
            for (old_path, new_path) in renames {
                if let Some(stamp) = existing.remove(&old_path) {
                    existing.insert(new_path, stamp);
                }
            }
        }
    }

    let mut batch = Vec::with_capacity(SCAN_BATCH_SIZE);

    for path in candidates {
        if cancel.load(Ordering::Acquire) {
            return Ok((progress, true));
        }
        let file_path = path.to_string_lossy().into_owned();
        progress.processed += 1;

        let metadata = match std::fs::metadata(&path) {
            Ok(meta) => meta,
            Err(err) => {
                warn!(path = %path.display(), %err, "No se pudieron leer metadatos del sistema de archivos");
                progress.failed += 1;
                continue;
            }
        };

        let file_size = metadata.len();
        let modified_at = modified_timestamp(&metadata);

        if let Some(stamp) = existing.get(&file_path)
            && stamp.file_size == file_size
            && stamp.modified_at == modified_at
        {
            progress.skipped += 1;
            if progress.processed.is_multiple_of(100) {
                on_progress(progress.clone());
            }
            continue;
        }

        match extract_track(&path, file_path, file_size, modified_at, artwork_cache) {
            Ok(record) => {
                batch.push(record);
                progress.indexed += 1;
                if batch.len() >= SCAN_BATCH_SIZE {
                    if cancel.load(Ordering::Acquire) {
                        return Ok((progress, true));
                    }
                    if require_registered {
                        let (_, still_registered) =
                            store.upsert_batch_if_folder_registered(folder, &batch)?;
                        if !still_registered {
                            info!(
                                folder = %folder.display(),
                                "Escaneo cancelado: la carpeta fue quitada o vaciada"
                            );
                            return Ok((progress, true));
                        }
                    } else {
                        store.upsert_batch(&batch)?;
                    }
                    batch.clear();
                    on_progress(progress.clone());
                } else if progress.processed.is_multiple_of(25) {
                    on_progress(progress.clone());
                }
            }
            Err(err) => {
                warn!(path = %path.display(), %err, "Archivo de audio corrupto o ilegible; se omite");
                progress.failed += 1;
            }
        }
    }

    if cancel.load(Ordering::Acquire) {
        return Ok((progress, true));
    }

    if !batch.is_empty() {
        if require_registered {
            let (_, still_registered) = store.upsert_batch_if_folder_registered(folder, &batch)?;
            if !still_registered {
                info!(
                    folder = %folder.display(),
                    "Escaneo cancelado antes del lote final: la carpeta fue quitada o vaciada"
                );
                return Ok((progress, true));
            }
        } else {
            store.upsert_batch(&batch)?;
        }
        batch.clear();
    }

    if require_registered && !store.is_folder_registered(folder)? {
        return Ok((progress, true));
    }

    if has_unlocated_walk_error {
        warn!(
            folder = %folder.display(),
            "Se omitió la purga de pistas ausentes por errores de lectura sin ruta"
        );
        progress.removed = 0;
    } else if progress.discovered == 0 && had_existing_in_folder {
        warn!(
            folder = %folder.display(),
            "La carpeta raíz existe pero no contiene audio; no se purgan pistas existentes"
        );
        progress.removed = 0;
    } else {
        progress.removed =
            store.remove_missing_in_folder_excluding(folder, &seen_paths, &failed_paths)?;
    }
    on_progress(progress.clone());

    info!(
        folder = %folder.display(),
        discovered = progress.discovered,
        indexed = progress.indexed,
        skipped = progress.skipped,
        failed = progress.failed,
        removed = progress.removed,
        "Escaneo incremental finalizado"
    );

    Ok((progress, false))
}

/// Lanza un escaneo incremental en un hilo dedicado `"resona-scanner"`.
pub fn spawn_folder_scan(
    paths: LibraryPaths,
    folder: PathBuf,
) -> Result<Receiver<ScanEvent>, LibraryError> {
    spawn_folder_scan_cancellable(paths, folder, Arc::new(AtomicBool::new(false)), true)
}

/// Lanza un escaneo cancelable en un hilo dedicado `"resona-scanner"`.
pub fn spawn_folder_scan_cancellable(
    paths: LibraryPaths,
    folder: PathBuf,
    cancel: Arc<AtomicBool>,
    require_registered: bool,
) -> Result<Receiver<ScanEvent>, LibraryError> {
    let (tx, rx) = unbounded();

    thread::Builder::new()
        .name("resona-scanner".into())
        .spawn(move || {
            let result = (|| -> Result<(ScanProgress, bool), LibraryError> {
                let mut store = LibraryStore::open(&paths.db_path)?;
                let artwork_cache = ArtworkCache::new(paths.artwork_dir)?;
                scan_folder_cancellable(
                    &mut store,
                    &artwork_cache,
                    &folder,
                    &cancel,
                    require_registered,
                    |progress| {
                        let _ = tx.send(ScanEvent::Progress(progress));
                    },
                )
            })();

            match result {
                Ok((summary, true)) => {
                    let _ = tx.send(ScanEvent::Cancelled(summary));
                }
                Ok((summary, false)) => {
                    let _ = tx.send(ScanEvent::Completed(summary));
                }
                Err(err) => {
                    debug!(%err, "Escaneo de carpeta finalizado con error");
                    let _ = tx.send(ScanEvent::Failed(err.to_string()));
                }
            }
        })?;

    Ok(rx)
}
