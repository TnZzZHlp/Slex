use rune::tok::TextStyle;
use rune::Color;

/// Strict minimalist black-and-white monochrome design tokens from `DESIGN.md`.
#[derive(Clone, Copy, Debug)]
pub struct SlexTheme {
    pub canvas_bg: Color,
    pub window_bg: Color,
    pub toolbar_bg: Color,
    pub surface_container: Color,
    pub hover_bg: Color,
    pub active_tab_bg: Color,
    pub text_primary: Color,
    pub text_secondary: Color,
    pub primary: Color,
    pub on_primary: Color,
    pub primary_hover: Color,
    pub border: Color,
    pub error: Color,
    pub error_bg: Color,
    pub window_shadow: (f32, f32, Color),
    pub popover_shadow: (f32, f32, Color),
    pub tab_shadow: (f32, f32, Color),
}

impl SlexTheme {
    pub fn light() -> Self {
        Self {
            canvas_bg: Color::srgb(0xFA_FAFA),
            window_bg: Color::srgb(0xFF_FFFF),
            toolbar_bg: Color::srgb(0xF5_F5F5),
            surface_container: Color::srgb(0xEF_EFEF),
            hover_bg: Color::srgb(0xE8_E8E8),
            active_tab_bg: Color::srgb(0xFF_FFFF),
            text_primary: Color::srgb(0x11_1111),
            text_secondary: Color::srgb(0x52_5252),
            primary: Color::srgb(0x11_1111),
            on_primary: Color::srgb(0xFF_FFFF),
            primary_hover: Color::srgb(0x26_2626),
            border: Color::srgb(0xE2_E2E2),
            error: Color::srgb(0xB9_1C1C),
            error_bg: Color::srgb(0xFE_E2E2),
            window_shadow: (12.0, 32.0, Color::srgb(0x00_0000).alpha(0.08)),
            popover_shadow: (12.0, 28.0, Color::srgb(0x00_0000).alpha(0.12)),
            tab_shadow: (1.0, 2.0, Color::srgb(0x00_0000).alpha(0.06)),
        }
    }

    pub fn dark() -> Self {
        Self {
            canvas_bg: Color::srgb(0x0A_0A0A),
            window_bg: Color::srgb(0x17_1717),
            toolbar_bg: Color::srgb(0x1F_1F1F),
            surface_container: Color::srgb(0x26_2626),
            hover_bg: Color::srgb(0x26_2626),
            active_tab_bg: Color::srgb(0x30_3030),
            text_primary: Color::srgb(0xF5_F5F5),
            text_secondary: Color::srgb(0xA3_A3A3),
            primary: Color::srgb(0xF5_F5F5),
            on_primary: Color::srgb(0x11_1111),
            primary_hover: Color::srgb(0xD4_D4D4),
            border: Color::srgb(0x2E_2E2E),
            error: Color::srgb(0xFC_A5A5),
            error_bg: Color::srgb(0x7F_1D1D),
            window_shadow: (16.0, 44.0, Color::srgb(0x00_0000).alpha(0.60)),
            popover_shadow: (16.0, 36.0, Color::srgb(0x00_0000).alpha(0.65)),
            tab_shadow: (1.0, 2.0, Color::srgb(0x00_0000).alpha(0.35)),
        }
    }

    pub fn for_dark(dark: bool) -> Self {
        if dark { Self::dark() } else { Self::light() }
    }
}

pub mod typo {
    use super::TextStyle;

    pub const HEADLINE_MD: TextStyle = TextStyle::new(18.0, 600.0).lh(24.0).tracking(-0.2);
    pub const TITLE_MD: TextStyle = TextStyle::new(15.0, 600.0).lh(20.0).tracking(-0.1);
    pub const TITLE_SM: TextStyle = TextStyle::new(13.0, 500.0).lh(18.0);
    pub const BODY_MD: TextStyle = TextStyle::new(14.0, 400.0).lh(22.0);
    pub const LABEL_LG: TextStyle = TextStyle::new(13.0, 500.0).lh(18.0);
    pub const LABEL_SM: TextStyle = TextStyle::new(12.0, 500.0).lh(16.0).tracking(0.2).mono();

    pub const fn body_lg(size: f32) -> TextStyle {
        TextStyle::new(size, 400.0).lh(size * 1.625)
    }
}
