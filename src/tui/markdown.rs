//! The model's reply as a terminal drawing: Markdown turned into styled rows.
//!
//! This is FreeHand's `Md` (ui.py:352) and `gutter` (ui.py:474) for a terminal `Line` instead of rich: the reply is
//! rendered a block at a time — a block ends at a blank line, or when a code fence closes — and every row is drawn
//! beside the thread, with no blank rows above or below a block and no trailing spaces.
//!
//! Colours follow `style.py:132-137`, the theme FreeHand gives rich: headings bold (h1 also italic and underlined),
//! `markdown.code` for code, underline accent for a link and dim for its address, italic dim for a block quote,
//! `markdown.hr` for a rule, and `markdown.table.border` / `markdown.table.header` for a table.

use super::{Line, Style, style};
use crate::style::Palette;

/// One inline run: text and how it is drawn. Inline code, links and emphasis are kept as runs so that a style
/// applies to the run only, as rich's `Text` spans do.
#[derive(Clone)]
struct Run {
    text: String,
    style: Style,
}

/// `text` as inline runs: `**bold**`, `*italic*`, `` `code` ``, `[text](url)`, and `![alt](url)`.
fn inline(text: &str, base: &Style, p: &Palette) -> Vec<Run> {
    let mut out: Vec<Run> = Vec::new();
    let mut plain = String::new();
    let mut chars = text.chars().peekable();
    let flush = |out: &mut Vec<Run>, plain: &mut String| {
        if !plain.is_empty() {
            out.push(Run {
                text: std::mem::take(plain),
                style: base.clone(),
            });
        }
    };
    while let Some(c) = chars.next() {
        match c {
            // a backtick: code until the next one, as rich draws `markdown.code`
            '`' => {
                let mut code = String::new();
                while let Some(&next) = chars.peek() {
                    chars.next();
                    if next == '`' {
                        break;
                    }
                    code.push(next);
                }
                if code.is_empty() {
                    plain.push('`');
                } else {
                    flush(&mut out, &mut plain);
                    out.push(Run {
                        text: code,
                        style: Style {
                            fg: Some(p.code.to_string()),
                            ..base.clone()
                        },
                    });
                }
            }
            // `**bold**` and `__bold__`
            '*' | '_' if chars.peek() == Some(&c) => {
                chars.next();
                let marker: String = [c, c].iter().collect();
                let mut inner = String::new();
                let mut closed = false;
                while let Some(next) = chars.next() {
                    if next == c && chars.peek() == Some(&c) {
                        chars.next();
                        closed = true;
                        break;
                    }
                    inner.push(next);
                }
                if closed {
                    flush(&mut out, &mut plain);
                    let bold = Style {
                        bold: true,
                        ..base.clone()
                    };
                    for run in inline(&inner, &bold, p) {
                        out.push(run);
                    }
                } else {
                    plain.push_str(&marker);
                    plain.push_str(&inner);
                }
            }
            // `*italic*` and `_italic_`; a lone `*` that never closes stays as it was typed
            '*' | '_' => {
                let mut inner = String::new();
                let mut closed = false;
                for next in chars.by_ref() {
                    if next == c {
                        closed = true;
                        break;
                    }
                    inner.push(next);
                }
                if closed && !inner.is_empty() {
                    flush(&mut out, &mut plain);
                    let italic = Style {
                        italic: true,
                        ..base.clone()
                    };
                    for run in inline(&inner, &italic, p) {
                        out.push(run);
                    }
                } else {
                    plain.push(c);
                    plain.push_str(&inner);
                }
            }
            // `[text](url)`: the text underlined in the accent, then the address in dim, as rich shows it without
            // hyperlinks; `![alt](url)` the same, with the alt text
            '[' | '!' => {
                let bang = c == '!';
                if bang && chars.peek() != Some(&'[') {
                    plain.push('!');
                    continue;
                }
                if bang {
                    chars.next();
                }
                let mut label = String::new();
                let mut depth = 0usize;
                let mut closed = false;
                for next in chars.by_ref() {
                    if next == ']' && depth == 0 {
                        closed = true;
                        break;
                    }
                    if next == '[' {
                        depth += 1;
                    }
                    if next == ']' {
                        depth -= 1;
                    }
                    label.push(next);
                }
                let mut url = String::new();
                let mut linked = false;
                if closed && chars.peek() == Some(&'(') {
                    chars.next();
                    for next in chars.by_ref() {
                        if next == ')' {
                            linked = true;
                            break;
                        }
                        url.push(next);
                    }
                }
                if linked {
                    flush(&mut out, &mut plain);
                    if !label.is_empty() {
                        let link = Style {
                            underline: true,
                            fg: Some(p.accent.to_string()),
                            ..base.clone()
                        };
                        for run in inline(&label, &link, p) {
                            out.push(run);
                        }
                    }
                    if !url.is_empty() {
                        let shown = if label.is_empty() {
                            url.clone()
                        } else {
                            format!(" ({url})")
                        };
                        out.push(Run {
                            text: shown,
                            style: Style {
                                fg: Some(p.dim.to_string()),
                                ..base.clone()
                            },
                        });
                    }
                } else {
                    plain.push(c);
                    plain.push_str(&label);
                    if closed {
                        plain.push(']');
                    }
                }
            }
            // `~~struck~~`: no style for it in the theme, so it is shown without the marks
            '~' if chars.peek() == Some(&'~') => {
                chars.next();
                let mut inner = String::new();
                let mut closed = false;
                while let Some(next) = chars.next() {
                    if next == '~' && chars.peek() == Some(&'~') {
                        chars.next();
                        closed = true;
                        break;
                    }
                    inner.push(next);
                }
                if closed {
                    flush(&mut out, &mut plain);
                    out.push(Run {
                        text: inner,
                        style: base.clone(),
                    });
                } else {
                    plain.push_str("~~");
                    plain.push_str(&inner);
                }
            }
            // a backslash escapes the next character
            '\\' => {
                if let Some(next) = chars.next() {
                    plain.push(next);
                } else {
                    plain.push('\\');
                }
            }
            other => plain.push(other),
        }
    }
    flush(&mut out, &mut plain);
    out
}

/// The runs wrapped to `width` cells, each row starting with `indent` (drawn in `mark`). A word wider than the row
/// is cut where the row ends, and a character wider than the room left for it gets a row of its own.
fn wrap(runs: &[Run], width: usize, indent: &str, mark: &Style) -> Vec<Line> {
    let room = width.saturating_sub(style::width(indent)).max(4);
    let mut rows: Vec<Line> = Vec::new();
    let mut row = Line::new();
    let mut used = 0usize;
    let mut started = false;
    for run in runs {
        for word in run.text.split_inclusive(' ') {
            let trimmed = word.trim_end_matches(' ');
            let tail = &word[trimmed.len()..];
            let mut rest = trimmed;
            loop {
                let w = style::width(rest);
                if used > 0 && used + w > room {
                    rows.push(std::mem::take(&mut row));
                    used = 0;
                    started = false;
                }
                if !started {
                    row.add(indent, mark.clone());
                    started = true;
                }
                if w <= room - used {
                    // the whole of what is left of the word fits on this row
                    row.add(rest, run.style.clone());
                    used += w;
                    rest = "";
                } else {
                    // cut the word where the row ends; a wide character that cannot fit whole is left to the next row
                    let fits = room - used;
                    let cut = style::cells(rest, 0, fits);
                    if cut.is_empty() {
                        // nothing fits: the row is full, so start another with this word
                        if used > 0 {
                            rows.push(std::mem::take(&mut row));
                            used = 0;
                            started = false;
                            continue;
                        }
                        // a single character wider than the whole room: it takes a row of its own
                        let one: String = rest.chars().take(1).collect();
                        row.add(&one, run.style.clone());
                        used = style::width(&one);
                        rest = &rest[one.len()..];
                    } else {
                        row.add(&cut, run.style.clone());
                        used += style::width(&cut);
                        rest = &rest[cut.len()..];
                    }
                }
                if rest.is_empty() {
                    break;
                }
                if used >= room {
                    rows.push(std::mem::take(&mut row));
                    used = 0;
                    started = false;
                }
            }
            // A break space at the end of a row is dropped: adding it made the row wider than `room`, and the
            // draw then cut the last word in half (context became "cont"/"xt").
            if !tail.is_empty() && used + style::width(tail) <= room {
                row.add(tail, run.style.clone());
                used += style::width(tail);
            }
        }
    }
    if !row.parts.is_empty() || rows.is_empty() {
        rows.push(row);
    }
    rows
}

/// The table as FreeHand draws it: `rich.Table(box=SQUARE, show_lines=True)`, the header centred and bold, the
/// borders in `markdown.table.border`.
fn table(header: &[String], body: &[Vec<String>], width: usize, p: &Palette) -> Vec<Line> {
    let cols = header
        .len()
        .max(body.iter().map(Vec::len).max().unwrap_or(0));
    if cols == 0 {
        return Vec::new();
    }
    let cell = |row: &[String], i: usize| row.get(i).cloned().unwrap_or_default();
    // every column as wide as its widest cell, wrapped so the whole table fits the screen
    let mut widths: Vec<usize> = (0..cols)
        .map(|i| {
            let head = style::width(&cell(header, i));
            let body_max = body
                .iter()
                .map(|r| style::width(&cell(r, i)))
                .max()
                .unwrap_or(0);
            head.max(body_max)
        })
        .collect();
    let borders = (cols + 1) * 3 + 1;
    let room = width.saturating_sub(borders).max(cols * 3);
    while widths.iter().sum::<usize>() > room {
        let widest = widths
            .iter()
            .enumerate()
            .max_by_key(|(_, w)| **w)
            .map(|(i, _)| i)
            .unwrap_or(0);
        if widths[widest] <= 3 {
            break;
        }
        widths[widest] -= 1;
    }
    let border = Style::fg(p.rule);
    let rule = |left: &str, mid: &str, right: &str| {
        let mut line = Line::new();
        line.add(left, border.clone());
        for (i, w) in widths.iter().enumerate() {
            line.add(&"─".repeat(w + 2), border.clone());
            line.add(if i + 1 == cols { right } else { mid }, border.clone());
        }
        line
    };
    let mut rows = vec![rule("┌", "┬", "┐")];
    if !header.is_empty() {
        rows.extend(table_row(
            header,
            &widths,
            &border,
            &Style {
                bold: true,
                ..Style::default()
            },
            true,
        ));
        rows.push(rule("├", "┼", "┤"));
    }
    for (n, row) in body.iter().enumerate() {
        if n > 0 {
            rows.push(rule("├", "┼", "┤"));
        }
        rows.extend(table_row(row, &widths, &border, &Style::default(), false));
    }
    rows.push(rule("└", "┴", "┘"));
    rows
}

/// One table row, each cell wrapped to its column and padded to it.
fn table_row(
    cells: &[String],
    widths: &[usize],
    border: &Style,
    text: &Style,
    centre: bool,
) -> Vec<Line> {
    let wrapped: Vec<Vec<String>> = widths
        .iter()
        .enumerate()
        .map(|(i, w)| {
            let cell = cells.get(i).cloned().unwrap_or_default();
            let mut lines: Vec<String> = Vec::new();
            let mut rest = cell;
            while style::width(&rest) > *w {
                let cut = style::offset_at(&rest, *w).max(1);
                let (head, tail) = rest.split_at(cut.min(rest.len()));
                lines.push(head.to_string());
                rest = tail.to_string();
            }
            lines.push(rest);
            lines
        })
        .collect();
    let height = wrapped.iter().map(Vec::len).max().unwrap_or(1);
    let mut rows = Vec::new();
    for line in 0..height {
        let mut row = Line::new();
        row.add("│", border.clone());
        for (i, w) in widths.iter().enumerate() {
            let text_line = wrapped[i].get(line).cloned().unwrap_or_default();
            let used = style::width(&text_line);
            let pad = w.saturating_sub(used);
            let (before, after) = if centre {
                (pad / 2, pad - pad / 2)
            } else {
                (0, pad)
            };
            row.add(" ", border.clone());
            row.add(&" ".repeat(before), text.clone());
            row.add(&text_line, text.clone());
            row.add(&" ".repeat(after), text.clone());
            row.add(" ", border.clone());
            row.add("│", border.clone());
        }
        rows.push(row);
    }
    rows
}

/// One block of Markdown as rows for a pane `width` cells wide, each row drawn beside the thread: the first with
/// `first` (the reply's branch) and the rest with `rest`. Nothing blank at either end, and no trailing spaces —
/// FreeHand's `gutter` (ui.py:474) strips both.
pub fn block(text: &str, width: usize, first: &str, rest: &str, p: &Palette) -> Vec<Line> {
    let mark = Style::fg(p.rule);
    let mut rows: Vec<Line> = Vec::new();
    let lines: Vec<&str> = text.split('\n').collect();
    let mut i = 0;
    let mut para: Vec<String> = Vec::new();
    let flush_para = |para: &mut Vec<String>, rows: &mut Vec<Line>| {
        if para.is_empty() {
            return;
        }
        let joined = para.join(" ");
        para.clear();
        let base = Style::default();
        let runs = inline(&joined, &base, p);
        rows.extend(wrap(&runs, width, rest, &mark));
    };
    let mut seen = usize::MAX;
    while i < lines.len() {
        if i == seen {
            // a branch left the index where it was: take the line as it stands rather than look at it again
            i += 1;
            continue;
        }
        seen = i;
        let line = lines[i];
        let trimmed = line.trim();
        // a fenced block: everything up to the closing fence, in `markdown.code`
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            flush_para(&mut para, &mut rows);
            let fence = &trimmed[..3];
            i += 1;
            let mut code: Vec<&str> = Vec::new();
            while i < lines.len() && !lines[i].trim().starts_with(fence) {
                code.push(lines[i]);
                i += 1;
            }
            if i < lines.len() {
                i += 1; // the closing fence
            }
            let code_style = Style::fg(p.code);
            for row in code {
                let mut l = Line::new();
                l.add(rest, mark.clone());
                l.add(row, code_style.clone());
                rows.push(l);
            }
            continue;
        }
        // a heading: bold, and h1 also italic and underlined (`markdown.h1`); the marks are not shown
        if let Some(hashes) = trimmed.strip_prefix('#') {
            let level = 1 + hashes.chars().take_while(|c| *c == '#').count();
            let title = hashes.trim_start_matches('#').trim();
            if !title.is_empty() {
                flush_para(&mut para, &mut rows);
                let base = Style {
                    bold: true,
                    italic: level == 1,
                    underline: level == 1,
                    ..Style::default()
                };
                rows.extend(wrap(&inline(title, &base, p), width, rest, &mark));
                i += 1;
                continue;
            }
        }
        // a horizontal rule: `---`, drawn as FreeHand draws it (`markdown.hr`)
        if trimmed.len() >= 3
            && (trimmed.chars().all(|c| c == '-')
                || trimmed.chars().all(|c| c == '*')
                || trimmed.chars().all(|c| c == '_'))
            && !trimmed.contains(' ')
        {
            flush_para(&mut para, &mut rows);
            let mut l = Line::new();
            l.add(rest, mark.clone());
            l.add("---", Style::fg(p.rule));
            rows.push(l);
            i += 1;
            continue;
        }
        // a table: a header row, the `|---|` line, then the body
        if trimmed.starts_with('|') && i + 1 < lines.len() && is_table_rule(lines[i + 1].trim()) {
            flush_para(&mut para, &mut rows);
            let header = table_cells(trimmed);
            i += 2;
            let mut body: Vec<Vec<String>> = Vec::new();
            while i < lines.len() && lines[i].trim().starts_with('|') {
                body.push(table_cells(lines[i].trim()));
                i += 1;
            }
            for row in table(&header, &body, width.saturating_sub(style::width(rest)), p) {
                let mut l = Line::new();
                l.add(rest, mark.clone());
                for (st, part) in row.parts {
                    l.parts.push((st, part));
                }
                rows.push(l);
            }
            continue;
        }
        // a block quote: italic dim, with the quote mark kept
        if trimmed.starts_with('>') {
            flush_para(&mut para, &mut rows);
            let mut quoted: Vec<String> = Vec::new();
            while i < lines.len() && lines[i].trim().starts_with('>') {
                quoted.push(
                    lines[i]
                        .trim()
                        .trim_start_matches('>')
                        .trim_start()
                        .to_string(),
                );
                i += 1;
            }
            let base = Style {
                italic: true,
                fg: Some(p.dim.to_string()),
                ..Style::default()
            };
            let joined = quoted.join(" ");
            let runs = inline(&joined, &base, p);
            for row in wrap(&runs, width, rest, &mark) {
                // the quote bar after the thread, before the text
                let mut l = Line::new();
                l.add(rest, mark.clone());
                l.add("▌ ", Style::fg(p.rule));
                for (st, part) in row.parts.into_iter().skip(1) {
                    l.parts.push((st, part));
                }
                rows.push(l);
            }
            continue;
        }
        // a list: `- `, `* `, `+ ` bullets and `1.` numbers, with the continuation indented under the marker
        if list_marker(line).is_some() {
            flush_para(&mut para, &mut rows);
            let mut n = i;
            let mut items: Vec<(String, String)> = Vec::new();
            while n < lines.len() {
                // a blank line between the items of a loose list is part of the list
                if lines[n].trim().is_empty() {
                    if n + 1 < lines.len() && list_marker(lines[n + 1]).is_some() {
                        n += 1;
                        continue;
                    }
                    break;
                }
                let Some((m, _)) = list_marker(lines[n]) else {
                    break;
                };
                let body = lines[n].trim()[m.len()..].trim_start().to_string();
                items.push((m, body));
                n += 1;
                while n < lines.len()
                    && list_marker(lines[n]).is_none()
                    && !lines[n].trim().is_empty()
                    && lines[n].starts_with(' ')
                {
                    let last = items.last_mut().expect("an item");
                    last.1.push(' ');
                    last.1.push_str(lines[n].trim());
                    n += 1;
                }
            }
            i = n.max(i + 1); // always past the line looked at, or the loop would spin on it
            let mut number = 0usize;
            for (m, body) in items {
                let marker_text = if m.ends_with('.') {
                    number += 1;
                    format!("{number}. ")
                } else {
                    "- ".to_string()
                };
                let hang = " ".repeat(style::width(&marker_text));
                let base = Style::default();
                let runs = inline(&body, &base, p);
                let room = width
                    .saturating_sub(style::width(rest) + style::width(&marker_text))
                    .max(8);
                // the first row carries the marker, the others the same room without it
                let mut wrapped: Vec<Line> = Vec::new();
                let mut first_row = true;
                for mut row in wrap(&runs, room, "", &Style::default()) {
                    let mut l = Line::new();
                    l.add(rest, mark.clone());
                    if first_row {
                        l.add(&marker_text, Style::default());
                        first_row = false;
                    } else {
                        l.add(&hang, Style::default());
                    }
                    for (st, part) in row.parts.drain(..) {
                        l.parts.push((st, part));
                    }
                    wrapped.push(l);
                }
                rows.extend(wrapped);
            }
            continue;
        }
        // a blank line ends the paragraph
        if trimmed.is_empty() {
            flush_para(&mut para, &mut rows);
            i += 1;
            continue;
        }
        para.push(trimmed.to_string());
        i += 1;
    }
    flush_para(&mut para, &mut rows);

    // FreeHand's gutter: no blank rows at either end, and no trailing spaces on a row
    while rows.first().is_some_and(|l| l.text().trim().is_empty()) {
        rows.remove(0);
    }
    while rows.last().is_some_and(|l| l.text().trim().is_empty()) {
        rows.pop();
    }
    for row in rows.iter_mut() {
        while let Some((_, part)) = row.parts.last_mut() {
            let cut = part.trim_end().len();
            if cut == part.len() {
                break;
            }
            if cut == 0 {
                row.parts.pop();
            } else {
                part.truncate(cut);
                break;
            }
        }
    }

    // the first row carries the reply's branch instead of the thread
    if let Some(first_row) = rows.first_mut()
        && let Some((st, part)) = first_row.parts.first_mut()
    {
        if part == rest {
            *part = first.to_string();
        }
        let _ = st;
    }
    rows
}

/// `| a | b |` as its cells.
fn table_cells(line: &str) -> Vec<String> {
    let inner = line.trim().trim_start_matches('|').trim_end_matches('|');
    inner.split('|').map(|c| c.trim().to_string()).collect()
}

/// `|---|---|` or `|:--|--:|` — the line that says a table's columns.
fn is_table_rule(line: &str) -> bool {
    let inner = line.trim().trim_start_matches('|').trim_end_matches('|');
    !inner.is_empty()
        && inner.split('|').all(|c| {
            let c = c.trim();
            !c.is_empty() && c.chars().all(|ch| ch == '-' || ch == ':')
        })
}

/// The list marker a line starts with — `- `, `* `, `+ `, `1. `, `1) ` — and how far in it is.
fn list_marker(line: &str) -> Option<(String, usize)> {
    let indent = line.len() - line.trim_start().len();
    let t = line.trim_start();
    for m in ["- ", "* ", "+ "] {
        if t.starts_with(m) {
            return Some((m.to_string(), indent));
        }
    }
    let digits: String = t.chars().take_while(char::is_ascii_digit).collect();
    if !digits.is_empty() && t[digits.len()..].starts_with(['.', ')']) {
        let after = &t[digits.len() + 1..];
        if after.starts_with(' ') || after.is_empty() {
            return Some((t[..digits.len() + 1].to_string(), indent));
        }
    }
    None
}

/// The reply as it is streamed: text arrives in pieces, and a block is only drawn once it is whole — at a blank
/// line, or when a code fence closes — as FreeHand's `emit` does (ui.py:744-760). `finish` draws what is left when
/// the turn ends; a fence that never closes is drawn as the code it was opened as.
pub struct Stream {
    lines: Vec<String>,
    partial: String,
    fence: Option<String>,
    /// Whether anything has been drawn for this reply: the first block takes the branch, the next ones a thread row
    /// between them, as `reply` does (ui.py:713-725).
    started: bool,
}

impl Stream {
    pub fn new() -> Stream {
        Stream {
            lines: Vec::new(),
            partial: String::new(),
            fence: None,
            started: false,
        }
    }

    /// Feed a delta; returns the blocks that are now complete, as rows.
    pub fn push(
        &mut self,
        delta: &str,
        width: usize,
        first: &str,
        rest: &str,
        p: &Palette,
    ) -> Vec<Vec<Line>> {
        self.partial.push_str(delta);
        let mut out: Vec<Vec<Line>> = Vec::new();
        while let Some(at) = self.partial.find('\n') {
            let line: String = self.partial.drain(..=at).collect();
            self.emit(
                line.trim_end_matches('\n')
                    .trim_end_matches('\r')
                    .to_string(),
                width,
                first,
                rest,
                p,
                &mut out,
            );
        }
        out
    }

    /// What is left when the turn ends, as rows.
    pub fn finish(&mut self, width: usize, first: &str, rest: &str, p: &Palette) -> Vec<Vec<Line>> {
        let mut out: Vec<Vec<Line>> = Vec::new();
        if !self.partial.is_empty() {
            let line = std::mem::take(&mut self.partial);
            self.emit(
                line.trim_end_matches('\r').to_string(),
                width,
                first,
                rest,
                p,
                &mut out,
            );
        }
        self.flush(width, first, rest, p, &mut out);
        out
    }

    fn emit(
        &mut self,
        line: String,
        width: usize,
        first: &str,
        rest: &str,
        p: &Palette,
        out: &mut Vec<Vec<Line>>,
    ) {
        let stripped = line.trim();
        // inside a fence every line is code, until the closing one
        if let Some(fence) = self.fence.clone() {
            let closes = stripped.starts_with(fence.as_str());
            self.lines.push(line);
            if closes {
                self.fence = None;
                self.flush(width, first, rest, p, out);
            }
            return;
        }
        if stripped.starts_with("```") || stripped.starts_with("~~~") {
            self.fence = Some(stripped[..3].to_string());
            self.lines.push(line);
        } else if stripped.is_empty() {
            self.flush(width, first, rest, p, out);
        } else {
            self.lines.push(line);
        }
    }

    fn flush(
        &mut self,
        width: usize,
        first: &str,
        rest: &str,
        p: &Palette,
        out: &mut Vec<Vec<Line>>,
    ) {
        if self.lines.is_empty() {
            return;
        }
        let text = self.lines.join("\n");
        self.lines.clear();
        self.fence = None;
        let rows = block(
            &text,
            width,
            if self.started { rest } else { first },
            rest,
            p,
        );
        if rows.is_empty() {
            return;
        }
        self.started = true;
        out.push(rows);
    }
}

#[cfg(test)]
mod width_tests {
    use super::*;

    #[test]
    fn wrapped_list_rows_never_exceed_the_pane() {
        let text = "- 模型干活时，活动行下面会多一行实时 HUD，随 turn 更新：` turn 325 · context 571K / 1.05M · in 106K (cached 105K) out 324K · total $0.56 `";
        let p = style::palette("dark");
        for width in 40..=120usize {
            let rows = block(text, width, "  ", "  ", p);
            for row in &rows {
                assert!(
                    style::width(&row.text()) <= width,
                    "width {width}: {:?} is {} cells",
                    row.text(),
                    style::width(&row.text())
                );
            }
            assert!(
                rows.iter().any(|r| r.text().contains("context")),
                "width {width}: the word context was split or lost"
            );
        }
    }
}
