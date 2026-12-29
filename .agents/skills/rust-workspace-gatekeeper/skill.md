---
name: rust-workspace-gatekeeper
description: Control de fronteras entre crates, higiene de Cargo Workspace, licencias GPLv3 y compuerta de verificación obligatoria para Resona. Activar en cualquier tarea de arquitectura, dependencias o cierre de fase.
---

# Skill: Workspace Gatekeeper & Calidad (Resona)

## Alcance
Aplica a todo el repositorio `resona/`, todos los `Cargo.toml` y al cierre de cualquier tarea o fase.

## Fronteras estrictas entre crates (DAG)
Respeta estrictamente este grafo de dependencias; cualquier inversión es un error arquitectónico:

```text
apps/desktop (resona)
  ├── crates/core (resona-core)
  ├── crates/audio-engine (resona-audio-engine) ──► crates/core
  └── crates/library-db (resona-library-db)     ──► crates/core
```

- `resona-core`: **Prohibido** depender de `slint`, `rodio`, `symphonia`, `cpal`, `rusqlite`, `lofty` o `rfd`. Solo tipos de dominio, eventos, comandos, traits y utilidades puras (`thiserror`, `serde` si aplica).
- `resona-audio-engine`: Solo depende de `resona-core` y librerías de audio/concurrencia. **Prohibido** importar `resona-library-db` o `slint`.
- `resona-library-db`: Solo depende de `resona-core` y librerías de DB/metadatos/archivos. **Prohibido** importar `resona-audio-engine` o `slint`.
- `resona` (`apps/desktop`): Es el único Composition Root que instancia e interconecta los crates.

## Higiene de Cargo y Código
1. **Dependencias centralizadas:** Toda dependencia usada por el proyecto se declara en `[workspace.dependencies]` del `Cargo.toml` raíz. Los miembros la consumen con `nombre.workspace = true`.
2. **Metadatos compartidos:** `edition = "2024"`, `license = "GPL-3.0-or-later"` y `version` viven en `[workspace.package]` y se heredan con `.workspace = true`.
3. **Errores idiomáticos:** Usa `thiserror` con enums de error claros en los crates de librería (`core`, `audio-engine`, `library-db`). Reserva `anyhow` exclusivamente para el binario `apps/desktop`.
4. **Logs estructurados:** Usa `tracing` (`info!`, `debug!`, `warn!`, `error!`). No dejes `println!`, `eprintln!` ni `dbg!` en el código.
5. **Alcance incremental:** No modifiques crates fuera de la fase actual salvo que un cambio en un contrato de `resona-core` lo exija explícitamente.

## Restricciones (PROHIBIDO)
- Inventar versiones antiguas de crates; verifica la versión estable actual antes de añadir una dependencia.
- Silenciar errores con `#[allow(warnings)]` o `#[allow(clippy::all)]`.
- Añadir dependencias con licencias incompatibles con GPLv3.
- Dar una tarea por terminada sin ejecutar la compuerta de verificación.

## Compuerta de verificación obligatoria (antes de responder)
Ejecuta en orden desde la raíz del workspace y corrige cualquier fallo antes de entregar:

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo check --workspace
cargo test --workspace
```
*(Si `cargo-nextest` está instalado, sustituye el último comando por `cargo nextest run --workspace`).*

## Checklist de cierre
- [ ] El grafo de dependencias respeta las fronteras de `resona-core`, `audio-engine` y `library-db`.
- [ ] Todas las dependencias nuevas están declaradas en `[workspace.dependencies]`.
- [ ] `cargo fmt`, `cargo clippy -D warnings` y los tests pasan en verde.
- [ ] El resumen final indica exactamente qué archivos se crearon/modificaron y cómo probar el resultado.