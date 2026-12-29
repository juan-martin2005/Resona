---
name: rust-audio-concurrency
description: Patrones de concurrencia segura, hilo dedicado de audio y puente Slint Event Loop para Resona. Activar al trabajar en crates/audio-engine o al conectar reproducción con la UI.
---

# Skill: Motor de Audio y Concurrencia Segura (Resona)

## Alcance
Aplica a `crates/audio-engine` y al código de sincronización de estado entre audio y UI en `apps/desktop`.

## Arquitectura obligatoria
1. **Hilo dedicado del SO:** El motor de audio corre en su propio `std::thread::Builder::new().name("resona-audio".into())`. Nunca ejecutes el `OutputStream` / `Sink` de `rodio` en el hilo principal de Slint.
2. **Comunicación estricta por canales (`crossbeam-channel`):**
   - Entrada al motor: `Receiver<PlayerCommand>` (`LoadAndPlay`, `Play`, `Pause`, `Stop`, `Seek`, `SetVolume`, `Shutdown`).
   - Salida hacia la app: `Sender<PlayerEvent>` (`StateChanged`, `TrackLoaded`, `Progress`, `TrackEnded`, `VolumeChanged`, `Error`).
3. **Encapsulamiento detrás de `resona-core`:** Implementa el puerto/trait definido en `resona-core`. Los detalles internos de `rodio` (`symphonia-all`) no deben filtrarse en las firmas públicas para permitir una futura migración a `symphonia` + `cpal` + `rubato` (ecualizador/gapless) sin tocar la UI.
4. **Puente seguro hacia Slint:**
   - Captura siempre `let ui_weak = ui.as_weak();` antes de moverlo al hilo observador de eventos.
   - Toda actualización de propiedades Slint debe ocurrir dentro de `slint::invoke_from_event_loop(move || { if let Some(ui) = ui_weak.upgrade() { ... } })`.
5. **Throttling de progreso:** Emite `PlayerEvent::Progress { position_ms, duration_ms }` con una cadencia controlada (cada 200–250 ms) y solo cuando el estado es `Playing`.

## Manejo de errores y ciclo de vida
- Si un archivo está corrupto, movido o en un formato no soportado, captura el error, registra con `tracing::error!`, emite `PlayerEvent::Error(String)` y mantén vivo el hilo de audio listo para la siguiente pista.
- Implementa cierre limpio: al cerrar la ventana de la app, envía `PlayerCommand::Shutdown` y haz `join()` con timeout razonable o suelta los canales para evitar procesos huérfanos en Windows/Linux/macOS.

## Restricciones (PROHIBIDO)
- Usar `.unwrap()`, `.expect()` o `panic!()` en rutas de decodificación, apertura de dispositivos de audio o lectura de archivos.
- Enviar instancias fuertes de `AppWindow` o tipos de Slint a hilos secundarios.
- Mantener un `Mutex` bloqueado mientras se invoca `invoke_from_event_loop` o mientras se decodifica un archivo.
- Emitir eventos de progreso en cada tick del buffer de audio (satura el event loop de la UI).

## Checklist antes de finalizar
- [ ] Cero `.unwrap()` / `.expect()` en código de producción de `crates/audio-engine`.
- [ ] El hilo de audio sobrevive a un archivo inexistente o corrupto y notifica `PlayerEvent::Error`.
- [ ] Los controles de la UI (`Play`, `Pause`, `Seek`, `Volume`) solo envían comandos por canal y retornan de inmediato sin bloquear.
- [ ] `PlaybackState` se mantiene sincronizado incluso cuando una pista termina de forma natural (`TrackEnded`).
- [ ] Existen tests unitarios para la máquina de estados y el manejo de comandos.