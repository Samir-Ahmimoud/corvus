//! Sistema de temas, paletas cromáticas, tipografías y helpers visuales para `corvus-desktop`.

use std::path::Path;
use std::sync::Arc;

use egui::style::TextStyle;
use egui::{
    Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Margin, RichText, Shadow,
    Stroke, Visuals,
};
use serde::{Deserialize, Serialize};

/// Preajustes visuales de tema disponibles para la interfaz de escritorio.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum ThemePreset {
    #[default]
    OrcaDark,
    OrcaMidnight,
    CarbonMono,
    NordicFrost,
    PaperLight,
    WarmSand,
}

impl ThemePreset {
    /// Lista ordenada de todos los preajustes de tema disponibles.
    pub const ALL: [Self; 6] = [
        Self::OrcaDark,
        Self::OrcaMidnight,
        Self::CarbonMono,
        Self::NordicFrost,
        Self::PaperLight,
        Self::WarmSand,
    ];

    /// Etiqueta legible para mostrar en el selector de tema.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::OrcaDark => "Corvus Dark",
            Self::OrcaMidnight => "Corvus Midnight",
            Self::CarbonMono => "Carbon Mono",
            Self::NordicFrost => "Nordic Frost",
            Self::PaperLight => "Paper Light",
            Self::WarmSand => "Warm Sand",
        }
    }

    /// Indica si el tema utiliza una superficie base oscura.
    #[must_use]
    pub const fn is_dark(self) -> bool {
        !matches!(self, Self::PaperLight | Self::WarmSand)
    }

    /// Devuelve la paleta cromática completa correspondiente al preajuste.
    #[must_use]
    pub const fn palette(self) -> ThemePalette {
        match self {
            Self::OrcaDark => ThemePalette {
                bg_canvas: Color32::from_rgb(15, 17, 23),
                bg_sidebar: Color32::from_rgb(19, 23, 32),
                bg_card: Color32::from_rgb(24, 29, 40),
                bg_elevated: Color32::from_rgb(31, 38, 52),
                bg_input: Color32::from_rgb(12, 15, 20),
                border: Color32::from_rgb(48, 56, 74),
                border_subtle: Color32::from_rgb(39, 45, 59),
                text_primary: Color32::from_rgb(230, 237, 243),
                text_secondary: Color32::from_rgb(157, 167, 184),
                text_muted: Color32::from_rgb(110, 120, 138),
                accent: Color32::from_rgb(76, 154, 255),
                accent_soft: Color32::from_rgb(26, 45, 74),
                success: Color32::from_rgb(63, 185, 80),
                warning: Color32::from_rgb(227, 179, 65),
                danger: Color32::from_rgb(248, 81, 73),
                magenta: Color32::from_rgb(188, 140, 255),
                user_bubble: Color32::from_rgb(24, 42, 68),
                assistant_bubble: Color32::from_rgb(24, 29, 40),
            },
            Self::OrcaMidnight => ThemePalette {
                bg_canvas: Color32::from_rgb(9, 11, 16),
                bg_sidebar: Color32::from_rgb(13, 16, 24),
                bg_card: Color32::from_rgb(18, 22, 33),
                bg_elevated: Color32::from_rgb(25, 31, 46),
                bg_input: Color32::from_rgb(7, 9, 14),
                border: Color32::from_rgb(43, 52, 74),
                border_subtle: Color32::from_rgb(30, 36, 51),
                text_primary: Color32::from_rgb(236, 242, 248),
                text_secondary: Color32::from_rgb(155, 166, 188),
                text_muted: Color32::from_rgb(102, 114, 138),
                accent: Color32::from_rgb(56, 189, 248),
                accent_soft: Color32::from_rgb(19, 46, 66),
                success: Color32::from_rgb(52, 211, 153),
                warning: Color32::from_rgb(251, 191, 36),
                danger: Color32::from_rgb(251, 113, 133),
                magenta: Color32::from_rgb(192, 132, 252),
                user_bubble: Color32::from_rgb(18, 41, 61),
                assistant_bubble: Color32::from_rgb(18, 22, 33),
            },
            Self::CarbonMono => ThemePalette {
                bg_canvas: Color32::from_rgb(18, 18, 20),
                bg_sidebar: Color32::from_rgb(23, 23, 26),
                bg_card: Color32::from_rgb(29, 29, 33),
                bg_elevated: Color32::from_rgb(39, 39, 44),
                bg_input: Color32::from_rgb(14, 14, 16),
                border: Color32::from_rgb(62, 62, 70),
                border_subtle: Color32::from_rgb(44, 44, 50),
                text_primary: Color32::from_rgb(240, 240, 242),
                text_secondary: Color32::from_rgb(165, 165, 175),
                text_muted: Color32::from_rgb(118, 118, 128),
                accent: Color32::from_rgb(220, 222, 228),
                accent_soft: Color32::from_rgb(48, 48, 56),
                success: Color32::from_rgb(74, 222, 128),
                warning: Color32::from_rgb(250, 204, 21),
                danger: Color32::from_rgb(248, 113, 113),
                magenta: Color32::from_rgb(216, 180, 254),
                user_bubble: Color32::from_rgb(38, 38, 44),
                assistant_bubble: Color32::from_rgb(28, 28, 32),
            },
            Self::NordicFrost => ThemePalette {
                bg_canvas: Color32::from_rgb(26, 32, 43),
                bg_sidebar: Color32::from_rgb(31, 38, 51),
                bg_card: Color32::from_rgb(38, 46, 61),
                bg_elevated: Color32::from_rgb(46, 56, 74),
                bg_input: Color32::from_rgb(22, 27, 36),
                border: Color32::from_rgb(67, 79, 102),
                border_subtle: Color32::from_rgb(51, 61, 79),
                text_primary: Color32::from_rgb(236, 239, 244),
                text_secondary: Color32::from_rgb(180, 190, 208),
                text_muted: Color32::from_rgb(129, 141, 163),
                accent: Color32::from_rgb(136, 192, 208),
                accent_soft: Color32::from_rgb(42, 64, 82),
                success: Color32::from_rgb(163, 190, 140),
                warning: Color32::from_rgb(235, 203, 139),
                danger: Color32::from_rgb(191, 97, 106),
                magenta: Color32::from_rgb(180, 142, 173),
                user_bubble: Color32::from_rgb(42, 58, 78),
                assistant_bubble: Color32::from_rgb(38, 46, 61),
            },
            Self::PaperLight => ThemePalette {
                bg_canvas: Color32::from_rgb(246, 248, 250),
                bg_sidebar: Color32::from_rgb(239, 243, 248),
                bg_card: Color32::from_rgb(255, 255, 255),
                bg_elevated: Color32::from_rgb(241, 245, 249),
                bg_input: Color32::from_rgb(255, 255, 255),
                border: Color32::from_rgb(208, 215, 222),
                border_subtle: Color32::from_rgb(226, 232, 240),
                text_primary: Color32::from_rgb(24, 30, 41),
                text_secondary: Color32::from_rgb(75, 85, 99),
                text_muted: Color32::from_rgb(110, 122, 138),
                accent: Color32::from_rgb(37, 99, 235),
                accent_soft: Color32::from_rgb(219, 234, 254),
                success: Color32::from_rgb(22, 163, 74),
                warning: Color32::from_rgb(180, 110, 10),
                danger: Color32::from_rgb(220, 38, 38),
                magenta: Color32::from_rgb(147, 51, 234),
                user_bubble: Color32::from_rgb(235, 243, 255),
                assistant_bubble: Color32::from_rgb(255, 255, 255),
            },
            Self::WarmSand => ThemePalette {
                bg_canvas: Color32::from_rgb(247, 243, 234),
                bg_sidebar: Color32::from_rgb(240, 234, 222),
                bg_card: Color32::from_rgb(253, 251, 246),
                bg_elevated: Color32::from_rgb(235, 228, 214),
                bg_input: Color32::from_rgb(255, 254, 250),
                border: Color32::from_rgb(212, 202, 184),
                border_subtle: Color32::from_rgb(227, 219, 204),
                text_primary: Color32::from_rgb(44, 38, 30),
                text_secondary: Color32::from_rgb(96, 86, 72),
                text_muted: Color32::from_rgb(135, 123, 106),
                accent: Color32::from_rgb(180, 83, 9),
                accent_soft: Color32::from_rgb(247, 228, 204),
                success: Color32::from_rgb(21, 128, 61),
                warning: Color32::from_rgb(161, 98, 7),
                danger: Color32::from_rgb(185, 28, 28),
                magenta: Color32::from_rgb(134, 58, 148),
                user_bubble: Color32::from_rgb(245, 235, 218),
                assistant_bubble: Color32::from_rgb(253, 251, 246),
            },
        }
    }
}

/// Paleta semántica de colores para superficies, bordes, tipografía y estados de `corvus-desktop`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThemePalette {
    pub bg_canvas: Color32,
    pub bg_sidebar: Color32,
    pub bg_card: Color32,
    pub bg_elevated: Color32,
    pub bg_input: Color32,
    pub border: Color32,
    pub border_subtle: Color32,
    pub text_primary: Color32,
    pub text_secondary: Color32,
    pub text_muted: Color32,
    pub accent: Color32,
    pub accent_soft: Color32,
    pub success: Color32,
    pub warning: Color32,
    pub danger: Color32,
    pub magenta: Color32,
    pub user_bubble: Color32,
    pub assistant_bubble: Color32,
}

/// Preajustes de tipografía proporcional para la interfaz de escritorio.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum UiFontPreset {
    #[default]
    NotoSans,
    Lato,
    DejaVuSans,
    LiberationSans,
    Ubuntu,
    Default,
    Custom,
}

impl UiFontPreset {
    /// Lista ordenada de preajustes tipográficos de interfaz.
    pub const ALL: [Self; 7] = [
        Self::NotoSans,
        Self::Lato,
        Self::DejaVuSans,
        Self::LiberationSans,
        Self::Ubuntu,
        Self::Default,
        Self::Custom,
    ];

    /// Nombre visible del preajuste de fuente UI.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::NotoSans => "Noto Sans (Limpia)",
            Self::Lato => "Lato Medium",
            Self::DejaVuSans => "DejaVu Sans",
            Self::LiberationSans => "Liberation Sans",
            Self::Ubuntu => "Noto Sans Display",
            Self::Default => "Predeterminada (egui)",
            Self::Custom => "Personalizada (.ttf)",
        }
    }

    /// Ruta del sistema donde suele residir la fuente TTF estática si aplica.
    #[must_use]
    pub const fn system_path(self) -> Option<&'static str> {
        match self {
            Self::NotoSans => Some("/usr/share/fonts/truetype/noto/NotoSans-Regular.ttf"),
            Self::Lato => Some("/usr/share/fonts/truetype/lato/Lato-Medium.ttf"),
            Self::DejaVuSans => Some("/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf"),
            Self::LiberationSans => {
                Some("/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf")
            }
            Self::Ubuntu => Some("/usr/share/fonts/truetype/noto/NotoSansDisplay-Regular.ttf"),
            Self::Default | Self::Custom => None,
        }
    }
}

/// Preajustes de tipografía monoespaciada para diffs, código, rutas y eventos.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum MonoFontPreset {
    #[default]
    DejaVuSansMono,
    NotoMono,
    LiberationMono,
    UbuntuMono,
    Default,
    Custom,
}

impl MonoFontPreset {
    /// Lista ordenada de preajustes tipográficos monoespaciados.
    pub const ALL: [Self; 6] = [
        Self::DejaVuSansMono,
        Self::NotoMono,
        Self::LiberationMono,
        Self::UbuntuMono,
        Self::Default,
        Self::Custom,
    ];

    /// Nombre visible del preajuste monoespaciado.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::DejaVuSansMono => "DejaVu Sans Mono (Nítida)",
            Self::NotoMono => "Noto Sans Mono",
            Self::LiberationMono => "Liberation Mono",
            Self::UbuntuMono => "Noto Mono Classic",
            Self::Default => "Predeterminada (Hack)",
            Self::Custom => "Personalizada (.ttf)",
        }
    }

    /// Ruta del sistema donde suele residir la fuente monoespaciada TTF estática si aplica.
    #[must_use]
    pub const fn system_path(self) -> Option<&'static str> {
        match self {
            Self::DejaVuSansMono => Some("/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf"),
            Self::NotoMono => Some("/usr/share/fonts/truetype/noto/NotoSansMono-Regular.ttf"),
            Self::LiberationMono => {
                Some("/usr/share/fonts/truetype/liberation/LiberationMono-Regular.ttf")
            }
            Self::UbuntuMono => Some("/usr/share/fonts/truetype/noto/NotoMono-Regular.ttf"),
            Self::Default | Self::Custom => None,
        }
    }
}

/// Densidad espacial de paneles, tarjetas y controles en la interfaz.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum LayoutDensity {
    Compact,
    #[default]
    Comfortable,
    Spacious,
}

impl LayoutDensity {
    /// Lista ordenada de niveles de densidad disponibles.
    pub const ALL: [Self; 3] = [Self::Compact, Self::Comfortable, Self::Spacious];

    /// Etiqueta legible del nivel de densidad.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Compact => "Compacta",
            Self::Comfortable => "Cómoda",
            Self::Spacious => "Espaciosa",
        }
    }

    /// Separación base entre elementos en píxeles lógicos.
    #[must_use]
    pub const fn item_gap(self) -> f32 {
        match self {
            Self::Compact => 4.0,
            Self::Comfortable => 8.0,
            Self::Spacious => 12.0,
        }
    }

    /// Relleno interior de tarjetas según la densidad activa.
    #[must_use]
    pub const fn card_pad(self) -> i8 {
        match self {
            Self::Compact => 8,
            Self::Comfortable => 12,
            Self::Spacious => 16,
        }
    }
}

/// Configuración persistible de apariencia, tipografías y densidad visual.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppearanceSettings {
    pub theme: ThemePreset,
    pub ui_font: UiFontPreset,
    pub mono_font: MonoFontPreset,
    pub custom_ui_font_path: String,
    pub custom_mono_font_path: String,
    pub ui_font_size: f32,
    pub code_font_size: f32,
    pub density: LayoutDensity,
}

impl Default for AppearanceSettings {
    fn default() -> Self {
        Self {
            theme: ThemePreset::default(),
            ui_font: UiFontPreset::default(),
            mono_font: MonoFontPreset::default(),
            custom_ui_font_path: String::new(),
            custom_mono_font_path: String::new(),
            ui_font_size: 14.5,
            code_font_size: 13.5,
            density: LayoutDensity::default(),
        }
    }
}

/// Aplica el tema, espaciado y escala tipográfica de `settings` al contexto `egui`.
pub fn apply_theme_to_ctx(ctx: &egui::Context, settings: &AppearanceSettings) {
    let palette = settings.theme.palette();
    let is_dark = settings.theme.is_dark();
    let radius = CornerRadius::same(8);

    let mut style = egui::Style::default();
    let mut visuals = if is_dark {
        Visuals::dark()
    } else {
        Visuals::light()
    };

    visuals.dark_mode = is_dark;
    visuals.panel_fill = palette.bg_canvas;
    visuals.window_fill = palette.bg_card;
    visuals.window_stroke = Stroke::new(1.0, palette.border);
    visuals.extreme_bg_color = palette.bg_input;
    visuals.faint_bg_color = palette.bg_elevated;
    visuals.code_bg_color = palette.bg_elevated;
    visuals.hyperlink_color = palette.accent;
    visuals.warn_fg_color = palette.warning;
    visuals.error_fg_color = palette.danger;
    visuals.selection.bg_fill = palette.accent_soft;
    visuals.selection.stroke = Stroke::new(1.0, palette.accent);
    visuals.window_corner_radius = radius;
    visuals.menu_corner_radius = radius;

    for (widget, bg_fill, weak_bg_fill, bg_stroke, fg_stroke, expansion) in [
        (
            &mut visuals.widgets.noninteractive,
            palette.bg_card,
            palette.bg_sidebar,
            Stroke::new(1.0, palette.border_subtle),
            Stroke::new(1.0, palette.text_secondary),
            0.0,
        ),
        (
            &mut visuals.widgets.inactive,
            palette.bg_elevated,
            palette.bg_card,
            Stroke::new(1.0, palette.border),
            Stroke::new(1.0, palette.text_primary),
            0.0,
        ),
        (
            &mut visuals.widgets.hovered,
            palette.bg_elevated,
            palette.accent_soft,
            Stroke::new(1.0, palette.accent),
            Stroke::new(1.5, palette.text_primary),
            1.0,
        ),
        (
            &mut visuals.widgets.active,
            palette.accent_soft,
            palette.accent_soft,
            Stroke::new(1.5, palette.accent),
            Stroke::new(1.5, palette.text_primary),
            1.0,
        ),
        (
            &mut visuals.widgets.open,
            palette.bg_elevated,
            palette.bg_card,
            Stroke::new(1.0, palette.accent),
            Stroke::new(1.0, palette.text_primary),
            0.0,
        ),
    ] {
        widget.bg_fill = bg_fill;
        widget.weak_bg_fill = weak_bg_fill;
        widget.bg_stroke = bg_stroke;
        widget.corner_radius = radius;
        widget.fg_stroke = fg_stroke;
        widget.expansion = expansion;
    }

    style.visuals = visuals;

    let gap = settings.density.item_gap();
    style.spacing.item_spacing = egui::vec2(gap, gap);
    style.spacing.button_padding = egui::vec2(gap + 4.0, (gap * 0.5).max(4.0));

    let ui_size = settings.ui_font_size.clamp(11.0, 22.0);
    let code_size = settings.code_font_size.clamp(10.0, 22.0);
    style.text_styles.insert(
        TextStyle::Small,
        FontId::new((ui_size - 2.0).max(10.0), FontFamily::Proportional),
    );
    style.text_styles.insert(
        TextStyle::Body,
        FontId::new(ui_size, FontFamily::Proportional),
    );
    style.text_styles.insert(
        TextStyle::Button,
        FontId::new(ui_size, FontFamily::Proportional),
    );
    style.text_styles.insert(
        TextStyle::Heading,
        FontId::new(ui_size + 4.0, FontFamily::Proportional),
    );
    style.text_styles.insert(
        TextStyle::Monospace,
        FontId::new(code_size, FontFamily::Monospace),
    );

    let egui_theme = if is_dark {
        egui::Theme::Dark
    } else {
        egui::Theme::Light
    };
    ctx.set_theme(egui_theme);
    let shared_style = Arc::new(style);
    ctx.set_style_of(egui::Theme::Dark, Arc::clone(&shared_style));
    ctx.set_style_of(egui::Theme::Light, shared_style);
}

/// Carga las tipografías configuradas en `settings` y devuelve un aviso si alguna fuente personalizada falla.
pub fn apply_fonts_to_ctx(ctx: &egui::Context, settings: &AppearanceSettings) -> Option<String> {
    let mut defs = FontDefinitions::default();
    let mut warnings = Vec::new();

    if let Some(warn) = apply_font_slot(
        &mut defs,
        FontFamily::Proportional,
        "corvus_ui_font",
        settings.ui_font.system_path(),
        settings.ui_font == UiFontPreset::Custom,
        &settings.custom_ui_font_path,
        "UI",
    ) {
        warnings.push(warn);
    }

    if let Some(warn) = apply_font_slot(
        &mut defs,
        FontFamily::Monospace,
        "corvus_mono_font",
        settings.mono_font.system_path(),
        settings.mono_font == MonoFontPreset::Custom,
        &settings.custom_mono_font_path,
        "monoespaciada",
    ) {
        warnings.push(warn);
    }

    ctx.set_fonts(defs);
    (!warnings.is_empty()).then(|| warnings.join(" | "))
}

fn apply_font_slot(
    defs: &mut FontDefinitions,
    family: FontFamily,
    font_key: &str,
    system_path: Option<&'static str>,
    is_custom: bool,
    custom_path: &str,
    slot_label: &str,
) -> Option<String> {
    if is_custom {
        let trimmed = custom_path.trim();
        if trimmed.is_empty() {
            return Some(format!(
                "La ruta de la fuente {slot_label} personalizada está vacía."
            ));
        }
        let path = Path::new(trimmed);
        match std::fs::read(path) {
            Ok(bytes) if !bytes.is_empty() => {
                insert_font_front(defs, family, font_key, bytes);
                None
            }
            Ok(_) => Some(format!(
                "El archivo de fuente {slot_label} '{}' está vacío.",
                path.display()
            )),
            Err(err) => Some(format!(
                "No se pudo cargar la fuente {slot_label} '{}': {err}",
                path.display()
            )),
        }
    } else if let Some(sys_path) = system_path {
        if let Ok(bytes) = std::fs::read(sys_path)
            && !bytes.is_empty()
        {
            insert_font_front(defs, family, font_key, bytes);
        }
        None
    } else {
        None
    }
}

fn insert_font_front(
    defs: &mut FontDefinitions,
    family: FontFamily,
    font_key: &str,
    bytes: Vec<u8>,
) {
    defs.font_data
        .insert(font_key.to_string(), Arc::new(FontData::from_owned(bytes)));
    let list = defs.families.entry(family).or_default();
    list.retain(|existing| existing != font_key);
    list.insert(0, font_key.to_string());
}

/// Construye el marco estándar de tarjeta adaptando el relleno a la densidad elegida.
pub fn card_frame(palette: &ThemePalette, density: LayoutDensity) -> egui::Frame {
    egui::Frame::default()
        .fill(palette.bg_card)
        .stroke(Stroke::new(1.0, palette.border_subtle))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::same(density.card_pad()))
        .shadow(Shadow::NONE)
}

/// Construye un marco elevado para cabeceras, barras o bloques destacados.
pub fn elevated_frame(palette: &ThemePalette) -> egui::Frame {
    egui::Frame::default()
        .fill(palette.bg_elevated)
        .stroke(Stroke::new(1.0, palette.border))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::same(12))
        .shadow(Shadow::NONE)
}

/// Construye un marco tipo burbuja conversacional con fondo y borde personalizados.
pub fn bubble_frame(fill: Color32, border: Color32) -> egui::Frame {
    egui::Frame::default()
        .fill(fill)
        .stroke(Stroke::new(1.0, border))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::symmetric(12, 8))
        .shadow(Shadow::NONE)
}

/// Dibuja una insignia tipo píldora con texto compacto y colores explícitos.
pub fn pill_badge(ui: &mut egui::Ui, text: &str, bg: Color32, fg: Color32) {
    egui::Frame::default()
        .fill(bg)
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::symmetric(8, 2))
        .shadow(Shadow::NONE)
        .show(ui, |ui| {
            ui.label(RichText::new(text).color(fg).small().strong());
        });
}

/// Dibuja un punto indicador de estado con descripción flotante opcional.
pub fn status_dot(ui: &mut egui::Ui, color: Color32, tooltip: &str) {
    let (rect, response) = ui.allocate_exact_size(egui::vec2(10.0, 10.0), egui::Sense::hover());
    if ui.is_rect_visible(rect) {
        ui.painter().circle_filled(rect.center(), 4.0, color);
    }
    if !tooltip.is_empty() {
        response.on_hover_text(tooltip);
    }
}

/// Construye un botón de acción primaria estilizado con el color de acento del tema.
pub fn accent_button<'a>(text: &str, palette: &ThemePalette) -> egui::Button<'a> {
    let fg = contrasting_fg(palette.accent);
    egui::Button::new(RichText::new(text).color(fg).strong())
        .fill(palette.accent)
        .stroke(Stroke::new(1.0, palette.accent))
        .corner_radius(CornerRadius::same(8))
}

fn contrasting_fg(bg: Color32) -> Color32 {
    let luminance =
        0.299 * f32::from(bg.r()) + 0.587 * f32::from(bg.g()) + 0.114 * f32::from(bg.b());
    if luminance > 160.0 {
        Color32::from_rgb(15, 17, 23)
    } else {
        Color32::from_rgb(248, 250, 252)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    fn perceived_brightness(color: Color32) -> f32 {
        0.299 * f32::from(color.r()) + 0.587 * f32::from(color.g()) + 0.114 * f32::from(color.b())
    }

    #[test]
    fn all_theme_presets_have_unique_labels_and_valid_palettes() {
        let mut labels = HashSet::new();

        for preset in ThemePreset::ALL {
            assert!(labels.insert(preset.label()));
            let palette = preset.palette();
            assert_ne!(palette.text_primary, palette.bg_canvas);
            assert_ne!(palette.user_bubble, palette.assistant_bubble);
            assert_ne!(palette.accent, palette.bg_card);

            let canvas_lum = perceived_brightness(palette.bg_canvas);
            if preset.is_dark() {
                assert!(
                    canvas_lum < 60.0,
                    "{} debe tener fondo oscuro (lum={canvas_lum})",
                    preset.label()
                );
            } else {
                assert!(
                    canvas_lum > 200.0,
                    "{} debe tener fondo claro (lum={canvas_lum})",
                    preset.label()
                );
            }
        }

        assert_eq!(labels.len(), ThemePreset::ALL.len());
    }

    #[test]
    fn apply_theme_to_ctx_sets_visuals_spacing_and_clamped_typography() {
        let ctx = egui::Context::default();
        let settings = AppearanceSettings {
            theme: ThemePreset::PaperLight,
            ui_font_size: 4.0,
            code_font_size: 42.0,
            density: LayoutDensity::Spacious,
            ..Default::default()
        };

        apply_theme_to_ctx(&ctx, &settings);

        let style = ctx.style_of(egui::Theme::Light);
        let palette = ThemePreset::PaperLight.palette();
        assert!(!style.visuals.dark_mode);
        assert_eq!(style.visuals.panel_fill, palette.bg_canvas);
        assert_eq!(style.visuals.window_fill, palette.bg_card);
        assert_eq!(style.spacing.item_spacing, egui::vec2(12.0, 12.0));
        assert_eq!(
            style.text_styles.get(&TextStyle::Body).map(|f| f.size),
            Some(11.0)
        );
        assert_eq!(
            style.text_styles.get(&TextStyle::Monospace).map(|f| f.size),
            Some(22.0)
        );

        let output = ctx.run_ui(egui::RawInput::default(), |ui| {
            card_frame(&palette, settings.density).show(ui, |ui| {
                pill_badge(ui, "OK", palette.accent_soft, palette.accent);
                status_dot(ui, palette.success, "Conectado");
                let _ = ui.add(accent_button("Ejecutar", &palette));
            });
            elevated_frame(&palette).show(ui, |ui| {
                bubble_frame(palette.user_bubble, palette.border).show(ui, |ui| {
                    ui.label("Mensaje de usuario");
                });
            });
        });
        assert!(!output.shapes.is_empty());
        output.drop_without_applying_deltas();
    }

    #[test]
    fn apply_fonts_to_ctx_reports_missing_custom_font_and_accepts_defaults() {
        let ctx = egui::Context::default();

        let defaults = AppearanceSettings {
            ui_font: UiFontPreset::Default,
            mono_font: MonoFontPreset::Default,
            ..Default::default()
        };
        assert_eq!(apply_fonts_to_ctx(&ctx, &defaults), None);

        let missing_custom = AppearanceSettings {
            ui_font: UiFontPreset::Custom,
            custom_ui_font_path: "/ruta/inexistente/corvus-font-missing.ttf".to_string(),
            mono_font: MonoFontPreset::Default,
            ..Default::default()
        };
        let warning = apply_fonts_to_ctx(&ctx, &missing_custom);
        assert!(
            warning
                .as_deref()
                .is_some_and(|msg| msg.contains("corvus-font-missing.ttf"))
        );

        let empty_mono_custom = AppearanceSettings {
            ui_font: UiFontPreset::Default,
            mono_font: MonoFontPreset::Custom,
            custom_mono_font_path: "   ".to_string(),
            ..Default::default()
        };
        assert!(apply_fonts_to_ctx(&ctx, &empty_mono_custom).is_some());
    }

    #[test]
    fn appearance_settings_serde_roundtrip_and_density_presets() {
        let original = AppearanceSettings {
            theme: ThemePreset::NordicFrost,
            ui_font: UiFontPreset::Ubuntu,
            mono_font: MonoFontPreset::DejaVuSansMono,
            custom_ui_font_path: String::new(),
            custom_mono_font_path: String::new(),
            ui_font_size: 15.0,
            code_font_size: 14.0,
            density: LayoutDensity::Compact,
        };

        let json = serde_json::to_string(&original).expect("serializar AppearanceSettings");
        let decoded: AppearanceSettings =
            serde_json::from_str(&json).expect("deserializar AppearanceSettings");
        assert_eq!(decoded, original);

        let partial: AppearanceSettings =
            serde_json::from_str("{}").expect("deserializar defaults parciales");
        assert_eq!(partial, AppearanceSettings::default());

        assert!(LayoutDensity::Compact.item_gap() < LayoutDensity::Comfortable.item_gap());
        assert!(LayoutDensity::Comfortable.item_gap() < LayoutDensity::Spacious.item_gap());
        assert!(LayoutDensity::Compact.card_pad() < LayoutDensity::Spacious.card_pad());
    }
}
