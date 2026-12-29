use std::fs;
use std::path::PathBuf;

use directories::ProjectDirs;

use crate::LibraryError;

/// Rutas estándar multiplataforma para la base de datos SQLite y caché de portadas.
#[derive(Debug, Clone)]
pub struct LibraryPaths {
    pub db_path: PathBuf,
    pub artwork_dir: PathBuf,
}

impl LibraryPaths {
    /// Resuelve las rutas estándar del SO (`ProjectDirs`) y crea los directorios si no existen.
    pub fn default_system() -> Result<Self, LibraryError> {
        let proj_dirs = ProjectDirs::from("org", "resona", "Resona").ok_or_else(|| {
            LibraryError::Storage("No se pudo resolver el directorio de datos".into())
        })?;

        let data_dir = proj_dirs.data_local_dir().to_path_buf();
        let artwork_dir = proj_dirs.cache_dir().join("artwork");

        fs::create_dir_all(&data_dir)?;
        fs::create_dir_all(&artwork_dir)?;

        Ok(Self {
            db_path: data_dir.join("library.db"),
            artwork_dir,
        })
    }

    pub fn from_dirs(db_path: PathBuf, artwork_dir: PathBuf) -> Self {
        Self {
            db_path,
            artwork_dir,
        }
    }
}
