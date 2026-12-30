use std::fs::{self, File, OpenOptions, TryLockError};
use std::io;
use std::path::Path;

/// Bloqueo exclusivo de archivo mantenido durante toda la vida del proceso para impedir
/// que dos instancias compartan la base SQLite o suenen al mismo tiempo.
pub struct InstanceLock {
    _file: File,
}

impl InstanceLock {
    /// Intenta adquirir el bloqueo exclusivo en `lock_path`.
    /// Devuelve `Ok(None)` si otra instancia ya mantiene el bloqueo.
    pub fn acquire(lock_path: &Path) -> io::Result<Option<Self>> {
        if let Some(parent) = lock_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(lock_path)?;

        match file.try_lock() {
            Ok(()) => Ok(Some(Self { _file: file })),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(err)) => Err(err),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;

    #[test]
    fn second_instance_is_rejected_while_lock_held_and_reacquired_after_drop() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("resona_instance_lock_{nanos}"));
        let lock_path = dir.join("resona.lock");

        let first = InstanceLock::acquire(&lock_path)
            .expect("first acquire ok")
            .expect("first instance gets lock");
        let second = InstanceLock::acquire(&lock_path).expect("second acquire ok");
        assert!(second.is_none(), "second instance must be rejected");

        drop(first);

        let third = InstanceLock::acquire(&lock_path).expect("third acquire ok");
        assert!(
            third.is_some(),
            "lock must be released and reacquirable after drop"
        );

        drop(third);
        let _ = fs::remove_dir_all(dir);
    }
}
