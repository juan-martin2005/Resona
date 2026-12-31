use std::any::Any;
use std::fs::File;
use std::io::BufReader;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crossbeam_channel::{RecvTimeoutError, bounded};
use rodio::Source;
use rodio::source::SeekError;
use tracing::{debug, error, info, warn};

use crate::AudioEngineError;
use crate::opus_source::OggOpusSource;
use crate::sanitize::{OffsetReader, prepare_safe_reader};

const DEFAULT_SEEK_TIMEOUT: Duration = Duration::from_secs(2);
const BACKEND_ERROR_WINDOW: Duration = Duration::from_secs(1);
const BACKEND_ERROR_BURST_THRESHOLD: u32 = 32;
const ERROR_LOG_THROTTLE: Duration = Duration::from_millis(500);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StreamErrorAction {
    Ignore,
    LogDebug,
    LogInfo,
    LogWarn,
    MarkOutputLost,
}

#[derive(Debug, Default)]
pub(crate) struct StreamErrorTracker {
    output_lost_reported: bool,
    logged_realtime_denied: bool,
    last_warn_log: Option<Instant>,
    last_info_log: Option<Instant>,
    backend_window_start: Option<Instant>,
    backend_error_count: u32,
}

impl StreamErrorTracker {
    fn should_log(last: &mut Option<Instant>, now: Instant) -> bool {
        if last.is_none_or(|prev| now.saturating_duration_since(prev) >= ERROR_LOG_THROTTLE) {
            *last = Some(now);
            true
        } else {
            false
        }
    }

    pub(crate) fn on_error(
        &mut self,
        kind: rodio::CpalErrorKind,
        now: Instant,
    ) -> StreamErrorAction {
        if self.output_lost_reported {
            return StreamErrorAction::Ignore;
        }

        match kind {
            rodio::CpalErrorKind::DeviceNotAvailable
            | rodio::CpalErrorKind::StreamInvalidated
            | rodio::CpalErrorKind::HostUnavailable
            | rodio::CpalErrorKind::PermissionDenied => {
                self.output_lost_reported = true;
                StreamErrorAction::MarkOutputLost
            }
            rodio::CpalErrorKind::Xrun => {
                if Self::should_log(&mut self.last_warn_log, now) {
                    StreamErrorAction::LogWarn
                } else {
                    StreamErrorAction::Ignore
                }
            }
            rodio::CpalErrorKind::DeviceChanged => {
                if Self::should_log(&mut self.last_info_log, now) {
                    StreamErrorAction::LogInfo
                } else {
                    StreamErrorAction::Ignore
                }
            }
            rodio::CpalErrorKind::RealtimeDenied => {
                if self.logged_realtime_denied {
                    StreamErrorAction::Ignore
                } else {
                    self.logged_realtime_denied = true;
                    StreamErrorAction::LogDebug
                }
            }
            _ => {
                let reset = self.backend_window_start.is_none_or(|start| {
                    now.saturating_duration_since(start) >= BACKEND_ERROR_WINDOW
                });
                if reset {
                    self.backend_window_start = Some(now);
                    self.backend_error_count = 1;
                } else {
                    self.backend_error_count = self.backend_error_count.saturating_add(1);
                }

                if self.backend_error_count >= BACKEND_ERROR_BURST_THRESHOLD {
                    self.output_lost_reported = true;
                    StreamErrorAction::MarkOutputLost
                } else if Self::should_log(&mut self.last_warn_log, now) {
                    StreamErrorAction::LogWarn
                } else {
                    StreamErrorAction::Ignore
                }
            }
        }
    }
}

fn make_stream_error_callback(
    lost_flag: Arc<AtomicBool>,
) -> impl FnMut(rodio::CpalError) + Send + Clone + 'static {
    let tracker = Arc::new(Mutex::new(StreamErrorTracker::default()));
    move |err| {
        let now = Instant::now();
        let action = match tracker.lock() {
            Ok(mut guard) => guard.on_error(err.kind(), now),
            Err(_) => StreamErrorAction::MarkOutputLost,
        };

        match action {
            StreamErrorAction::Ignore => {}
            StreamErrorAction::LogDebug => {
                debug!(%err, kind = ?err.kind(), "Aviso de programación en tiempo real del stream");
            }
            StreamErrorAction::LogInfo => {
                info!(%err, kind = ?err.kind(), "Cambio transitorio en el dispositivo de salida");
            }
            StreamErrorAction::LogWarn => {
                warn!(%err, kind = ?err.kind(), "Error transitorio en el dispositivo de salida");
            }
            StreamErrorAction::MarkOutputLost => {
                error!(%err, kind = ?err.kind(), "Se perdió el dispositivo de salida de audio");
                lost_flag.store(true, Ordering::Release);
            }
        }
    }
}

pub(crate) fn panic_payload_message(payload: Box<dyn Any + Send>) -> String {
    if let Some(msg) = payload.downcast_ref::<&'static str>() {
        (*msg).to_owned()
    } else if let Some(msg) = payload.downcast_ref::<String>() {
        msg.clone()
    } else {
        "pánico desconocido en el decodificador".to_owned()
    }
}

/// Adaptador que protege el hilo de salida (`cpal`) y al motor frente a pánicos
/// de los decodificadores subyacentes.
pub(crate) struct CatchUnwindSource<S> {
    inner: S,
    first_sample: Option<rodio::Sample>,
    channels: rodio::ChannelCount,
    sample_rate: rodio::SampleRate,
    panicked: bool,
    runtime_error: Arc<Mutex<Option<String>>>,
}

impl<S: Source> CatchUnwindSource<S> {
    pub(crate) fn new(
        mut inner: S,
        runtime_error: Arc<Mutex<Option<String>>>,
    ) -> Result<Self, String> {
        let result = catch_unwind(AssertUnwindSafe(|| {
            let channels = inner.channels();
            let sample_rate = inner.sample_rate();
            // Pre-decodifica la primera muestra para capturar de inmediato pánicos
            // del primer paquete (p. ej. divisiones por cero en symphonia).
            let first_sample = inner.next();
            (inner, channels, sample_rate, first_sample)
        }));

        match result {
            Ok((inner, channels, sample_rate, first_sample)) => Ok(Self {
                inner,
                first_sample,
                channels,
                sample_rate,
                panicked: false,
                runtime_error,
            }),
            Err(payload) => Err(panic_payload_message(payload)),
        }
    }

    fn record_panic(&mut self, msg: String) {
        self.panicked = true;
        error!(error = %msg, "Pánico capturado durante decodificación/seek de audio");
        if let Ok(mut guard) = self.runtime_error.lock()
            && guard.is_none()
        {
            *guard = Some(msg);
        }
    }
}

impl<S: Source> Iterator for CatchUnwindSource<S> {
    type Item = rodio::Sample;

    fn next(&mut self) -> Option<Self::Item> {
        if self.panicked {
            return None;
        }
        if let Some(sample) = self.first_sample.take() {
            return Some(sample);
        }

        match catch_unwind(AssertUnwindSafe(|| self.inner.next())) {
            Ok(sample) => sample,
            Err(payload) => {
                self.record_panic(panic_payload_message(payload));
                None
            }
        }
    }
}

impl<S: Source> Source for CatchUnwindSource<S> {
    fn current_span_len(&self) -> Option<usize> {
        if self.panicked {
            return None;
        }
        catch_unwind(AssertUnwindSafe(|| self.inner.current_span_len()))
            .ok()
            .flatten()
    }

    fn channels(&self) -> rodio::ChannelCount {
        self.channels
    }

    fn sample_rate(&self) -> rodio::SampleRate {
        self.sample_rate
    }

    fn total_duration(&self) -> Option<Duration> {
        if self.panicked {
            return None;
        }
        catch_unwind(AssertUnwindSafe(|| self.inner.total_duration()))
            .ok()
            .flatten()
    }

    fn try_seek(&mut self, pos: Duration) -> Result<(), SeekError> {
        if self.panicked {
            return Err(SeekError::Other(Arc::new(std::io::Error::other(
                "el decodificador entró en pánico previamente",
            ))));
        }

        match catch_unwind(AssertUnwindSafe(|| self.inner.try_seek(pos))) {
            Ok(res) => res,
            Err(payload) => {
                let msg = panic_payload_message(payload);
                self.record_panic(msg.clone());
                Err(SeekError::Other(Arc::new(std::io::Error::other(msg))))
            }
        }
    }
}

/// Abstracción interna para probar la máquina de estados sin hardware de audio.
pub(crate) trait AudioBackend {
    fn load_and_play(&mut self, path: &Path, volume: f32) -> Result<u64, AudioEngineError>;
    fn load_and_play_at(
        &mut self,
        path: &Path,
        volume: f32,
        position: Duration,
    ) -> Result<(u64, u64), AudioEngineError> {
        let duration_ms = self.load_and_play(path, volume)?;
        if position.is_zero() {
            return Ok((duration_ms, 0));
        }
        let target = if duration_ms > 0 {
            position.min(Duration::from_millis(duration_ms))
        } else {
            position
        };
        match self.try_seek(target) {
            Ok(()) => Ok((duration_ms, target.as_millis() as u64)),
            Err(err) => {
                warn!(%err, "No se pudo posicionar la pista al reanudar; iniciando desde 0");
                Ok((duration_ms, 0))
            }
        }
    }
    fn play(&mut self);
    fn pause(&mut self);
    fn stop(&mut self);
    fn try_seek(&mut self, position: Duration) -> Result<(), AudioEngineError>;
    fn set_volume(&mut self, volume: f32);
    fn position(&self) -> Duration;
    fn is_finished(&self) -> bool;
    fn take_runtime_error(&mut self) -> Option<String> {
        None
    }
    fn is_output_lost(&self) -> bool {
        false
    }
    fn shutdown(&mut self);
}

/// Unifica la decodificación de `rodio`/`symphonia` con `OggOpusSource` (`libopus`).
pub(crate) enum DecodedSource {
    Rodio(Box<rodio::Decoder<OffsetReader<BufReader<File>>>>),
    Opus(Box<OggOpusSource<BufReader<File>>>),
}

impl Iterator for DecodedSource {
    type Item = rodio::Sample;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Rodio(src) => src.next(),
            Self::Opus(src) => src.next(),
        }
    }
}

impl Source for DecodedSource {
    fn current_span_len(&self) -> Option<usize> {
        match self {
            Self::Rodio(src) => src.current_span_len(),
            Self::Opus(src) => src.current_span_len(),
        }
    }

    fn channels(&self) -> rodio::ChannelCount {
        match self {
            Self::Rodio(src) => src.channels(),
            Self::Opus(src) => src.channels(),
        }
    }

    fn sample_rate(&self) -> rodio::SampleRate {
        match self {
            Self::Rodio(src) => src.sample_rate(),
            Self::Opus(src) => src.sample_rate(),
        }
    }

    fn total_duration(&self) -> Option<Duration> {
        match self {
            Self::Rodio(src) => src.total_duration(),
            Self::Opus(src) => src.total_duration(),
        }
    }

    fn try_seek(&mut self, pos: Duration) -> Result<(), SeekError> {
        match self {
            Self::Rodio(src) => src.try_seek(pos),
            Self::Opus(src) => src.try_seek(pos),
        }
    }
}

type SafeDecoder = CatchUnwindSource<DecodedSource>;

#[cfg(test)]
struct HeadlessMixer {
    mixer: rodio::mixer::Mixer,
    stop: Arc<AtomicBool>,
    drain: Option<thread::JoinHandle<()>>,
}

#[cfg(test)]
impl HeadlessMixer {
    fn new() -> Self {
        let (mixer, mut output) = rodio::mixer::mixer(
            std::num::NonZeroU16::new(2).expect("nonzero channels"),
            std::num::NonZeroU32::new(44_100).expect("nonzero sample rate"),
        );
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let drain = thread::Builder::new()
            .name("resona-headless-mixer".into())
            .spawn(move || {
                while !stop_flag.load(Ordering::Acquire) {
                    for _ in 0..512 {
                        let _ = output.next();
                    }
                    thread::sleep(Duration::from_millis(1));
                }
            })
            .ok();
        Self { mixer, stop, drain }
    }
}

#[cfg(test)]
impl Drop for HeadlessMixer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.drain.take() {
            let _ = handle.join();
        }
    }
}

/// Backend real basado en `rodio` (feature `symphonia-all`).
pub(crate) struct RodioBackend {
    sink: Option<rodio::MixerDeviceSink>,
    #[cfg(test)]
    headless_mixer: Option<HeadlessMixer>,
    player: Option<Arc<rodio::Player>>,
    output_lost: Arc<AtomicBool>,
    seek_timeout: Duration,
    runtime_error: Option<Arc<Mutex<Option<String>>>>,
}

impl Default for RodioBackend {
    fn default() -> Self {
        Self {
            sink: None,
            #[cfg(test)]
            headless_mixer: None,
            player: None,
            output_lost: Arc::new(AtomicBool::new(false)),
            seek_timeout: DEFAULT_SEEK_TIMEOUT,
            runtime_error: None,
        }
    }
}

impl RodioBackend {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    #[cfg(test)]
    pub(crate) fn new_headless() -> Self {
        Self {
            headless_mixer: Some(HeadlessMixer::new()),
            ..Self::default()
        }
    }

    #[cfg(test)]
    pub(crate) fn from_test_player(player: Arc<rodio::Player>, seek_timeout: Duration) -> Self {
        Self {
            sink: None,
            headless_mixer: None,
            player: Some(player),
            output_lost: Arc::new(AtomicBool::new(false)),
            seek_timeout,
            runtime_error: None,
        }
    }

    fn connect_player(&mut self) -> Result<Arc<rodio::Player>, AudioEngineError> {
        #[cfg(test)]
        if let Some(headless) = &self.headless_mixer {
            return Ok(Arc::new(rodio::Player::connect_new(&headless.mixer)));
        }

        let sink = self.ensure_sink()?;
        Ok(Arc::new(rodio::Player::connect_new(sink.mixer())))
    }

    fn ensure_sink(&mut self) -> Result<&rodio::MixerDeviceSink, AudioEngineError> {
        if self.output_lost.load(Ordering::Acquire) {
            self.player.take();
            self.sink.take();
            self.output_lost.store(false, Ordering::Release);
        }

        if self.sink.is_none() {
            let mut sink = self.open_device_sink()?;
            sink.log_on_drop(false);
            info!(config = ?sink.config(), "Dispositivo de salida de audio inicializado");
            self.sink = Some(sink);
        }

        self.sink.as_ref().ok_or_else(|| {
            AudioEngineError::DeviceInit("Dispositivo de salida no disponible".into())
        })
    }

    #[cfg(target_os = "linux")]
    fn open_device_sink(&self) -> Result<rodio::MixerDeviceSink, AudioEngineError> {
        let lost_flag = Arc::clone(&self.output_lost);
        let attempt_fixed = rodio::DeviceSinkBuilder::from_default_device().and_then(|builder| {
            builder
                .with_buffer_size(rodio::cpal::BufferSize::Fixed(4096))
                .with_error_callback(make_stream_error_callback(Arc::clone(&lost_flag)))
                .open_sink_or_fallback()
        });
        if let Ok(sink) = attempt_fixed {
            return Ok(sink);
        }

        let attempt_default_buf =
            rodio::DeviceSinkBuilder::from_default_device().and_then(|builder| {
                builder
                    .with_buffer_size(rodio::cpal::BufferSize::Default)
                    .with_error_callback(make_stream_error_callback(Arc::clone(&lost_flag)))
                    .open_sink_or_fallback()
            });
        if let Ok(sink) = attempt_default_buf {
            return Ok(sink);
        }

        let attempt_plain_cb =
            rodio::DeviceSinkBuilder::from_default_device().and_then(|builder| {
                builder
                    .with_error_callback(make_stream_error_callback(lost_flag))
                    .open_sink_or_fallback()
            });
        if let Ok(sink) = attempt_plain_cb {
            return Ok(sink);
        }

        rodio::DeviceSinkBuilder::open_default_sink()
            .map_err(|err| AudioEngineError::DeviceInit(err.to_string()))
    }

    #[cfg(not(target_os = "linux"))]
    fn open_device_sink(&self) -> Result<rodio::MixerDeviceSink, AudioEngineError> {
        let lost_flag = Arc::clone(&self.output_lost);
        rodio::DeviceSinkBuilder::from_default_device()
            .and_then(|builder| {
                builder
                    .with_error_callback(make_stream_error_callback(lost_flag))
                    .open_sink_or_fallback()
            })
            .or_else(|_| rodio::DeviceSinkBuilder::open_default_sink())
            .map_err(|err| AudioEngineError::DeviceInit(err.to_string()))
    }

    #[cfg(test)]
    pub(crate) fn decode_for_test(
        path: &Path,
        runtime_error: Arc<Mutex<Option<String>>>,
    ) -> Result<(SafeDecoder, u64), AudioEngineError> {
        Self::decode_file(path, runtime_error)
    }

    fn decode_file(
        path: &Path,
        runtime_error: Arc<Mutex<Option<String>>>,
    ) -> Result<(SafeDecoder, u64), AudioEngineError> {
        let mut file = File::open(path).map_err(|source| AudioEngineError::OpenFile {
            path: path.to_path_buf(),
            source,
        })?;

        let byte_len = file
            .metadata()
            .map_err(|source| AudioEngineError::OpenFile {
                path: path.to_path_buf(),
                source,
            })?
            .len();

        let is_opus = OggOpusSource::probe_is_ogg_opus(&mut file).map_err(|err| {
            AudioEngineError::Decode {
                path: path.to_path_buf(),
                message: err.to_string(),
            }
        })?;

        if is_opus {
            let build_opus = catch_unwind(AssertUnwindSafe(|| {
                let opus_src = OggOpusSource::new(BufReader::new(file), byte_len, path)?;
                let duration_ms = opus_src
                    .total_duration()
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or(0);
                let wrapped =
                    CatchUnwindSource::new(DecodedSource::Opus(Box::new(opus_src)), runtime_error)
                        .map_err(|message| AudioEngineError::Decode {
                            path: path.to_path_buf(),
                            message,
                        })?;
                Ok((wrapped, duration_ms))
            }));

            return match build_opus {
                Ok(inner) => inner,
                Err(payload) => Err(AudioEngineError::Decode {
                    path: path.to_path_buf(),
                    message: format!(
                        "Error interno del decodificador Opus: {}",
                        panic_payload_message(payload)
                    ),
                }),
            };
        }

        let (safe_reader, adjusted_len) = prepare_safe_reader(file, byte_len, path)?;

        let ext_hint = path
            .extension()
            .and_then(|ext| ext.to_str())
            .map(str::to_ascii_lowercase);

        let build_result = catch_unwind(AssertUnwindSafe(|| {
            let mut builder = rodio::Decoder::builder()
                .with_data(safe_reader)
                .with_byte_len(adjusted_len)
                .with_seekable(true)
                .with_gapless(true);

            if let Some(ext) = ext_hint.as_deref() {
                builder = builder.with_hint(ext);
            }

            let decoder = builder.build().map_err(|err| AudioEngineError::Decode {
                path: path.to_path_buf(),
                message: err.to_string(),
            })?;
            let duration_ms = decoder
                .total_duration()
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);
            let wrapped =
                CatchUnwindSource::new(DecodedSource::Rodio(Box::new(decoder)), runtime_error)
                    .map_err(|message| AudioEngineError::Decode {
                        path: path.to_path_buf(),
                        message,
                    })?;
            Ok((wrapped, duration_ms))
        }));

        match build_result {
            Ok(inner) => inner,
            Err(payload) => Err(AudioEngineError::Decode {
                path: path.to_path_buf(),
                message: format!(
                    "Error interno del decodificador: {}",
                    panic_payload_message(payload)
                ),
            }),
        }
    }
}

impl AudioBackend for RodioBackend {
    fn load_and_play(&mut self, path: &Path, volume: f32) -> Result<u64, AudioEngineError> {
        let runtime_error = Arc::new(Mutex::new(None));
        let (source, duration_ms) = Self::decode_file(path, Arc::clone(&runtime_error))?;

        // Soltar el Player previo detiene inmediatamente la pista anterior sin bloquear.
        self.player.take();
        let player = self.connect_player()?;
        player.set_volume(volume);
        player.append(source);
        player.play();
        self.player = Some(player);
        self.runtime_error = Some(runtime_error);

        Ok(duration_ms)
    }

    fn load_and_play_at(
        &mut self,
        path: &Path,
        volume: f32,
        position: Duration,
    ) -> Result<(u64, u64), AudioEngineError> {
        if position.is_zero() {
            return self.load_and_play(path, volume).map(|d| (d, 0));
        }

        let runtime_error = Arc::new(Mutex::new(None));
        let (source, duration_ms) = Self::decode_file(path, Arc::clone(&runtime_error))?;

        self.player.take();
        let player = self.connect_player()?;
        player.set_volume(volume);
        player.pause();
        player.append(source);
        self.player = Some(player);
        self.runtime_error = Some(runtime_error);

        let target = if duration_ms > 0 {
            position.min(Duration::from_millis(duration_ms))
        } else {
            position
        };
        let start_ms = match self.try_seek(target) {
            Ok(()) => target.as_millis() as u64,
            Err(err) => {
                warn!(%err, "No se pudo posicionar la pista al reanudar; iniciando desde 0");
                0
            }
        };
        self.play();

        Ok((duration_ms, start_ms))
    }

    fn play(&mut self) {
        if let Some(player) = &self.player {
            player.play();
        }
    }

    fn pause(&mut self) {
        if let Some(player) = &self.player {
            player.pause();
        }
    }

    fn stop(&mut self) {
        self.player.take();
        self.runtime_error = None;
    }

    fn try_seek(&mut self, position: Duration) -> Result<(), AudioEngineError> {
        if self.output_lost.load(Ordering::Acquire) {
            self.player.take();
            self.sink.take();
            return Err(AudioEngineError::Seek(
                "Dispositivo de salida de audio perdido".into(),
            ));
        }

        let Some(player) = self.player.as_ref().map(Arc::clone) else {
            return Ok(());
        };

        let (tx, rx) = bounded::<Result<(), String>>(1);
        thread::Builder::new()
            .name("resona-seek".into())
            .spawn(move || {
                let res = catch_unwind(AssertUnwindSafe(|| {
                    player.try_seek(position).map_err(|err| err.to_string())
                }));
                let mapped = match res {
                    Ok(inner) => inner,
                    Err(payload) => Err(panic_payload_message(payload)),
                };
                let _ = tx.send(mapped);
            })
            .map_err(|err| AudioEngineError::Seek(err.to_string()))?;

        match rx.recv_timeout(self.seek_timeout) {
            Ok(Ok(())) => Ok(()),
            Ok(Err(msg)) => Err(AudioEngineError::Seek(msg)),
            Err(RecvTimeoutError::Timeout) | Err(RecvTimeoutError::Disconnected) => {
                warn!("try_seek excedió el tiempo límite; marcando salida de audio como perdida");
                self.output_lost.store(true, Ordering::Release);
                self.player.take();
                self.sink.take();
                Err(AudioEngineError::Seek(
                    "Tiempo de espera agotado al posicionar la reproducción".into(),
                ))
            }
        }
    }

    fn set_volume(&mut self, volume: f32) {
        if let Some(player) = &self.player {
            player.set_volume(volume);
        }
    }

    fn position(&self) -> Duration {
        self.player
            .as_deref()
            .map_or(Duration::ZERO, rodio::Player::get_pos)
    }

    fn is_finished(&self) -> bool {
        self.player.as_deref().is_none_or(rodio::Player::empty)
    }

    fn take_runtime_error(&mut self) -> Option<String> {
        let slot = self.runtime_error.as_ref()?;
        slot.lock().ok()?.take()
    }

    fn is_output_lost(&self) -> bool {
        self.output_lost.load(Ordering::Acquire)
    }

    fn shutdown(&mut self) {
        self.player.take();
        self.runtime_error = None;
        self.sink.take();
        #[cfg(test)]
        self.headless_mixer.take();
    }
}
