//! Colours for the terminal, shared by the interactive screen.
//!
//! Two palettes: dark (the default) and light. `"theme": "light"` in config.json (or /theme) picks one; without a
//! setting the terminal is asked for its background colour (OSC 11), and COLORFGBG is the fallback.
//!
//! The roles follow the logo (logo/script-f-sunset), sparingly: its sunset spectrum is drawn once, on the f in the
//! welcome; what a person acts on, the context bar and the working dot are violet; the shell's `$` and `!` are pink;
//! green, red and amber mean ok, error and warning and nothing else. The rest is ink on paper, in greys.

use std::io::{IsTerminal, Write};

/// The roles a palette names, plus `s1..s8`: the logo's ribbon from its left tip to its right one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Palette {
    pub accent: &'static str,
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
    spectrum: ["#FFC42E", "#FF8A2A", "#FF4A4A", "#FF4D8D", "#D43DD0", "#7A4DFF", "#3A78FF", "#22C3F3"],
};

// On paper the stops are a little deeper, so that a thin stroke in the lightest of them does not vanish.
pub const LIGHT: Palette = Palette {
    accent: "#6B3FF2",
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
    spectrum: ["#D49400", "#E86A0C", "#EC3B3B", "#EC3A7C", "#C232BE", "#6B3FF2", "#2F6BF0", "#0FA3D6"],
};

pub fn palette(name: &str) -> &'static Palette {
    if name == "light" {
        &LIGHT
    } else {
        &DARK
    }
}

pub const THEMES: [&str; 3] = ["auto", "dark", "light"];

/// Whether a palette is for a dark terminal: its text is the light one.
pub fn is_dark(p: &Palette) -> bool {
    oklch(p.text).0 > 0.6
}

/// What a flash of light heads for: white on a dark terminal; on a light one white would vanish, so the text.
pub fn hot(p: &Palette) -> &'static str {
    if is_dark(p) {
        "#ffffff"
    } else {
        p.text
    }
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
        if f % 2 == 0 {
            f
        } else {
            f + 1
        }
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
        round_half(255.0 * if v <= 0.0031308 { 12.92 * v } else { 1.055 * v.powf(1.0 / 2.4) - 0.055 }).clamp(0, 255) as u8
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

/// Decode an OSC 11 RGB reply: "light" or "dark", or `None` when it is not one.
pub fn background_theme(reply: &str) -> Option<&'static str> {
    let body = reply.strip_prefix("\x1b]11;").unwrap_or(reply);
    let body = body.strip_suffix('\x07').or_else(|| body.strip_suffix("\x1b\\")).unwrap_or(body);
    let body = body.strip_prefix("rgb:")?;
    let mut parts = body.split('/');
    let channel = |part: Option<&str>| -> Option<f64> {
        let digits = part?;
        if digits.is_empty() || digits.len() > 4 || !digits.chars().all(|c| c.is_ascii_hexdigit()) {
            return None;
        }
        Some(i64::from_str_radix(digits, 16).ok()? as f64 / (16f64.powi(digits.len() as i32) - 1.0))
    };
    let r = channel(parts.next())?;
    let g = channel(parts.next())?;
    let b = channel(parts.next())?;
    if parts.next().is_some() {
        return None;
    }
    Some(if 0.2126 * r + 0.7152 * g + 0.0722 * b > 0.5 { "light" } else { "dark" })
}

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

/// Whether the process's own stdin and stdout are a terminal.
pub fn on_terminal() -> bool {
    std::io::stdin().is_terminal() && std::io::stdout().is_terminal()
}

/// Writes the OSC 11 query. The answer comes back on stdin and is read by whoever owns the input at the time.
pub fn write_background_query(out: &mut impl Write) -> std::io::Result<()> {
    out.write_all(b"\x1b]11;?\x1b\\")?;
    out.flush()
}

// ---- terminal cells ------------------------------------------------------------------------------------------ //

/// How many terminal cells a character takes, as prompt_toolkit's `get_cwidth` counts them: combining marks and
/// zero-width characters take none, East Asian wide and fullwidth characters take two, controls take none here
/// (prompt_toolkit reports -1; nothing drawn in the log holds one), everything else takes one.
pub fn char_width(c: char) -> usize {
    let u = c as u32;
    if u == 0 || u < 32 || (0x7f..0xa0).contains(&u) {
        return 0;
    }
    if is_combining(u) || matches!(u, 0x200b..=0x200f | 0x2060..=0x2064 | 0xfeff) {
        return 0;
    }
    if is_wide(u) {
        2
    } else {
        1
    }
}

/// The width of `text` in terminal cells.
pub fn width(text: &str) -> usize {
    text.chars().map(char_width).sum()
}

/// `text` padded with spaces to `width` cells: `str.ljust` counts characters, and a row with CJK or an emoji in it
/// came out wider than the rest.
pub fn pad(text: &str, width: usize) -> String {
    let mut out = text.to_string();
    out.extend(std::iter::repeat(' ').take(width.saturating_sub(self::width(text))));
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

/// The combining marks (`unicodedata.combining(c) != 0`) that turn up in text typed or pasted into a terminal: the
/// Latin, Greek, Cyrillic, Hebrew, Arabic, Indic and East Asian blocks and the two variation-selector ranges.
fn is_combining(u: u32) -> bool {
    matches!(u,
        0x0300..=0x036f | 0x0483..=0x0489 | 0x0591..=0x05bd | 0x05bf | 0x05c1..=0x05c2 | 0x05c4..=0x05c5 | 0x05c7
        | 0x0610..=0x061a | 0x064b..=0x065f | 0x0670 | 0x06d6..=0x06dc | 0x06df..=0x06e4 | 0x06e7..=0x06e8 | 0x06ea..=0x06ed
        | 0x0711 | 0x0730..=0x074a | 0x07a6..=0x07b0 | 0x07eb..=0x07f3 | 0x0816..=0x0819 | 0x081b..=0x0823 | 0x0825..=0x0827
        | 0x0829..=0x082d | 0x0859..=0x085b | 0x08d3..=0x08e1 | 0x08e3..=0x0903 | 0x093a..=0x093c | 0x093e..=0x094f | 0x0951..=0x0957
        | 0x0962..=0x0963 | 0x0981..=0x0983 | 0x09bc | 0x09be..=0x09c4 | 0x09c7..=0x09c8 | 0x09cb..=0x09cd | 0x09d7 | 0x09e2..=0x09e3
        | 0x0a01..=0x0a03 | 0x0a3c | 0x0a3e..=0x0a42 | 0x0a47..=0x0a48 | 0x0a4b..=0x0a4d | 0x0a51 | 0x0a70..=0x0a71 | 0x0a75
        | 0x0a81..=0x0a83 | 0x0abc | 0x0abe..=0x0ac5 | 0x0ac7..=0x0ac9 | 0x0acb..=0x0acd | 0x0ae2..=0x0ae3 | 0x0b01..=0x0b03
        | 0x0b3c | 0x0b3e..=0x0b44 | 0x0b47..=0x0b48 | 0x0b4b..=0x0b4d | 0x0b56..=0x0b57 | 0x0b62..=0x0b63 | 0x0b82 | 0x0bbe..=0x0bc2
        | 0x0bc6..=0x0bc8 | 0x0bca..=0x0bcd | 0x0bd7 | 0x0c00..=0x0c04 | 0x0c3e..=0x0c44 | 0x0c46..=0x0c48 | 0x0c4a..=0x0c4d
        | 0x0c55..=0x0c56 | 0x0c62..=0x0c63 | 0x0c81..=0x0c83 | 0x0cbc | 0x0cbe..=0x0cc4 | 0x0cc6..=0x0cc8 | 0x0cca..=0x0ccd
        | 0x0cd5..=0x0cd6 | 0x0ce2..=0x0ce3 | 0x0d00..=0x0d03 | 0x0d3b..=0x0d3c | 0x0d3e..=0x0d44 | 0x0d46..=0x0d48 | 0x0d4a..=0x0d4d
        | 0x0d57 | 0x0d62..=0x0d63 | 0x0d82..=0x0d83 | 0x0dca | 0x0dcf..=0x0dd4 | 0x0dd6 | 0x0dd8..=0x0ddf | 0x0df2..=0x0df3
        | 0x0e31 | 0x0e34..=0x0e3a | 0x0e47..=0x0e4e | 0x0eb1 | 0x0eb4..=0x0ebc | 0x0ec8..=0x0ecd | 0x0f18..=0x0f19 | 0x0f35
        | 0x0f37 | 0x0f39 | 0x0f3e..=0x0f3f | 0x0f71..=0x0f84 | 0x0f86..=0x0f87 | 0x0f8d..=0x0f97 | 0x0f99..=0x0fad | 0x0fb1..=0x0fb7
        | 0x0fbd | 0x0fc6 | 0x0fcc..=0x0fcd | 0x102b..=0x103e | 0x1056..=0x1059 | 0x105e..=0x1060 | 0x1062..=0x1064 | 0x1067..=0x106d
        | 0x1071..=0x1074 | 0x1082..=0x108d | 0x108f | 0x109a..=0x109d | 0x135d..=0x135f | 0x1712..=0x1714 | 0x1732..=0x1734
        | 0x1752..=0x1753 | 0x1772..=0x1773 | 0x17b4..=0x17d3 | 0x17dd | 0x180b..=0x180d | 0x18a9 | 0x1920..=0x192b | 0x1930..=0x193b
        | 0x1a17..=0x1a1b | 0x1a55..=0x1a5e | 0x1a60..=0x1a7c | 0x1a7f | 0x1ab0..=0x1ace | 0x1b00..=0x1b04 | 0x1b34..=0x1b44
        | 0x1b6b..=0x1b73 | 0x1b80..=0x1b82 | 0x1ba1..=0x1bad | 0x1be6..=0x1bf3 | 0x1c24..=0x1c37 | 0x1cd0..=0x1cd2 | 0x1cd4..=0x1ce8
        | 0x1ced | 0x1cf2..=0x1cf4 | 0x1cf8..=0x1cf9 | 0x1dc0..=0x1dff | 0x20d0..=0x20f0 | 0x2cef..=0x2cf1 | 0x2d7f | 0x2de0..=0x2dff
        | 0x302a..=0x302f | 0x3099..=0x309a | 0xa66f..=0xa67d | 0xa69e..=0xa69f | 0xa6f0..=0xa6f1 | 0xa802 | 0xa806 | 0xa80b
        | 0xa823..=0xa827 | 0xa880..=0xa881 | 0xa8b4..=0xa8c5 | 0xa8e0..=0xa8f1 | 0xa926..=0xa92d | 0xa947..=0xa953 | 0xa980..=0xa983
        | 0xa9b3..=0xa9c0 | 0xa9e5 | 0xaa29..=0xaa36 | 0xaa43 | 0xaa4c..=0xaa4d | 0xaa7b..=0xaa7d | 0xaab0 | 0xaab2..=0xaab4
        | 0xaab7..=0xaab8 | 0xaabe..=0xaabf | 0xaac1 | 0xaaec..=0xaaed | 0xaaf6 | 0xabe5..=0xabe6 | 0xabe8..=0xabea | 0xabeb
        | 0xabed..=0xabef | 0xfb1e | 0xfe00..=0xfe0f | 0xfe20..=0xfe2f)
}

/// East Asian Wide and Fullwidth, as `unicodedata.east_asian_width` reports W and F.
fn is_wide(u: u32) -> bool {
    matches!(u,
        0x1100..=0x115f | 0x231a..=0x231b | 0x2329..=0x232a | 0x23e9..=0x23ec | 0x23f0 | 0x23f3 | 0x25fd..=0x25fe
        | 0x2614..=0x2615 | 0x2648..=0x2653 | 0x267f | 0x2693 | 0x26a1 | 0x26aa..=0x26ab | 0x26bd..=0x26be | 0x26c4..=0x26c5
        | 0x26ce | 0x26d4 | 0x26ea | 0x26f2..=0x26f3 | 0x26f5 | 0x26fa | 0x26fd | 0x2705 | 0x270a..=0x270b | 0x2728 | 0x274c
        | 0x274e | 0x2753..=0x2755 | 0x2757 | 0x2795..=0x2797 | 0x27b0 | 0x27bf | 0x2b1b..=0x2b1c | 0x2b50 | 0x2b55
        | 0x2e80..=0x2e99 | 0x2e9b..=0x2ef3 | 0x2f00..=0x2fd5 | 0x2ff0..=0x2ffb | 0x3000..=0x303e | 0x3041..=0x3096
        | 0x3099..=0x30ff | 0x3105..=0x312f | 0x3131..=0x318e | 0x3190..=0x31e3 | 0x31f0..=0x321e | 0x3220..=0x3247
        | 0x3250..=0x4dbf | 0x4e00..=0xa48c | 0xa490..=0xa4c6 | 0xa960..=0xa97c | 0xac00..=0xd7a3 | 0xf900..=0xfaff
        | 0xfe10..=0xfe19 | 0xfe30..=0xfe52 | 0xfe54..=0xfe66 | 0xfe68..=0xfe6b | 0xff01..=0xff60 | 0xffe0..=0xffe6
        | 0x16fe0..=0x16fe4 | 0x16ff0..=0x16ff1 | 0x17000..=0x187f7 | 0x18800..=0x18cd5 | 0x18d00..=0x18d08
        | 0x1aff0..=0x1aff3 | 0x1aff5..=0x1affb | 0x1affd..=0x1affe | 0x1b000..=0x1b122 | 0x1b132 | 0x1b150..=0x1b152
        | 0x1b155 | 0x1b164..=0x1b167 | 0x1b170..=0x1b2fb | 0x1f004 | 0x1f0cf | 0x1f18e | 0x1f191..=0x1f19a
        | 0x1f200..=0x1f202 | 0x1f210..=0x1f23b | 0x1f240..=0x1f248 | 0x1f250..=0x1f251 | 0x1f260..=0x1f265
        | 0x1f300..=0x1f320 | 0x1f32d..=0x1f335 | 0x1f337..=0x1f37c | 0x1f37e..=0x1f393 | 0x1f3a0..=0x1f3ca
        | 0x1f3cf..=0x1f3d3 | 0x1f3e0..=0x1f3f0 | 0x1f3f4 | 0x1f3f8..=0x1f43e | 0x1f440 | 0x1f442..=0x1f4fc
        | 0x1f4ff..=0x1f53d | 0x1f54b..=0x1f54e | 0x1f550..=0x1f567 | 0x1f57a | 0x1f595..=0x1f596 | 0x1f5a4
        | 0x1f5fb..=0x1f64f | 0x1f680..=0x1f6c5 | 0x1f6cc | 0x1f6d0..=0x1f6d2 | 0x1f6d5..=0x1f6d7 | 0x1f6dc..=0x1f6df
        | 0x1f6eb..=0x1f6ec | 0x1f6f4..=0x1f6fc | 0x1f7e0..=0x1f7eb | 0x1f7f0 | 0x1f90c..=0x1f93a | 0x1f93c..=0x1f945
        | 0x1f947..=0x1f9ff | 0x1fa70..=0x1fa7c | 0x1fa80..=0x1fa88 | 0x1fa90..=0x1fabd | 0x1fabf..=0x1fac5
        | 0x1face..=0x1fadb | 0x1fae0..=0x1fae8 | 0x1faf0..=0x1faf6 | 0x20000..=0x2fffd | 0x30000..=0x3fffd)
}

// ---- the logo in the terminal (brand.py) --------------------------------------------------------------------- //

/// The script f drawn as one thin stroke: the centre line of the logo's ribbon plotted into braille cells.
pub const MARK: [&str; 6] = ["   ⢰⠋⢳", "   ⢸ ⡼", "   ⣼⠞⠁", "⣠⠴⠚⣇⣠⠤⠖⠒⠂", " ⡴⢋⡇", " ⢧⡼"];
/// How far along the stroke each cell of `MARK` is: 0 the left tip, z the right one.
pub const ALONG: [&str; 6] = ["   eca", "   g 7", "   i55", "123wwxyzz", " tvv", " ro"];
pub const MARK_WIDTH: usize = 10;
pub const NAME: &str = "Freehand";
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
                    let t = SCALE.find(at).map_or(0.0, |i| i as f64 / (SCALE.len() - 1) as f64);
                    line.push(ch, crate::tui::Style::fg(&ramp(&stops, t)));
                }
            }
            for _ in cells.chars().count()..MARK_WIDTH {
                line.push(' ', crate::tui::Style::default());
            }
            line
        })
        .collect()
}
