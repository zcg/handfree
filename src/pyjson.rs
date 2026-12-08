//! JSON text byte-for-byte as Python's `json.dumps` writes it. FreeHand hashes what it writes (transcript.json's
//! sha in meta.json, request hashes in the call trace), so a session `freehand` and `handfree` share must be written the
//! same way by both.

use serde_json::Value;
use std::fmt::Write;

#[derive(Clone, Copy)]
pub enum Style {
    /// `json.dumps(v)`: `", "` and `": "`, non-ASCII escaped. What FreeHand sends over HTTP.
    Default,
    /// `json.dumps(v, ensure_ascii=False, separators=(",", ":"))`: the call trace's records.
    Compact,
    /// `json.dumps(v, indent=1, ensure_ascii=False)`: the files of a session.
    Indented,
    /// `json.dumps(v, ensure_ascii=False)`: journal lines.
    Unicode,
    /// `json.dumps(v, indent=1)`: a new session's config.json and session.json.
    IndentedAscii,
}

pub fn dumps(value: &Value, style: Style) -> String {
    let mut out = String::new();
    write_value(&mut out, value, style, 0);
    out
}

pub fn default(value: &Value) -> String {
    dumps(value, Style::Default)
}

pub fn compact(value: &Value) -> String {
    dumps(value, Style::Compact)
}

pub fn indented(value: &Value) -> String {
    dumps(value, Style::Indented)
}

pub fn indented_ascii(value: &Value) -> String {
    dumps(value, Style::IndentedAscii)
}

pub fn unicode(value: &Value) -> String {
    dumps(value, Style::Unicode)
}

/// Python's `repr()` of a string, for messages that quote what the person typed.
pub fn py_repr(s: &str) -> String {
    let quote = if s.contains('\'') && !s.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::from(quote);
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                out.push_str(&format!("\\x{:02x}", c as u32))
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

/// Python's `str()` of a scalar read from a config file.
pub fn py_str(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        other => other.to_string(),
    }
}

fn ascii_only(style: Style) -> bool {
    matches!(style, Style::Default | Style::IndentedAscii)
}

fn indents(style: Style) -> bool {
    matches!(style, Style::Indented | Style::IndentedAscii)
}

fn write_value(out: &mut String, value: &Value, style: Style, depth: usize) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                let _ = write!(out, "{i}");
            } else if let Some(u) = n.as_u64() {
                let _ = write!(out, "{u}");
            } else {
                out.push_str(&float_repr(n.as_f64().unwrap_or(0.0)));
            }
        }
        Value::String(s) => write_string(out, s, ascii_only(style)),
        Value::Array(items) => {
            if items.is_empty() {
                out.push_str("[]");
                return;
            }
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(item_separator(style));
                }
                newline(out, style, depth + 1);
                write_value(out, item, style, depth + 1);
            }
            newline(out, style, depth);
            out.push(']');
        }
        Value::Object(map) => {
            if map.is_empty() {
                out.push_str("{}");
                return;
            }
            out.push('{');
            for (i, (key, item)) in map.iter().enumerate() {
                if i > 0 {
                    out.push_str(item_separator(style));
                }
                newline(out, style, depth + 1);
                write_string(out, key, ascii_only(style));
                out.push_str(if matches!(style, Style::Compact) {
                    ":"
                } else {
                    ": "
                });
                write_value(out, item, style, depth + 1);
            }
            newline(out, style, depth);
            out.push('}');
        }
    }
}

fn item_separator(style: Style) -> &'static str {
    match style {
        Style::Default | Style::Unicode => ", ",
        Style::Compact | Style::Indented | Style::IndentedAscii => ",",
    }
}

fn newline(out: &mut String, style: Style, depth: usize) {
    if indents(style) {
        out.push('\n');
        out.extend(std::iter::repeat_n(' ', depth));
    }
}

fn write_string(out: &mut String, s: &str, ascii: bool) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c if ascii && !(' '..='~').contains(&c) => {
                let mut units = [0u16; 2];
                for unit in c.encode_utf16(&mut units) {
                    let _ = write!(out, "\\u{unit:04x}");
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// Python's `repr(float)`: the shortest digits that round-trip, in positional notation when the decimal exponent
/// is from -4 to 15, otherwise as `1e-05` / `1.5e+16`.
pub fn float_repr(x: f64) -> String {
    if x.is_nan() {
        return "NaN".to_string();
    }
    if x.is_infinite() {
        return if x > 0.0 { "Infinity" } else { "-Infinity" }.to_string();
    }
    if x == 0.0 {
        return if x.is_sign_negative() { "-0.0" } else { "0.0" }.to_string();
    }
    let sci = format!("{:e}", x.abs());
    let (mantissa, exp) = sci.split_once('e').unwrap_or((&sci, "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    let digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
    let sign = if x < 0.0 { "-" } else { "" };
    let decpt = exp + 1;
    if (-3..=16).contains(&decpt) {
        let body = if decpt <= 0 {
            format!("0.{}{}", "0".repeat((-decpt) as usize), digits)
        } else if decpt as usize >= digits.len() {
            format!("{}{}.0", digits, "0".repeat(decpt as usize - digits.len()))
        } else {
            format!(
                "{}.{}",
                &digits[..decpt as usize],
                &digits[decpt as usize..]
            )
        };
        format!("{sign}{body}")
    } else {
        let mantissa = if digits.len() > 1 {
            format!("{}.{}", &digits[..1], &digits[1..])
        } else {
            digits
        };
        let e_sign = if exp < 0 { "-" } else { "+" };
        format!("{sign}{mantissa}e{e_sign}{:02}", exp.abs())
    }
}

/// Python's `f"{x:g}"`: six significant digits, trailing zeros dropped, exponent form outside 1e-4..1e6.
pub fn fmt_g(x: f64) -> String {
    if x == 0.0 {
        return "0".into();
    }
    let sci = format!("{:.5e}", x);
    let (mantissa, exp) = sci.split_once('e').unwrap_or((&sci, "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    if !(-4..6).contains(&exp) {
        let m = mantissa.trim_end_matches('0').trim_end_matches('.');
        return format!("{m}e{}{:02}", if exp < 0 { '-' } else { '+' }, exp.abs());
    }
    let decimals = (5 - exp).max(0) as usize;
    let fixed = format!("{x:.decimals$}");
    if fixed.contains('.') {
        fixed
            .trim_end_matches('0')
            .trim_end_matches('.')
            .to_string()
    } else {
        fixed
    }
}

/// `f"{n:,}"`: an integer with thousands separators.
pub fn commas(n: i64) -> String {
    let digits = n.unsigned_abs().to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    if n < 0 { format!("-{out}") } else { out }
}

/// A float as Python's `round(x, ndigits)` would leave it when written back out.
pub fn round(x: f64, ndigits: usize) -> f64 {
    // Both round the exact binary value to the nearest decimal, ties to even.
    format!("{x:.ndigits$}").parse().unwrap_or(x)
}

/// Why Python's `json.loads` refuses `text`, in its words ("Expecting value: line 1 column 1 (char 0)"), for a
/// text serde_json has refused. The model reads these in tool results and harness notes.
pub fn decode_error(text: &str) -> String {
    let doc: Vec<char> = text.chars().collect();
    let scanner = Scanner { doc: &doc };
    let (msg, pos) = match scanner.document() {
        Err(e) => e,
        Ok(()) => ("Expecting value", 0),
    };
    let lineno = doc[..pos].iter().filter(|&&c| c == '\n').count() + 1;
    let colno = match doc[..pos].iter().rposition(|&c| c == '\n') {
        Some(nl) => pos - nl,
        None => pos + 1,
    };
    format!("{msg}: line {lineno} column {colno} (char {pos})")
}

/// CPython's json scanner, reduced to finding where and why a document fails.
struct Scanner<'a> {
    doc: &'a [char],
}

type Scan = Result<usize, (&'static str, usize)>;

impl Scanner<'_> {
    fn ws(&self, mut i: usize) -> usize {
        while i < self.doc.len() && matches!(self.doc[i], ' ' | '\t' | '\n' | '\r') {
            i += 1;
        }
        i
    }

    fn document(&self) -> Result<(), (&'static str, usize)> {
        let start = self.ws(0);
        let end = self.value(start)?;
        let end = self.ws(end);
        if end != self.doc.len() {
            return Err(("Extra data", end));
        }
        Ok(())
    }

    fn starts(&self, i: usize, word: &str) -> bool {
        word.chars()
            .enumerate()
            .all(|(k, c)| self.doc.get(i + k) == Some(&c))
    }

    fn value(&self, i: usize) -> Scan {
        let Some(&c) = self.doc.get(i) else {
            return Err(("Expecting value", i));
        };
        match c {
            '"' => self.string(i),
            '{' => self.object(i + 1),
            '[' => self.array(i + 1),
            'n' if self.starts(i, "null") => Ok(i + 4),
            't' if self.starts(i, "true") => Ok(i + 4),
            'f' if self.starts(i, "false") => Ok(i + 5),
            'N' if self.starts(i, "NaN") => Ok(i + 3),
            'I' if self.starts(i, "Infinity") => Ok(i + 8),
            '-' if self.starts(i, "-Infinity") => Ok(i + 9),
            _ => self.number(i),
        }
    }

    fn number(&self, i: usize) -> Scan {
        let digit = |k: usize| self.doc.get(k).is_some_and(char::is_ascii_digit);
        let mut k = i;
        if self.doc.get(k) == Some(&'-') {
            k += 1;
        }
        if self.doc.get(k) == Some(&'0') {
            k += 1;
        } else if digit(k) {
            while digit(k) {
                k += 1;
            }
        } else {
            return Err(("Expecting value", i));
        }
        if self.doc.get(k) == Some(&'.') && digit(k + 1) {
            k += 1;
            while digit(k) {
                k += 1;
            }
        }
        if matches!(self.doc.get(k), Some('e' | 'E')) {
            let mut e = k + 1;
            if matches!(self.doc.get(e), Some('+' | '-')) {
                e += 1;
            }
            if digit(e) {
                while digit(e) {
                    e += 1;
                }
                k = e;
            }
        }
        Ok(k)
    }

    fn string(&self, start: usize) -> Scan {
        let mut i = start + 1;
        loop {
            let Some(&c) = self.doc.get(i) else {
                return Err(("Unterminated string starting at", start));
            };
            match c {
                '"' => return Ok(i + 1),
                '\\' => {
                    let Some(&e) = self.doc.get(i + 1) else {
                        return Err(("Unterminated string starting at", start));
                    };
                    if e == 'u' {
                        let hex = self.doc.get(i + 2..i + 6);
                        if !hex.is_some_and(|h| h.iter().all(char::is_ascii_hexdigit)) {
                            return Err(("Invalid \\uXXXX escape", i + 1));
                        }
                        i += 6;
                    } else if "\"\\/bfnrt".contains(e) {
                        i += 2;
                    } else {
                        return Err(("Invalid \\escape", i));
                    }
                }
                c if (c as u32) < 0x20 => return Err(("Invalid control character at", i)),
                _ => i += 1,
            }
        }
    }

    fn object(&self, i: usize) -> Scan {
        let mut i = self.ws(i);
        if self.doc.get(i) == Some(&'}') {
            return Ok(i + 1);
        }
        loop {
            if self.doc.get(i) != Some(&'"') {
                return Err(("Expecting property name enclosed in double quotes", i));
            }
            i = self.ws(self.string(i)?);
            if self.doc.get(i) != Some(&':') {
                return Err(("Expecting ':' delimiter", i));
            }
            i = self.ws(self.value(self.ws(i + 1))?);
            match self.doc.get(i) {
                Some('}') => return Ok(i + 1),
                Some(',') => i = self.ws(i + 1),
                _ => return Err(("Expecting ',' delimiter", i)),
            }
        }
    }

    fn array(&self, i: usize) -> Scan {
        let mut i = self.ws(i);
        if self.doc.get(i) == Some(&']') {
            return Ok(i + 1);
        }
        loop {
            i = self.ws(self.value(i)?);
            match self.doc.get(i) {
                Some(']') => return Ok(i + 1),
                Some(',') => i = self.ws(i + 1),
                _ => return Err(("Expecting ',' delimiter", i)),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn floats_read_as_python_writes_them() {
        for (x, want) in [
            (1e-5, "1e-05"),
            (0.0001, "0.0001"),
            (1e16, "1e+16"),
            (1e15, "1000000000000000.0"),
            (1.0, "1.0"),
            (0.1, "0.1"),
            (123.456, "123.456"),
            (-2.5e-7, "-2.5e-07"),
            (1.5e300, "1.5e+300"),
            (1764000000.123, "1764000000.123"),
        ] {
            assert_eq!(float_repr(x), want, "{x}");
        }
    }

    #[test]
    fn default_style_escapes_non_ascii_with_spaces() {
        let v = json!({"a": [1, "é😀\u{7f}"], "b": {}});
        assert_eq!(
            default(&v),
            r#"{"a": [1, "\u00e9\ud83d\ude00\u007f"], "b": {}}"#
        );
    }

    #[test]
    fn control_characters_and_astral_text_match_python() {
        let v = json!({"a": [1, 2, {"b": null, "c": true}], "é": "日本 \u{2028} \u{7f} \u{1} \"q\" \\ \n\t😀", "f": 2.5, "e": [], "o": {}});
        assert_eq!(
            default(&v),
            r#"{"a": [1, 2, {"b": null, "c": true}], "\u00e9": "\u65e5\u672c \u2028 \u007f \u0001 \"q\" \\ \n\t\ud83d\ude00", "f": 2.5, "e": [], "o": {}}"#
        );
        let text = indented(&v);
        assert!(text.starts_with("{\n \"a\": [\n  1,\n  2,\n  {\n   \"b\": null,"));
        assert!(text.contains("\"é\": \"日本 \u{2028} \u{7f} \\u0001 \\\"q\\\" \\\\ \\n\\t😀\""));
        assert!(text.ends_with(" \"e\": [],\n \"o\": {}\n}"));
        assert!(indented_ascii(&v).contains("\"\\u00e9\": \"\\u65e5"));
    }

    #[test]
    fn compact_and_indented_styles_keep_unicode() {
        let v = json!({"a": [1, "é"], "b": []});
        assert_eq!(compact(&v), r#"{"a":[1,"é"],"b":[]}"#);
        assert_eq!(
            indented(&v),
            "{\n \"a\": [\n  1,\n  \"é\"\n ],\n \"b\": []\n}"
        );
    }

    #[test]
    fn g_format_and_commas() {
        assert_eq!(fmt_g(0.2), "0.2");
        assert_eq!(fmt_g(5.0), "5");
        assert_eq!(fmt_g(0.21345678), "0.213457");
        assert_eq!(fmt_g(60.0), "60");
        assert_eq!(fmt_g(1234567.0), "1.23457e+06");
        assert_eq!(fmt_g(0.00001), "1e-05");
        assert_eq!(commas(1234567), "1,234,567");
        assert_eq!(commas(999), "999");
    }

    #[test]
    fn decode_errors_read_as_pythons() {
        assert_eq!(
            decode_error(""),
            "Expecting value: line 1 column 1 (char 0)"
        );
        assert_eq!(
            decode_error("not json\n"),
            "Expecting value: line 1 column 1 (char 0)"
        );
        assert_eq!(
            decode_error("{\"command\": "),
            "Expecting value: line 1 column 13 (char 12)"
        );
        assert_eq!(
            decode_error("{not json"),
            "Expecting property name enclosed in double quotes: line 1 column 2 (char 1)"
        );
        assert_eq!(
            decode_error("{\"a\" 1}"),
            "Expecting ':' delimiter: line 1 column 6 (char 5)"
        );
        assert_eq!(
            decode_error("[1 2]"),
            "Expecting ',' delimiter: line 1 column 4 (char 3)"
        );
        assert_eq!(
            decode_error("{}\n x"),
            "Extra data: line 2 column 2 (char 4)"
        );
        assert_eq!(
            decode_error("\"abc"),
            "Unterminated string starting at: line 1 column 1 (char 0)"
        );
        assert_eq!(
            decode_error("\"a\\q\""),
            "Invalid \\escape: line 1 column 3 (char 2)"
        );
        assert_eq!(
            decode_error("\"a\\u12\""),
            "Invalid \\uXXXX escape: line 1 column 4 (char 3)"
        );
        assert_eq!(
            decode_error("\"a\u{1}\""),
            "Invalid control character at: line 1 column 3 (char 2)"
        );
        assert_eq!(
            decode_error("[1,]"),
            "Expecting value: line 1 column 4 (char 3)"
        );
        assert_eq!(decode_error("1."), "Extra data: line 1 column 2 (char 1)");
        assert_eq!(decode_error("01"), "Extra data: line 1 column 2 (char 1)");
    }

    #[test]
    fn key_order_is_kept() {
        let v: Value = serde_json::from_str(r#"{"z": 1, "a": 2}"#).unwrap();
        assert_eq!(default(&v), r#"{"z": 1, "a": 2}"#);
    }
}
