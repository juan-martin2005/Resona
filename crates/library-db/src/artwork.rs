use std::fs::{self, File};
use std::io::{BufWriter, Cursor, Seek, Write};
use std::path::{Path, PathBuf};

use image::{DynamicImage, ImageFormat, ImageReader, Limits, RgbImage};
use tracing::warn;

use crate::LibraryError;

/// Tamaño máximo de lado (en píxeles) para las miniaturas de portada cacheadas.
pub const THUMBNAIL_MAX_DIM: u32 = 300;

/// Límite máximo de ancho/alto de entrada al decodificar carátulas embebidas.
pub const ARTWORK_MAX_INPUT_DIM: u32 = 4_096;

/// Límite máximo de memoria de decodificación para evitar bombas de descompresión (64 MiB).
pub const ARTWORK_MAX_DECODE_ALLOC: u64 = 64 * 1024 * 1024;

/// Límites compartidos para decodificar carátulas tanto en el escaneo como en reproducción.
pub fn artwork_decode_limits() -> Limits {
    let mut limits = Limits::default();
    limits.max_image_width = Some(ARTWORK_MAX_INPUT_DIM);
    limits.max_image_height = Some(ARTWORK_MAX_INPUT_DIM);
    limits.max_alloc = Some(ARTWORK_MAX_DECODE_ALLOC);
    limits
}

fn decode_bounded_image(raw_bytes: &[u8]) -> Result<DynamicImage, LibraryError> {
    let mut reader = ImageReader::new(Cursor::new(raw_bytes))
        .with_guessed_format()
        .map_err(|err| LibraryError::Artwork(err.to_string()))?;
    reader.limits(artwork_decode_limits());
    reader
        .decode()
        .map_err(|err| LibraryError::Artwork(err.to_string()))
}

pub(crate) fn write_jpeg_checked<W: Write + Seek>(
    img: &RgbImage,
    mut writer: W,
) -> Result<(), LibraryError> {
    img.write_to(&mut writer, ImageFormat::Jpeg)
        .map_err(|err| LibraryError::Artwork(err.to_string()))?;
    writer.flush()?;
    Ok(())
}

/// Comprueba que un hash de carátula tenga exactamente 32 dígitos hexadecimales en minúscula.
pub fn is_valid_artwork_hash(hash: &str) -> bool {
    hash.len() == 32 && hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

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

    pub fn thumbnail_path(&self, hash: &str) -> Option<PathBuf> {
        is_valid_artwork_hash(hash).then(|| self.dir.join(format!("{hash}.jpg")))
    }

    /// Deduplica por hash BLAKE3, redimensiona a máx. 300×300 px y persiste en disco de forma atómica.
    pub fn store_from_bytes(&self, raw_bytes: &[u8]) -> Result<String, LibraryError> {
        let full_hex = blake3::hash(raw_bytes).to_hex();
        let hash = full_hex.as_str()[..32].to_owned();
        let dest = self
            .thumbnail_path(&hash)
            .ok_or_else(|| LibraryError::Artwork("Hash de carátula inválido".into()))?;

        if dest.exists() && fs::metadata(&dest).is_ok_and(|m| m.len() > 0) {
            return Ok(hash);
        }

        let decoded = decode_bounded_image(raw_bytes)?;
        let resized = decoded
            .thumbnail(THUMBNAIL_MAX_DIM, THUMBNAIL_MAX_DIM)
            .to_rgb8();

        let tmp_name = format!("{hash}.{}.tmp", std::process::id());
        let tmp_path = self.dir.join(tmp_name);

        let write_result = (|| -> Result<(), LibraryError> {
            let file = File::create(&tmp_path)?;
            let mut writer = BufWriter::new(file);
            write_jpeg_checked(&resized, &mut writer)?;
            let file = writer
                .into_inner()
                .map_err(|err| LibraryError::Io(err.into_error()))?;
            file.sync_data()?;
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
        let path = self
            .thumbnail_path(hash)
            .ok_or_else(|| LibraryError::Artwork("Hash de carátula inválido".into()))?;
        let img = match image::open(&path) {
            Ok(img) => img,
            Err(err) => {
                let is_not_found = matches!(
                    &err,
                    image::ImageError::IoError(io_err)
                        if io_err.kind() == std::io::ErrorKind::NotFound
                );
                if !is_not_found && path.exists() {
                    warn!(path = %path.display(), %err, "Miniatura cacheada corrupta; se elimina para regenerar");
                    let _ = fs::remove_file(&path);
                }
                return Err(LibraryError::Artwork(err.to_string()));
            }
        };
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
        && let Ok(decoded) = decode_bounded_image(pic.data())
    {
        let rgba = decoded.thumbnail(max_dim, max_dim).to_rgba8();
        let (width, height) = rgba.dimensions();
        return Some((width, height, rgba.into_raw()));
    }

    fallback_hash.and_then(|hash| cache.load_rgba(hash).ok())
}
