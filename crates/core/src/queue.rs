use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use crate::Track;

/// Modo de repetición de la cola de reproducción.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum RepeatMode {
    #[default]
    Off,
    All,
    One,
}

impl RepeatMode {
    /// Alterna en ciclo `Off -> All -> One -> Off`.
    pub fn cycle(self) -> Self {
        match self {
            Self::Off => Self::All,
            Self::All => Self::One,
            Self::One => Self::Off,
        }
    }

    pub fn to_index(self) -> i32 {
        match self {
            Self::Off => 0,
            Self::All => 1,
            Self::One => 2,
        }
    }

    pub fn from_index(value: i32) -> Self {
        match value {
            1 => Self::All,
            2 => Self::One,
            _ => Self::Off,
        }
    }
}

/// Generador pseudoaleatorio determinista SplitMix64 (sin dependencias externas).
#[derive(Debug, Clone)]
struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn next_usize(&mut self, upper_exclusive: usize) -> usize {
        if upper_exclusive <= 1 {
            return 0;
        }
        (self.next_u64() as usize) % upper_exclusive
    }
}

fn fisher_yates(slice: &mut [usize], rng: &mut SplitMix64) {
    for i in (1..slice.len()).rev() {
        let j = rng.next_usize(i + 1);
        slice.swap(i, j);
    }
}

/// Gestor de cola de reproducción con soporte para Siguiente, Anterior, Shuffle
/// (ciclo completo sin repeticiones), Repeat (`Off`, `All`, `One`) y "Reproducir a continuación".
#[derive(Debug, Clone)]
pub struct PlaybackQueue {
    original: Vec<Track>,
    play_order: Vec<usize>,
    cursor: Option<usize>,
    shuffle: bool,
    repeat_mode: RepeatMode,
    rng: SplitMix64,
}

impl Default for PlaybackQueue {
    fn default() -> Self {
        Self::new()
    }
}

impl PlaybackQueue {
    pub fn new() -> Self {
        Self::with_seed(0x5245_534F_4E41_0004)
    }

    pub fn with_seed(seed: u64) -> Self {
        Self {
            original: Vec::new(),
            play_order: Vec::new(),
            cursor: None,
            shuffle: false,
            repeat_mode: RepeatMode::Off,
            rng: SplitMix64::new(seed),
        }
    }

    /// Reemplaza el contenido de la cola conservando el modo shuffle/repeat actual.
    pub fn set_tracks(&mut self, tracks: Vec<Track>, start_index: Option<usize>) {
        self.original = tracks;
        let len = self.original.len();
        if len == 0 {
            self.play_order.clear();
            self.cursor = None;
            return;
        }

        let valid_start = start_index.filter(|&i| i < len);
        if self.shuffle {
            let mut order = Vec::with_capacity(len);
            if let Some(first) = valid_start {
                order.push(first);
                let mut rest: Vec<usize> = (0..len).filter(|&i| i != first).collect();
                fisher_yates(&mut rest, &mut self.rng);
                order.extend(rest);
                self.play_order = order;
                self.cursor = Some(0);
            } else {
                order.extend(0..len);
                fisher_yates(&mut order, &mut self.rng);
                self.play_order = order;
                self.cursor = None;
            }
        } else {
            self.play_order = (0..len).collect();
            self.cursor = valid_start;
        }
    }

    /// Reemplaza la cola y comienza reproducción respetando el modo `shuffle`.
    ///
    /// - Con `shuffle` activo, mezcla todas las pistas y empieza por una pista aleatoria
    ///   (cuando hay más de una pista, evita empezar por la primera de la lista).
    /// - Con `shuffle` desactivado, comienza por la primera pista (`0`).
    pub fn start_from_list(&mut self, tracks: Vec<Track>) -> Option<&Track> {
        self.set_tracks(tracks, None);
        if self.play_order.is_empty() {
            return None;
        }
        if self.shuffle && self.play_order.len() > 1 && self.play_order[0] == 0 {
            let swap_idx = 1 + self.rng.next_usize(self.play_order.len() - 1);
            self.play_order.swap(0, swap_idx);
        }
        self.cursor = Some(0);
        self.current()
    }

    pub fn len(&self) -> usize {
        self.play_order.len()
    }

    pub fn is_empty(&self) -> bool {
        self.play_order.is_empty()
    }

    pub fn current_position(&self) -> Option<usize> {
        self.cursor
    }

    pub fn current(&self) -> Option<&Track> {
        let pos = self.cursor?;
        let orig_idx = *self.play_order.get(pos)?;
        self.original.get(orig_idx)
    }

    pub fn ordered_tracks(&self) -> Vec<&Track> {
        self.play_order
            .iter()
            .filter_map(|&orig_idx| self.original.get(orig_idx))
            .collect()
    }

    pub fn shuffle(&self) -> bool {
        self.shuffle
    }

    pub fn repeat_mode(&self) -> RepeatMode {
        self.repeat_mode
    }

    pub fn set_repeat_mode(&mut self, mode: RepeatMode) {
        self.repeat_mode = mode;
    }

    pub fn cycle_repeat_mode(&mut self) -> RepeatMode {
        self.repeat_mode = self.repeat_mode.cycle();
        self.repeat_mode
    }

    /// Activa o desactiva shuffle manteniendo intacta la pista que está sonando.
    pub fn set_shuffle(&mut self, enabled: bool) {
        if self.shuffle == enabled {
            return;
        }
        self.shuffle = enabled;

        if self.play_order.is_empty() {
            return;
        }

        let current_orig = self
            .cursor
            .and_then(|pos| self.play_order.get(pos).copied());
        if enabled {
            let mut order: Vec<usize> = self
                .play_order
                .iter()
                .copied()
                .filter(|&idx| Some(idx) != current_orig)
                .collect();
            fisher_yates(&mut order, &mut self.rng);
            if let Some(first) = current_orig {
                order.insert(0, first);
                self.cursor = Some(0);
            }
            self.play_order = order;
        } else {
            let mut order = self.play_order.clone();
            order.sort_unstable();
            self.cursor = current_orig.and_then(|orig| order.iter().position(|&idx| idx == orig));
            self.play_order = order;
        }
    }

    fn start_new_shuffle_cycle(&mut self, avoid_first: Option<usize>) {
        if self.play_order.len() <= 1 {
            return;
        }
        fisher_yates(&mut self.play_order, &mut self.rng);
        if let Some(last) = avoid_first
            && self.play_order[0] == last
        {
            self.play_order.swap(0, 1);
        }
    }

    /// Avanza manualmente a la siguiente pista de la cola.
    pub fn next_track(&mut self) -> Option<&Track> {
        let len = self.play_order.len();
        if len == 0 {
            return None;
        }

        match self.cursor {
            None => {
                self.cursor = Some(0);
            }
            Some(pos) if pos + 1 < len => {
                self.cursor = Some(pos + 1);
            }
            Some(pos) => {
                if self.repeat_mode == RepeatMode::All {
                    let last_orig = self.play_order.get(pos).copied();
                    if self.shuffle {
                        self.start_new_shuffle_cycle(last_orig);
                    }
                    self.cursor = Some(0);
                } else {
                    return None;
                }
            }
        }

        self.current()
    }

    /// Avanza automáticamente al recibir `PlayerEvent::TrackEnded`.
    pub fn on_track_ended(&mut self) -> Option<&Track> {
        let pos = self.cursor?;
        if self.play_order.is_empty() {
            return None;
        }

        if self.repeat_mode == RepeatMode::One {
            return self.current();
        }

        if pos + 1 < self.play_order.len() {
            self.cursor = Some(pos + 1);
            return self.current();
        }

        if self.repeat_mode == RepeatMode::All {
            let last_orig = self.play_order.get(pos).copied();
            if self.shuffle {
                self.start_new_shuffle_cycle(last_orig);
            }
            self.cursor = Some(0);
            return self.current();
        }

        None
    }

    /// Retrocede a la pista anterior; en el inicio reinicia la primera o envuelve con `RepeatMode::All`.
    pub fn previous_track(&mut self) -> Option<&Track> {
        let len = self.play_order.len();
        if len == 0 {
            return None;
        }

        match self.cursor {
            None => {
                self.cursor = Some(len - 1);
            }
            Some(pos) if pos > 0 => {
                self.cursor = Some(pos - 1);
            }
            Some(_) => {
                if self.repeat_mode == RepeatMode::All {
                    self.cursor = Some(len - 1);
                } else {
                    self.cursor = Some(0);
                }
            }
        }

        self.current()
    }

    /// Inserta una pista inmediatamente después de la pista actual ("Reproducir a continuación").
    pub fn play_next(&mut self, track: Track) {
        let orig_idx = self.original.len();
        self.original.push(track);

        match self.cursor {
            None => {
                self.play_order.insert(0, orig_idx);
                self.cursor = Some(0);
            }
            Some(pos) => {
                let insert_at = (pos + 1).min(self.play_order.len());
                self.play_order.insert(insert_at, orig_idx);
            }
        }
    }

    /// Incorpora pistas nuevas a la cola activa sin duplicar por `Track::id`.
    ///
    /// - Si `shuffle` está activo, inserta cada pista nueva en una posición aleatoria
    ///   estrictamente después de `cursor` (o en toda la cola si `cursor` es `None`),
    ///   preservando la pista actual y el historial ya reproducido.
    /// - Si `shuffle` está desactivado, las añade al final de la cola manteniendo `cursor`.
    pub fn insert_new_tracks(&mut self, tracks: Vec<Track>) -> usize {
        let mut existing_ids: HashSet<i64> = self
            .play_order
            .iter()
            .filter_map(|&idx| self.original.get(idx).map(|t| t.id))
            .collect();

        let mut inserted = 0usize;
        for track in tracks {
            if !existing_ids.insert(track.id) {
                continue;
            }
            let orig_idx = self.original.len();
            self.original.push(track);

            if self.shuffle {
                let start = match self.cursor {
                    Some(pos) => (pos + 1).min(self.play_order.len()),
                    None => 0,
                };
                let span = self.play_order.len() - start + 1;
                let insert_at = start + self.rng.next_usize(span);
                self.play_order.insert(insert_at, orig_idx);
            } else {
                self.play_order.push(orig_idx);
            }
            inserted += 1;
        }

        inserted
    }

    /// Salta directamente a una posición dentro de la cola.
    pub fn jump_to(&mut self, queue_pos: usize) -> Option<&Track> {
        if queue_pos >= self.play_order.len() {
            return None;
        }
        self.cursor = Some(queue_pos);
        self.current()
    }

    /// Mueve un elemento de la cola manteniendo sincronizado el cursor activo.
    pub fn move_item(&mut self, from: usize, to: usize) -> bool {
        let len = self.play_order.len();
        if from >= len || to >= len || from == to {
            return false;
        }

        let item = self.play_order.remove(from);
        self.play_order.insert(to, item);

        if let Some(pos) = self.cursor {
            if pos == from {
                self.cursor = Some(to);
            } else if from < pos && to >= pos {
                self.cursor = Some(pos - 1);
            } else if from > pos && to <= pos {
                self.cursor = Some(pos + 1);
            }
        }

        true
    }

    /// Elimina un elemento de la cola por posición y devuelve la pista removida.
    pub fn remove_at(&mut self, queue_pos: usize) -> Option<Track> {
        if queue_pos >= self.play_order.len() {
            return None;
        }

        let orig_idx = self.play_order.remove(queue_pos);
        let removed = self.original.get(orig_idx).cloned();

        if self.play_order.is_empty() {
            self.cursor = None;
        } else if let Some(pos) = self.cursor {
            if queue_pos < pos {
                self.cursor = Some(pos - 1);
            } else if queue_pos == pos {
                self.cursor = Some(pos.min(self.play_order.len() - 1));
            }
        }

        removed
    }

    pub fn clear(&mut self) {
        self.original.clear();
        self.play_order.clear();
        self.cursor = None;
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::path::PathBuf;

    use super::*;

    fn sample_tracks(count: usize) -> Vec<Track> {
        (1..=count)
            .map(|i| Track {
                id: i as i64,
                path: PathBuf::from(format!("track_{i}.flac")),
                title: format!("Pista {i}"),
                artist: Some("Artista".to_owned()),
                album: Some("Álbum".to_owned()),
                album_artist: None,
                track_number: Some(i as u32),
                duration_ms: 180_000,
                artwork_hash: None,
            })
            .collect()
    }

    fn current_id(queue: &PlaybackQueue) -> Option<i64> {
        queue.current().map(|t| t.id)
    }

    #[test]
    fn sequential_next_and_previous_respect_bounds() {
        let mut queue = PlaybackQueue::new();
        assert_eq!(queue.next_track(), None);
        assert_eq!(queue.previous_track(), None);

        queue.set_tracks(sample_tracks(3), Some(0));
        assert_eq!(current_id(&queue), Some(1));
        assert_eq!(queue.next_track().map(|t| t.id), Some(2));
        assert_eq!(queue.next_track().map(|t| t.id), Some(3));
        assert_eq!(queue.next_track(), None);
        assert_eq!(current_id(&queue), Some(3));

        assert_eq!(queue.previous_track().map(|t| t.id), Some(2));
        assert_eq!(queue.previous_track().map(|t| t.id), Some(1));
        // Al inicio con Repeat Off se queda en la primera pista para reiniciarla
        assert_eq!(queue.previous_track().map(|t| t.id), Some(1));
    }

    #[test]
    fn on_track_ended_handles_off_all_and_one() {
        let mut queue = PlaybackQueue::new();
        queue.set_tracks(sample_tracks(2), Some(0));

        // Repeat Off
        assert_eq!(queue.on_track_ended().map(|t| t.id), Some(2));
        assert_eq!(queue.on_track_ended(), None);

        // Repeat One
        queue.set_repeat_mode(RepeatMode::One);
        assert_eq!(queue.on_track_ended().map(|t| t.id), Some(2));
        assert_eq!(queue.on_track_ended().map(|t| t.id), Some(2));

        // Repeat All
        queue.set_repeat_mode(RepeatMode::All);
        assert_eq!(queue.on_track_ended().map(|t| t.id), Some(1));
        assert_eq!(queue.previous_track().map(|t| t.id), Some(2));
    }

    #[test]
    fn repeat_mode_cycles_in_expected_order() {
        assert_eq!(RepeatMode::Off.cycle(), RepeatMode::All);
        assert_eq!(RepeatMode::All.cycle(), RepeatMode::One);
        assert_eq!(RepeatMode::One.cycle(), RepeatMode::Off);
    }

    #[test]
    fn shuffle_plays_full_cycle_without_repeats_and_avoids_boundary_repeat() {
        let mut queue = PlaybackQueue::with_seed(42);
        queue.set_shuffle(true);
        queue.set_repeat_mode(RepeatMode::All);
        queue.set_tracks(sample_tracks(6), Some(2)); // id 3 primero

        let mut seen = HashSet::new();
        let first_id = current_id(&queue).expect("first track");
        assert_eq!(first_id, 3);
        seen.insert(first_id);

        let mut last_id = first_id;
        for _ in 0..5 {
            let next_id = queue.on_track_ended().expect("next in cycle").id;
            assert!(
                seen.insert(next_id),
                "no deben repetirse pistas en el ciclo"
            );
            last_id = next_id;
        }
        assert_eq!(seen.len(), 6);

        // Al iniciar un nuevo ciclo en Repeat All no debe repetir inmediatamente la última pista
        let next_cycle_first = queue.on_track_ended().expect("new cycle start").id;
        assert_ne!(next_cycle_first, last_id);
    }

    #[test]
    fn toggling_shuffle_preserves_active_track() {
        let mut queue = PlaybackQueue::with_seed(7);
        queue.set_tracks(sample_tracks(5), Some(3)); // id 4
        assert_eq!(current_id(&queue), Some(4));

        queue.set_shuffle(true);
        assert_eq!(current_id(&queue), Some(4));
        assert_eq!(queue.current_position(), Some(0));
        assert_eq!(queue.len(), 5);

        queue.set_shuffle(false);
        assert_eq!(current_id(&queue), Some(4));
        assert_eq!(queue.current_position(), Some(3));
    }

    #[test]
    fn play_next_inserts_immediately_after_current_in_both_modes() {
        let extra = Track {
            id: 99,
            path: PathBuf::from("next.flac"),
            title: "Siguiente".to_owned(),
            artist: None,
            album: None,
            album_artist: None,
            track_number: None,
            duration_ms: 100_000,
            artwork_hash: None,
        };

        let mut seq_queue = PlaybackQueue::new();
        seq_queue.set_tracks(sample_tracks(3), Some(0));
        seq_queue.play_next(extra.clone());
        assert_eq!(current_id(&seq_queue), Some(1));
        assert_eq!(seq_queue.next_track().map(|t| t.id), Some(99));
        assert_eq!(seq_queue.next_track().map(|t| t.id), Some(2));

        let mut shuf_queue = PlaybackQueue::with_seed(11);
        shuf_queue.set_shuffle(true);
        shuf_queue.set_tracks(sample_tracks(4), Some(1));
        let active = current_id(&shuf_queue).expect("active");
        shuf_queue.play_next(extra);
        assert_eq!(current_id(&shuf_queue), Some(active));
        assert_eq!(shuf_queue.next_track().map(|t| t.id), Some(99));
    }

    #[test]
    fn move_item_and_remove_at_keep_cursor_consistent() {
        let mut queue = PlaybackQueue::new();
        queue.set_tracks(sample_tracks(4), Some(1)); // [1, *2*, 3, 4]
        assert_eq!(current_id(&queue), Some(2));

        // Mover la pista actual al final: [1, 3, 4, *2*]
        assert!(queue.move_item(1, 3));
        assert_eq!(current_id(&queue), Some(2));
        assert_eq!(queue.current_position(), Some(3));

        // Mover elemento de antes hacia arriba no altera la pista actual
        assert!(queue.move_item(0, 2)); // [3, 4, 1, *2*]
        assert_eq!(current_id(&queue), Some(2));
        assert_eq!(queue.current_position(), Some(3));

        // Eliminar antes del cursor decrementa el cursor
        assert_eq!(queue.remove_at(0).map(|t| t.id), Some(3));
        assert_eq!(current_id(&queue), Some(2));
        assert_eq!(queue.current_position(), Some(2));

        // Eliminar el cursor actual mantiene una posición válida
        assert_eq!(queue.remove_at(2).map(|t| t.id), Some(2));
        assert_eq!(current_id(&queue), Some(1));
        assert_eq!(queue.len(), 2);

        queue.clear();
        assert!(queue.is_empty());
        assert_eq!(queue.current(), None);
    }

    #[test]
    fn jump_to_validates_bounds() {
        let mut queue = PlaybackQueue::new();
        queue.set_tracks(sample_tracks(3), Some(0));
        assert_eq!(queue.jump_to(2).map(|t| t.id), Some(3));
        assert_eq!(queue.jump_to(10), None);
        assert_eq!(current_id(&queue), Some(3));
    }

    #[test]
    fn insert_new_tracks_in_shuffle_places_only_after_cursor_and_interleaves() {
        let mut queue = PlaybackQueue::with_seed(1);
        queue.set_shuffle(true);
        queue.set_tracks(sample_tracks(10), Some(0));
        assert_eq!(
            queue.jump_to(3).map(|t| t.id),
            queue.current().map(|t| t.id)
        );

        let prefix_before: Vec<i64> = queue.ordered_tracks()[..=3].iter().map(|t| t.id).collect();
        let remaining_before: HashSet<i64> =
            queue.ordered_tracks()[4..].iter().map(|t| t.id).collect();

        let new_tracks: Vec<Track> = (101..=105)
            .map(|id| Track {
                id,
                path: PathBuf::from(format!("new_{id}.flac")),
                title: format!("Nueva {id}"),
                artist: Some("Nuevo Artista".to_owned()),
                album: Some("Nuevo Álbum".to_owned()),
                album_artist: None,
                track_number: Some(id as u32),
                duration_ms: 150_000,
                artwork_hash: None,
            })
            .collect();

        let inserted = queue.insert_new_tracks(new_tracks.clone());
        assert_eq!(inserted, 5);
        assert_eq!(queue.current_position(), Some(3));
        assert_eq!(queue.len(), 15);

        let ordered_after: Vec<i64> = queue.ordered_tracks().iter().map(|t| t.id).collect();
        assert_eq!(&ordered_after[..=3], prefix_before.as_slice());

        let remaining_after: HashSet<i64> = ordered_after[4..].iter().copied().collect();
        for old_id in remaining_before {
            assert!(remaining_after.contains(&old_id));
        }
        for new_id in 101..=105 {
            assert!(remaining_after.contains(&new_id));
        }

        // No deben quedar todas pegadas al final: al menos una nueva va antes del último bloque contiguo.
        let tail_ids: HashSet<i64> = ordered_after[10..].iter().copied().collect();
        let all_at_end = (101..=105).all(|id| tail_ids.contains(&id));
        assert!(
            !all_at_end,
            "las pistas nuevas deben intercalarse aleatoriamente entre las pendientes: {:?}",
            &ordered_after[4..]
        );

        // Reinsertar las mismas pistas no debe duplicarlas.
        assert_eq!(queue.insert_new_tracks(new_tracks), 0);
        assert_eq!(queue.len(), 15);
    }

    #[test]
    fn insert_new_tracks_at_end_of_queue_in_shuffle_plays_next() {
        let mut queue = PlaybackQueue::with_seed(99);
        queue.set_shuffle(true);
        queue.set_tracks(sample_tracks(3), Some(0));
        assert!(queue.jump_to(2).is_some());
        let last_before = current_id(&queue);

        let new_tracks: Vec<Track> = (201..=203)
            .map(|id| Track {
                id,
                path: PathBuf::from(format!("end_{id}.flac")),
                title: format!("Final {id}"),
                artist: None,
                album: None,
                album_artist: None,
                track_number: None,
                duration_ms: 120_000,
                artwork_hash: None,
            })
            .collect();

        assert_eq!(queue.insert_new_tracks(new_tracks), 3);
        assert_eq!(queue.current_position(), Some(2));
        assert_eq!(current_id(&queue), last_before);

        let mut upcoming = HashSet::new();
        while let Some(track) = queue.on_track_ended() {
            upcoming.insert(track.id);
        }
        assert_eq!(upcoming, HashSet::from([201, 202, 203]));
    }

    #[test]
    fn insert_new_tracks_without_shuffle_appends_and_later_shuffle_includes_them() {
        let mut queue = PlaybackQueue::with_seed(77);
        queue.set_tracks(sample_tracks(4), Some(2)); // cursor en id 3
        let new_tracks: Vec<Track> = (301..=303)
            .map(|id| Track {
                id,
                path: PathBuf::from(format!("seq_{id}.flac")),
                title: format!("Seq {id}"),
                artist: None,
                album: None,
                album_artist: None,
                track_number: None,
                duration_ms: 100_000,
                artwork_hash: None,
            })
            .collect();

        assert_eq!(queue.insert_new_tracks(new_tracks), 3);
        let ordered: Vec<i64> = queue.ordered_tracks().iter().map(|t| t.id).collect();
        assert_eq!(ordered, vec![1, 2, 3, 4, 301, 302, 303]);
        assert_eq!(queue.current_position(), Some(2));

        queue.set_shuffle(true);
        assert_eq!(queue.current_position(), Some(0));
        assert_eq!(current_id(&queue), Some(3));
        let remaining: HashSet<i64> = queue.ordered_tracks()[1..].iter().map(|t| t.id).collect();
        for id in [301, 302, 303] {
            assert!(remaining.contains(&id));
        }
    }

    #[test]
    fn start_from_list_respects_shuffle_and_avoids_first_track() {
        for seed in 0..25 {
            let mut queue = PlaybackQueue::with_seed(seed);
            queue.set_shuffle(true);
            let first_id = queue
                .start_from_list(sample_tracks(5))
                .expect("should select a track")
                .id;
            assert!(queue.shuffle(), "shuffle must remain enabled");
            assert_eq!(queue.current_position(), Some(0));
            assert_ne!(
                first_id, 1,
                "seed {seed} started on the first track while shuffle was enabled"
            );
            let ordered_ids: HashSet<i64> = queue.ordered_tracks().iter().map(|t| t.id).collect();
            assert_eq!(ordered_ids, HashSet::from([1, 2, 3, 4, 5]));
        }

        // Con una sola pista debe reproducirla sin fallar.
        let mut single = PlaybackQueue::with_seed(1);
        single.set_shuffle(true);
        assert_eq!(
            single.start_from_list(sample_tracks(1)).map(|t| t.id),
            Some(1)
        );
        assert!(single.shuffle());

        // Con aleatorio desactivado debe comenzar por la primera pista.
        let mut seq = PlaybackQueue::with_seed(1);
        seq.set_shuffle(false);
        assert_eq!(seq.start_from_list(sample_tracks(5)).map(|t| t.id), Some(1));
        assert_eq!(
            seq.ordered_tracks()
                .iter()
                .map(|t| t.id)
                .collect::<Vec<_>>(),
            vec![1, 2, 3, 4, 5]
        );
    }
}
