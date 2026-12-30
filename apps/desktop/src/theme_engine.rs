use std::path::PathBuf;
use std::thread::{self, JoinHandle};

use anyhow::{Context, Result};
use crossbeam_channel::{Receiver, Sender, unbounded};
use material_colors::color::Rgb;
use material_colors::image::extract_color;
use material_colors::theme::ThemeBuilder;
use resona_library_db::{ArtworkCache, load_hi_res_cover_rgba};
use slint::{Color, ComponentHandle, Weak};
use tracing::debug;

use crate::{AppWindow, FloatingPlayerWindow, Theme};

const HI_RES_COVER_MAX_DIM: u32 = 600;
const MIN_WCAG_CONTRAST: f64 = 4.5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RgbaColor {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl RgbaColor {
    pub const fn rgba(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r, g, b, a }
    }

    pub const fn rgb(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b, a: 255 }
    }

    pub const fn from_material(c: Rgb) -> Self {
        Self::rgb(c.red, c.green, c.blue)
    }

    pub const fn with_alpha(self, a: u8) -> Self {
        Self { a, ..self }
    }

    pub fn to_slint(self) -> Color {
        Color::from_argb_u8(self.a, self.r, self.g, self.b)
    }
}

/// Paleta completa lista para aplicar sobre `Theme` en Slint.
#[derive(Debug, Clone, Copy)]
pub struct ResonaPalette {
    pub bg_base: RgbaColor,
    pub bg_sidebar: RgbaColor,
    pub bg_surface: RgbaColor,
    pub bg_surface_elevated: RgbaColor,
    pub bg_surface_hover: RgbaColor,
    pub bg_player_bar: RgbaColor,
    pub text_primary: RgbaColor,
    pub text_secondary: RgbaColor,
    pub text_muted: RgbaColor,
    pub border_subtle: RgbaColor,
    pub accent: RgbaColor,
    pub accent_hover: RgbaColor,
    pub accent_soft: RgbaColor,
    pub on_accent: RgbaColor,
    pub cover_placeholder_start: RgbaColor,
    pub cover_placeholder_end: RgbaColor,
    pub track_bar_bg: RgbaColor,
    pub error_bg: RgbaColor,
    pub error_border: RgbaColor,
    pub error_text: RgbaColor,
    pub now_playing_bg_start: RgbaColor,
    pub now_playing_bg_end: RgbaColor,
    pub tooltip_bg: RgbaColor,
    pub tooltip_text: RgbaColor,
    pub modal_backdrop: RgbaColor,
    pub floating_controls_bg: RgbaColor,
}

fn channel_to_linear(channel: u8) -> f64 {
    let s = f64::from(channel) / 255.0;
    if s <= 0.03928 {
        s / 12.92
    } else {
        ((s + 0.055) / 1.055).powf(2.4)
    }
}

fn relative_luminance(c: RgbaColor) -> f64 {
    0.2126 * channel_to_linear(c.r)
        + 0.7152 * channel_to_linear(c.g)
        + 0.0722 * channel_to_linear(c.b)
}

/// Razón de contraste WCAG 2.1 entre dos colores opacos.
pub fn contrast_ratio(a: RgbaColor, b: RgbaColor) -> f64 {
    let l1 = relative_luminance(a);
    let l2 = relative_luminance(b);
    let (hi, lo) = if l1 >= l2 { (l1, l2) } else { (l2, l1) };
    (hi + 0.05) / (lo + 0.05)
}

fn ensure_contrast(fg: RgbaColor, bg: RgbaColor, min_ratio: f64) -> RgbaColor {
    if contrast_ratio(fg, bg) >= min_ratio {
        return fg;
    }
    let white = RgbaColor::rgb(255, 255, 255);
    let black = RgbaColor::rgb(12, 12, 16);
    if contrast_ratio(white, bg) >= contrast_ratio(black, bg) {
        white
    } else {
        black
    }
}

fn blend(base: RgbaColor, tint: RgbaColor, weight: f32) -> RgbaColor {
    let w = weight.clamp(0.0, 1.0);
    let inv = 1.0 - w;
    RgbaColor::rgb(
        (f32::from(base.r) * inv + f32::from(tint.r) * w).round() as u8,
        (f32::from(base.g) * inv + f32::from(tint.g) * w).round() as u8,
        (f32::from(base.b) * inv + f32::from(tint.b) * w).round() as u8,
    )
}

/// Paleta base de Resona (Oscura o Clara) usada cuando el color dinámico está desactivado
/// o cuando la pista actual no tiene carátula.
pub fn base_palette(dark_mode: bool) -> ResonaPalette {
    if dark_mode {
        ResonaPalette {
            bg_base: RgbaColor::rgb(0x12, 0x12, 0x16),
            bg_sidebar: RgbaColor::rgb(0x16, 0x16, 0x1c),
            bg_surface: RgbaColor::rgb(0x1d, 0x1d, 0x25),
            bg_surface_elevated: RgbaColor::rgb(0x25, 0x25, 0x30),
            bg_surface_hover: RgbaColor::rgb(0x2a, 0x2a, 0x37),
            bg_player_bar: RgbaColor::rgb(0x18, 0x18, 0x1f),
            text_primary: RgbaColor::rgb(0xf4, 0xf4, 0xf6),
            text_secondary: RgbaColor::rgb(0xa8, 0xa8, 0xb8),
            text_muted: RgbaColor::rgb(0x6f, 0x6f, 0x82),
            border_subtle: RgbaColor::rgba(0xff, 0xff, 0xff, 0x14),
            accent: RgbaColor::rgb(0xf2, 0x7b, 0x35),
            accent_hover: RgbaColor::rgb(0xff, 0x8e, 0x4d),
            accent_soft: RgbaColor::rgba(0xf2, 0x7b, 0x35, 0x26),
            on_accent: ensure_contrast(
                RgbaColor::rgb(0x14, 0x12, 0x10),
                RgbaColor::rgb(0xf2, 0x7b, 0x35),
                MIN_WCAG_CONTRAST,
            ),
            cover_placeholder_start: RgbaColor::rgb(0x2c, 0x2c, 0x38),
            cover_placeholder_end: RgbaColor::rgb(0x1e, 0x1e, 0x28),
            track_bar_bg: RgbaColor::rgba(0xff, 0xff, 0xff, 0x20),
            error_bg: RgbaColor::rgba(0xe0, 0x52, 0x52, 0x24),
            error_border: RgbaColor::rgba(0xe0, 0x52, 0x52, 0x55),
            error_text: RgbaColor::rgb(0xff, 0x8a, 0x8a),
            now_playing_bg_start: RgbaColor::rgb(0x26, 0x1b, 0x17),
            now_playing_bg_end: RgbaColor::rgb(0x12, 0x12, 0x16),
            tooltip_bg: RgbaColor::rgb(0x25, 0x25, 0x30),
            tooltip_text: RgbaColor::rgb(0xf4, 0xf4, 0xf6),
            modal_backdrop: RgbaColor::rgba(0x00, 0x00, 0x00, 0x8c),
            floating_controls_bg: RgbaColor::rgba(0x12, 0x12, 0x16, 0xa8),
        }
    } else {
        let accent = RgbaColor::rgb(0xc2, 0x4d, 0x0d);
        let bg_surface = RgbaColor::rgb(0xff, 0xff, 0xff);
        ResonaPalette {
            bg_base: RgbaColor::rgb(0xf2, 0xf3, 0xf7),
            bg_sidebar: RgbaColor::rgb(0xf9, 0xf9, 0xfc),
            bg_surface,
            bg_surface_elevated: RgbaColor::rgb(0xed, 0xee, 0xf4),
            bg_surface_hover: RgbaColor::rgb(0xe3, 0xe5, 0xee),
            bg_player_bar: RgbaColor::rgb(0xfc, 0xfc, 0xfe),
            text_primary: ensure_contrast(
                RgbaColor::rgb(0x18, 0x18, 0x1f),
                bg_surface,
                MIN_WCAG_CONTRAST,
            ),
            text_secondary: RgbaColor::rgb(0x4f, 0x51, 0x62),
            text_muted: RgbaColor::rgb(0x6e, 0x71, 0x82),
            border_subtle: RgbaColor::rgba(0x18, 0x18, 0x1f, 0x1a),
            accent,
            accent_hover: RgbaColor::rgb(0xb2, 0x47, 0x0c),
            accent_soft: accent.with_alpha(0x22),
            on_accent: ensure_contrast(RgbaColor::rgb(0xff, 0xff, 0xff), accent, MIN_WCAG_CONTRAST),
            cover_placeholder_start: RgbaColor::rgb(0xe4, 0xe6, 0xef),
            cover_placeholder_end: RgbaColor::rgb(0xd4, 0xd7, 0xe3),
            track_bar_bg: RgbaColor::rgba(0x18, 0x18, 0x1f, 0x22),
            error_bg: RgbaColor::rgba(0xcf, 0x2e, 0x2e, 0x1a),
            error_border: RgbaColor::rgba(0xcf, 0x2e, 0x2e, 0x44),
            error_text: RgbaColor::rgb(0xa3, 0x1b, 0x1b),
            now_playing_bg_start: RgbaColor::rgb(0xfa, 0xe8, 0xdc),
            now_playing_bg_end: RgbaColor::rgb(0xf2, 0xf3, 0xf7),
            tooltip_bg: RgbaColor::rgb(0x22, 0x22, 0x2b),
            tooltip_text: RgbaColor::rgb(0xf7, 0xf7, 0xfa),
            modal_backdrop: RgbaColor::rgba(0x10, 0x12, 0x1c, 0x66),
            floating_controls_bg: RgbaColor::rgba(0xf9, 0xf9, 0xfc, 0xb8),
        }
    }
}

/// Extrae paletas tonales Oscura y Clara desde bytes RGBA usando Material Color Utilities.
pub fn extract_palettes_from_rgba(
    rgba: &[u8],
    width: u32,
    height: u32,
) -> Option<(ResonaPalette, ResonaPalette)> {
    if width == 0 || height == 0 || rgba.len() < (width as usize) * (height as usize) * 4 {
        return None;
    }

    let max_side = width.max(height);
    let step = (max_side / 64).max(1) as usize;
    let w = width as usize;
    let h = height as usize;

    let mut samples = Vec::with_capacity((w / step + 1) * (h / step + 1));
    for y in (0..h).step_by(step) {
        for x in (0..w).step_by(step) {
            let idx = (y * w + x) * 4;
            if rgba[idx + 3] >= 32 {
                samples.push(Rgb::new(rgba[idx], rgba[idx + 1], rgba[idx + 2]));
            }
        }
    }

    if samples.is_empty() {
        return None;
    }

    let source = extract_color(&samples);
    let theme = ThemeBuilder::with_source(source).build();

    let dark_scheme = theme.schemes.dark;
    let dark_primary = RgbaColor::from_material(dark_scheme.primary);
    let dark_bg_raw = RgbaColor::from_material(dark_scheme.surface_container_lowest);
    let dark_surface_raw = RgbaColor::from_material(dark_scheme.surface_container_low);
    let dark_elevated_raw = RgbaColor::from_material(dark_scheme.surface_container);
    let dark_hover_raw = RgbaColor::from_material(dark_scheme.surface_container_high);

    let dark_base = base_palette(true);
    let dark_bg_base = blend(dark_base.bg_base, dark_bg_raw, 0.45);
    let dark_bg_surface = blend(dark_base.bg_surface, dark_surface_raw, 0.45);
    let dark_text_primary = ensure_contrast(
        RgbaColor::from_material(dark_scheme.on_surface),
        dark_bg_surface,
        MIN_WCAG_CONTRAST,
    );
    let dark_on_accent = ensure_contrast(
        RgbaColor::from_material(dark_scheme.on_primary),
        dark_primary,
        MIN_WCAG_CONTRAST,
    );

    let dark = ResonaPalette {
        bg_base: dark_bg_base,
        bg_sidebar: blend(dark_base.bg_sidebar, dark_surface_raw, 0.35),
        bg_surface: dark_bg_surface,
        bg_surface_elevated: blend(dark_base.bg_surface_elevated, dark_elevated_raw, 0.50),
        bg_surface_hover: blend(dark_base.bg_surface_hover, dark_hover_raw, 0.50),
        bg_player_bar: blend(dark_base.bg_player_bar, dark_surface_raw, 0.42),
        text_primary: dark_text_primary,
        text_secondary: blend(dark_text_primary, dark_bg_surface, 0.30),
        text_muted: blend(dark_text_primary, dark_bg_surface, 0.48),
        border_subtle: dark_text_primary.with_alpha(0x18),
        accent: dark_primary,
        accent_hover: blend(dark_primary, RgbaColor::rgb(255, 255, 255), 0.16),
        accent_soft: dark_primary.with_alpha(0x2e),
        on_accent: dark_on_accent,
        cover_placeholder_start: blend(dark_base.cover_placeholder_start, dark_primary, 0.22),
        cover_placeholder_end: dark_bg_base,
        track_bar_bg: dark_text_primary.with_alpha(0x26),
        error_bg: dark_base.error_bg,
        error_border: dark_base.error_border,
        error_text: dark_base.error_text,
        now_playing_bg_start: blend(dark_bg_base, dark_primary, 0.34),
        now_playing_bg_end: dark_bg_base,
        tooltip_bg: blend(dark_base.bg_surface_elevated, dark_elevated_raw, 0.55),
        tooltip_text: dark_text_primary,
        modal_backdrop: dark_base.modal_backdrop,
        floating_controls_bg: dark_bg_base.with_alpha(0xa8),
    };

    let light_scheme = theme.schemes.light;
    let light_primary_raw = RgbaColor::from_material(light_scheme.primary);
    // Garantizar suficiente saturación/contraste en modo claro incluso con carátulas muy claras
    let light_accent = if contrast_ratio(light_primary_raw, RgbaColor::rgb(255, 255, 255)) >= 3.2 {
        light_primary_raw
    } else {
        blend(light_primary_raw, RgbaColor::rgb(24, 24, 32), 0.35)
    };
    let light_base = base_palette(false);
    let light_bg_base = blend(
        light_base.bg_base,
        RgbaColor::from_material(light_scheme.surface_container_low),
        0.50,
    );
    let light_bg_surface = blend(
        RgbaColor::rgb(255, 255, 255),
        RgbaColor::from_material(light_scheme.primary_container),
        0.08,
    );
    let light_text_primary = ensure_contrast(
        RgbaColor::from_material(light_scheme.on_surface),
        light_bg_surface,
        MIN_WCAG_CONTRAST,
    );
    let light_on_accent = ensure_contrast(
        RgbaColor::from_material(light_scheme.on_primary),
        light_accent,
        MIN_WCAG_CONTRAST,
    );

    let light = ResonaPalette {
        bg_base: light_bg_base,
        bg_sidebar: blend(light_base.bg_sidebar, light_accent, 0.04),
        bg_surface: light_bg_surface,
        bg_surface_elevated: blend(light_base.bg_surface_elevated, light_accent, 0.08),
        bg_surface_hover: blend(light_base.bg_surface_hover, light_accent, 0.12),
        bg_player_bar: blend(light_base.bg_player_bar, light_accent, 0.05),
        text_primary: light_text_primary,
        text_secondary: blend(light_text_primary, light_bg_surface, 0.30),
        text_muted: blend(light_text_primary, light_bg_surface, 0.48),
        border_subtle: light_text_primary.with_alpha(0x1c),
        accent: light_accent,
        accent_hover: blend(light_accent, RgbaColor::rgb(0, 0, 0), 0.14),
        accent_soft: light_accent.with_alpha(0x22),
        on_accent: light_on_accent,
        cover_placeholder_start: blend(light_base.cover_placeholder_start, light_accent, 0.18),
        cover_placeholder_end: light_bg_base,
        track_bar_bg: light_text_primary.with_alpha(0x22),
        error_bg: light_base.error_bg,
        error_border: light_base.error_border,
        error_text: light_base.error_text,
        now_playing_bg_start: blend(light_bg_base, light_accent, 0.24),
        now_playing_bg_end: light_bg_base,
        tooltip_bg: light_base.tooltip_bg,
        tooltip_text: light_base.tooltip_text,
        modal_backdrop: light_base.modal_backdrop,
        floating_controls_bg: light_bg_surface.with_alpha(0xb8),
    };

    Some((dark, light))
}

fn apply_palette_to_theme(theme: Theme<'_>, palette: &ResonaPalette) {
    theme.set_bg_base(palette.bg_base.to_slint());
    theme.set_bg_sidebar(palette.bg_sidebar.to_slint());
    theme.set_bg_surface(palette.bg_surface.to_slint());
    theme.set_bg_surface_elevated(palette.bg_surface_elevated.to_slint());
    theme.set_bg_surface_hover(palette.bg_surface_hover.to_slint());
    theme.set_bg_player_bar(palette.bg_player_bar.to_slint());
    theme.set_text_primary(palette.text_primary.to_slint());
    theme.set_text_secondary(palette.text_secondary.to_slint());
    theme.set_text_muted(palette.text_muted.to_slint());
    theme.set_border_subtle(palette.border_subtle.to_slint());
    theme.set_accent(palette.accent.to_slint());
    theme.set_accent_hover(palette.accent_hover.to_slint());
    theme.set_accent_soft(palette.accent_soft.to_slint());
    theme.set_on_accent(palette.on_accent.to_slint());
    theme.set_cover_placeholder_start(palette.cover_placeholder_start.to_slint());
    theme.set_cover_placeholder_end(palette.cover_placeholder_end.to_slint());
    theme.set_track_bar_bg(palette.track_bar_bg.to_slint());
    theme.set_error_bg(palette.error_bg.to_slint());
    theme.set_error_border(palette.error_border.to_slint());
    theme.set_error_text(palette.error_text.to_slint());
    theme.set_now_playing_bg_start(palette.now_playing_bg_start.to_slint());
    theme.set_now_playing_bg_end(palette.now_playing_bg_end.to_slint());
    theme.set_tooltip_bg(palette.tooltip_bg.to_slint());
    theme.set_tooltip_text(palette.tooltip_text.to_slint());
    theme.set_modal_backdrop(palette.modal_backdrop.to_slint());
    theme.set_floating_controls_bg(palette.floating_controls_bg.to_slint());
}

/// Aplica todos los tokens de color de `palette` sobre el singleton global `Theme`.
pub fn apply_palette(ui: &AppWindow, palette: &ResonaPalette) {
    apply_palette_to_theme(ui.global::<Theme>(), palette);
}

/// Aplica todos los tokens de color de `palette` sobre el reproductor flotante.
pub fn apply_palette_to_floating(floating: &FloatingPlayerWindow, palette: &ResonaPalette) {
    apply_palette_to_theme(floating.global::<Theme>(), palette);
}

pub struct ThemeRequest {
    pub track_id: i64,
    pub audio_path: PathBuf,
    pub artwork_hash: Option<String>,
}

pub struct ThemeUpdate {
    pub track_id: i64,
    pub hi_res_cover: Option<(u32, u32, Vec<u8>)>,
    pub palettes: Option<(ResonaPalette, ResonaPalette)>,
}

/// Arranca el hilo de fondo `"resona-theme-worker"` que carga carátulas en alta resolución
/// y calcula las paletas Material sin bloquear ni la UI ni el audio.
pub fn spawn_theme_worker(
    artwork_cache: ArtworkCache,
    ui_weak: Weak<AppWindow>,
) -> Result<(Sender<ThemeRequest>, Receiver<ThemeUpdate>, JoinHandle<()>)> {
    let (req_tx, req_rx) = unbounded::<ThemeRequest>();
    let (res_tx, res_rx) = unbounded::<ThemeUpdate>();

    let handle = thread::Builder::new()
        .name("resona-theme-worker".into())
        .spawn(move || {
            while let Ok(mut req) = req_rx.recv() {
                // Coalescer solicitudes rápidas cuando el usuario pulsa Siguiente varias veces.
                while let Ok(newer) = req_rx.try_recv() {
                    req = newer;
                }

                let hi_res_cover = load_hi_res_cover_rgba(
                    &req.audio_path,
                    &artwork_cache,
                    req.artwork_hash.as_deref(),
                    HI_RES_COVER_MAX_DIM,
                );
                let palettes = hi_res_cover
                    .as_ref()
                    .and_then(|(w, h, rgba)| extract_palettes_from_rgba(rgba, *w, *h));

                debug!(
                    track_id = req.track_id,
                    has_cover = hi_res_cover.is_some(),
                    has_palette = palettes.is_some(),
                    "Paleta dinámica y portada procesadas"
                );

                let _ = res_tx.send(ThemeUpdate {
                    track_id: req.track_id,
                    hi_res_cover,
                    palettes,
                });

                let ui_weak = ui_weak.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_weak.upgrade() {
                        ui.invoke_drain_theme_updates();
                    }
                });
            }
        })
        .context("No se pudo iniciar el hilo de tema dinámico")?;

    Ok((req_tx, res_rx, handle))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_palette_legible(label: &str, p: &ResonaPalette) {
        let accent_c = contrast_ratio(p.accent, p.on_accent);
        let text_c = contrast_ratio(p.bg_surface, p.text_primary);
        assert!(
            accent_c >= MIN_WCAG_CONTRAST,
            "{label}: contraste acento insuficiente ({accent_c:.2})"
        );
        assert!(
            text_c >= MIN_WCAG_CONTRAST,
            "{label}: contraste texto/superficie insuficiente ({text_c:.2})"
        );
    }

    #[test]
    fn base_palettes_meet_wcag_contrast() {
        assert_palette_legible("base dark", &base_palette(true));
        assert_palette_legible("base light", &base_palette(false));
    }

    #[test]
    fn extracted_palettes_stay_legible_for_extreme_covers() {
        let cases = [
            ("solid white", [255u8, 255, 255, 255]),
            ("solid black", [0, 0, 0, 255]),
            ("bright yellow", [255, 240, 40, 255]),
            ("deep blue", [15, 35, 160, 255]),
            ("crimson", [200, 30, 50, 255]),
        ];

        for (name, pixel) in cases {
            let mut rgba = Vec::with_capacity(16 * 16 * 4);
            for _ in 0..(16 * 16) {
                rgba.extend_from_slice(&pixel);
            }
            let (dark, light) =
                extract_palettes_from_rgba(&rgba, 16, 16).expect("palette extracted");
            assert_palette_legible(&format!("{name} (dark)"), &dark);
            assert_palette_legible(&format!("{name} (light)"), &light);
        }
    }
}
