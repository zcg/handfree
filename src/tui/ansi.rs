//! Terminal control sequences in command output and model text are data, never commands to our terminal.
//!
//! `vte` is Alacritty's VT state machine; it consumes every escape family (CSI, OSC, DCS/SOS/PM/APC, two- and
//! three-byte escapes, 8-bit C1) and hands us only printable text and the few controls we draw. This replaces the
//! hand-written CSI scanner, which treated an unknown private sequence such as `ESC[?25l` (hide cursor, printed by
//! cargo, pip, npm and most progress bars) as plain text and leaked `?25l` into the conversation.
use super::{Line, Style};
use crate::style;
use vte::{Params, Perform};

/// One log line's ANSI SGR runs and visible text, as styled fragments.
///
/// Tabs advance to the next 4-cell stop, as rich does for code and command output; a C0/C1 control other than tab
/// (BEL, BS, CR, newline) has no cell and is dropped. All non-SGR CSI sequences, OSC/DCS payloads and other escapes
/// are consumed without producing text.
pub fn parse_line(line: &str) -> Line {
    if !line.chars().any(char::is_control) {
        let mut out = Line::new();
        out.add(line, Style::default());
        return out;
    }
    let mut performer = LogLine {
        line: Line::new(),
        style: Style::default(),
        text: String::new(),
        column: 0,
    };
    let mut parser = vte::Parser::new();
    parser.advance(&mut performer, line.as_bytes());
    performer.finish()
}

struct LogLine {
    line: Line,
    style: Style,
    text: String,
    column: usize,
}

impl LogLine {
    fn flush(&mut self) {
        if !self.text.is_empty() {
            self.line.add(&self.text, self.style.clone());
            self.text.clear();
        }
    }

    fn push_char(&mut self, c: char) {
        self.text.push(c);
        self.column += style::char_width(c);
    }

    fn apply_sgr(&mut self, params: &Params) {
        self.flush();
        // Each item is one semicolon-separated parameter; colon subparameters stay together in the slice.
        let items: Vec<&[u16]> = params.iter().collect();
        let mut i = 0;
        while i < items.len() {
            let item = items[i];
            if item.len() > 1 {
                // Colon form: 38:2::r:g:b or 38:5:n (optionally with a colour-space id before the channels).
                match (item[0], item.get(1).copied()) {
                    (38 | 48, Some(2)) if item.len() >= 5 => {
                        let r = channel(item[item.len() - 3]);
                        let g = channel(item[item.len() - 2]);
                        let b = channel(item[item.len() - 1]);
                        set_colour(&mut self.style, item[0], Some(style::hex([r, g, b])));
                    }
                    (38 | 48, Some(5)) if item.len() >= 3 => {
                        let index = channel(item[item.len() - 1]);
                        set_colour(&mut self.style, item[0], Some(xterm(index)));
                    }
                    _ => {}
                }
                i += 1;
                continue;
            }
            let code = item[0];
            match code {
                0 => self.style = Style::default(),
                1 => self.style.bold = true,
                3 => self.style.italic = true,
                4 => self.style.underline = true,
                7 => self.style.reverse = true,
                22 => self.style.bold = false,
                23 => self.style.italic = false,
                24 => self.style.underline = false,
                27 => self.style.reverse = false,
                39 => self.style.fg = None,
                49 => self.style.bg = None,
                38 | 48 => {
                    let mode = items.get(i + 1).and_then(|p| p.first()).copied();
                    if mode == Some(2) && items.len() > i + 4 {
                        let r = items[i + 2].first().copied().map_or(0, channel);
                        let g = items[i + 3].first().copied().map_or(0, channel);
                        let b = items[i + 4].first().copied().map_or(0, channel);
                        set_colour(&mut self.style, code, Some(style::hex([r, g, b])));
                        i += 4;
                    } else if mode == Some(5) && items.len() > i + 2 {
                        let index = items[i + 2].first().copied().map_or(0, channel);
                        set_colour(&mut self.style, code, Some(xterm(index)));
                        i += 2;
                    }
                }
                30..=37 => self.style.fg = Some(xterm((code - 30) as u8)),
                90..=97 => self.style.fg = Some(xterm((code - 90 + 8) as u8)),
                40..=47 => self.style.bg = Some(xterm((code - 40) as u8)),
                100..=107 => self.style.bg = Some(xterm((code - 100 + 8) as u8)),
                _ => {}
            }
            i += 1;
        }
    }

    fn finish(mut self) -> Line {
        self.flush();
        self.line
    }
}

fn channel(value: u16) -> u8 {
    value.min(255) as u8
}

fn set_colour(style: &mut Style, code: u16, colour: Option<String>) {
    let target = if code == 38 {
        &mut style.fg
    } else {
        &mut style.bg
    };
    *target = colour;
}

impl Perform for LogLine {
    fn print(&mut self, c: char) {
        if !c.is_control() {
            self.push_char(c);
        }
    }

    fn execute(&mut self, byte: u8) {
        if byte == b'\t' {
            let spaces = 4 - self.column % 4;
            for _ in 0..spaces {
                self.push_char(' ');
            }
        }
    }

    fn csi_dispatch(&mut self, params: &Params, intermediates: &[u8], ignore: bool, action: char) {
        // Only SGR changes how text is drawn; every other CSI (cursor, erase, private modes, mouse) is consumed.
        if action == 'm' && intermediates.is_empty() && !ignore {
            self.apply_sgr(params);
        }
    }
}

/// Printable text of `text` with every terminal control sequence and non-line control character removed.
///
/// Line breaks, tabs and carriage returns are kept as they are so a caller can normalise line endings (a paste
/// keeps tabs byte for byte); every escape sequence (CSI, OSC, DCS/SOS/PM/APC, two-byte) is consumed.
pub fn strip_sequences(text: &str) -> String {
    if !text
        .chars()
        .any(|c| c.is_control() && !matches!(c, '\n' | '\t' | '\r'))
    {
        return text.to_owned();
    }
    let mut out = TextOnly {
        text: String::with_capacity(text.len()),
    };
    let mut parser = vte::Parser::new();
    parser.advance(&mut out, text.as_bytes());
    out.text
}

struct TextOnly {
    text: String,
}

impl Perform for TextOnly {
    fn print(&mut self, c: char) {
        if !c.is_control() {
            self.text.push(c);
        }
    }

    fn execute(&mut self, byte: u8) {
        if matches!(byte, b'\n' | b'\t' | b'\r') {
            self.text.push(byte as char);
        }
    }
}

/// The 16 colours and the 216-colour cube and greys of a 256-colour index.
fn xterm(index: u8) -> String {
    const BASE: [&str; 16] = [
        "#000000", "#800000", "#008000", "#808000", "#000080", "#800080", "#008080", "#c0c0c0",
        "#808080", "#ff0000", "#00ff00", "#ffff00", "#0000ff", "#ff00ff", "#00ffff", "#ffffff",
    ];
    if index < 16 {
        return BASE[index as usize].to_string();
    }
    if index < 232 {
        let n = index as u32 - 16;
        let step = |v: u32| [0, 95, 135, 175, 215, 255][v as usize];
        return style::hex([step(n / 36), step(n / 6 % 6), step(n % 6)]);
    }
    let grey = 8 + (index as u32 - 232) * 10;
    style::hex([grey as u8, grey as u8, grey as u8])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_and_unknown_csi_never_leak_as_text() {
        let e = '\u{1b}';
        let line = format!("A{e}[?25lB{e}[?25hC{e}[>0uD{e}[2JE{e}[1 qF{e}[<0;1;2MG");
        assert_eq!(parse_line(&line).text(), "ABCDEFG");
    }

    #[test]
    fn osc_dcs_apc_and_controls_are_not_text() {
        let e = '\u{1b}';
        let st = "\\";
        let line =
            format!("a\u{7}b\u{8}c\rD{e}]52;c;ZXZpbA==\u{7}E{e}Ppayload{e}{st}F{e}_apc{e}{st}G");
        let plain = parse_line(&line).text();
        assert_eq!(plain, "abcDEFG");
        assert!(!plain.contains('\u{7}') && !plain.contains('\u{8}') && !plain.contains('\r'));
    }

    #[test]
    fn sgr_colours_in_semicolon_and_colon_forms() {
        let e = '\u{1b}';
        let semicolon = parse_line(&format!("{e}[1;38;2;255;0;0;48;5;0mred"));
        assert_eq!(semicolon.text(), "red");
        let (st, _) = &semicolon.parts[0];
        assert!(st.bold);
        assert_eq!(st.fg.as_deref(), Some("#ff0000"));
        assert_eq!(st.bg.as_deref(), Some("#000000"));

        let colon = parse_line(&format!("{e}[38:2::0:255:0mgreen"));
        let (st, _) = &colon.parts[0];
        assert_eq!(st.fg.as_deref(), Some("#00ff00"));

        let indexed = parse_line(&format!("{e}[38:5:196mred"));
        let (st, _) = &indexed.parts[0];
        assert_eq!(st.fg.as_deref(), Some("#ff0000"));

        let reset = parse_line(&format!("{e}[31mred{e}[0mplain"));
        assert_eq!(reset.text(), "redplain");
        assert_eq!(reset.parts[1].0.fg, None);
    }

    #[test]
    fn tabs_advance_to_four_cell_stops_and_count_wide_characters() {
        assert_eq!(parse_line("a\tb").text(), "a   b");
        assert_eq!(parse_line("한\tb").text(), "한  b");
        assert_eq!(parse_line("abcd\te").text(), "abcd    e");
    }

    #[test]
    fn partial_and_non_sgr_sequences_do_not_break_text() {
        let e = '\u{1b}';
        let parsed = parse_line(&format!("{e}(Bnormal {e}[31mred{e}[0m"));
        assert_eq!(parsed.text(), "normal red");
        assert_eq!(parse_line(&format!("ok{e}[31")).text(), "ok");
        assert_eq!(
            parse_line(&format!("ok{e}]8;;https://example.org{e}\\link")).text(),
            "oklink"
        );
    }

    #[test]
    fn strip_sequences_keeps_paste_text_and_line_endings() {
        let e = '\u{1b}';
        let raw = format!("{e}[31mred{e}[0m\r\nsecond\rthird\x08\x07");
        assert_eq!(strip_sequences(&raw), "red\r\nsecond\rthird");
        assert_eq!(strip_sequences("a\tb\n中文🙂"), "a\tb\n中文🙂");
        assert_eq!(
            strip_sequences(&format!("{e}]8;;url{e}\\link{e}]8;;{e}\\")),
            "link"
        );
    }
}
