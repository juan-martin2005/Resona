use std::fs::{self, File};
use std::io::BufWriter;
use std::path::{Path, PathBuf};

use image::ImageFormat;

use crate::LibraryError;

/// Tamaño máximo de lado (en píxeles) para las miniaturas de portada cacheadas.
pub const THUMBNAIL_MAX_DIM: u32 = 300;

/// Caché deduplicada en disco de carátulas redimensionadas.
#[derive(Debug, Clone)]
pub struct ArtworkCache {
    dir: PathBuf,
}

impl ArtworkCache {
    pub fn new(dir: PathBuf) -> Result<Self, LibraryError> {
        fs::create_dir_all(&dir)?;
        Ok(Self { dir })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn thumbnail_path(&self, hash: &str) -> PathBuf {
        self.dir.join(format!("{hash}.jpg"))
    }

    /// Deduplica por hash BLAKE3, redimensiona a máx. 300×300 px y persiste en disco de forma atómica.
    pub fn store_from_bytes(&self, raw_bytes: &[u8]) -> Result<String, LibraryError> {
        let full_hex = blake3::hash(raw_bytes).to_hex();
        let hash = full_hex.as_str()[..32].to_owned();
        let dest = self.thumbnail_path(&hash);

        if dest.exists() {
            return Ok(hash);
        }

        let decoded = image::load_from_memory(raw_bytes)
            .map_err(|err| LibraryError::Artwork(err.to_string()))?;
        let resized = decoded
            .thumbnail(THUMBNAIL_MAX_DIM, THUMBNAIL_MAX_DIM)
            .to_rgb8();

        let tmp_name = format!("{hash}.{}.tmp", std::process::id());
        let tmp_path = self.dir.join(tmp_name);

        let write_result = (|| -> Result<(), LibraryError> {
            let file = File::create(&tmp_path)?;
            let mut writer = BufWriter::new(file);
            resized
                .write_to(&mut writer, ImageFormat::Jpeg)
                .map_err(|err| LibraryError::Artwork(err.to_string()))?;
            Ok(())
        })();

        if let Err(err) = write_result {
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }

        if let Err(err) = fs::rename(&tmp_path, &dest) {
            let _ = fs::remove_file(&tmp_path);
            // Tolerar carrera benigna cuando otro hilo ya creó exactamente el mismo hash.
            if !dest.exists() {
                return Err(LibraryError::Io(err));
            }
        }

        Ok(hash)
    }

    /// Decodifica la miniatura cacheada a RGBA8 listo para cargar en `slint::Image`.
    pub fn load_rgba(&self, hash: &str) -> Result<(u32, u32, Vec<u8>), LibraryError> {
        let path = self.thumbnail_path(hash);
        let img = image::open(&path).map_err(|err| LibraryError::Artwork(err.to_string()))?;
        let rgba = img.to_rgba8();
        let (width, height) = rgba.dimensions();
        Ok((width, height, rgba.into_raw()))
    }
}

/// Intenta leer la carátula en alta resolución desde los metadatos del archivo de audio,
/// redimensionada a `max_dim` px; si no está disponible, usa la miniatura cacheada como respaldo.
pub fn load_hi_res_cover_rgba(
    audio_path: &Path,
    cache: &ArtworkCache,
    fallback_hash: Option<&str>,
    max_dim: u32,
) -> Option<(u32, u32, Vec<u8>)> {
    use lofty::file::TaggedFileExt;
    use lofty::picture::PictureType;
    use lofty::probe::Probe;

    if let Ok(probe) = Probe::open(audio_path)
        && let Ok(guessed) = probe.guess_file_type()
        && let Ok(tagged) = guessed.read()
        && let Some(tag) = tagged.primary_tag().or_else(|| tagged.first_tag())
        && let Some(pic) = tag
            .pictures()
            .iter()
            .find(|p| p.pic_type() == PictureType::CoverFront)
            .or_else(|| tag.pictures().first())
        && let Ok(decoded) = image::load_from_memory(pic.data())
    {
        let rgba = decoded.thumbnail(max_dim, max_dim).to_rgba8();
        let (width, height) = rgba.dimensions();
        return Some((width, height, rgba.into_raw()));
    }

    fallback_hash.and_then(|hash| cache.load_rgba(hash).ok())
}
