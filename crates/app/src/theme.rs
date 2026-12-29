//! The colours of `docs/PRD.md` section 7.2 on top of the component themes.

use gpui_kit::component::{Theme, ThemeColor, ThemeMode};
use gpui_kit::*;
use windows_sys::Win32::Graphics::Dwm::DwmGetColorizationColor;

use crate::system::{Contrast, System};

/// Preset accents: the Windows default blue, then green, violet, pink, orange and teal.
pub const ACCENTS: [u32; 6] = [0x0078d4, 0x107c10, 0x8764b8, 0xe3008c, 0xf7630c, 0x038387];

/// The Windows accent colour, if the system reports one.
fn system_accent() -> Option<u32> {
    let (mut color, mut opaque) = (0, 0);
    // SAFETY: both pointers are valid for writes for the length of the call.
    let status = unsafe { DwmGetColorizationColor(&raw mut color, &raw mut opaque) };
    (status == 0).then_some(color & 0xff_ffff)
}

/// `#rrggbb` or `rrggbb`.
pub fn parse_accent(text: &str) -> Option<u32> {
    let hex = text.trim().trim_start_matches('#');
    (hex.len() == 6 && hex.bytes().all(|b| b.is_ascii_hexdigit())).then(|| u32::from_str_radix(hex, 16).ok())?
}

/// Moves a colour towards white or black until it stands out from the panel behind it.
fn readable(color: u32, dark: bool) -> u32 {
    let [_, mut r, mut g, mut b] = color.to_be_bytes().map(u32::from);
    let luminance = |r: u32, g: u32, b: u32| (r * 299 + g * 587 + b * 114) / 1000;
    for _ in 0..16 {
        let l = luminance(r, g, b);
        if dark && l < 120 {
            [r, g, b] = [r, g, b].map(|c| c + (255 - c) / 6 + 1).map(|c| c.min(255));
        } else if !dark && l > 140 {
            [r, g, b] = [r, g, b].map(|c| c * 5 / 6);
        } else {
            break;
        }
    }
    (r << 16) | (g << 8) | b
}

/// `accent` is `None` for the Windows colour. With `glass` the chrome lets the desktop tint through.
/// A high contrast theme of Windows replaces all of these colours.
pub fn apply(dark: bool, accent: Option<u32>, glass: bool, system: &System, cx: &mut App) {
    cx.set_reduce_motion(!system.animations);
    let dark = system.contrast.map_or(dark, |c| is_dark(c.window));
    Theme::change(if dark { ThemeMode::Dark } else { ThemeMode::Light }, None, cx);
    let c = |hex: u32| -> Hsla { rgb(hex).into() };
    let pick = |d: u32, l: u32| c(if dark { d } else { l });
    let chrome = pick(0x202020, 0xf3f3f3);
    let panel = pick(0x1b1b1b, 0xf9f9f9);
    let card = pick(0x262626, 0xf0f0f0);
    let border = pick(0x373737, 0xececec);
    let selected = pick(0x343434, 0xe4e4e4);
    let tab = pick(0x2d2d2d, 0xfbfbfb);
    let accent = accent.or_else(system_accent).unwrap_or(if dark { 0x4cc2ff } else { 0x0067c0 });
    let accent_value = readable(accent, dark);
    let [_, r, g, b] = accent_value.to_be_bytes().map(u32::from);
    let on_accent = c(if (r * 299 + g * 587 + b * 114) / 1000 > 140 { 0x101010 } else { 0xffffff });
    let accent = c(accent_value);
    let text = pick(0xf2f2f2, 0x171717);
    let muted = pick(0xa0a0a0, 0x5b5b5b);
    let through = |color: Hsla, opacity: f32| if glass { color.opacity(opacity) } else { color };
    Theme::update(cx, |theme| {
        theme.font_family = "Segoe UI".into();
        theme.mono_font_family = "Cascadia Mono".into();
        theme.radius = px(6.);
        // Scrollbars stay visible wherever there is more than fits.
        theme.scrollbar_mode = gpui_kit::component::scroll::ScrollbarMode::Always;
        let t = &mut theme.colors;
        // What the window itself is painted with; the main panel uses `list`, which stays solid.
        t.background = through(panel, 0.);
        t.foreground = text;
        t.muted = card;
        t.muted_foreground = muted;
        t.border = border;
        t.input = border;
        t.popover = card;
        t.popover_foreground = text;
        t.title_bar = through(chrome, 0.5);
        t.title_bar_border = through(chrome, 0.);
        t.status_bar = through(chrome, 0.5);
        t.status_bar_border = border;
        t.sidebar = through(chrome, 0.4);
        t.sidebar_foreground = text;
        t.sidebar_border = border;
        t.sidebar_accent = selected;
        t.sidebar_accent_foreground = text;
        t.tab_bar = through(chrome, 0.);
        t.tab = through(chrome, 0.);
        t.tab_active = tab;
        t.tab_foreground = muted;
        t.tab_active_foreground = text;
        t.secondary = card;
        t.secondary_hover = selected;
        t.secondary_foreground = text;
        t.accent = selected;
        t.accent_foreground = text;
        t.list = panel;
        t.list_hover = card;
        t.list_active = selected;
        t.list_active_border = accent;
        t.list_head = panel;
        t.table = panel;
        t.table_head = panel;
        t.table_head_foreground = muted;
        t.table_even = panel;
        t.table_hover = card;
        // Drawn over the cell, so it must let the text through.
        t.table_active = accent.opacity(0.14);
        t.table_active_border = accent;
        t.table_row_border = card;
        t.primary = accent;
        t.primary_hover = accent.opacity(0.9);
        t.primary_active = accent.opacity(0.8);
        t.primary_foreground = on_accent;
        t.button_primary = accent;
        t.button_primary_hover = accent.opacity(0.9);
        t.button_primary_active = accent.opacity(0.8);
        t.button_primary_foreground = on_accent;
        t.ring = accent;
        t.caret = accent;
        t.link = accent;
        t.selection = accent.opacity(0.3);
        t.danger = pick(0xff99a4, 0xc42b1c);
        if let Some(contrast) = system.contrast {
            high_contrast(t, contrast);
        }
    });
}

fn is_dark(color: u32) -> bool {
    let [_, r, g, b] = color.to_be_bytes().map(u32::from);
    (r * 299 + g * 587 + b * 114) / 1000 < 128
}

/// Flat surfaces in the colours Windows gives: borders separate what tints did.
fn high_contrast(t: &mut ThemeColor, c: Contrast) {
    let [window, text, highlight, highlight_text, gray] =
        [c.window, c.text, c.highlight, c.highlight_text, c.gray].map(|hex| Hsla::from(rgb(hex)));
    for surface in [
        &mut t.background,
        &mut t.muted,
        &mut t.popover,
        &mut t.title_bar,
        &mut t.status_bar,
        &mut t.sidebar,
        &mut t.tab_bar,
        &mut t.tab,
        &mut t.secondary,
        &mut t.list,
        &mut t.list_head,
        &mut t.table,
        &mut t.table_head,
        &mut t.table_even,
    ] {
        *surface = window;
    }
    // Drawn behind text that keeps its colour, so the highlight is only a wash.
    for chosen in [
        &mut t.tab_active,
        &mut t.sidebar_accent,
        &mut t.accent,
        &mut t.secondary_hover,
        &mut t.list_hover,
        &mut t.list_active,
        &mut t.table_hover,
        &mut t.table_active,
        &mut t.selection,
    ] {
        *chosen = highlight.opacity(0.35);
    }
    for words in [
        &mut t.foreground,
        &mut t.popover_foreground,
        &mut t.sidebar_foreground,
        &mut t.sidebar_accent_foreground,
        &mut t.tab_active_foreground,
        &mut t.secondary_foreground,
        &mut t.accent_foreground,
        &mut t.table_head_foreground,
        &mut t.danger,
    ] {
        *words = text;
    }
    // Disabled text is the only grey one in these themes; descriptions stay readable.
    t.muted_foreground = text;
    t.tab_foreground = text;
    for line in [
        &mut t.border,
        &mut t.input,
        &mut t.title_bar_border,
        &mut t.status_bar_border,
        &mut t.sidebar_border,
        &mut t.table_row_border,
    ] {
        *line = gray;
    }
    for mark in [
        &mut t.primary,
        &mut t.primary_hover,
        &mut t.primary_active,
        &mut t.button_primary,
        &mut t.button_primary_hover,
        &mut t.button_primary_active,
        &mut t.ring,
        &mut t.link,
        &mut t.list_active_border,
        &mut t.table_active_border,
    ] {
        *mark = highlight;
    }
    t.caret = text;
    t.primary_foreground = highlight_text;
    t.button_primary_foreground = highlight_text;
}

#[cfg(test)]
mod tests {
    // Not `super::*`: GPUI exports a `test` macro that would replace the built-in one.
    use super::{parse_accent, readable};

    #[test]
    fn accents_are_parsed_and_kept_readable() {
        assert_eq!(parse_accent("#4CC2FF"), Some(0x4cc2ff));
        assert_eq!(parse_accent("0067c0"), Some(0x0067c0));
        assert_eq!((parse_accent("#fff"), parse_accent("zzzzzz")), (None, None));
        assert_eq!(readable(0x4cc2ff, true), 0x4cc2ff);
        assert_eq!(readable(0x0067c0, false), 0x0067c0);
        assert!(readable(0x000080, true) > 0x404000);
        assert!(readable(0xffff00, false) < 0xb0b000);
    }
}
