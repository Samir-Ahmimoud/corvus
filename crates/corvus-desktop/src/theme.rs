//! Sistema de temas, paletas cromáticas, tipografías y helpers visuales para `corvus-desktop`.

use std::path::Path;
use std::sync::Arc;

use egui::style::TextStyle;
use egui::{
    Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Margin, RichText, Shadow,
    Stroke, Visuals,
};
use serde::{Deserialize, Serialize};

/// Preajustes visuales de tema Bohemian disponibles para la interfaz de escritorio.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[allow(clippy::enum_variant_names)]
pub enum ThemePreset {
    #[default]
    #[serde(alias = "OrcaDark")]
    BohemianEspresso,
    #[serde(alias = "OrcaMidnight")]
    BohemianTerracottaDusk,
    #[serde(alias = "CarbonMono", alias = "NordicFrost")]
    BohemianVelvetIndigo,
    #[serde(alias = "PaperLight")]
    BohemianParchment,
    BohemianSageStudio,
    #[serde(alias = "WarmSand")]
    BohemianOchreSun,
}

impl ThemePreset {
    /// Lista ordenada de todos los preajustes de tema disponibles.
    pub const ALL: [Self; 6] = [
        Self::BohemianEspresso,
        Self::BohemianTerracottaDusk,
        Self::BohemianVelvetIndigo,
        Self::BohemianParchment,
        Self::BohemianSageStudio,
        Self::BohemianOchreSun,
    ];

    /// Etiqueta legible para mostrar en el selector de tema.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::BohemianEspresso => "Bohemian Espresso",
            Self::BohemianTerracottaDusk => "Bohemian Terracotta Dusk",
            Self::BohemianVelvetIndigo => "Bohemian Velvet Indigo",
            Self::BohemianParchment => "Bohemian Parchment",
            Self::BohemianSageStudio => "Bohemian Sage Studio",
            Self::BohemianOchreSun => "Bohemian Ochre Sun",
        }
    }

    /// Indica si el tema utiliza una superficie base oscura.
    #[must_use]
    pub const fn is_dark(self) -> bool {
        matches!(
            self,
            Self::BohemianEspresso | Self::BohemianTerracottaDusk | Self::BohemianVelvetIndigo
        )
    }

    /// Devuelve la paleta cromática completa correspondiente al preajuste.
    #[must_use]
    pub const fn palette(self) -> ThemePalette {
        match self {
            Self::BohemianEspresso => ThemePalette {
                bg_canvas: Color32::from_rgb(23, 18, 15),
                bg_sidebar: Color32::from_rgb(29, 23, 19),
                bg_card: Color32::from_rgb(38, 31, 26),
                bg_elevated: Color32::from_rgb(50, 41, 35),
                bg_input: Color32::from_rgb(17, 13, 11),
                border: Color32::from_rgb(76, 62, 53),
                border_subtle: Color32::from_rgb(56, 45, 38),
                text_primary: Color32::from_rgb(247, 238, 220),
                text_secondary: Color32::from_rgb(200, 184, 164),
                text_muted: Color32::from_rgb(143, 126, 108),
                accent: Color32::from_rgb(217, 114, 72),
                accent_soft: Color32::from_rgb(61, 36, 27),
                success: Color32::from_rgb(122, 168, 116),
                warning: Color32::from_rgb(229, 178, 76),
                danger: Color32::from_rgb(212, 92, 82),
                magenta: Color32::from_rgb(194, 132, 154),
                user_bubble: Color32::from_rgb(51, 34, 26),
                assistant_bubble: Color32::from_rgb(38, 31, 26),
            },
            Self::BohemianTerracottaDusk => ThemePalette {
                bg_canvas: Color32::from_rgb(30, 20, 17),
                bg_sidebar: Color32::from_rgb(38, 25, 21),
                bg_card: Color32::from_rgb(48, 32, 27),
                bg_elevated: Color32::from_rgb(61, 41, 34),
                bg_input: Color32::from_rgb(22, 14, 12),
                border: Color32::from_rgb(94, 64, 54),
                border_subtle: Color32::from_rgb(69, 46, 39),
                text_primary: Color32::from_rgb(251, 240, 226),
                text_secondary: Color32::from_rgb(212, 184, 166),
                text_muted: Color32::from_rgb(156, 126, 110),
                accent: Color32::from_rgb(232, 168, 69),
                accent_soft: Color32::from_rgb(74, 49, 25),
                success: Color32::from_rgb(130, 173, 112),
                warning: Color32::from_rgb(234, 179, 70),
                danger: Color32::from_rgb(224, 98, 83),
                magenta: Color32::from_rgb(208, 141, 163),
                user_bubble: Color32::from_rgb(65, 39, 30),
                assistant_bubble: Color32::from_rgb(48, 32, 27),
            },
            Self::BohemianVelvetIndigo => ThemePalette {
                bg_canvas: Color32::from_rgb(21, 20, 31),
                bg_sidebar: Color32::from_rgb(27, 26, 41),
                bg_card: Color32::from_rgb(35, 33, 52),
                bg_elevated: Color32::from_rgb(46, 43, 66),
                bg_input: Color32::from_rgb(15, 14, 23),
                border: Color32::from_rgb(71, 66, 99),
                border_subtle: Color32::from_rgb(52, 48, 74),
                text_primary: Color32::from_rgb(244, 239, 230),
                text_secondary: Color32::from_rgb(190, 182, 201),
                text_muted: Color32::from_rgb(136, 128, 156),
                accent: Color32::from_rgb(217, 164, 82),
                accent_soft: Color32::from_rgb(60, 50, 36),
                success: Color32::from_rgb(117, 176, 149),
                warning: Color32::from_rgb(230, 181, 92),
                danger: Color32::from_rgb(217, 107, 117),
                magenta: Color32::from_rgb(196, 149, 214),
                user_bubble: Color32::from_rgb(47, 40, 66),
                assistant_bubble: Color32::from_rgb(35, 33, 52),
            },
            Self::BohemianParchment => ThemePalette {
                bg_canvas: Color32::from_rgb(247, 240, 226),
                bg_sidebar: Color32::from_rgb(240, 231, 213),
                bg_card: Color32::from_rgb(255, 252, 245),
                bg_elevated: Color32::from_rgb(234, 223, 201),
                bg_input: Color32::from_rgb(255, 253, 248),
                border: Color32::from_rgb(212, 194, 168),
                border_subtle: Color32::from_rgb(229, 215, 193),
                text_primary: Color32::from_rgb(36, 27, 21),
                text_secondary: Color32::from_rgb(93, 77, 64),
                text_muted: Color32::from_rgb(138, 119, 102),
                accent: Color32::from_rgb(184, 74, 39),
                accent_soft: Color32::from_rgb(245, 223, 211),
                success: Color32::from_rgb(59, 110, 76),
                warning: Color32::from_rgb(176, 120, 20),
                danger: Color32::from_rgb(179, 58, 50),
                magenta: Color32::from_rgb(135, 67, 99),
                user_bubble: Color32::from_rgb(244, 229, 210),
                assistant_bubble: Color32::from_rgb(255, 252, 245),
            },
            Self::BohemianSageStudio => ThemePalette {
                bg_canvas: Color32::from_rgb(237, 241, 233),
                bg_sidebar: Color32::from_rgb(229, 236, 224),
                bg_card: Color32::from_rgb(250, 252, 248),
                bg_elevated: Color32::from_rgb(220, 229, 213),
                bg_input: Color32::from_rgb(255, 255, 255),
                border: Color32::from_rgb(191, 201, 182),
                border_subtle: Color32::from_rgb(213, 222, 208),
                text_primary: Color32::from_rgb(30, 38, 31),
                text_secondary: Color32::from_rgb(74, 89, 76),
                text_muted: Color32::from_rgb(116, 132, 118),
                accent: Color32::from_rgb(71, 107, 75),
                accent_soft: Color32::from_rgb(216, 230, 215),
                success: Color32::from_rgb(47, 112, 72),
                warning: Color32::from_rgb(168, 116, 26),
                danger: Color32::from_rgb(180, 70, 52),
                magenta: Color32::from_rgb(131, 76, 108),
                user_bubble: Color32::from_rgb(226, 235, 220),
                assistant_bubble: Color32::from_rgb(250, 252, 248),
            },
            Self::BohemianOchreSun => ThemePalette {
                bg_canvas: Color32::from_rgb(246, 235, 210),
                bg_sidebar: Color32::from_rgb(239, 225, 194),
                bg_card: Color32::from_rgb(255, 251, 240),
                bg_elevated: Color32::from_rgb(232, 215, 179),
                bg_input: Color32::from_rgb(255, 253, 246),
                border: Color32::from_rgb(209, 186, 143),
                border_subtle: Color32::from_rgb(227, 208, 171),
                text_primary: Color32::from_rgb(43, 32, 19),
                text_secondary: Color32::from_rgb(99, 78, 53),
                text_muted: Color32::from_rgb(143, 120, 91),
                accent: Color32::from_rgb(179, 84, 30),
                accent_soft: Color32::from_rgb(243, 222, 197),
                success: Color32::from_rgb(60, 110, 71),
                warning: Color32::from_rgb(166, 111, 12),
                danger: Color32::from_rgb(179, 57, 46),
                magenta: Color32::from_rgb(130, 66, 92),
                user_bubble: Color32::from_rgb(242, 226, 196),
                assistant_bubble: Color32::from_rgb(255, 251, 240),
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
    LiberationSerif,
    DejaVuSerif,
    Ubuntu,
    Default,
    Custom,
}

impl UiFontPreset {
    /// Lista ordenada de preajustes tipográficos de interfaz.
    pub const ALL: [Self; 9] = [
        Self::NotoSans,
        Self::Lato,
        Self::DejaVuSans,
        Self::LiberationSans,
        Self::LiberationSerif,
        Self::DejaVuSerif,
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
            Self::LiberationSerif => "Liberation Serif (Editorial)",
            Self::DejaVuSerif => "DejaVu Serif",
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
            Self::LiberationSerif => {
                Some("/usr/share/fonts/truetype/liberation/LiberationSerif-Regular.ttf")
            }
            Self::DejaVuSerif => Some("/usr/share/fonts/truetype/dejavu/DejaVuSerif.ttf"),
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
    let radius = CornerRadius::same(10);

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
        match std::fs::read(sys_path) {
            Ok(bytes) if !bytes.is_empty() => {
                insert_font_front(defs, family, font_key, bytes);
                None
            }
            Ok(_) => Some(format!(
                "La fuente de sistema {slot_label} '{}' está vacía.",
                sys_path
            )),
            Err(err) => Some(format!(
                "No se pudo cargar la fuente de sistema {slot_label} '{sys_path}': {err}. \
                 Instálala o elige otra tipografía."
            )),
        }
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
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::same(density.card_pad()))
        .shadow(Shadow::NONE)
}

/// Construye un marco elevado para cabeceras, barras o bloques destacados.
pub fn elevated_frame(palette: &ThemePalette) -> egui::Frame {
    egui::Frame::default()
        .fill(palette.bg_elevated)
        .stroke(Stroke::new(1.0, palette.border))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::same(12))
        .shadow(Shadow::NONE)
}

/// Construye un marco tipo burbuja conversacional con fondo y borde personalizados.
pub fn bubble_frame(fill: Color32, border: Color32) -> egui::Frame {
    egui::Frame::default()
        .fill(fill)
        .stroke(Stroke::new(1.0, border))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::symmetric(12, 8))
        .shadow(Shadow::NONE)
}

/// Dibuja una insignia tipo píldora con texto compacto y colores explícitos.
pub fn pill_badge(ui: &mut egui::Ui, text: &str, bg: Color32, fg: Color32) {
    egui::Frame::default()
        .fill(bg)
        .corner_radius(CornerRadius::same(12))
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
        .corner_radius(CornerRadius::same(10))
}

fn contrasting_fg(bg: Color32) -> Color32 {
    let luminance =
        0.299 * f32::from(bg.r()) + 0.587 * f32::from(bg.g()) + 0.114 * f32::from(bg.b());
    if luminance > 130.0 {
        Color32::from_rgb(23, 18, 15)
    } else {
        Color32::from_rgb(247, 238, 220)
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
        assert_eq!(ThemePreset::ALL.len(), 6);
        assert_eq!(ThemePreset::default(), ThemePreset::BohemianEspresso);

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
                assert_eq!(
                    contrasting_fg(palette.accent),
                    Color32::from_rgb(23, 18, 15)
                );
            } else {
                assert!(
                    canvas_lum > 200.0,
                    "{} debe tener fondo claro (lum={canvas_lum})",
                    preset.label()
                );
                assert_eq!(
                    contrasting_fg(palette.accent),
                    Color32::from_rgb(247, 238, 220)
                );
            }
        }

        assert_eq!(labels.len(), ThemePreset::ALL.len());
    }

    #[test]
    fn apply_theme_to_ctx_sets_visuals_spacing_and_clamped_typography() {
        let ctx = egui::Context::default();
        let settings = AppearanceSettings {
            theme: ThemePreset::BohemianParchment,
            ui_font_size: 4.0,
            code_font_size: 42.0,
            density: LayoutDensity::Spacious,
            ..Default::default()
        };

        apply_theme_to_ctx(&ctx, &settings);

        let style = ctx.style_of(egui::Theme::Light);
        let palette = ThemePreset::BohemianParchment.palette();
        assert!(!style.visuals.dark_mode);
        assert_eq!(style.visuals.panel_fill, palette.bg_canvas);
        assert_eq!(style.visuals.window_fill, palette.bg_card);
        assert_eq!(style.visuals.window_corner_radius, CornerRadius::same(10));
        assert_eq!(style.visuals.menu_corner_radius, CornerRadius::same(10));
        assert_eq!(
            style.visuals.widgets.inactive.corner_radius,
            CornerRadius::same(10)
        );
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
    fn apply_font_slot_warns_when_system_font_is_missing() {
        let mut defs = egui::FontDefinitions::default();
        let warn = apply_font_slot(
            &mut defs,
            egui::FontFamily::Proportional,
            "corvus-ui-test",
            Some("/nonexistent/corvus/Lato-Medium.ttf"),
            false,
            "",
            "UI",
        );
        let warn = warn.expect("una fuente de sistema ausente debe avisar");
        assert!(warn.contains("No se pudo cargar"), "aviso: {warn}");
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

        assert!(UiFontPreset::ALL.contains(&UiFontPreset::LiberationSerif));
        assert!(UiFontPreset::ALL.contains(&UiFontPreset::DejaVuSerif));
        assert_eq!(
            UiFontPreset::LiberationSerif.system_path(),
            Some("/usr/share/fonts/truetype/liberation/LiberationSerif-Regular.ttf")
        );
        assert_eq!(
            UiFontPreset::DejaVuSerif.system_path(),
            Some("/usr/share/fonts/truetype/dejavu/DejaVuSerif.ttf")
        );
        let ui_labels: HashSet<&str> = UiFontPreset::ALL.iter().map(|f| f.label()).collect();
        assert_eq!(ui_labels.len(), UiFontPreset::ALL.len());

        for serif in [UiFontPreset::LiberationSerif, UiFontPreset::DejaVuSerif] {
            assert!(!serif.label().is_empty());
            let serif_settings = AppearanceSettings {
                ui_font: serif,
                mono_font: MonoFontPreset::Default,
                ..Default::default()
            };
            assert_eq!(apply_fonts_to_ctx(&ctx, &serif_settings), None);
        }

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
            theme: ThemePreset::BohemianVelvetIndigo,
            ui_font: UiFontPreset::LiberationSerif,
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
        assert_eq!(partial.theme, ThemePreset::BohemianEspresso);

        assert!(LayoutDensity::Compact.item_gap() < LayoutDensity::Comfortable.item_gap());
        assert!(LayoutDensity::Comfortable.item_gap() < LayoutDensity::Spacious.item_gap());
        assert!(LayoutDensity::Compact.card_pad() < LayoutDensity::Spacious.card_pad());
    }

    #[test]
    fn legacy_theme_preset_serde_aliases_deserialize_to_bohemian() {
        for (legacy_name, expected) in [
            ("OrcaDark", ThemePreset::BohemianEspresso),
            ("OrcaMidnight", ThemePreset::BohemianTerracottaDusk),
            ("CarbonMono", ThemePreset::BohemianVelvetIndigo),
            ("NordicFrost", ThemePreset::BohemianVelvetIndigo),
            ("PaperLight", ThemePreset::BohemianParchment),
            ("WarmSand", ThemePreset::BohemianOchreSun),
        ] {
            let json_val = format!("\"{legacy_name}\"");
            let from_json: ThemePreset =
                serde_json::from_str(&json_val).expect("deserializar alias JSON");
            assert_eq!(from_json, expected);

            let toml_raw = format!("theme = \"{legacy_name}\"\n");
            let from_toml: AppearanceSettings =
                toml::from_str(&toml_raw).expect("deserializar alias TOML");
            assert_eq!(from_toml.theme, expected);
        }
    }
}
