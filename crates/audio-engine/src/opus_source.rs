use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::num::{NonZeroU16, NonZeroU32};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use ogg::PacketReader;
use rodio::Source;
use rodio::source::SeekError;
use tracing::warn;

use crate::AudioEngineError;

const OPUS_SAMPLE_RATE: u32 = 48_000;
const OPUS_MAX_FRAME_SAMPLES_PER_CH: usize = 5_760; // 120 ms a 48 kHz
const OPUS_SEEK_PREROLL_SAMPLES: u64 = 3_840; // 80 ms RFC 7845
const MAX_OPUS_CHANNELS: u8 = 8;
const MAX_CONSECUTIVE_PACKET_ERRORS: usize = 32;
const TAIL_SCAN_MAX_BYTES: u64 = 256 * 1024;
const OGG_PAGE_HEADER_MIN_LEN: usize = 27;

enum OpusDecoderKind {
    Simple(opus::Decoder),
    Multistream(opus::MSDecoder),
}

impl OpusDecoderKind {
    fn decode_float(&mut self, input: &[u8], output: &mut [f32]) -> Result<usize, opus::Error> {
        match self {
            Self::Simple(dec) => dec.decode_float(input, output, false),
            Self::Multistream(dec) => dec.decode_float(input, output, false),
        }
    }

    fn set_gain(&mut self, gain_q8_db: i32) -> Result<(), opus::Error> {
        match self {
            Self::Simple(dec) => dec.set_gain(gain_q8_db),
            Self::Multistream(dec) => dec.set_gain(gain_q8_db),
        }
    }

    fn reset_state(&mut self) -> Result<(), opus::Error> {
        match self {
            Self::Simple(dec) => dec.reset_state(),
            Self::Multistream(dec) => dec.reset_state(),
        }
    }
}

struct OpusHead {
    channels: u8,
    pre_skip: u16,
    output_gain: i16,
    decoder: OpusDecoderKind,
}

fn parse_opus_head(data: &[u8], path: &Path) -> Result<OpusHead, AudioEngineError> {
    let err = |msg: &str| AudioEngineError::Decode {
        path: path.to_path_buf(),
        message: msg.to_owned(),
    };

    if data.len() < 19 || &data[0..8] != b"OpusHead" {
        return Err(err("Cabecera OpusHead inválida o truncada"));
    }

    // RFC 7845 §5.1: la versión mayor (4 bits altos) debe ser 0.
    if (data[8] & 0xF0) != 0 {
        return Err(err("Versión de encabezado Opus no soportada"));
    }

    let channels = data[9];
    if channels == 0 || channels > MAX_OPUS_CHANNELS {
        return Err(err("Cantidad de canales Opus no soportada"));
    }

    let pre_skip = u16::from_le_bytes([data[10], data[11]]);
    let output_gain = i16::from_le_bytes([data[16], data[17]]);
    let mapping_family = data[18];

    let mut decoder = if mapping_family == 0 {
        let ch = match channels {
            1 => opus::Channels::Mono,
            2 => opus::Channels::Stereo,
            _ => return Err(err("Familia de mapeo Opus 0 requiere 1 o 2 canales")),
        };
        let dec = opus::Decoder::new(OPUS_SAMPLE_RATE, ch)
            .map_err(|e| err(&format!("Error creando decodificador libopus: {e}")))?;
        OpusDecoderKind::Simple(dec)
    } else {
        let required_len = 21usize + usize::from(channels);
        if data.len() < required_len {
            return Err(err("Tabla de mapeo de canales Opus truncada"));
        }
        let stream_count = data[19];
        let coupled_count = data[20];
        if stream_count == 0 || coupled_count > stream_count {
            return Err(err("Configuración multistream Opus inválida"));
        }
        let max_index = u16::from(stream_count) + u16::from(coupled_count);
        if max_index > 255 {
            return Err(err("Total de streams Opus fuera de rango"));
        }
        let mapping = &data[21..required_len];
        if mapping
            .iter()
            .any(|&idx| u16::from(idx) >= max_index && idx != 255)
        {
            return Err(err("Índice de canal inválido en cabecera OpusHead"));
        }
        let dec = opus::MSDecoder::new(OPUS_SAMPLE_RATE, stream_count, coupled_count, mapping)
            .map_err(|e| {
                err(&format!(
                    "Error creando decodificador multistream libopus: {e}"
                ))
            })?;
        OpusDecoderKind::Multistream(dec)
    };

    if output_gain != 0
        && let Err(e) = decoder.set_gain(i32::from(output_gain))
    {
        warn!(error = %e, "No se pudo aplicar ganancia de cabecera OpusHead");
    }

    Ok(OpusHead {
        channels,
        pre_skip,
        output_gain,
        decoder,
    })
}

fn samples_to_duration(samples_per_ch: u64) -> Duration {
    let nanos = (u128::from(samples_per_ch) * 1_000_000_000u128) / u128::from(OPUS_SAMPLE_RATE);
    Duration::from_nanos(nanos.min(u128::from(u64::MAX)) as u64)
}

fn find_last_granule<R: Read + Seek>(
    reader: &mut R,
    byte_len: u64,
    stream_serial: u32,
) -> Option<u64> {
    if byte_len < OGG_PAGE_HEADER_MIN_LEN as u64 {
        return None;
    }

    let saved_pos = reader.stream_position().ok()?;
    let scan_len = byte_len.min(TAIL_SCAN_MAX_BYTES) as usize;
    let start_pos = byte_len.saturating_sub(scan_len as u64);

    let result = (|| {
        reader.seek(SeekFrom::Start(start_pos)).ok()?;
        let mut tail = vec![0u8; scan_len];
        reader.read_exact(&mut tail).ok()?;

        if tail.len() < OGG_PAGE_HEADER_MIN_LEN {
            return None;
        }

        let mut i = tail.len() - OGG_PAGE_HEADER_MIN_LEN;
        loop {
            if &tail[i..i + 4] == b"OggS" && tail[i + 4] == 0 {
                let seg_count = usize::from(tail[i + 26]);
                if i + OGG_PAGE_HEADER_MIN_LEN + seg_count <= tail.len() {
                    let serial = u32::from_le_bytes([
                        tail[i + 14],
                        tail[i + 15],
                        tail[i + 16],
                        tail[i + 17],
                    ]);
                    let granule = u64::from_le_bytes([
                        tail[i + 6],
                        tail[i + 7],
                        tail[i + 8],
                        tail[i + 9],
                        tail[i + 10],
                        tail[i + 11],
                        tail[i + 12],
                        tail[i + 13],
                    ]);
                    if serial == stream_serial && granule != u64::MAX && granule > 0 {
                        return Some(granule);
                    }
                }
            }
            if i == 0 {
                break;
            }
            i -= 1;
        }
        None
    })();

    let _ = reader.seek(SeekFrom::Start(saved_pos));
    result
}

/// Fuente de audio Ogg Opus decodificada con `libopus` oficial y demuxing `ogg`.
pub(crate) struct OggOpusSource<R: Read + Seek> {
    reader: PacketReader<R>,
    decoder: OpusDecoderKind,
    channels: NonZeroU16,
    sample_rate: NonZeroU32,
    stream_serial: u32,
    pre_skip: u64,
    last_granule: Option<u64>,
    total_duration: Option<Duration>,
    decode_buf: Vec<f32>,
    buf_pos: usize,
    buf_len: usize,
    skip_samples_remaining: usize,
    consecutive_errors: usize,
    finished: bool,
}

impl OggOpusSource<std::io::BufReader<File>> {
    /// Detecta de forma rápida y segura si un archivo es un contenedor Ogg con pista OpusHead.
    ///
    /// Siempre rebobina el cursor de `file` a la posición 0 antes de retornar.
    pub(crate) fn probe_is_ogg_opus(file: &mut File) -> Result<bool, std::io::Error> {
        file.seek(SeekFrom::Start(0))?;
        let mut magic = [0u8; 4];
        let is_ogg = match file.read_exact(&mut magic) {
            Ok(()) => &magic == b"OggS",
            Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => false,
            Err(err) => {
                let _ = file.seek(SeekFrom::Start(0));
                return Err(err);
            }
        };

        if !is_ogg {
            file.seek(SeekFrom::Start(0))?;
            return Ok(false);
        }

        file.seek(SeekFrom::Start(0))?;
        let is_opus = {
            let mut reader = PacketReader::new(&mut *file);
            matches!(
                reader.read_packet(),
                Ok(Some(packet)) if packet.data.starts_with(b"OpusHead")
            )
        };
        file.seek(SeekFrom::Start(0))?;
        Ok(is_opus)
    }
}

impl<R: Read + Seek> OggOpusSource<R> {
    pub(crate) fn new(mut inner: R, byte_len: u64, path: &Path) -> Result<Self, AudioEngineError> {
        let decode_err = |msg: String| AudioEngineError::Decode {
            path: path.to_path_buf(),
            message: msg,
        };

        inner
            .seek(SeekFrom::Start(0))
            .map_err(|e| decode_err(e.to_string()))?;

        let mut reader = PacketReader::new(inner);
        let head_packet = reader
            .read_packet()
            .map_err(|e| decode_err(format!("Error leyendo cabecera Ogg Opus: {e}")))?
            .ok_or_else(|| decode_err("Archivo Ogg Opus vacío".into()))?;

        let stream_serial = head_packet.stream_serial();
        let head = parse_opus_head(&head_packet.data, path)?;
        let _ = head.output_gain;

        // Consumir cabecera OpusTags obligatoria si está presente.
        loop {
            match reader.read_packet() {
                Ok(Some(packet)) => {
                    if packet.stream_serial() != stream_serial {
                        continue;
                    }
                    if !packet.data.starts_with(b"OpusTags") {
                        return Err(decode_err("Falta cabecera OpusTags requerida".into()));
                    }
                    break;
                }
                Ok(None) => {
                    return Err(decode_err("Archivo Ogg Opus sin cabecera OpusTags".into()));
                }
                Err(e) => return Err(decode_err(format!("Error leyendo OpusTags: {e}"))),
            }
        }

        let last_granule = find_last_granule(reader.get_mut(), byte_len, stream_serial);
        let pre_skip = u64::from(head.pre_skip);
        let total_duration =
            last_granule.map(|granule| samples_to_duration(granule.saturating_sub(pre_skip)));

        let ch_u16 = u16::from(head.channels);
        let channels = NonZeroU16::new(ch_u16)
            .ok_or_else(|| decode_err("Cantidad de canales Opus inválida".into()))?;
        let sample_rate = NonZeroU32::new(OPUS_SAMPLE_RATE)
            .ok_or_else(|| decode_err("Frecuencia de muestreo Opus inválida".into()))?;

        let max_interleaved = OPUS_MAX_FRAME_SAMPLES_PER_CH * usize::from(ch_u16);
        let skip_samples_remaining = (pre_skip as usize).saturating_mul(usize::from(ch_u16));

        Ok(Self {
            reader,
            decoder: head.decoder,
            channels,
            sample_rate,
            stream_serial,
            pre_skip,
            last_granule,
            total_duration,
            decode_buf: vec![0.0f32; max_interleaved],
            buf_pos: 0,
            buf_len: 0,
            skip_samples_remaining,
            consecutive_errors: 0,
            finished: false,
        })
    }

    fn channel_count(&self) -> usize {
        usize::from(self.channels.get())
    }

    fn skip_headers_after_start_seek(&mut self) -> Result<(), AudioEngineError> {
        let mut saw_tags = false;
        while !saw_tags {
            match self.reader.read_packet() {
                Ok(Some(packet)) => {
                    if packet.stream_serial() != self.stream_serial {
                        continue;
                    }
                    if packet.data.starts_with(b"OpusHead") {
                        continue;
                    }
                    if packet.data.starts_with(b"OpusTags") {
                        saw_tags = true;
                        continue;
                    }
                    // Si un stream atípico no repite OpusTags, continuar con audio.
                    break;
                }
                Ok(None) => {
                    self.finished = true;
                    break;
                }
                Err(e) => {
                    return Err(AudioEngineError::Seek(format!(
                        "Error rebobinando flujo Ogg Opus: {e}"
                    )));
                }
            }
        }
        Ok(())
    }

    fn refill_buffer(&mut self) -> bool {
        let ch = self.channel_count();
        while !self.finished {
            let packet = match self.reader.read_packet() {
                Ok(Some(pkt)) => pkt,
                Ok(None) => {
                    self.finished = true;
                    return false;
                }
                Err(err) => {
                    self.consecutive_errors = self.consecutive_errors.saturating_add(1);
                    warn!(error = %err, "Error leyendo paquete Ogg Opus; omitiendo");
                    if self.consecutive_errors >= MAX_CONSECUTIVE_PACKET_ERRORS {
                        self.finished = true;
                        return false;
                    }
                    continue;
                }
            };

            if packet.stream_serial() != self.stream_serial {
                continue;
            }
            if packet.data.starts_with(b"OpusHead") || packet.data.starts_with(b"OpusTags") {
                continue;
            }

            match self
                .decoder
                .decode_float(&packet.data, &mut self.decode_buf)
            {
                Ok(samples_per_ch) => {
                    self.consecutive_errors = 0;
                    if samples_per_ch == 0 {
                        if packet.last_in_stream() {
                            self.finished = true;
                            return false;
                        }
                        continue;
                    }

                    let total = samples_per_ch.saturating_mul(ch);
                    self.buf_pos = 0;
                    self.buf_len = total.min(self.decode_buf.len());

                    if packet.last_in_stream() {
                        self.finished = true;
                    }
                    return true;
                }
                Err(err) => {
                    self.consecutive_errors = self.consecutive_errors.saturating_add(1);
                    warn!(error = %err, "Paquete Opus corrupto; omitiendo");
                    if self.consecutive_errors >= MAX_CONSECUTIVE_PACKET_ERRORS {
                        self.finished = true;
                        return false;
                    }
                }
            }
        }
        false
    }
}

impl<R: Read + Seek> Iterator for OggOpusSource<R> {
    type Item = rodio::Sample;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if self.buf_pos >= self.buf_len && !self.refill_buffer() {
                return None;
            }

            if self.skip_samples_remaining > 0 {
                let avail = self.buf_len - self.buf_pos;
                let to_skip = avail.min(self.skip_samples_remaining);
                self.buf_pos += to_skip;
                self.skip_samples_remaining -= to_skip;
                continue;
            }

            let sample = self.decode_buf[self.buf_pos];
            self.buf_pos += 1;
            return Some(sample);
        }
    }
}

impl<R: Read + Seek> Source for OggOpusSource<R> {
    fn current_span_len(&self) -> Option<usize> {
        if self.buf_pos < self.buf_len {
            Some(self.buf_len - self.buf_pos)
        } else {
            None
        }
    }

    fn channels(&self) -> rodio::ChannelCount {
        self.channels
    }

    fn sample_rate(&self) -> rodio::SampleRate {
        self.sample_rate
    }

    fn total_duration(&self) -> Option<Duration> {
        self.total_duration
    }

    fn try_seek(&mut self, pos: Duration) -> Result<(), SeekError> {
        let seek_err = |msg: String| SeekError::Other(Arc::new(std::io::Error::other(msg)));
        let ch = self.channel_count();

        self.buf_pos = 0;
        self.buf_len = 0;
        self.consecutive_errors = 0;

        if pos.is_zero() {
            self.finished = false;
            self.reader
                .seek_bytes(SeekFrom::Start(0))
                .map_err(|e| seek_err(format!("Error rebobinando Ogg Opus: {e}")))?;
            self.skip_headers_after_start_seek()
                .map_err(|e| seek_err(e.to_string()))?;
            self.decoder
                .reset_state()
                .map_err(|e| seek_err(format!("Error reiniciando decodificador Opus: {e}")))?;
            self.skip_samples_remaining = (self.pre_skip as usize).saturating_mul(ch);
            return Ok(());
        }

        let target_samples = ((pos.as_nanos() * u128::from(OPUS_SAMPLE_RATE)) / 1_000_000_000u128)
            .min(u128::from(u64::MAX)) as u64;
        let target_granule = target_samples.saturating_add(self.pre_skip);

        if self.last_granule.is_some_and(|last| target_granule >= last) {
            self.finished = true;
            self.skip_samples_remaining = 0;
            return Ok(());
        }

        let seek_goal = target_granule.saturating_sub(OPUS_SEEK_PREROLL_SAMPLES);
        self.finished = false;

        if seek_goal <= self.pre_skip {
            self.reader
                .seek_bytes(SeekFrom::Start(0))
                .map_err(|e| seek_err(format!("Error posicionando Ogg Opus al inicio: {e}")))?;
            self.skip_headers_after_start_seek()
                .map_err(|e| seek_err(e.to_string()))?;
            self.decoder
                .reset_state()
                .map_err(|e| seek_err(format!("Error reiniciando decodificador Opus: {e}")))?;
            self.skip_samples_remaining = (target_granule as usize).saturating_mul(ch);
            return Ok(());
        }

        let found = self
            .reader
            .seek_absgp(Some(self.stream_serial), seek_goal)
            .map_err(|e| seek_err(format!("Error buscando posición Ogg Opus: {e}")))?;
        if !found {
            self.finished = true;
            self.skip_samples_remaining = 0;
            return Ok(());
        }

        self.decoder
            .reset_state()
            .map_err(|e| seek_err(format!("Error reiniciando decodificador Opus: {e}")))?;
        self.skip_samples_remaining =
            (target_granule.saturating_sub(seek_goal) as usize).saturating_mul(ch);
        Ok(())
    }
}
