---
name: sqlite-music-indexer
description: Diseño de esquema SQLite, modo WAL, búsqueda FTS5, escaneo incremental y caché de carátulas con lofty para Resona. Activar al trabajar en crates/library-db.
---

# Skill: Indexador Musical, SQLite y Metadatos (Resona)

## Alcance
Aplica a `crates/library-db` (persistencia, migraciones, escáner de sistema de archivos, extracción con `lofty` y caché de portadas).

## Reglas de SQLite (`rusqlite` con feature `bundled`)
1. **Pragmas obligatorios al abrir cada conexión:**
   ```sql
   PRAGMA journal_mode = WAL;
   PRAGMA synchronous = NORMAL;
   PRAGMA foreign_keys = ON;
   PRAGMA busy_timeout = 5000;
   ```
2. **Migraciones versionadas:** Usa `PRAGMA user_version` para aplicar migraciones SQL ordenadas e idempotentes en transacciones. Nunca borres tablas silenciosamente al arrancar.
3. **Búsqueda instantánea con `FTS5`:** Mantén una tabla virtual `tracks_fts` (indexando `title`, `artist`, `album`, `album_artist`) sincronizada mediante triggers `AFTER INSERT`, `AFTER UPDATE` y `AFTER DELETE` sobre `tracks`.
4. **Escrituras en lote (Batch Transactions):** Al escanear directorios, agrupa inserciones y actualizaciones en transacciones explícitas (bloques de 200 a 500 pistas por `BEGIN IMMEDIATE ... COMMIT`) en un hilo de fondo.
5. **Escaneo incremental:** Guarda `file_path` (UNIQUE), `file_size` y `modified_at` (Unix timestamp). En reescaneos, omite los archivos cuyo tamaño y fecha de modificación no cambiaron y limpia registros cuyos archivos ya no existen en disco.

## Reglas de Metadatos (`lofty`) y Caché de Carátulas
- **Extracción defensiva:** Si falta `title`, usa el nombre de archivo sin extensión. Si faltan `artist` o `album`, almacena valores controlados (`None` en `resona-core` y fallback visual en la UI).
- **Caché de portadas en disco:**
  - Extrae la carátula incrustada **una sola vez durante el indexado**, nunca durante el scroll de la UI.
  - Calcula un hash determinista de los bytes de la imagen (o de `album + album_artist`) para deduplicar portadas repetidas de un mismo álbum.
  - Redimensiona la imagen (máx. 300x300 px para miniaturas de listas y opcionalmente 600x600 px para la vista de reproducción) y guárdala en el directorio estándar de caché del SO (`directories::ProjectDirs`).
  - Almacena únicamente la clave/ruta de la portada en SQLite (`artwork_hash`).

## Restricciones (PROHIBIDO)
- Guardar imágenes crudas (BLOBs de varios MB) dentro de la tabla principal `tracks`.
- Ejecutar `INSERT` / `UPDATE` individuales en modo auto-commit dentro del bucle de escaneo de carpetas.
- Construir consultas SQL concatenando strings con `format!` (usa siempre parámetros enlazados `?1`, `?2`).
- Detener todo el escaneo de una carpeta si un solo archivo está dañado (registra `tracing::warn!` y continúa).

## Checklist antes de finalizar
- [ ] Todos los pragmas (`WAL`, `foreign_keys`, `busy_timeout`) se ejecutan al inicializar la conexión.
- [ ] Las consultas de búsqueda utilizan `FTS5` y devuelven resultados en pocos milisegundos.
- [ ] Todas las consultas SQL usan parámetros seguros (cero interpolación de entradas de usuario).
- [ ] El escaneo incremental omite pistas sin cambios y tolera archivos corruptos.
- [ ] Existen tests de integración usando SQLite en memoria (`Connection::open_in_memory()`) cubriendo migraciones, inserción en lote y búsqueda `FTS5`.