# Resona

Reproductor de música nativo multiplataforma escrito en **Rust (edición 2024)** y **Slint 1.x**.

## Características

- **Motor de audio nativo (`resona-audio-engine`):** Hilo dedicado del SO (`rodio` + `symphonia-all` y `libopus` vía `opus`/`ogg`) con soporte FLAC, MP3, OGG, OPUS, WAV, M4A, AAC, AIFF y ALAC, comunicación por canales (`crossbeam-channel`), **Silent Scrubbing**, throttling de progreso y detección de fin de pista.
- **Biblioteca local y búsqueda instantánea (`resona-library-db`):** SQLite (`rusqlite` `bundled`, modo WAL + `foreign_keys` + `busy_timeout`), migraciones versionadas (`user_version`), búsqueda `FTS5` insensible a diacríticos, escáner incremental con `lofty`, caché deduplicada de carátulas (`BLAKE3`, máx. 300×300 px) y **vigilancia en tiempo real** de carpetas con `notify` y debounce.
- **Cola, vistas y persistencia (`resona-core` + `apps/desktop`):** `PlaybackQueue` con Shuffle (ciclo completo sin repeticiones), Repeat (`Off`, `All`, `One`), **Reproducir a continuación**, panel lateral de Cola, vistas de Canciones (ordenable), Álbumes (cuadrícula virtualizada + detalle), Artistas, Playlists locales y restauración de sesión.
- **Tema dinámico Material y "Reproduciendo ahora":** Extracción de paleta tonal desde la carátula con `material-colors` en hilo de fondo, contraste WCAG garantizado (`>= 4.5:1`), alternancia **Modo Oscuro / Claro**, toggle de color dinámico y vista expandida con carátula en alta resolución.
- **Integración multimedia nativa:** Controles del sistema operativo y teclas multimedia físicas vía `souvlaki` (Windows SMTC, Linux MPRIS, macOS MediaPlayer).

## Arquitectura del Workspace

```text
resona/
├── Cargo.toml                  # Workspace, dependencias centralizadas y [profile.release]
├── deny.toml                   # Validación de licencias compatibles con GPL-3.0-or-later
├── apps/
│   └── desktop/                # Binario `resona` (Composition Root, build.rs, ui/*.slint)
└── crates/
    ├── core/                   # `resona-core`: entidades, cola, comandos, eventos y traits
    ├── audio-engine/           # `resona-audio-engine`: hilo dedicado de audio (`rodio`)
    └── library-db/             # `resona-library-db`: SQLite WAL/FTS5, `lofty`, caché y `notify`
```

## Compilación y desarrollo

### Requisitos previos
- **Rust stable** (compatible con edición 2024; probado con `1.101.0`).
- **CMake** (requerido para compilar `libopus` empaquetado).
- **Windows:** MSVC Build Tools (incluido con Visual Studio Build Tools).
- **Linux:** paquetes de desarrollo de ALSA (`libasound2-dev`), OpenGL/Wayland/X11 y DBus según distribución.
- **macOS:** Xcode Command Line Tools.

### Comandos principales

```bash
# Ejecutar en modo desarrollo
cargo run -p resona

# Verificación obligatoria del workspace
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo check --workspace
cargo test --workspace

# Verificar licencias compatibles con GPLv3 (requiere cargo-deny)
cargo deny check licenses

# Compilar binario optimizado de producción
cargo build --release -p resona
```

El binario optimizado se genera en:
- **Windows:** `target\release\resona.exe`
- **Linux / macOS:** `target/release/resona`

## Descargas y lanzamientos (Beta)

Los instaladores y paquetes multiplataforma se compilan automáticamente mediante **GitHub Actions** ([`.github/workflows/release.yml`](.github/workflows/release.yml)) al publicar un tag `v*`:

- **Windows (x86_64):** instalador `setup.exe` (por usuario) y archivo `portable.zip`.
- **Linux (x86_64, glibc 2.35+):** `.AppImage`, `.deb` y `.tar.gz`.
- **macOS (Universal Apple Silicon + Intel):** `.dmg` con `Resona.app`.
- **Verificación de integridad:** `SHA256SUMS.txt` incluido en cada release.

> **Nota para versiones Beta sin firma comercial:** En Windows SmartScreen pulsa **Más información → Ejecutar de todas formas**. En macOS Gatekeeper ejecuta `xattr -cr /Applications/Resona.app` tras arrastrar la aplicación a `/Applications`.

Para publicar una nueva beta desde la rama principal:

```bash
git tag v0.2.0-beta.1
git push origin v0.2.0-beta.1
```

Los tags con sufijo (`-beta`, `-alpha`, `-rc`) se marcan automáticamente como **Pre-release** en GitHub Releases.

## Licencia

Distribuido bajo la licencia **GNU General Public License v3.0 or later (`GPL-3.0-or-later`)**.
