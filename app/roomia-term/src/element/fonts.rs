//! The terminal font and its fallbacks: installed Nerd Fonts for icons, then CJK fonts.

use gpui::{App, Font, FontFallbacks, FontFeatures, font};
use std::sync::Arc;

pub const DEFAULT_FAMILY: &str = "JetBrainsMonoNL Nerd Font Mono";

/// `family` with ligatures off and fallbacks: Nerd Fonts first (the configured family's own
/// first, then the `Mono` variants), then CJK fonts, monospace ones first.
pub fn terminal_font(family: &str, cx: &App) -> Font {
    let mut font = font(family.to_owned());
    let names = cx.text_system().all_font_names();
    let mut nerd: Vec<String> = names
        .iter()
        .filter(|name| name.to_ascii_lowercase().contains("nerd font"))
        .cloned()
        .collect();
    nerd.sort_by_key(|name| {
        (
            name != family,
            !name.ends_with("Nerd Font Mono"),
            name.clone(),
        )
    });
    let mut cjk: Vec<String> = names
        .iter()
        .filter(|name| is_cjk_font(name))
        .cloned()
        .collect();
    cjk.sort_by_key(|name| (cjk_rank(name), name.clone()));
    nerd.extend(cjk);
    font.fallbacks = Some(FontFallbacks(Arc::new(nerd)));
    font.features = FontFeatures::new(vec![
        (gpui::FontFeatureTag::expect_valid(*b"calt"), 0),
        (gpui::FontFeatureTag::expect_valid(*b"liga"), 0),
        (gpui::FontFeatureTag::expect_valid(*b"clig"), 0),
    ]);
    font
}

/// The Nerd Font to force for private-use characters (icons), when the fallbacks start with one.
pub fn icon_family(font: &Font) -> Option<&String> {
    font.fallbacks
        .as_ref()
        .and_then(|fonts| fonts.0.first())
        .filter(|name| name.to_ascii_lowercase().contains("nerd font"))
}

/// Families that cover CJK ideographs, matched by name among the installed fonts.
pub fn is_cjk_font(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    [
        "cjk",
        "source han",
        "noto sans sc",
        "noto sans tc",
        "noto sans jp",
        "noto sans kr",
        "noto serif sc",
        "noto serif tc",
        "noto serif jp",
        "noto serif kr",
        "wenquanyi",
        "wqy",
        "droid sans fallback",
        "unifont",
        "sarasa",
        "ipagothic",
        "ipaexgothic",
        "takao",
        "vl gothic",
        "baekmuk",
        "nanum",
        "ar pl",
        "ming",
        "simsun",
        "simhei",
        "microsoft yahei",
        "pingfang",
        "hiragino",
        "meiryo",
        "yu gothic",
        "malgun",
    ]
    .iter()
    .any(|pattern| name.contains(pattern))
}

/// Order among CJK fallbacks: monospace first, so wide cells keep the terminal's look.
pub fn cjk_rank(name: &str) -> u8 {
    let name = name.to_ascii_lowercase();
    if name.contains("mono") || name.contains("sarasa") || name.contains("wenquanyi") {
        0
    } else if name.contains("sans") {
        1
    } else {
        2
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cjk_fonts_are_recognised_by_name() {
        assert!(is_cjk_font("Noto Sans Mono CJK SC"));
        assert!(is_cjk_font("WenQuanYi Micro Hei"));
        assert!(!is_cjk_font("JetBrainsMonoNL Nerd Font Mono"));
        assert!(cjk_rank("Noto Sans Mono CJK SC") < cjk_rank("Noto Sans CJK SC"));
    }
}
