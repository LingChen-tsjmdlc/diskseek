use gpui_kit::{
    App, Hsla, Window, WindowAppearance,
    component::{Theme, ThemeMode},
    rgb,
};

/// 让界面配色跟随系统亮暗主题。
pub fn sync(window: Option<&mut Window>, cx: &mut App) {
    let appearance = window
        .as_ref()
        .map_or_else(|| cx.window_appearance(), |w| w.appearance());
    apply(appearance, cx);
}

/// 按指定主题应用配色。
pub(crate) fn apply(appearance: WindowAppearance, cx: &mut App) {
    let dark = matches!(
        appearance,
        WindowAppearance::Dark | WindowAppearance::VibrantDark
    );
    let palette = Palette::new(dark);
    Theme::change(
        if dark {
            ThemeMode::Dark
        } else {
            ThemeMode::Light
        },
        None,
        cx,
    );
    Theme::update(cx, |theme| {
        theme.background = palette.chrome;
        theme.foreground = palette.text;
        theme.muted_foreground = palette.secondary;
        theme.popover = palette.surface;
        theme.popover_foreground = palette.text;
        theme.border = palette.border;
        theme.input = palette.border;
        theme.primary = palette.accent;
        theme.ring = palette.accent;
        theme.table = palette.surface;
        theme.table_head = palette.header;
        theme.table_head_foreground = palette.secondary;
        theme.table_hover = palette.hover;
        theme.table_active = palette.selection;
        theme.table_active_border = palette.accent;
        theme.table_row_border = palette.rule;
        theme.warning = palette.warning;
        theme.danger = palette.danger;
        theme.list_active = palette.selection;
        theme.list_active_border = palette.accent;
    });
}

struct Palette {
    chrome: Hsla,
    surface: Hsla,
    header: Hsla,
    text: Hsla,
    secondary: Hsla,
    border: Hsla,
    accent: Hsla,
    hover: Hsla,
    selection: Hsla,
    rule: Hsla,
    warning: Hsla,
    danger: Hsla,
}

/// 给出搜索框背景色。
pub fn search_fill(dark: bool) -> Hsla {
    rgb(if dark { 0x161d25 } else { 0xffffff }).into()
}

/// 给出强调色的淡背景。
pub fn accent_wash(dark: bool) -> Hsla {
    rgb(if dark { 0x25423f } else { 0xe4f1ef }).into()
}

impl Palette {
    /// 构造一组主题配色。
    fn new(dark: bool) -> Self {
        let colors = if dark {
            [
                0x202730, 0x181f27, 0x232c36, 0xe9edf2, 0xaab7c6, 0x384450, 0x79d0c5, 0x222e39,
                0x243d3d, 0x2a3440, 0xf0c77a, 0xff9ba5,
            ]
        } else {
            [
                0xf4f6f8, 0xffffff, 0xf5f7f9, 0x1c2733, 0x506071, 0xdbe1e7, 0x0e6864, 0xf3f6f8,
                0xe8f3f1, 0xedf0f3, 0x77500b, 0xa22b37,
            ]
        };
        let [
            chrome,
            surface,
            header,
            text,
            secondary,
            border,
            accent,
            hover,
            selection,
            rule,
            warning,
            danger,
        ] = colors.map(|color| Hsla::from(rgb(color)));
        Self {
            chrome,
            surface,
            header,
            text,
            secondary,
            border,
            accent,
            hover,
            selection,
            rule,
            warning,
            danger,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::Rgba;

    /// 计算颜色亮度。
    fn luminance(color: Hsla) -> f32 {
        let color = Rgba::from(color);
        let linear = |x: f32| {
            if x <= 0.04045 {
                x / 12.92
            } else {
                ((x + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * linear(color.r) + 0.7152 * linear(color.g) + 0.0722 * linear(color.b)
    }

    #[test]
    /// 验证两种系统主题下文字可读。
    fn text_remains_readable_in_both_system_themes() {
        for dark in [false, true, false] {
            let colors = Palette::new(dark);
            for background in [
                colors.chrome,
                colors.surface,
                colors.header,
                colors.selection,
                colors.hover,
            ] {
                for foreground in [colors.text, colors.secondary, colors.accent] {
                    let (a, b) = (luminance(foreground), luminance(background));
                    assert!((a.max(b) + 0.05) / (a.min(b) + 0.05) >= 4.5);
                }
            }
        }
    }
}
