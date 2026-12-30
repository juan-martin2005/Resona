#[cfg(any(target_os = "windows", test))]
use resona_core::Track;

#[cfg(any(target_os = "windows", test))]
use crate::i18n::{self, EffectiveLang};

#[cfg(any(target_os = "windows", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TaskbarGlyph {
    Previous,
    Play,
    Pause,
    Next,
}

/// Codifica un texto en UTF-16 terminado en `\0` dentro del búfer fijo de `THUMBBUTTON.szTip`.
#[cfg(any(target_os = "windows", test))]
fn encode_tooltip_utf16(text: &str) -> [u16; 260] {
    let mut buf = [0u16; 260];
    let mut len = 0usize;
    for ch in text.chars() {
        let mut tmp = [0u16; 2];
        let units = ch.encode_utf16(&mut tmp);
        if len + units.len() >= buf.len() {
            break;
        }
        buf[len..len + units.len()].copy_from_slice(units);
        len += units.len();
    }
    buf
}

#[cfg(any(target_os = "windows", test))]
fn format_thumbnail_tooltip(track: Option<&Track>, lang: EffectiveLang) -> String {
    match track {
        Some(t) => format!("{} — {}", t.title, i18n::display_track_artist(t, lang)),
        None => "Resona".to_owned(),
    }
}

#[cfg(any(target_os = "windows", test))]
fn point_in_triangle(p: (f32, f32), a: (f32, f32), b: (f32, f32), c: (f32, f32)) -> bool {
    let sign = |p1: (f32, f32), p2: (f32, f32), p3: (f32, f32)| {
        (p1.0 - p3.0) * (p2.1 - p3.1) - (p2.0 - p3.0) * (p1.1 - p3.1)
    };
    let d1 = sign(p, a, b);
    let d2 = sign(p, b, c);
    let d3 = sign(p, c, a);
    let has_neg = d1 < 0.0 || d2 < 0.0 || d3 < 0.0;
    let has_pos = d1 > 0.0 || d2 > 0.0 || d3 > 0.0;
    !(has_neg && has_pos)
}

#[cfg(any(target_os = "windows", test))]
fn glyph_covers(glyph: TaskbarGlyph, u: f32, v: f32) -> bool {
    match glyph {
        TaskbarGlyph::Play => point_in_triangle((u, v), (0.28, 0.16), (0.28, 0.84), (0.80, 0.50)),
        TaskbarGlyph::Pause => {
            let left = (0.24..=0.42).contains(&u) && (0.18..=0.82).contains(&v);
            let right = (0.58..=0.76).contains(&u) && (0.18..=0.82).contains(&v);
            left || right
        }
        TaskbarGlyph::Previous => {
            let bar = (0.20..=0.31).contains(&u) && (0.20..=0.80).contains(&v);
            let tri = point_in_triangle((u, v), (0.78, 0.20), (0.78, 0.80), (0.34, 0.50));
            bar || tri
        }
        TaskbarGlyph::Next => {
            let bar = (0.69..=0.80).contains(&u) && (0.20..=0.80).contains(&v);
            let tri = point_in_triangle((u, v), (0.22, 0.20), (0.22, 0.80), (0.66, 0.50));
            bar || tri
        }
    }
}

/// Rasteriza un ícono blanco con antialiasing 4×4 en formato RGBA8 (`size × size`).
#[cfg(any(target_os = "windows", test))]
fn render_icon_rgba(glyph: TaskbarGlyph, size: usize) -> Vec<u8> {
    let mut out = vec![0u8; size * size * 4];
    if size == 0 {
        return out;
    }

    let inv_size = 1.0 / size as f32;
    let sub_offsets = [0.125f32, 0.375, 0.625, 0.875];
    for y in 0..size {
        for x in 0..size {
            let mut hits = 0u32;
            for oy in sub_offsets {
                for ox in sub_offsets {
                    let u = (x as f32 + ox) * inv_size;
                    let v = (y as f32 + oy) * inv_size;
                    if glyph_covers(glyph, u, v) {
                        hits += 1;
                    }
                }
            }
            let alpha = ((hits * 255) / 16) as u8;
            let idx = (y * size + x) * 4;
            out[idx] = 255;
            out[idx + 1] = 255;
            out[idx + 2] = 255;
            out[idx + 3] = alpha;
        }
    }
    out
}

#[cfg(target_os = "windows")]
mod platform {
    use std::ffi::c_void;
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::ptr;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use resona_core::{PlaybackState, Track};
    use slint::{ComponentHandle, Weak};
    use tracing::{info, warn};
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RPC_E_CHANGED_MODE, WPARAM};
    use windows::Win32::Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateBitmap, CreateDIBSection, DIB_RGB_COLORS,
        DeleteObject, HGDIOBJ,
    };
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
    };
    use windows::Win32::UI::Shell::{
        DefSubclassProc, ITaskbarList3, RemoveWindowSubclass, SetWindowSubclass, THB_FLAGS,
        THB_ICON, THB_TOOLTIP, THBF_ENABLED, THBN_CLICKED, THUMBBUTTON, TaskbarList,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateIconIndirect, DestroyIcon, GetSystemMetrics, HICON, ICONINFO, RegisterWindowMessageW,
        SM_CXSMICON, WM_COMMAND, WM_NCDESTROY,
    };
    use windows::core::{PCWSTR, w};

    use super::{TaskbarGlyph, encode_tooltip_utf16, format_thumbnail_tooltip, render_icon_rgba};
    use crate::AppWindow;
    use crate::i18n::{self, EffectiveLang};

    const BTN_PREV: u32 = 1001;
    const BTN_PLAY_PAUSE: u32 = 1002;
    const BTN_NEXT: u32 = 1003;
    const SUBCLASS_UID: usize = 0x5245_534F_4E41;

    struct SubclassData {
        ui_weak: Weak<AppWindow>,
        taskbar_created_msg: u32,
        reclaimed: AtomicBool,
    }

    fn extract_win32_hwnd(ui: &AppWindow) -> Option<HWND> {
        let handle = ui.window().window_handle();
        let raw = handle.window_handle().ok()?;
        match raw.as_raw() {
            RawWindowHandle::Win32(win32) => Some(HWND(win32.hwnd.get() as *mut c_void)),
            _ => None,
        }
    }

    fn create_hicon_from_rgba(size: i32, rgba: &[u8]) -> Option<HICON> {
        let pixel_count = (size as usize).checked_mul(size as usize)?;
        if rgba.len() != pixel_count * 4 {
            return None;
        }

        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: size,
                // Altura negativa para DIB top-down (coordenadas coinciden con RGBA).
                biHeight: -size,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };

        let mut bits: *mut c_void = ptr::null_mut();
        // SAFETY: parámetros válidos para crear un DIB 32bpp en memoria.
        let color_bmp =
            unsafe { CreateDIBSection(None, &bmi, DIB_RGB_COLORS, &mut bits, None, 0) }.ok()?;
        if bits.is_null() {
            // SAFETY: color_bmp es un handle GDI válido recién creado.
            let _ = unsafe { DeleteObject(HGDIOBJ(color_bmp.0)) };
            return None;
        }

        // SAFETY: `bits` apunta a `pixel_count * 4` bytes asignados por `CreateDIBSection`.
        unsafe {
            let dst = std::slice::from_raw_parts_mut(bits.cast::<u8>(), pixel_count * 4);
            for i in 0..pixel_count {
                let s = i * 4;
                // RGBA -> BGRA premultiplicado.
                let a = rgba[s + 3] as u32;
                dst[s] = ((rgba[s + 2] as u32 * a) / 255) as u8;
                dst[s + 1] = ((rgba[s + 1] as u32 * a) / 255) as u8;
                dst[s + 2] = ((rgba[s] as u32 * a) / 255) as u8;
                dst[s + 3] = rgba[s + 3];
            }
        }

        let stride = ((size as usize).div_ceil(16)) * 2;
        let mask_bits = vec![0u8; stride * (size as usize)];
        // SAFETY: buffer de máscara monocroma dimensionado con alineación de 16 bits.
        let mask_bmp = unsafe { CreateBitmap(size, size, 1, 1, Some(mask_bits.as_ptr().cast())) };
        if mask_bmp.is_invalid() {
            // SAFETY: color_bmp sigue siendo válido.
            let _ = unsafe { DeleteObject(HGDIOBJ(color_bmp.0)) };
            return None;
        }

        let info = ICONINFO {
            fIcon: true.into(),
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: mask_bmp,
            hbmColor: color_bmp,
        };
        // SAFETY: `info` contiene bitmaps válidos que permanecen vivos durante la llamada.
        let icon = unsafe { CreateIconIndirect(&info) }.ok();

        // SAFETY: `CreateIconIndirect` duplica los bitmaps; liberamos los originales.
        unsafe {
            let _ = DeleteObject(HGDIOBJ(mask_bmp.0));
            let _ = DeleteObject(HGDIOBJ(color_bmp.0));
        }

        icon
    }

    unsafe extern "system" fn subclass_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
        _uid: usize,
        dwrefdata: usize,
    ) -> LRESULT {
        let result = catch_unwind(AssertUnwindSafe(|| {
            if dwrefdata == 0 {
                // SAFETY: delega al siguiente procedimiento en la cadena.
                return unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
            }

            // SAFETY: `dwrefdata` proviene de `Arc::into_raw` en `TaskbarControls::new`
            // y solo se libera una vez usando `reclaimed` en `WM_NCDESTROY` o `Drop`.
            let data = unsafe { &*(dwrefdata as *const SubclassData) };

            if msg == WM_COMMAND && (((wparam.0 >> 16) & 0xFFFF) as u32) == THBN_CLICKED {
                let btn_id = (wparam.0 & 0xFFFF) as u32;
                let ui_weak = data.ui_weak.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(ui) = ui_weak.upgrade() else {
                        return;
                    };
                    match btn_id {
                        BTN_PREV => ui.invoke_previous_track(),
                        BTN_PLAY_PAUSE => ui.invoke_toggle_play(),
                        BTN_NEXT => ui.invoke_next_track(),
                        _ => {}
                    }
                });
                return LRESULT(0);
            }

            if data.taskbar_created_msg != 0 && msg == data.taskbar_created_msg {
                let ui_weak = data.ui_weak.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_weak.upgrade() {
                        ui.invoke_taskbar_reattach();
                    }
                });
            }

            if msg == WM_NCDESTROY {
                // SAFETY: desinstalamos el subclass antes de que se destruya el HWND.
                let removed =
                    unsafe { RemoveWindowSubclass(hwnd, Some(subclass_proc), SUBCLASS_UID) };
                if removed.as_bool() && !data.reclaimed.swap(true, Ordering::AcqRel) {
                    // SAFETY: reclamamos el `Arc` una sola vez.
                    let _ = unsafe { Arc::from_raw(dwrefdata as *const SubclassData) };
                }
            }

            // SAFETY: delega al siguiente procedimiento en la cadena.
            unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
        }));

        result.unwrap_or_else(|_| {
            // SAFETY: respaldo seguro para evitar propagar pánicos por FFI.
            unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
        })
    }

    pub struct TaskbarControls {
        hwnd: HWND,
        taskbar: ITaskbarList3,
        icon_prev: HICON,
        icon_play: HICON,
        icon_pause: HICON,
        icon_next: HICON,
        is_playing: bool,
        lang: EffectiveLang,
        subclass_ptr: usize,
        subclass_installed: bool,
    }

    impl TaskbarControls {
        pub fn new(ui: &AppWindow, is_playing: bool, lang: EffectiveLang) -> Option<Self> {
            let hwnd = extract_win32_hwnd(ui)?;

            // SAFETY: COM STA requerido para `ITaskbarList3` en el hilo de UI.
            let coinit = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
            if coinit.is_err() && coinit != RPC_E_CHANGED_MODE {
                warn!(hr = ?coinit, "No se pudo inicializar COM para la barra de tareas");
                return None;
            }

            // SAFETY: instancia oficial del shell de Windows.
            let taskbar: ITaskbarList3 =
                match unsafe { CoCreateInstance(&TaskbarList, None, CLSCTX_INPROC_SERVER) } {
                    Ok(tb) => tb,
                    Err(err) => {
                        warn!(%err, "No se pudo crear ITaskbarList3");
                        return None;
                    }
                };
            // SAFETY: inicialización obligatoria antes de usar otros métodos.
            if let Err(err) = unsafe { taskbar.HrInit() } {
                warn!(%err, "Fallo HrInit en ITaskbarList3");
                return None;
            }

            // SAFETY: consulta de métrica global del sistema.
            let icon_size = unsafe { GetSystemMetrics(SM_CXSMICON) }.clamp(16, 48);
            let sz = icon_size as usize;
            let icon_prev =
                create_hicon_from_rgba(icon_size, &render_icon_rgba(TaskbarGlyph::Previous, sz));
            let icon_play =
                create_hicon_from_rgba(icon_size, &render_icon_rgba(TaskbarGlyph::Play, sz));
            let icon_pause =
                create_hicon_from_rgba(icon_size, &render_icon_rgba(TaskbarGlyph::Pause, sz));
            let icon_next =
                create_hicon_from_rgba(icon_size, &render_icon_rgba(TaskbarGlyph::Next, sz));

            let (Some(icon_prev), Some(icon_play), Some(icon_pause), Some(icon_next)) =
                (icon_prev, icon_play, icon_pause, icon_next)
            else {
                for icon in [icon_prev, icon_play, icon_pause, icon_next]
                    .into_iter()
                    .flatten()
                {
                    // SAFETY: libera íconos creados parcialmente.
                    let _ = unsafe { DestroyIcon(icon) };
                }
                warn!("No se pudieron crear los íconos de vista previa de la barra de tareas");
                return None;
            };

            // SAFETY: mensaje registrado estándar del shell cuando Explorer reinicia la barra.
            let taskbar_created_msg = unsafe { RegisterWindowMessageW(w!("TaskbarButtonCreated")) };

            let data = Arc::new(SubclassData {
                ui_weak: ui.as_weak(),
                taskbar_created_msg,
                reclaimed: AtomicBool::new(false),
            });
            let subclass_ptr = Arc::into_raw(data) as usize;

            // SAFETY: `hwnd` pertenece al hilo de UI actual y `subclass_ptr` vive hasta `RemoveWindowSubclass`.
            let installed =
                unsafe { SetWindowSubclass(hwnd, Some(subclass_proc), SUBCLASS_UID, subclass_ptr) }
                    .as_bool();
            if !installed {
                // SAFETY: si no se instaló el subclass, recuperamos el `Arc` inmediatamente.
                let _ = unsafe { Arc::from_raw(subclass_ptr as *const SubclassData) };
                unsafe {
                    let _ = DestroyIcon(icon_prev);
                    let _ = DestroyIcon(icon_play);
                    let _ = DestroyIcon(icon_pause);
                    let _ = DestroyIcon(icon_next);
                }
                warn!("No se pudo instalar el subclass para Thumbnail Preview Controls");
                return None;
            }

            let controller = Self {
                hwnd,
                taskbar,
                icon_prev,
                icon_play,
                icon_pause,
                icon_next,
                is_playing,
                lang,
                subclass_ptr,
                subclass_installed: true,
            };

            controller.add_buttons();
            info!("Controles de vista previa en barra de tareas (Windows) habilitados");
            Some(controller)
        }

        fn build_buttons(&self) -> [THUMBBUTTON; 3] {
            let mask = THB_ICON | THB_TOOLTIP | THB_FLAGS;
            let (play_icon, play_tip) = if self.is_playing {
                (self.icon_pause, i18n::taskbar_pause(self.lang))
            } else {
                (self.icon_play, i18n::taskbar_play(self.lang))
            };
            [
                THUMBBUTTON {
                    dwMask: mask,
                    iId: BTN_PREV,
                    iBitmap: 0,
                    hIcon: self.icon_prev,
                    szTip: encode_tooltip_utf16(i18n::taskbar_previous(self.lang)),
                    dwFlags: THBF_ENABLED,
                },
                THUMBBUTTON {
                    dwMask: mask,
                    iId: BTN_PLAY_PAUSE,
                    iBitmap: 0,
                    hIcon: play_icon,
                    szTip: encode_tooltip_utf16(play_tip),
                    dwFlags: THBF_ENABLED,
                },
                THUMBBUTTON {
                    dwMask: mask,
                    iId: BTN_NEXT,
                    iBitmap: 0,
                    hIcon: self.icon_next,
                    szTip: encode_tooltip_utf16(i18n::taskbar_next(self.lang)),
                    dwFlags: THBF_ENABLED,
                },
            ]
        }

        fn add_buttons(&self) {
            let buttons = self.build_buttons();
            // SAFETY: `self.hwnd` y los handles `HICON` son válidos durante toda la vida de `self`.
            if let Err(err) = unsafe { self.taskbar.ThumbBarAddButtons(self.hwnd, &buttons) } {
                warn!(%err, "No se pudieron añadir botones de vista previa a la barra de tareas");
            }
        }

        fn update_buttons(&self) {
            let buttons = self.build_buttons();
            // SAFETY: `self.hwnd` y los handles `HICON` son válidos.
            if let Err(err) = unsafe { self.taskbar.ThumbBarUpdateButtons(self.hwnd, &buttons) } {
                warn!(%err, "No se pudieron actualizar botones de vista previa de la barra de tareas");
            }
        }

        pub fn on_taskbar_created(
            &mut self,
            state: PlaybackState,
            track: Option<&Track>,
            lang: EffectiveLang,
        ) {
            self.is_playing = state == PlaybackState::Playing;
            self.lang = lang;
            self.add_buttons();
            self.sync_track(track, lang);
        }

        pub fn sync_playback(&mut self, state: PlaybackState) {
            let playing = state == PlaybackState::Playing;
            if self.is_playing != playing {
                self.is_playing = playing;
                self.update_buttons();
            }
        }

        pub fn sync_track(&mut self, track: Option<&Track>, lang: EffectiveLang) {
            self.lang = lang;
            let text = format_thumbnail_tooltip(track, lang);
            let mut wide: Vec<u16> = text.encode_utf16().collect();
            wide.push(0);
            // SAFETY: `wide` termina en `\0` y vive durante toda la llamada.
            if let Err(err) = unsafe {
                self.taskbar
                    .SetThumbnailTooltip(self.hwnd, PCWSTR::from_raw(wide.as_ptr()))
            } {
                warn!(%err, "No se pudo actualizar el tooltip de la vista previa en barra de tareas");
            }
        }

        pub fn sync_language(&mut self, lang: EffectiveLang, track: Option<&Track>) {
            self.lang = lang;
            self.update_buttons();
            self.sync_track(track, lang);
        }
    }

    impl Drop for TaskbarControls {
        fn drop(&mut self) {
            if self.subclass_installed {
                self.subclass_installed = false;
                // SAFETY: intentamos desinstalar el subclass; si ya se quitó en `WM_NCDESTROY`,
                // `removed` será `false` y no liberaremos el `Arc` dos veces.
                let removed =
                    unsafe { RemoveWindowSubclass(self.hwnd, Some(subclass_proc), SUBCLASS_UID) };
                if removed.as_bool() && self.subclass_ptr != 0 {
                    // SAFETY: `subclass_ptr` apunta a un `Arc<SubclassData>` vivo.
                    let data = unsafe { &*(self.subclass_ptr as *const SubclassData) };
                    if !data.reclaimed.swap(true, Ordering::AcqRel) {
                        let _ = unsafe { Arc::from_raw(self.subclass_ptr as *const SubclassData) };
                    }
                }
            }
            // SAFETY: los 4 handles `HICON` son propiedad exclusiva de `self`.
            unsafe {
                let _ = DestroyIcon(self.icon_prev);
                let _ = DestroyIcon(self.icon_play);
                let _ = DestroyIcon(self.icon_pause);
                let _ = DestroyIcon(self.icon_next);
            }
        }
    }
}

#[cfg(not(target_os = "windows"))]
mod platform {
    use resona_core::{PlaybackState, Track};

    use crate::AppWindow;
    use crate::i18n::EffectiveLang;

    pub struct TaskbarControls;

    impl TaskbarControls {
        pub fn new(_ui: &AppWindow, _is_playing: bool, _lang: EffectiveLang) -> Option<Self> {
            None
        }

        pub fn on_taskbar_created(
            &mut self,
            _state: PlaybackState,
            _track: Option<&Track>,
            _lang: EffectiveLang,
        ) {
        }

        pub fn sync_playback(&mut self, _state: PlaybackState) {}

        pub fn sync_track(&mut self, _track: Option<&Track>, _lang: EffectiveLang) {}

        pub fn sync_language(&mut self, _lang: EffectiveLang, _track: Option<&Track>) {}
    }
}

pub use platform::TaskbarControls;

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    #[test]
    fn renders_non_empty_icons_for_all_glyphs() {
        for glyph in [
            TaskbarGlyph::Previous,
            TaskbarGlyph::Play,
            TaskbarGlyph::Pause,
            TaskbarGlyph::Next,
        ] {
            let rgba = render_icon_rgba(glyph, 24);
            assert_eq!(rgba.len(), 24 * 24 * 4);
            let opaque_pixels = rgba.as_chunks::<4>().0.iter().filter(|p| p[3] > 0).count();
            assert!(opaque_pixels > 20, "glyph {glyph:?} rendered empty");
            assert!(opaque_pixels < 24 * 24, "glyph {glyph:?} filled entire box");
        }
    }

    #[test]
    fn encodes_tooltip_utf16_with_null_termination_and_safe_truncation() {
        let short = encode_tooltip_utf16("Canción — José");
        let nul_pos = short.iter().position(|&u| u == 0).expect("null terminator");
        let decoded = String::from_utf16(&short[..nul_pos]).expect("valid utf-16");
        assert_eq!(decoded, "Canción — José");

        let long_text = "é".repeat(400);
        let truncated = encode_tooltip_utf16(&long_text);
        assert_eq!(truncated[259], 0, "buffer must remain null-terminated");
        assert!(truncated.iter().take(259).all(|&u| u != 0));
    }

    #[test]
    fn formats_thumbnail_tooltip_for_active_and_empty_track() {
        assert_eq!(format_thumbnail_tooltip(None, EffectiveLang::Es), "Resona");
        let track = Track {
            id: 1,
            path: PathBuf::from("demo.flac"),
            title: "Luz de Luna".to_owned(),
            artist: Some("Artista".to_owned()),
            album: None,
            album_artist: None,
            track_number: None,
            duration_ms: 10_000,
            artwork_hash: None,
        };
        assert_eq!(
            format_thumbnail_tooltip(Some(&track), EffectiveLang::Es),
            "Luz de Luna — Artista"
        );
    }
}
