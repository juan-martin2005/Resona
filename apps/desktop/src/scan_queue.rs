use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crossbeam_channel::Receiver;
use resona_library_db::ScanEvent;

/// Cola FIFO de escaneos de carpetas con deduplicación y cancelación cooperativa.
#[derive(Default)]
pub struct ScanQueue {
    active: Option<(PathBuf, Arc<AtomicBool>)>,
    pending: VecDeque<PathBuf>,
}

impl ScanQueue {
    pub fn new() -> Self {
        Self::default()
    }

    /// Encola `folder`. Si no hay escaneo activo, la marca como activa y devuelve
    /// `(folder, cancel_flag)` para arrancarla de inmediato; si ya hay uno activo,
    /// la añade a la cola pendiente y devuelve `None`.
    pub fn enqueue(&mut self, folder: PathBuf) -> Option<(PathBuf, Arc<AtomicBool>)> {
        if self
            .active
            .as_ref()
            .is_some_and(|(active, _)| active == &folder)
            || self.pending.iter().any(|p| p == &folder)
        {
            return None;
        }

        if self.active.is_none() {
            let cancel = Arc::new(AtomicBool::new(false));
            self.active = Some((folder.clone(), Arc::clone(&cancel)));
            Some((folder, cancel))
        } else {
            self.pending.push_back(folder);
            None
        }
    }

    /// Marca el escaneo activo como finalizado y extrae la siguiente carpeta pendiente, si existe.
    pub fn finish_active(&mut self) -> Option<(PathBuf, Arc<AtomicBool>)> {
        self.active = None;
        let next = self.pending.pop_front()?;
        let cancel = Arc::new(AtomicBool::new(false));
        self.active = Some((next.clone(), Arc::clone(&cancel)));
        Some((next, cancel))
    }

    /// Cancela el escaneo activo si coincide con `folder` y la retira de la cola pendiente.
    pub fn cancel_folder(&mut self, folder: &Path) {
        self.pending.retain(|p| p != folder);
        if let Some((active, cancel)) = self.active.as_ref()
            && active == folder
        {
            cancel.store(true, Ordering::Release);
        }
    }

    /// Vacía la cola pendiente y solicita cancelar el escaneo activo.
    pub fn cancel_all(&mut self) {
        self.pending.clear();
        if let Some((_, cancel)) = self.active.as_ref() {
            cancel.store(true, Ordering::Release);
        }
    }

    #[cfg(test)]
    pub fn is_scanning(&self) -> bool {
        self.active.is_some()
    }
}

/// Observa el canal de un escaneo y garantiza invocar `on_abrupt_exit` si el hilo
/// terminó sin evento terminal, además de `on_finished` en todos los casos.
pub fn observe_scan_channel<E, A, F>(
    rx: Receiver<ScanEvent>,
    mut on_event: E,
    on_abrupt_exit: A,
    on_finished: F,
) where
    E: FnMut(ScanEvent),
    A: FnOnce(),
    F: FnOnce(),
{
    let mut saw_terminal = false;
    while let Ok(event) = rx.recv() {
        let is_terminal = matches!(
            event,
            ScanEvent::Completed(_) | ScanEvent::Cancelled(_) | ScanEvent::Failed(_)
        );
        on_event(event);
        if is_terminal {
            saw_terminal = true;
            break;
        }
    }
    if !saw_terminal {
        on_abrupt_exit();
    }
    on_finished();
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use crossbeam_channel::unbounded;
    use resona_library_db::LibraryStore;

    use super::*;

    #[test]
    fn adding_second_folder_while_first_is_scanning_persists_and_queues_both() {
        let mut store = LibraryStore::open_in_memory().expect("open store");
        let mut queue = ScanQueue::new();

        let folder_a = PathBuf::from("C:/music/alpha");
        let folder_b = PathBuf::from("C:/music/beta");

        // Siempre se persiste primero, incluso si ya hay un escaneo activo.
        store.add_library_folder(&folder_a).expect("persist A");
        let started_a = queue.enqueue(folder_a.clone());
        assert!(started_a.is_some(), "first folder must start immediately");
        assert!(queue.is_scanning());

        store.add_library_folder(&folder_b).expect("persist B");
        let started_b = queue.enqueue(folder_b.clone());
        assert!(started_b.is_none(), "second folder must be queued");
        assert!(queue.enqueue(folder_b.clone()).is_none(), "dedup B");

        assert_eq!(
            store.list_library_folders().expect("folders"),
            vec![folder_a, folder_b.clone()]
        );

        let next = queue.finish_active().expect("B must be popped next");
        assert_eq!(next.0, folder_b);
        assert!(queue.finish_active().is_none());
        assert!(!queue.is_scanning());
    }

    #[test]
    fn abruptly_closed_scan_channel_resets_scanning_state_and_advances_queue() {
        let mut queue = ScanQueue::new();
        let folder_a = PathBuf::from("C:/music/alpha");
        let folder_b = PathBuf::from("C:/music/beta");
        assert!(queue.enqueue(folder_a).is_some());
        assert!(queue.enqueue(folder_b.clone()).is_none());

        let (tx, rx) = unbounded::<ScanEvent>();
        drop(tx); // Simula muerte abrupta del hilo escáner sin evento terminal.

        let saw_abrupt = AtomicBool::new(false);
        let saw_finished = AtomicBool::new(false);
        observe_scan_channel(
            rx,
            |_| {},
            || saw_abrupt.store(true, Ordering::Release),
            || saw_finished.store(true, Ordering::Release),
        );

        assert!(saw_abrupt.load(Ordering::Acquire));
        assert!(saw_finished.load(Ordering::Acquire));

        let next = queue.finish_active().expect("queue must advance to B");
        assert_eq!(next.0, folder_b);
    }

    #[test]
    fn cancel_folder_removes_pending_and_signals_active() {
        let mut queue = ScanQueue::new();
        let folder_a = PathBuf::from("C:/music/alpha");
        let folder_b = PathBuf::from("C:/music/beta");
        let (_, cancel_a) = queue.enqueue(folder_a.clone()).expect("start A");
        assert!(queue.enqueue(folder_b.clone()).is_none());

        queue.cancel_folder(&folder_b);
        assert!(!cancel_a.load(Ordering::Acquire));
        queue.cancel_folder(&folder_a);
        assert!(cancel_a.load(Ordering::Acquire));
        assert!(queue.finish_active().is_none());
    }
}
