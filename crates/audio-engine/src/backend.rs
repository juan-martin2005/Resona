use std::fs::File;
use std::io::BufReader;
use std::path::Path;
use std::time::Duration;

use rodio::Source;

use crate::AudioEngineError;

/// Abstracción interna para probar la máquina de estados sin hardware de audio.
pub(crate) trait AudioBackend {
    fn load_and_play(&mut self, path: &Path, volume: f32) -> Result<u64, AudioEngineError>;
    fn play(&mut self);
    fn pause(&mut self);
    fn stop(&mut self);
    fn try_seek(&mut self, position: Duration) -> Result<(), AudioEngineError>;
    fn set_volume(&mut self, volume: f32);
    fn position(&self) -> Duration;
    fn is_finished(&self) -> bool;
    fn shutdown(&mut self);
}

/// Backend real basado en `rodio` (feature `symphonia-all`).
#[derive(Default)]
pub(crate) struct RodioBackend {
    sink: Option<rodio::MixerDeviceSink>,
    player: Option<rodio::Player>,
}

impl RodioBackend {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    fn ensure_sink(&mut self) -> Result<&rodio::MixerDeviceSink, AudioEngineError> {
        if self.sink.is_none() {
            let mut sink = rodio::DeviceSinkBuilder::open_default_sink()
                .map_err(|err| AudioEngineError::DeviceInit(err.to_string()))?;
            sink.log_on_drop(false);
            self.sink = Some(sink);
        }

        self.sink.as_ref().ok_or_else(|| {
            AudioEngineError::DeviceInit("Dispositivo de salida no disponible".into())
        })
    }

    fn decode_file(path: &Path) -> Result<rodio::Decoder<BufReader<File>>, AudioEngineError> {
        let file = File::open(path).map_err(|source| AudioEngineError::OpenFile {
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

        let ext_hint = path
            .extension()
            .and_then(|ext| ext.to_str())
            .map(str::to_ascii_lowercase);

        let mut builder = rodio::Decoder::builder()
            .with_data(BufReader::new(file))
            .with_byte_len(byte_len)
            .with_seekable(true)
            .with_gapless(true);

        if let Some(ext) = ext_hint.as_deref() {
            builder = builder.with_hint(ext);
        }

        builder.build().map_err(|err| AudioEngineError::Decode {
            path: path.to_path_buf(),
            message: err.to_string(),
        })
    }
}

impl AudioBackend for RodioBackend {
    fn load_and_play(&mut self, path: &Path, volume: f32) -> Result<u64, AudioEngineError> {
        let source = Self::decode_file(path)?;
        let duration_ms = source
            .total_duration()
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);

        // Soltar el Player previo detiene inmediatamente la pista anterior sin bloquear.
        self.player.take();
        let sink = self.ensure_sink()?;

        let player = rodio::Player::connect_new(sink.mixer());
        player.set_volume(volume);
        player.append(source);
        player.play();
        self.player = Some(player);

        Ok(duration_ms)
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
    }

    fn try_seek(&mut self, position: Duration) -> Result<(), AudioEngineError> {
        if let Some(player) = &self.player {
            player
                .try_seek(position)
                .map_err(|err| AudioEngineError::Seek(err.to_string()))?;
        }
        Ok(())
    }

    fn set_volume(&mut self, volume: f32) {
        if let Some(player) = &self.player {
            player.set_volume(volume);
        }
    }

    fn position(&self) -> Duration {
        self.player
            .as_ref()
            .map_or(Duration::ZERO, rodio::Player::get_pos)
    }

    fn is_finished(&self) -> bool {
        self.player.as_ref().is_none_or(rodio::Player::empty)
    }

    fn shutdown(&mut self) {
        self.player.take();
        self.sink.take();
    }
}
