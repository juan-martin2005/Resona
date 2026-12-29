# AGENTS.md — Resona

Implementación nativa multiplataforma en **Rust (edición 2024)** + **Slint 1.x** de reproductor de música. Licencia **GPL-3.0-or-later** `README.md`.

## Arquitectura del Workspace

Respeta estrictamente las fronteras del Cargo Workspace (sin dependencias circulares ni atajos entre capas):

| Ruta | Paquete | Responsabilidad | Dependencias permitidas |
|---|---|---|---|
| `apps/desktop` | `resona` | Binario, `build.rs` (`slint-build`), UI en `ui/*.slint` y Composition Root. | `resona-core`, `resona-audio-engine`, `resona-library-db`, `slint`, `anyhow`. |
| `crates/core` | `resona-core` | Entidades (`Track`, `Album`, `PlaybackState`), `PlayerCommand`, `PlayerEvent` y traits de puertos. | Solo utilidades puras (`thiserror`, `serde`). **Prohibido** `slint`, `rodio`, `rusqlite`, `lofty`. |
| `crates/audio-engine` | `resona-audio-engine` | Hilo dedicado de audio (`rodio` + `symphonia-all`) controlado por `crossbeam-channel`. | `resona-core` y crates de audio/concurrencia. **Prohibido** `slint` o `resona-library-db`. |
| `crates/library-db` | `resona-library-db` | SQLite (`rusqlite` `bundled`, modo WAL + FTS5), escáner incremental, `lofty` y caché de portadas. | `resona-core` y crates de DB/metadatos/FS. **Prohibido** `slint` o `resona-audio-engine`. |

```
resona/
├── Cargo.toml                  # Workspace + [workspace.dependencies]
├── apps/
│   └── desktop/                # Binario (main.rs, build.rs, Composition Root)
│       └── ui/                 # Archivos .slint (app.slint, theme.slint, components/)
└── crates/
    ├── core/                   # Entidades, PlayerCommand, PlayerEvent, Traits (0 deps de UI/DB)
    ├── audio-engine/           # Hilo dedicado de audio, decodificación y estado de reproducción
    └── library-db/             # SQLite (rusqlite), escáner de carpetas y metadatos (lofty)

```

## Cuándo activar cada Skill

Carga únicamente la skill que corresponda a los archivos que vas a tocar:

| Skill | Cuándo activarla |
|---|---|
| **`slint-resona-ui`** | Al crear o editar archivos en `apps/desktop/ui/` (`theme.slint`, `app.slint`, componentes) o el enlace visual en `apps/desktop/src/`. |
| **`rust-audio-concurrency`** | Al trabajar en `crates/audio-engine/` o en la sincronización de comandos/eventos entre el hilo de audio y Slint (`invoke_from_event_loop`). |
| **`sqlite-music-indexer`** | Al modificar `crates/library-db/` (esquema SQL, migraciones, FTS5, escaneo de carpetas, extracción con `lofty` o caché de carátulas). |
| **`rust-workspace-gatekeeper`** | En cualquier cambio de `Cargo.toml`, creación de módulos/dependencias, revisión de arquitectura y **siempre** antes de cerrar una tarea o fase. |

## Reglas invariantes de ingeniería

- **Trabajo incremental:** Implementa únicamente el alcance de la fase actual; no modifiques otros crates salvo que un cambio en un trait de `resona-core` lo requiera.
- **Dependencias centralizadas:** Declara versiones en `[workspace.dependencies]` y metadatos en `[workspace.package]` del `Cargo.toml` raíz. Verifica versiones estables actuales antes de añadir crates.
- **UI desacoplada y segura:** Cero colores hexadecimales fuera de `ui/theme.slint`, listas grandes siempre con `ListView` y actualizaciones desde otros hilos exclusivamente vía `slint::Weak<AppWindow>` + `slint::invoke_from_event_loop`.
- **Errores y logs:** `thiserror` en crates de librería, `anyhow` solo en `apps/desktop`, y `tracing` para logs (sin `println!`, `dbg!` ni `.unwrap()` en rutas de audio/IO).
- **Control de versiones:** No hagas `git add .` ni commits automáticos sin aprobación explícita; cuando se solicite un commit, usa Conventional Commits atómicos por capa.

## Comandos de verificación obligatorios

Antes de dar cualquier tarea por terminada, ejecuta desde la raíz del workspace y corrige cualquier error o warning:

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo check --workspace
cargo test --workspace
```

**Comandos útiles de desarrollo:**

```bash
# Ejecutar tests más rápido (si cargo-nextest está instalado)
cargo nextest run --workspace

# Lanzar la aplicación de escritorio
cargo run -p resona

# Previsualizar cambios visuales de Slint en vivo sin recompilar Rust
slint-viewer --auto-reload apps/desktop/ui/app.slint
```