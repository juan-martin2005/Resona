---
name: slint-resona-ui
description: Reglas de diseño, arquitectura de componentes y rendimiento en Slint 1.x para replicar la estética moderna en Resona. Activar al crear o modificar archivos .slint o el puente visual en apps/desktop.
---

# Skill: Slint UI & Estética (Resona)

## Alcance
Aplica a todo archivo dentro de `apps/desktop/ui/` y al módulo de enlace visual en `apps/desktop/src/`.

## Reglas de diseño (Lenguaje visual)
1. **Tokens centralizados en `Theme`:** Todos los colores, radios, tipografía y espaciados deben leerse de `export global Theme` definido en `apps/desktop/ui/theme.slint`.
   - Superficies mínimas: `bg-base`, `bg-sidebar`, `bg-surface`, `bg-surface-hover`, `bg-player-bar`.
   - Texto y acentos: `text-primary`, `text-secondary`, `text-muted`, `accent`, `accent-soft`, `on-accent`, `border-subtle`.
   - Radios consistentes: `radius-sm` (6px para filas/botones pequeños), `radius-md` (12px para tarjetas y carátulas), `radius-lg` (16px para paneles principales).
2. **Estructura de 3 zonas:**
   - Barra lateral izquierda fija/colapsable (navegación: Inicio, Canciones, Álbumes, Artistas, Playlists, Ajustes).
   - Panel central principal con bordes redondeados y scroll fluido.
   - Barra inferior fija de reproducción con 3 bloques: izquierda (carátula + título/artista), centro (controles + barra de progreso con tiempos), derecha (volumen, cola, letras/opciones).
3. **Paleta dinámica lista para transición:** Usa `animate background, color, border-color { duration: 250ms; easing: ease-in-out; }` en los contenedores que dependan de `Theme.accent` o `Theme.bg-base` para suavizar el cambio de color al cambiar de álbum.

## Reglas técnicas de Slint 1.x
- **Compilación por `build.rs`:** Usa `slint_build::compile_with_config("ui/app.slint", config)` con `with_bundled_translations("translations")` en `apps/desktop/build.rs` y `slint::include_modules!();` en Rust.
- **UI puramente declarativa:** Los archivos `.slint` solo definen estado visual (`in property`, `in-out property`) y eventos (`callback`). Toda lógica de filtrado, ordenamiento, formateo complejo de negocio o I/O vive en Rust.
- **Virtualización obligatoria:** Toda lista de canciones, álbumes o artistas debe renderizarse con `ListView` (o un modelo virtualizado respaldado por `slint::Model` / `Rc<VecModel<T>>` en Rust).
- **Componentes reutilizables:** Divide la interfaz en archivos pequeños dentro de `apps/desktop/ui/components/` (`sidebar.slint`, `player_bar.slint`, `track_row.slint`, `cover_art.slint`).

## Crate
- material-color-utils
- souvlaki
- notify
- rfd
- crossbeam-channel
- tracing + tracing-subscriber
- directories


## Restricciones (PROHIBIDO)
- **Hardcodear colores hexadecimales (`#121212`, `#ffffff`) fuera de `theme.slint`.**
- Dibujar paths SVG manuales para íconos o usar emojis/símbolos Unicode como botones de acción.
- Escribir texto visible directamente sin `@tr("...")` en archivos `.slint`.
- Usar `for item in items` dentro de un `Flickable` para colecciones que puedan superar 50 elementos (destruye el rendimiento al abrir bibliotecas grandes).
- Ejecutar lecturas de disco, SQLite o decodificación de imágenes directamente dentro de un callback de Slint en el hilo de UI.
- Usar sintaxis deprecada de Slint 0.x o la macro `slint!` para la ventana principal.

## Íconos (Lucide Icons) e i18n (reglas permanentes)
- **Íconos vectoriales:** Usa exclusivamente `Icons` (`apps/desktop/ui/icons.slint`, alimentado por SVGs oficiales de Lucide en `apps/desktop/assets/icons/ui/`) junto con `IconButton` (`apps/desktop/ui/components/icon_button.slint`) usando `Image { colorize: ... }` ligado a tokens de `Theme` para que respondan a modo Oscuro, modo Claro y paleta dinámica por carátula.
- **Internacionalización (`@tr`):** Envuelve **todo** texto visible en `apps/desktop/ui/` con `@tr("...")` usando inglés como idioma base (con plurales `@tr("{n} ..." | "{n} ..." % n)` donde corresponda), manteniendo `apps/desktop/build.rs` configurado con `with_bundled_translations("translations")` y actualizando `apps/desktop/translations/es/LC_MESSAGES/resona.po` para cada nueva cadena. Los textos/errores generados en Rust se mapean en `apps/desktop/src/i18n.rs`, manteniendo `resona-core` libre de traducciones.

## Checklist antes de finalizar
- [ ] Ningún archivo `.slint` fuera de `theme.slint` contiene colores literales.
- [ ] Todos los botones e íconos de UI usan `Icons` + `IconButton` (Lucide SVGs con `colorize`), sin paths SVG inventados ni emojis.
- [ ] Todo texto visible en `apps/desktop/ui/` usa `@tr("...")` y tiene entrada correspondiente en `apps/desktop/translations/es/LC_MESSAGES/resona.po`.
- [ ] Las listas de canciones usan `ListView` con un struct plano (`TrackItem`) definido en Slint.
- [ ] Todos los botones y controles exponen `callback` claros conectados en Rust.
- [ ] La ventana redimensiona correctamente sin solapamientos ni textos cortados sin `overflow: elide`.
- [ ] `cargo check -p resona` compila sin warnings de `slint-build`.