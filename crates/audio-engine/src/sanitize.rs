use std::fs::File;
use std::io::{self, BufReader, Read, Seek, SeekFrom};
use std::path::Path;

use crate::AudioEngineError;

const FLAC_BLOCK_VORBIS_COMMENT: u8 = 4;
const FLAC_BLOCK_PICTURE: u8 = 6;
const FLAC_BLOCK_INVALID: u8 = 127;

/// Lector desplazado que expone el rango `[start_offset, start_offset + len)` como `[0, len)`.
///
/// Permite entregar a `rodio`/`symphonia` flujos MP3 sin la etiqueta ID3v2 inicial,
/// evitando las reservas sin acotar de `symphonia-core::io::ReadBytes::read_boxed_slice_exact`
/// sobre tamaños declarados en frames ID3v2 malformados.
pub(crate) struct OffsetReader<R> {
    inner: R,
    start_offset: u64,
    len: u64,
}

impl<R> OffsetReader<R> {
    pub(crate) fn new(inner: R, start_offset: u64, len: u64) -> Self {
        Self {
            inner,
            start_offset,
            len,
        }
    }
}

impl<R: Read> Read for OffsetReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.inner.read(buf)
    }
}

impl<R: Seek> Seek for OffsetReader<R> {
    fn seek(&mut self, style: SeekFrom) -> io::Result<u64> {
        let abs_target = match style {
            SeekFrom::Start(pos) => self
                .start_offset
                .checked_add(pos)
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "seek overflow"))?,
            SeekFrom::End(offset) => {
                let end = self
                    .start_offset
                    .checked_add(self.len)
                    .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "seek overflow"))?;
                let target = i128::from(end) + i128::from(offset);
                if target < i128::from(self.start_offset) || target > i128::from(u64::MAX) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "seek before start of audio payload",
                    ));
                }
                target as u64
            }
            SeekFrom::Current(offset) => {
                let cur = self.inner.stream_position()?;
                let target = i128::from(cur) + i128::from(offset);
                if target < i128::from(self.start_offset) || target > i128::from(u64::MAX) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "seek before start of audio payload",
                    ));
                }
                target as u64
            }
        };

        let new_abs = self.inner.seek(SeekFrom::Start(abs_target))?;
        Ok(new_abs.saturating_sub(self.start_offset))
    }
}

fn decode_err(path: &Path, message: impl Into<String>) -> AudioEngineError {
    AudioEngineError::Decode {
        path: path.to_path_buf(),
        message: message.into(),
    }
}

fn read_u32_le_at(file: &mut File, pos: u64, path: &Path) -> Result<u32, AudioEngineError> {
    let mut buf = [0u8; 4];
    file.seek(SeekFrom::Start(pos))
        .map_err(|err| decode_err(path, err.to_string()))?;
    file.read_exact(&mut buf)
        .map_err(|err| decode_err(path, err.to_string()))?;
    Ok(u32::from_le_bytes(buf))
}

fn read_u32_be_at(file: &mut File, pos: u64, path: &Path) -> Result<u32, AudioEngineError> {
    let mut buf = [0u8; 4];
    file.seek(SeekFrom::Start(pos))
        .map_err(|err| decode_err(path, err.to_string()))?;
    file.read_exact(&mut buf)
        .map_err(|err| decode_err(path, err.to_string()))?;
    Ok(u32::from_be_bytes(buf))
}

fn skip_id3v2_tags(file: &mut File, byte_len: u64, path: &Path) -> Result<u64, AudioEngineError> {
    let mut offset = 0u64;

    while let Some(header_end) = offset.checked_add(10)
        && header_end <= byte_len
    {
        let mut hdr = [0u8; 10];
        file.seek(SeekFrom::Start(offset))
            .map_err(|err| decode_err(path, err.to_string()))?;
        file.read_exact(&mut hdr)
            .map_err(|err| decode_err(path, err.to_string()))?;

        if &hdr[0..3] != b"ID3" {
            break;
        }

        if hdr[6..10].iter().any(|b| b & 0x80 != 0) {
            return Err(decode_err(
                path,
                "Cabecera ID3v2 con tamaño synchsafe inválido",
            ));
        }

        let tag_size = (u64::from(hdr[6]) << 21)
            | (u64::from(hdr[7]) << 14)
            | (u64::from(hdr[8]) << 7)
            | u64::from(hdr[9]);
        let footer_size = if hdr[5] & 0x10 != 0 { 10u64 } else { 0u64 };

        let next_offset = header_end
            .checked_add(tag_size)
            .and_then(|v| v.checked_add(footer_size))
            .ok_or_else(|| decode_err(path, "Tamaño ID3v2 con desbordamiento"))?;

        if next_offset >= byte_len {
            return Err(decode_err(
                path,
                "La etiqueta ID3v2 excede el tamaño del archivo",
            ));
        }

        offset = next_offset;
    }

    Ok(offset)
}

fn validate_vorbis_comment_block(
    file: &mut File,
    block_start: u64,
    block_len: u64,
    path: &Path,
) -> Result<(), AudioEngineError> {
    let block_end = block_start
        .checked_add(block_len)
        .ok_or_else(|| decode_err(path, "Desbordamiento en bloque VORBIS_COMMENT de FLAC"))?;

    let mut cursor = block_start;
    if cursor.checked_add(4).is_none_or(|end| end > block_end) {
        return Err(decode_err(path, "Bloque VORBIS_COMMENT de FLAC truncado"));
    }
    let vendor_len = u64::from(read_u32_le_at(file, cursor, path)?);
    cursor = cursor
        .checked_add(4)
        .and_then(|v| v.checked_add(vendor_len))
        .ok_or_else(|| decode_err(path, "Desbordamiento en vendor string de FLAC"))?;
    if cursor > block_end {
        return Err(decode_err(
            path,
            "Longitud de vendor en FLAC excede el bloque de metadatos",
        ));
    }

    if cursor.checked_add(4).is_none_or(|end| end > block_end) {
        return Err(decode_err(path, "Conteo de comentarios en FLAC truncado"));
    }
    let comment_count = u64::from(read_u32_le_at(file, cursor, path)?);
    cursor += 4;

    let remaining = block_end - cursor;
    let min_bytes = comment_count
        .checked_mul(4)
        .ok_or_else(|| decode_err(path, "Conteo de comentarios en FLAC inválido"))?;
    if min_bytes > remaining {
        return Err(decode_err(
            path,
            "Conteo de comentarios en FLAC excede el bloque de metadatos",
        ));
    }

    for _ in 0..comment_count {
        if cursor.checked_add(4).is_none_or(|end| end > block_end) {
            return Err(decode_err(path, "Entrada de comentario en FLAC truncada"));
        }
        let entry_len = u64::from(read_u32_le_at(file, cursor, path)?);
        cursor = cursor
            .checked_add(4)
            .and_then(|v| v.checked_add(entry_len))
            .ok_or_else(|| decode_err(path, "Desbordamiento en comentario de FLAC"))?;
        if cursor > block_end {
            return Err(decode_err(
                path,
                "Longitud de comentario en FLAC excede el bloque de metadatos",
            ));
        }
    }

    Ok(())
}

fn validate_picture_block(
    file: &mut File,
    block_start: u64,
    block_len: u64,
    path: &Path,
) -> Result<(), AudioEngineError> {
    let block_end = block_start
        .checked_add(block_len)
        .ok_or_else(|| decode_err(path, "Desbordamiento en bloque PICTURE de FLAC"))?;

    // picture_type (4 bytes) + mime_len (4 bytes)
    let mut cursor = block_start
        .checked_add(4)
        .ok_or_else(|| decode_err(path, "Bloque PICTURE de FLAC inválido"))?;
    if cursor.checked_add(4).is_none_or(|end| end > block_end) {
        return Err(decode_err(path, "Bloque PICTURE de FLAC truncado"));
    }
    let mime_len = u64::from(read_u32_be_at(file, cursor, path)?);
    cursor = cursor
        .checked_add(4)
        .and_then(|v| v.checked_add(mime_len))
        .ok_or_else(|| decode_err(path, "Desbordamiento en MIME de carátula FLAC"))?;
    if cursor > block_end {
        return Err(decode_err(
            path,
            "Longitud MIME de carátula FLAC excede el bloque",
        ));
    }

    // desc_len (4 bytes)
    if cursor.checked_add(4).is_none_or(|end| end > block_end) {
        return Err(decode_err(path, "Descripción de carátula FLAC truncada"));
    }
    let desc_len = u64::from(read_u32_be_at(file, cursor, path)?);
    cursor = cursor
        .checked_add(4)
        .and_then(|v| v.checked_add(desc_len))
        .ok_or_else(|| decode_err(path, "Desbordamiento en descripción de carátula FLAC"))?;
    if cursor > block_end {
        return Err(decode_err(
            path,
            "Longitud de descripción FLAC excede el bloque",
        ));
    }

    // width (4) + height (4) + depth (4) + indexed colors (4) + data_len (4) = 20 bytes
    if cursor.checked_add(20).is_none_or(|end| end > block_end) {
        return Err(decode_err(
            path,
            "Cabecera dimensional de carátula FLAC truncada",
        ));
    }
    let data_len = u64::from(read_u32_be_at(file, cursor + 16, path)?);
    cursor = cursor
        .checked_add(20)
        .and_then(|v| v.checked_add(data_len))
        .ok_or_else(|| decode_err(path, "Desbordamiento en imagen de carátula FLAC"))?;
    if cursor > block_end {
        return Err(decode_err(
            path,
            "Longitud de imagen FLAC excede el bloque de metadatos",
        ));
    }

    Ok(())
}

fn validate_flac_metadata(
    file: &mut File,
    start_offset: u64,
    byte_len: u64,
    path: &Path,
) -> Result<(), AudioEngineError> {
    if byte_len.saturating_sub(start_offset) < 4 {
        return Ok(());
    }

    let mut magic = [0u8; 4];
    file.seek(SeekFrom::Start(start_offset))
        .map_err(|err| decode_err(path, err.to_string()))?;
    file.read_exact(&mut magic)
        .map_err(|err| decode_err(path, err.to_string()))?;
    if &magic != b"fLaC" {
        return Ok(());
    }

    let mut pos = start_offset
        .checked_add(4)
        .ok_or_else(|| decode_err(path, "Desbordamiento en cabecera FLAC"))?;
    let mut saw_last = false;

    while let Some(hdr_end) = pos.checked_add(4)
        && hdr_end <= byte_len
    {
        let mut hdr = [0u8; 4];
        file.seek(SeekFrom::Start(pos))
            .map_err(|err| decode_err(path, err.to_string()))?;
        file.read_exact(&mut hdr)
            .map_err(|err| decode_err(path, err.to_string()))?;

        let is_last = (hdr[0] & 0x80) != 0;
        let block_type = hdr[0] & 0x7f;
        let block_len = (u64::from(hdr[1]) << 16) | (u64::from(hdr[2]) << 8) | u64::from(hdr[3]);

        if block_type == FLAC_BLOCK_INVALID {
            return Err(decode_err(path, "Bloque de metadatos FLAC inválido (127)"));
        }

        let block_end = hdr_end
            .checked_add(block_len)
            .ok_or_else(|| decode_err(path, "Desbordamiento en tamaño de bloque FLAC"))?;
        if block_end > byte_len {
            return Err(decode_err(
                path,
                "Bloque de metadatos FLAC excede el tamaño del archivo",
            ));
        }

        match block_type {
            FLAC_BLOCK_VORBIS_COMMENT => {
                validate_vorbis_comment_block(file, hdr_end, block_len, path)?;
            }
            FLAC_BLOCK_PICTURE => {
                validate_picture_block(file, hdr_end, block_len, path)?;
            }
            _ => {}
        }

        pos = block_end;
        if is_last {
            saw_last = true;
            break;
        }
    }

    if !saw_last || pos >= byte_len {
        return Err(decode_err(
            path,
            "Metadatos FLAC incompletos o sin frames de audio",
        ));
    }

    Ok(())
}

/// Valida cabeceras peligrosas y devuelve un lector desplazado listo para `rodio::Decoder`.
pub(crate) fn prepare_safe_reader(
    mut file: File,
    byte_len: u64,
    path: &Path,
) -> Result<(OffsetReader<BufReader<File>>, u64), AudioEngineError> {
    let start_offset = skip_id3v2_tags(&mut file, byte_len, path)?;
    validate_flac_metadata(&mut file, start_offset, byte_len, path)?;

    let adjusted_len = byte_len.saturating_sub(start_offset);
    file.seek(SeekFrom::Start(start_offset))
        .map_err(|err| decode_err(path, err.to_string()))?;

    Ok((
        OffsetReader::new(BufReader::new(file), start_offset, adjusted_len),
        adjusted_len,
    ))
}
