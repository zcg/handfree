//! Colours for the terminal, shared by the interactive screen.
//!
//! Two palettes: dark (the default) and light. `"theme": "light"` in config.json (or /theme) picks one; without a
//! setting the terminal is asked for its background colour (OSC 11), and COLORFGBG is the fallback.
//!
//! The roles follow the logo (logo/script-f-sunset), sparingly: its sunset spectrum is drawn once, on the f in the
//! welcome; what a person acts on, the context bar and the working dot are violet; the shell's `$` and `!` are pink;
//! green, red and amber mean ok, error and warning and nothing else. The rest is ink on paper, in greys.

use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// The roles a palette names, plus `s1..s8`: the logo's ribbon from its left tip to its right one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Palette {
    pub accent: &'static str,
    pub link: &'static str,
    pub link256: &'static str,
    pub text: &'static str,
    pub dim: &'static str,
    pub rule: &'static str,
    pub ok: &'static str,
    pub err: &'static str,
    pub warn: &'static str,
    pub code: &'static str,
    pub shell: &'static str,
    pub str_: &'static str,
    pub num: &'static str,
    pub add_bg: &'static str,
    pub del_bg: &'static str,
    pub add: &'static str,
    pub del: &'static str,
    pub band: &'static str,
    /// The logo's spectrum, `s1..s8`.
    pub spectrum: [&'static str; 8],
}

pub const DARK: Palette = Palette {
    accent: "#A48BFF",
    link: "#0096AF",
    link256: "#00AFD7",
    text: "#F5F5F2",
    dim: "#9C9CA1",
    rule: "#55555C",
    ok: "#5CC98B",
    err: "#FF6B6B",
    warn: "#F2B84B",
    code: "#8FB6FF",
    shell: "#FF4D8D",
    str_: "#9AD9AE",
    num: "#EDC27A",
    add_bg: "#14361F",
    del_bg: "#451A20",
    add: "#7EE2A8",
    del: "#FFA8B4",
    band: "#26262B",
    spectrum: [
        "#FFC42E", "#FF8A2A", "#FF4A4A", "#FF4D8D", "#D43DD0", "#7A4DFF", "#3A78FF", "#22C3F3",
    ],
};

// On paper the stops are a little deeper, so that a thin stroke in the lightest of them does not vanish.
pub const LIGHT: Palette = Palette {
    accent: "#6B3FF2",
    link: "#007387",
    link256: "#005F87",
    text: "#0B0B0C",
    dim: "#66666B",
    rule: "#B4B4AE",
    ok: "#1A7F37",
    err: "#CF222E",
    warn: "#8F5F00",
    code: "#2A5FD1",
    shell: "#D92A5E",
    str_: "#22723F",
    num: "#8A5300",
    add_bg: "#DCF3E0",
    del_bg: "#FBE2E0",
    add: "#1A7F37",
    del: "#CF222E",
    band: "#E9E9E4",
    spectrum: [
        "#D49400", "#E86A0C", "#EC3B3B", "#EC3A7C", "#C232BE", "#6B3FF2", "#2F6BF0", "#0FA3D6",
    ],
};

pub fn palette(name: &str) -> &'static Palette {
    if name == "light" { &LIGHT } else { &DARK }
}

/// A Markdown link's colour: the teal the browser gives links where the terminal draws true colour, the nearest
/// 256-colour teal otherwise.
pub fn link_colour(p: &Palette) -> &'static str {
    if color_depth() == ColorDepth::TrueColor {
        p.link
    } else {
        p.link256
    }
}

pub const THEMES: [&str; 3] = ["auto", "dark", "light"];

/// Whether a palette is for a dark terminal: its text is the light one.
pub fn is_dark(p: &Palette) -> bool {
    oklch(p.text).0 > 0.6
}

/// What a flash of light heads for: white on a dark terminal; on a light one white would vanish, so the text.
pub fn hot(p: &Palette) -> &'static str {
    if is_dark(p) { "#ffffff" } else { p.text }
}

// ---- colour arithmetic (as meter.py does it: blends in OKLCH so every step is the same hue) -------------------- //

/// A colour as `#rrggbb`.
pub type Rgb = [u8; 3];

pub fn parse(hex: &str) -> Rgb {
    let byte = |i: usize| u8::from_str_radix(hex.get(i..i + 2).unwrap_or("00"), 16).unwrap_or(0);
    [byte(1), byte(3), byte(5)]
}

pub fn hex(c: Rgb) -> String {
    format!("#{:02x}{:02x}{:02x}", c[0], c[1], c[2])
}

fn round_half(x: f64) -> i64 {
    // Python's round(): halves to even, which is what `round(u + (v - u) * t)` in meter.blend does.
    let floor = x.floor();
    let diff = x - floor;
    if (diff - 0.5).abs() < f64::EPSILON {
        let f = floor as i64;
        if f % 2 == 0 { f } else { f + 1 }
    } else {
        x.round() as i64
    }
}

/// `a` toward `b` by `t` (0..1) in sRGB.
pub fn blend(a: &str, b: &str, t: f64) -> String {
    let t = t.clamp(0.0, 1.0);
    let (x, y) = (parse(a), parse(b));
    let mut out = [0u8; 3];
    for i in 0..3 {
        out[i] = round_half(x[i] as f64 + (y[i] as f64 - x[i] as f64) * t).clamp(0, 255) as u8;
    }
    hex(out)
}

/// (lightness, chroma, hue) in OKLCH.
pub fn oklch(c: &str) -> (f64, f64, f64) {
    let rgb = parse(c);
    let lin = |v: u8| {
        let v = v as f64 / 255.0;
        if v <= 0.04045 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    };
    let (r, g, b) = (lin(rgb[0]), lin(rgb[1]), lin(rgb[2]));
    let (l, m, s) = (
        (0.4122214708 * r + 0.5363325363 * g + 0.0514459929 * b).cbrt(),
        (0.2119034982 * r + 0.6806995451 * g + 0.1073969566 * b).cbrt(),
        (0.0883024619 * r + 0.2817188376 * g + 0.6299787005 * b).cbrt(),
    );
    let (big_l, a, bb) = (
        0.2104542553 * l + 0.7936177850 * m - 0.0040720468 * s,
        1.9779984951 * l - 2.4285922050 * m + 0.4505937099 * s,
        0.0259040371 * l + 0.7827717662 * m - 0.8086757660 * s,
    );
    (big_l, a.hypot(bb), bb.atan2(a))
}

/// An OKLCH colour as `#rrggbb`, or `None` where the terminal's sRGB cannot show it.
pub fn from_oklch(big_l: f64, chroma: f64, hue: f64) -> Option<String> {
    let (a, b) = (chroma * hue.cos(), chroma * hue.sin());
    let (l, m, s) = (
        (big_l + 0.3963377774 * a + 0.2158037573 * b).powi(3),
        (big_l - 0.1055613458 * a - 0.0638541728 * b).powi(3),
        (big_l - 0.0894841775 * a - 1.2914855480 * b).powi(3),
    );
    let rgb = [
        4.0767416621 * l - 3.3077115913 * m + 0.2309699292 * s,
        -1.2684380046 * l + 2.6097574011 * m - 0.3413193965 * s,
        -0.0041960863 * l - 0.7034186147 * m + 1.7076147010 * s,
    ];
    if rgb.iter().any(|v| !(-1e-4..=1.0 + 1e-4).contains(v)) {
        return None;
    }
    let gamma = |v: f64| {
        let v = v.clamp(0.0, 1.0);
        round_half(
            255.0
                * if v <= 0.0031308 {
                    12.92 * v
                } else {
                    1.055 * v.powf(1.0 / 2.4) - 0.055
                },
        )
        .clamp(0, 255) as u8
    };
    Some(hex([gamma(rgb[0]), gamma(rgb[1]), gamma(rgb[2])]))
}

/// From `grey` (its lightness only) to `colour` along that colour's own hue, so every step in between is the same
/// colour, only greyer, never drifting toward yellow or blue the way a plain RGB blend does. `lift` moves the far
/// end's lightness; chroma is trimmed where the terminal's sRGB cannot show it.
pub fn tint(grey: &str, colour: &str, t: f64, lift: f64) -> String {
    let t = t.clamp(0.0, 1.0);
    let l0 = oklch(grey).0;
    let (l1, c1, h) = oklch(colour);
    let big_l = l0 + (l1 + lift - l0) * t;
    let mut chroma = c1 * t;
    while chroma > 0.0 && from_oklch(big_l, chroma, h).is_none() {
        chroma -= 0.005;
    }
    from_oklch(big_l, chroma.max(0.0), h).unwrap_or_else(|| blend(grey, colour, t))
}

/// The colour at `t` (0..1) along `stops`, which are spread evenly.
pub fn ramp(stops: &[&str], t: f64) -> String {
    if stops.is_empty() {
        return "#ffffff".into();
    }
    if stops.len() == 1 {
        return stops[0].to_string();
    }
    let t = t.clamp(0.0, 1.0) * (stops.len() - 1) as f64;
    let i = (t as usize).min(stops.len() - 2);
    blend(stops[i], stops[i + 1], t - i as f64)
}

// ---- which palette ------------------------------------------------------------------------------------------ //

/// The palette for `setting`: dark or light as named, else ("auto", or none) by what the terminal answered
/// (`asked`, read once at the start by whoever owns the input), else by COLORFGBG, else dark.
pub fn detect(setting: Option<&str>, asked: Option<&str>) -> &'static str {
    if let Some(name) = setting.filter(|s| *s == "dark" || *s == "light") {
        return if name == "light" { "light" } else { "dark" };
    }
    if let Some(name) = asked {
        return if name == "light" { "light" } else { "dark" };
    }
    let fgbg = std::env::var("COLORFGBG").unwrap_or_default();
    match fgbg.rsplit(';').next().and_then(|v| v.parse::<i64>().ok()) {
        Some(7) | Some(15) => "light",
        _ => "dark",
    }
}

// ---- terminal cells ------------------------------------------------------------------------------------------ //

/// How many terminal cells a character takes, from the generated Unicode width tables. The crate's default policy
/// is that East Asian *ambiguous* characters are narrow, which is what Windows Terminal and most non-CJK-locale
/// terminals do; a control character has no printable cell and counts as zero.
pub fn char_width(c: char) -> usize {
    UnicodeWidthChar::width(c).unwrap_or(0)
}

/// The width of `text` in terminal cells.
pub fn width(text: &str) -> usize {
    UnicodeWidthStr::width(text)
}

/// `text` padded with spaces to `width` cells: `str.ljust` counts characters, and a row with CJK or an emoji in it
/// came out wider than the rest.
pub fn pad(text: &str, width: usize) -> String {
    let mut out = text.to_string();
    out.extend(std::iter::repeat_n(
        ' ',
        width.saturating_sub(self::width(text)),
    ));
    out
}

/// The characters of `text` that fit in `room` cells, starting at cell `from`: at most `room` cells wide, never
/// more. A wide character that would not fit whole is left out rather than cut in half, so what comes back can
/// always be printed in the room there is for it.
fn take_cells(text: &str, from: usize, room: usize) -> String {
    let mut out = String::new();
    let mut col = 0;
    for ch in text.chars() {
        let w = char_width(ch);
        if col + w > from + room {
            break;
        }
        if col >= from {
            out.push(ch);
        }
        col += w;
    }
    out
}

/// `text` cut to `width` cells, ending with … when cut: never wider than `width`.
pub fn fit(text: &str, width: usize) -> String {
    if self::width(text) <= width {
        return text.to_string();
    }
    if width == 0 {
        return String::new();
    }
    // the ellipsis takes one cell, so what precedes it gets the rest; a wide character that does not fit whole goes
    let head = take_cells(text, 0, width - 1);
    let mut out = head;
    out.push('…');
    out
}

/// The characters of `text` that sit in terminal cells start..end (end not included): never wider than end - start.
pub fn cells(text: &str, start: usize, end: usize) -> String {
    if end <= start {
        return String::new();
    }
    take_cells(text, start, end - start)
}

/// The byte offset of the character at terminal cell `col`, or the length when there is none.
pub fn offset_at(text: &str, col: usize) -> usize {
    let mut at = 0;
    for (i, ch) in text.char_indices() {
        if at >= col {
            return i;
        }
        at += char_width(ch);
    }
    text.len()
}

// ---- the logo in the terminal (brand.py) --------------------------------------------------------------------- //

/// The script f drawn as one thin stroke: the centre line of the logo's ribbon plotted into braille cells.
pub const MARK: [&str; 6] = ["   ⢰⠋⢳", "   ⢸ ⡼", "   ⣼⠞⠁", "⣠⠴⠚⣇⣠⠤⠖⠒⠂", " ⡴⢋⡇", " ⢧⡼"];
/// How far along the stroke each cell of `MARK` is: 0 the left tip, z the right one.
pub const ALONG: [&str; 6] = ["   eca", "   g 7", "   i55", "123wwxyzz", " tvv", " ro"];
pub const MARK_WIDTH: usize = 10;
pub const NAME: &str = "handfree";
pub const SLOGAN: &str = "Give the model a freehand!";
const SCALE: &str = "0123456789abcdefghijklmnopqrstuvwxyz";

/// The f as styled text, a row of the terminal per entry, each padded to `MARK_WIDTH`.
pub fn mark(p: &Palette) -> Vec<crate::tui::Line> {
    let stops: Vec<&str> = p.spectrum.to_vec();
    MARK.iter()
        .zip(ALONG.iter())
        .map(|(cells, along)| {
            let mut line = crate::tui::Line::new();
            for (ch, at) in cells.chars().zip(along.chars()) {
                if ch == ' ' {
                    line.push(ch, crate::tui::Style::default());
                } else {
                    let t = SCALE
                        .find(at)
                        .map_or(0.0, |i| i as f64 / (SCALE.len() - 1) as f64);
                    line.push(ch, crate::tui::Style::fg(&ramp(&stops, t)));
                }
            }
            for _ in self::width(cells)..MARK_WIDTH {
                line.push(' ', crate::tui::Style::default());
            }
            line
        })
        .collect()
}

// ---- colour depth and quantisation ---------------------------------------------------------------------------- //

/// How many colours the terminal can show. The palette is authored in 24-bit RGB; `Style::ansi` maps each colour
/// at the moment it is written, so choosing a narrower depth never changes a layout or a cached rendering.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColorDepth {
    None,
    Standard,
    EightBit,
    TrueColor,
}

static DEPTH: std::sync::OnceLock<ColorDepth> = std::sync::OnceLock::new();

/// The colour depth for this process, read once from the environment (prompt_toolkit's variables included).
pub fn color_depth() -> ColorDepth {
    *DEPTH.get_or_init(|| depth_from(|k| std::env::var(k).ok()))
}

/// prompt_toolkit's rules, with enough of the modern terminals recognised to stay in 24-bit where it is certain:
/// `PROMPT_TOOLKIT_COLOR_DEPTH` wins, then `NO_COLOR`, then `COLORTERM` / known true-colour terminals / `TERM`.
pub fn depth_from(get: impl Fn(&str) -> Option<String>) -> ColorDepth {
    let var = |k: &str| get(k).unwrap_or_default();
    if let Some(depth) = match var("PROMPT_TOOLKIT_COLOR_DEPTH").as_str() {
        "DEPTH_1_BIT" => Some(ColorDepth::None),
        "DEPTH_4_BIT" => Some(ColorDepth::Standard),
        "DEPTH_8_BIT" => Some(ColorDepth::EightBit),
        "DEPTH_24_BIT" => Some(ColorDepth::TrueColor),
        _ => None,
    } {
        return depth;
    }
    if !var("NO_COLOR").is_empty() {
        return ColorDepth::None;
    }
    let colourterm = var("COLORTERM").to_ascii_lowercase();
    if colourterm.contains("truecolor") || colourterm.contains("24bit") {
        return ColorDepth::TrueColor;
    }
    let program = var("TERM_PROGRAM").to_ascii_lowercase();
    if !var("WT_SESSION").is_empty()
        || matches!(
            program.as_str(),
            "iterm.app" | "wezterm" | "vscode" | "ghostty" | "kitty" | "alacritty"
        )
    {
        return ColorDepth::TrueColor;
    }
    let term = var("TERM").to_ascii_lowercase();
    if term.is_empty() {
        // Windows consoles often leave TERM unset; keep the previous 24-bit behaviour there.
        return ColorDepth::TrueColor;
    }
    match term.as_str() {
        "dumb" | "unknown" => ColorDepth::None,
        "linux" | "eterm-color" | "vt100" | "ansi" | "cons25" => ColorDepth::Standard,
        _ if term.ends_with("-direct") => ColorDepth::TrueColor,
        _ if term.contains("kitty")
            || term.contains("alacritty")
            || term.contains("wezterm")
            || term.contains("ghostty") =>
        {
            ColorDepth::TrueColor
        }
        _ => ColorDepth::EightBit,
    }
}

/// The 16 base colours a 16-colour terminal (or the first 16 of the 256-colour palette) names.
const BASE16: [Rgb; 16] = [
    [0x00, 0x00, 0x00],
    [0x80, 0x00, 0x00],
    [0x00, 0x80, 0x00],
    [0x80, 0x80, 0x00],
    [0x00, 0x00, 0x80],
    [0x80, 0x00, 0x80],
    [0x00, 0x80, 0x80],
    [0xc0, 0xc0, 0xc0],
    [0x80, 0x80, 0x80],
    [0xff, 0x00, 0x00],
    [0x00, 0xff, 0x00],
    [0xff, 0xff, 0x00],
    [0x00, 0x00, 0xff],
    [0xff, 0x00, 0xff],
    [0x00, 0xff, 0xff],
    [0xff, 0xff, 0xff],
];

fn distance(a: Rgb, b: Rgb) -> u32 {
    let d = |x: u8, y: u8| {
        let v = i32::from(x) - i32::from(y);
        (v * v) as u32
    };
    d(a[0], b[0]) + d(a[1], b[1]) + d(a[2], b[2])
}

/// The nearest of the 16 base colours (0..15).
fn nearest16(rgb: Rgb) -> u8 {
    BASE16
        .iter()
        .enumerate()
        .min_by_key(|(_, colour)| distance(rgb, **colour))
        .map_or(0, |(i, _)| i as u8)
}

/// The nearest 256-colour index. The first 16 are skipped (users configure them), so the 6×6×6 cube (16..231)
/// and the 24 greys (232..255) are all that is considered.
fn nearest256(rgb: Rgb) -> u8 {
    const STEPS: [u8; 6] = [0, 95, 135, 175, 215, 255];
    let nearest_step = |v: u8| -> usize {
        STEPS
            .iter()
            .enumerate()
            .min_by_key(|(_, s)| (i32::from(v) - i32::from(**s)).unsigned_abs())
            .map_or(0, |(i, _)| i)
    };
    let (ri, gi, bi) = (
        nearest_step(rgb[0]),
        nearest_step(rgb[1]),
        nearest_step(rgb[2]),
    );
    let cube = [STEPS[ri], STEPS[gi], STEPS[bi]];
    let cube_index = 16 + (36 * ri + 6 * gi + bi) as u8;
    let mean = (u32::from(rgb[0]) + u32::from(rgb[1]) + u32::from(rgb[2])) as i32;
    let gray = (((mean * 10 - 240 + 150) / 300).clamp(0, 23)) as u8;
    let grey_value = 8 + 10 * gray;
    let gray_rgb = [grey_value, grey_value, grey_value];
    if distance(rgb, gray_rgb) < distance(rgb, cube) {
        232 + gray
    } else {
        cube_index
    }
}

/// The SGR sequence that selects `hex` at `depth`, or `None` when colour is off.
pub fn colour_escape(hex: &str, depth: ColorDepth, background: bool) -> Option<String> {
    let rgb = parse(hex);
    match depth {
        ColorDepth::None => None,
        ColorDepth::TrueColor => Some(format!(
            "\x1b[{};2;{};{};{}m",
            if background { 48 } else { 38 },
            rgb[0],
            rgb[1],
            rgb[2]
        )),
        ColorDepth::EightBit => Some(format!(
            "\x1b[{};5;{}m",
            if background { 48 } else { 38 },
            nearest256(rgb)
        )),
        ColorDepth::Standard => {
            let index = nearest16(rgb);
            let code = if index < 8 {
                index + if background { 40 } else { 30 }
            } else {
                index - 8 + if background { 100 } else { 90 }
            };
            Some(format!("\x1b[{code}m"))
        }
    }
}

#[cfg(test)]
mod depth_tests {
    use super::*;

    fn env<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |k| {
            pairs
                .iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| (*v).to_string())
        }
    }

    #[test]
    fn environment_selects_the_colour_depth() {
        assert_eq!(
            depth_from(env(&[("NO_COLOR", "1"), ("COLORTERM", "truecolor")])),
            ColorDepth::None
        );
        assert_eq!(
            depth_from(env(&[
                ("PROMPT_TOOLKIT_COLOR_DEPTH", "DEPTH_1_BIT"),
                ("COLORTERM", "truecolor")
            ])),
            ColorDepth::None
        );
        assert_eq!(
            depth_from(env(&[("PROMPT_TOOLKIT_COLOR_DEPTH", "DEPTH_4_BIT")])),
            ColorDepth::Standard
        );
        assert_eq!(
            depth_from(env(&[("TERM", "xterm-256color")])),
            ColorDepth::EightBit
        );
        assert_eq!(depth_from(env(&[("TERM", "linux")])), ColorDepth::Standard);
        assert_eq!(depth_from(env(&[("TERM", "dumb")])), ColorDepth::None);
        assert_eq!(
            depth_from(env(&[
                ("TERM", "xterm-256color"),
                ("COLORTERM", "truecolor")
            ])),
            ColorDepth::TrueColor
        );
        assert_eq!(
            depth_from(env(&[("TERM", "xterm-256color"), ("WT_SESSION", "1")])),
            ColorDepth::TrueColor
        );
        assert_eq!(depth_from(env(&[])), ColorDepth::TrueColor);
    }

    #[test]
    fn rgb_quantises_to_nearest_256_and_16_codes() {
        assert_eq!(nearest256([255, 0, 0]), 196);
        assert_eq!(nearest256([0, 255, 0]), 46);
        assert_eq!(nearest256([0, 0, 0]), 16);
        assert_eq!(nearest256([255, 255, 255]), 231);
        assert_eq!(nearest256([8, 8, 8]), 232);
        assert_eq!(nearest16([255, 0, 0]), 9);
        assert_eq!(nearest16([0x80, 0x80, 0x80]), 8);
        assert_eq!(
            colour_escape("#ff0000", ColorDepth::TrueColor, false).as_deref(),
            Some("\x1b[38;2;255;0;0m")
        );
        assert_eq!(
            colour_escape("#ff0000", ColorDepth::EightBit, false).as_deref(),
            Some("\x1b[38;5;196m")
        );
        assert_eq!(
            colour_escape("#ff0000", ColorDepth::Standard, false).as_deref(),
            Some("\x1b[91m")
        );
        assert_eq!(
            colour_escape("#ff0000", ColorDepth::Standard, true).as_deref(),
            Some("\x1b[101m")
        );
        assert_eq!(colour_escape("#ff0000", ColorDepth::None, false), None);
    }
}
