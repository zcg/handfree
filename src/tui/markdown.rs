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

/// `text` as inline runs, parsed with pulldown-cmark so entities (`&amp;`), escapes, HTML tags, code spans,
/// emphasis and links follow CommonMark instead of a hand-written scanner.
fn inline(text: &str, base: &Style, p: &Palette) -> Vec<Run> {
    use pulldown_cmark::{Event, LinkType, Options, Parser, Tag, TagEnd};
    fn push(out: &mut Vec<Run>, text: &str, style: &Style) {
        if !text.is_empty() {
            out.push(Run {
                text: text.to_string(),
                style: style.clone(),
            });
        }
    }
    let mut out: Vec<Run> = Vec::new();
    let mut style = base.clone();
    let mut wrappers: Vec<Style> = Vec::new();
    let mut link: Option<(String, LinkType, Style)> = None;
    let mut images: Vec<(String, usize, Style)> = Vec::new();
    let mut keycaps = 0usize;
    let parser = Parser::new_ext(text, Options::ENABLE_STRIKETHROUGH);
    for event in parser {
        match event {
            Event::Start(Tag::Strong) => {
                wrappers.push(style.clone());
                style.bold = true;
            }
            Event::Start(Tag::Emphasis) => {
                wrappers.push(style.clone());
                style.italic = true;
            }
            Event::Start(Tag::Strikethrough) => {
                // The theme has no strike-through role; the marks are dropped, the words stay.
                wrappers.push(style.clone());
            }
            Event::End(TagEnd::Strong | TagEnd::Emphasis | TagEnd::Strikethrough) => {
                style = wrappers.pop().unwrap_or_else(|| base.clone());
            }
            Event::Start(Tag::Link {
                dest_url,
                link_type,
                ..
            }) => {
                let prev = style.clone();
                style.underline = true;
                style.fg = Some(p.accent.to_string());
                link = Some((dest_url.to_string(), link_type, prev));
            }
            Event::End(TagEnd::Link) => {
                if let Some((url, kind, prev)) = link.take() {
                    style = prev;
                    let mut dest = url.clone();
                    if kind == LinkType::Email && !dest.starts_with("mailto:") {
                        dest = format!("mailto:{dest}");
                    }
                    if !dest.is_empty() {
                        push(
                            &mut out,
                            &format!(" ({dest})"),
                            &Style {
                                fg: Some(p.dim.to_string()),
                                ..style.clone()
                            },
                        );
                    }
                }
            }
            Event::Start(Tag::Image { dest_url, .. }) => {
                images.push((dest_url.to_string(), out.len(), style.clone()));
            }
            Event::End(TagEnd::Image) => {
                if let Some((url, start, prev)) = images.pop() {
                    style = prev;
                    let dim = Style {
                        fg: Some(p.dim.to_string()),
                        ..style.clone()
                    };
                    if out.len() == start {
                        push(&mut out, &url, &dim);
                    } else if !url.is_empty() {
                        push(&mut out, &format!(" ({url})"), &dim);
                    }
                }
            }
            Event::Text(text) => {
                let mut st = style.clone();
                if keycaps > 0 {
                    st.bold = true;
                    st.fg = Some(p.accent.to_string());
                }
                push(&mut out, &visible(&text), &st);
            }
            Event::Code(text) => {
                let mut st = style.clone();
                st.fg = Some(p.code.to_string());
                if keycaps > 0 {
                    st.bold = true;
                    st.fg = Some(p.accent.to_string());
                }
                push(&mut out, &visible(&text), &st);
            }
            Event::InlineHtml(raw) | Event::Html(raw) => {
                let tag = raw.trim().to_ascii_lowercase();
                match tag.as_str() {
                    "<kbd>" => keycaps += 1,
                    "</kbd>" => keycaps = keycaps.saturating_sub(1),
                    "<b>" | "<strong>" => {
                        wrappers.push(style.clone());
                        style.bold = true;
                    }
                    "<i>" | "<em>" => {
                        wrappers.push(style.clone());
                        style.italic = true;
                    }
                    "</b>" | "</strong>" | "</i>" | "</em>" => {
                        style = wrappers.pop().unwrap_or_else(|| base.clone());
                    }
                    "<code>" => {
                        wrappers.push(style.clone());
                        style.fg = Some(p.code.to_string());
                    }
                    "</code>" => {
                        style = wrappers.pop().unwrap_or_else(|| base.clone());
                    }
                    "<br>" | "<br/>" | "<br />" => push(&mut out, "\n", &style),
                    _ => {}
                }
            }
            Event::SoftBreak => push(&mut out, " ", &style),
            Event::HardBreak => push(&mut out, "\n", &style),
            _ => {}
        }
    }
    out
}

/// Text from the model may carry controls or non-breaking spaces; neither has a cell of its own.
fn visible(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control() || *c == '\n')
        .map(|c| if c == '\u{a0}' { ' ' } else { c })
        .collect()
}

/// The runs wrapped to `width` cells, each row starting with `indent` (drawn in `mark`). A word wider than the row
/// is cut where the row ends, and a character wider than the room left for it gets a row of its own.
fn wrap(runs: &[Run], width: usize, indent: &str, mark: &Style) -> Vec<Line> {
    let room = width.saturating_sub(style::width(indent)).max(1);
    let mut rows: Vec<Line> = Vec::new();
    let mut row = Line::new();
    let mut used = 0usize;
    let mut started = false;
    for run in runs {
        let mut segments = run.text.split('\n');
        let mut first_segment = true;
        while let Some(segment) = segments.next() {
            if !first_segment {
                if !row.parts.is_empty() {
                    rows.push(std::mem::take(&mut row));
                }
                used = 0;
                started = false;
            }
            first_segment = false;
            for word in segment.split_inclusive(' ') {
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
                        row.add(rest, run.style.clone());
                        used += w;
                        rest = "";
                    } else {
                        let fits = room - used;
                        let cut = style::cells(rest, 0, fits);
                        if cut.is_empty() {
                            if used > 0 {
                                rows.push(std::mem::take(&mut row));
                                used = 0;
                                started = false;
                                continue;
                            }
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
                // A break space at the end of a row is dropped: adding it made the row wider than `room`, and
                // the draw then cut the last word in half (context became "cont"/"xt").
                if !tail.is_empty() && used + style::width(tail) <= room {
                    row.add(tail, run.style.clone());
                    used += style::width(tail);
                }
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
            p,
        ));
        rows.push(rule("├", "┼", "┤"));
    }
    for (n, row) in body.iter().enumerate() {
        if n > 0 {
            rows.push(rule("├", "┼", "┤"));
        }
        rows.extend(table_row(
            row,
            &widths,
            &border,
            &Style::default(),
            false,
            p,
        ));
    }
    rows.push(rule("└", "┴", "┘"));
    rows
}

/// One table row, each cell parsed as inline Markdown, wrapped to its column and padded to it.
fn table_row(
    cells: &[String],
    widths: &[usize],
    border: &Style,
    text: &Style,
    centre: bool,
    p: &Palette,
) -> Vec<Line> {
    let wrapped: Vec<Vec<Vec<(Style, String)>>> = widths
        .iter()
        .enumerate()
        .map(|(i, w)| {
            let cell = cells.get(i).cloned().unwrap_or_default();
            let runs = inline(&cell, text, p);
            wrap(&runs, *w, "", &Style::default())
                .into_iter()
                .map(|line| line.parts)
                .collect()
        })
        .collect();
    let height = wrapped.iter().map(Vec::len).max().unwrap_or(1).max(1);
    let mut rows = Vec::new();
    for line in 0..height {
        let mut row = Line::new();
        row.add("│", border.clone());
        for (i, w) in widths.iter().enumerate() {
            let parts = wrapped[i].get(line).cloned().unwrap_or_default();
            let used: usize = parts.iter().map(|(_, t)| style::width(t)).sum();
            let pad = w.saturating_sub(used);
            let (before, after) = if centre {
                (pad / 2, pad - pad / 2)
            } else {
                (0, pad)
            };
            row.add(" ", border.clone());
            row.add(&" ".repeat(before), text.clone());
            for (st, part) in parts {
                row.add(&part, st);
            }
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
    let cleaned = clean_source(text);
    let lines: Vec<&str> = cleaned.split('\n').collect();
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
            let lang = trimmed[3..].trim().to_string();
            i += 1;
            let mut code: Vec<&str> = Vec::new();
            while i < lines.len() && !lines[i].trim().starts_with(fence) {
                code.push(lines[i]);
                i += 1;
            }
            if i < lines.len() {
                i += 1; // the closing fence
            }
            for parts in code_runs(&lang, &code, p) {
                let mut l = Line::new();
                l.add(rest, mark.clone());
                for (st, part) in parts {
                    l.add(&part, st);
                }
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
        // a block quote: italic dim, with one "▌ " bar per nesting level; lines at the same depth form one
        // paragraph, and an empty quoted line separates paragraphs inside the quote.
        if trimmed.starts_with('>') {
            flush_para(&mut para, &mut rows);
            let base = Style {
                italic: true,
                fg: Some(p.dim.to_string()),
                ..Style::default()
            };
            let mut paragraph: Vec<String> = Vec::new();
            let mut depth = 0usize;
            let flush_quote = |paragraph: &mut Vec<String>, depth: usize, rows: &mut Vec<Line>| {
                if paragraph.is_empty() {
                    return;
                }
                let joined = paragraph.join(" ");
                paragraph.clear();
                let runs = inline(&joined, &base, p);
                let indent = format!("{rest}{}", "▌ ".repeat(depth));
                rows.extend(wrap(&runs, width, &indent, &mark));
            };
            while i < lines.len() && lines[i].trim_start().starts_with('>') {
                let mut rest_line = lines[i].trim_start();
                let mut level = 0usize;
                loop {
                    if let Some(after) = rest_line.strip_prefix('>') {
                        level += 1;
                        rest_line = after.strip_prefix(' ').unwrap_or(after);
                    } else {
                        break;
                    }
                }
                let text = rest_line.trim().to_string();
                if level != depth || text.is_empty() {
                    flush_quote(&mut paragraph, depth, &mut rows);
                    depth = level;
                    if text.is_empty() {
                        i += 1;
                        continue;
                    }
                }
                paragraph.push(text);
                i += 1;
            }
            flush_quote(&mut paragraph, depth, &mut rows);
            continue;
        }
        // a list: bullets and ordered numbers, nested by indentation; ordered lists keep their starting number
        // and count per nesting level, with continuation lines indented under the item's marker.
        if list_marker(line).is_some() {
            flush_para(&mut para, &mut rows);
            let mut raw: Vec<(String, usize, Vec<String>)> = Vec::new();
            let mut n = i;
            while n < lines.len() {
                let ln = lines[n];
                if ln.trim().is_empty() {
                    let mut k = n + 1;
                    while k < lines.len() && lines[k].trim().is_empty() {
                        k += 1;
                    }
                    if k < lines.len() && list_marker(lines[k]).is_some() {
                        n = k;
                        continue;
                    }
                    break;
                }
                let Some((marker, indent)) = list_marker(ln) else {
                    break;
                };
                let t = ln.trim_start();
                let body = t[marker.len()..].trim_start().to_string();
                raw.push((marker, indent, vec![body]));
                n += 1;
                while n < lines.len()
                    && !lines[n].trim().is_empty()
                    && list_marker(lines[n]).is_none()
                    && lines[n].starts_with(' ')
                {
                    if let Some(last) = raw.last_mut() {
                        last.2.push(lines[n].trim().to_string());
                    }
                    n += 1;
                }
            }
            i = n.max(i + 1);
            struct Level {
                indent: usize,
                ordered: bool,
                next: u64,
            }
            let mut levels: Vec<Level> = Vec::new();
            for (marker, indent, body_lines) in raw {
                let ordered = marker.ends_with('.') || marker.ends_with(')');
                let number: u64 = if ordered {
                    marker.trim_end_matches(['.', ')']).parse().unwrap_or(1)
                } else {
                    0
                };
                while levels.last().is_some_and(|l| l.indent > indent) {
                    levels.pop();
                }
                let same_kind = levels
                    .last()
                    .is_some_and(|l| l.indent == indent && l.ordered == ordered);
                if !same_kind {
                    if levels.last().is_some_and(|l| l.indent == indent) {
                        levels.pop();
                    }
                    levels.push(Level {
                        indent,
                        ordered,
                        next: number,
                    });
                }
                let level = levels.last_mut().expect("pushed");
                let marker_text = if ordered {
                    let shown = level.next;
                    level.next += 1;
                    format!("{shown}. ")
                } else {
                    "- ".to_string()
                };
                let prefix = format!("{}{}", " ".repeat(indent), marker_text);
                let hang = " ".repeat(style::width(&prefix));
                let joined = body_lines.join(" ");
                let runs = inline(&joined, &Style::default(), p);
                let room = width
                    .saturating_sub(style::width(rest) + style::width(&prefix))
                    .max(1);
                let wrapped = wrap(&runs, room, "", &Style::default());
                let wrapped = if wrapped.is_empty() {
                    vec![Line::new()]
                } else {
                    wrapped
                };
                for (row_no, mut row) in wrapped.into_iter().enumerate() {
                    let mut l = Line::new();
                    l.add(rest, mark.clone());
                    if row_no == 0 {
                        l.add(&prefix, Style::default());
                    } else {
                        l.add(&hang, Style::default());
                    }
                    l.parts.append(&mut row.parts);
                    rows.push(l);
                }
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

/// A fenced code block's rows: highlighted when the optional `syntax` feature is built and the language is known
/// and within the work bounds, otherwise plain `markdown.code` colour. One row per source line (blank lines stay).
fn code_runs(lang: &str, code: &[&str], p: &Palette) -> Vec<Vec<(Style, String)>> {
    #[cfg(feature = "syntax")]
    if !lang.is_empty()
        && let Some(rows) = super::syntax::highlight(lang, code, p)
    {
        return rows;
    }
    let _ = lang;
    let plain = Style::fg(p.code);
    code.iter()
        .map(|line| {
            if line.is_empty() {
                Vec::new()
            } else {
                vec![(plain.clone(), (*line).to_string())]
            }
        })
        .collect()
}

/// Model Markdown as safe display text: terminal controls removed, tabs expanded at 4-cell stops, CRLF/CR
/// normalised, U+00A0 turned into a space, and HTML comments (`<!-- ... -->`) dropped.
fn clean_source(text: &str) -> String {
    let stripped = super::ansi::strip_sequences(text);
    let stripped = stripped.replace("\r\n", "\n").replace('\r', "\n");
    let mut out = String::with_capacity(stripped.len());
    let mut chars = stripped.chars().peekable();
    let mut column = 0usize;
    while let Some(c) = chars.next() {
        if c == '<' && chars.peek() == Some(&'!') {
            let mut look = String::new();
            let mut probe = chars.clone();
            for _ in 0..3 {
                if let Some(ch) = probe.next() {
                    look.push(ch);
                }
            }
            if look == "--" {
                // consume "!--", then everything up to "-->"; keep its line breaks so blocks stay apart
                for _ in 0..3 {
                    chars.next();
                }
                let mut dash = 0usize;
                for ch in chars.by_ref() {
                    if ch == '\n' {
                        out.push('\n');
                        column = 0;
                    }
                    if ch == '-' {
                        dash += 1;
                    } else {
                        if ch == '>' && dash >= 2 {
                            break;
                        }
                        dash = 0;
                    }
                }
                continue;
            }
        }
        match c {
            '\t' => {
                let spaces = 4 - column % 4;
                for _ in 0..spaces {
                    out.push(' ');
                }
                column += spaces;
            }
            '\n' => {
                out.push('\n');
                column = 0;
            }
            '\u{a0}' => {
                out.push(' ');
                column += 1;
            }
            c if c.is_control() => {}
            c => {
                out.push(c);
                column += style::width(&c.to_string());
            }
        }
    }
    out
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

#[cfg(test)]
mod corpus_tests {
    use super::*;

    fn rows(text: &str, width: usize) -> Vec<Line> {
        block(text, width, "  ", "  ", style::palette("dark"))
    }

    fn plain(text: &str, width: usize) -> String {
        rows(text, width)
            .iter()
            .map(|l| l.text())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn style_has(text: &str, width: usize, needle: &str, check: impl Fn(&Style) -> bool) -> bool {
        rows(text, width).iter().any(|line| {
            line.parts.iter().any(|(st, part)| {
                part.contains(needle)
                    && check(&Style {
                        fg: st.fg.clone(),
                        bg: st.bg.clone(),
                        bold: st.bold,
                        italic: st.italic,
                        underline: st.underline,
                        reverse: st.reverse,
                    })
            })
        })
    }

    const SAMPLES: &[(&str, &str)] = &[
        (
            "headings",
            "# 제목 One\n\n## Second heading\n\n### Third heading",
        ),
        ("inline", "Plain **bold** *italic* `inline` and ***both***."),
        ("lists", "- alpha\n- beta\n  - child\n  - next\n- end"),
        (
            "nested-number",
            "9. nine\n   1. child alpha\n   2. child beta\n10. ten",
        ),
        (
            "list-code",
            "1. first item\n\n   ```py\n   print(\"hello\")\n   ```\n\n2. last item",
        ),
        (
            "quote-table",
            "> | Name | Value |\n> |---|---|\n> | a | b |",
        ),
        (
            "quotes",
            "> first line\n>\n> > nested **quote**\n>\n> last line",
        ),
        (
            "links",
            "Visit [the guide](https://example.org/manual) for details.",
        ),
        (
            "table",
            "| Language | Example |\n|---|---|\n| **Rust** | `let` |\n| 한국어 | *테스트* |",
        ),
        (
            "checkbox",
            "- [x] test done **yes**\n- [ ] TODO\n  - [X] sub-item",
        ),
        (
            "html-key",
            "비교 <kbd>Ctrl</kbd> + <b>Enter</b> and A<br>B &amp; 한글 &lt;신호&gt;.",
        ),
        ("space", "left\u{a0}right &nbsp; &copy; `a\u{a0}b`"),
        (
            "comment",
            "before\n\n<!-- hidden\nsecond line\n-->\n\nafter",
        ),
        ("blank-code", "```text\n\n    block\n\n    next\n\n```"),
        ("empty-code", "```\n```"),
        (
            "mixed-images",
            "[docs](guide) ![map](x.png) ![](img/y.png) **end**",
        ),
        ("image-only", "![](logo.png)"),
        (
            "email",
            "<reader@example.org> [local file](<src/my files/file.rs>)",
        ),
        ("rule", "above\n\n---\n\nbelow"),
        (
            "indent",
            "```python\nif ready:\n\tstart()\n\tif nested:\n\t\tfinish()\n```",
        ),
        (
            "patch",
            "```diff\n--- old.rs\n+++ new.rs\n@@ -1,1 +1,1 @@\n-old\n+new\n```",
        ),
        (
            "json",
            "```json\n{ \"flag\": true, \"data\": [1, 2], \"key\": null }\n```",
        ),
        (
            "rust",
            "```rust\nfn greet(name: &str) -> String {\n    format!(\"Hello, {name}!\")\n}\n```",
        ),
        ("code", "```ts\nconst retries: number = 42; // checked\n```"),
        (
            "korean",
            "한글과 English가 섞인 문장에서 줄바꿈을 확인합니다. 한글과 English가 섞인 문장에서 줄바꿈을 확인합니다. 마지막입니다。",
        ),
        (
            "wide",
            "한글 😀 cafe\u{301} 🦀 문장 한글 😀 cafe\u{301} 🦀 문장 끝",
        ),
        (
            "url",
            "한글 https://example.org/long-path/long-path/long-path/end",
        ),
    ];

    #[test]
    fn headings_and_inline_spans_follow_markdown() {
        let text = plain("# 제목 One\n\n## Second heading\n\n### Third heading", 80);
        assert!(
            text.contains("제목 One")
                && text.contains("Second heading")
                && text.contains("Third heading")
        );
        assert!(style_has("# 제목 One", 80, "제목", |s| s.bold
            && s.italic
            && s.underline));
        assert!(style_has("### Third", 80, "Third", |s| s.bold && !s.italic));
        let inline = plain("Plain **bold** *italic* `inline` and ***both***.", 80);
        assert_eq!(inline.trim(), "Plain bold italic inline and both.");
        assert!(style_has("Plain **bold**", 80, "bold", |s| s.bold));
        assert!(style_has("Plain *italic*", 80, "italic", |s| s.italic));
        assert!(style_has("Plain `inline`", 80, "inline", |s| s
            .fg
            .as_deref()
            == Some(style::DARK.code)));
        assert!(style_has("and ***both***.", 80, "both", |s| s.bold && s.italic));
    }

    #[test]
    fn lists_keep_nesting_and_starting_numbers() {
        let nested = plain("- alpha\n- beta\n  - child\n  - next\n- end", 80);
        assert!(nested.contains("- alpha"));
        assert!(
            nested.contains("  - child"),
            "nested bullet keeps its indent: {nested:?}"
        );
        assert!(nested.contains("  - next"));
        assert!(nested.lines().any(|l| l.trim() == "- end"));
        let numbered = plain("9. nine\n   1. child alpha\n   2. child beta\n10. ten", 80);
        assert!(numbered.contains("9. nine"), "{numbered:?}");
        assert!(numbered.contains("   1. child alpha"), "{numbered:?}");
        assert!(numbered.contains("   2. child beta"), "{numbered:?}");
        assert!(numbered.contains("10. ten"), "{numbered:?}");
        let code_list = plain(
            "1. first item\n\n   ```py\n   print(\"hello\")\n   ```\n\n2. last item",
            80,
        );
        assert!(code_list.contains("first item"));
        assert!(code_list.contains("print(\"hello\")"));
        assert!(code_list.contains("2. last item"));
    }

    #[test]
    fn tables_render_inline_cells_and_checkboxes_keep_their_box() {
        let text = plain(
            "| Language | Example |\n|---|---|\n| **Rust** | `let` |\n| 한국어 | *테스트* |",
            80,
        );
        assert!(text.contains("Language") && text.contains("Example"));
        assert!(text.contains("Rust") && text.contains("let"));
        assert!(text.contains("한국어") && text.contains("테스트"));
        assert!(!text.contains("**") && !text.contains('`'), "{text:?}");
        assert!(style_has("| **Rust** |", 80, "Rust", |s| s.bold));
        assert!(style_has("| `let` |", 80, "let", |s| s.fg.as_deref()
            == Some(style::DARK.code)));
        assert!(style_has("| *테스트* |", 80, "테스트", |s| s.italic));
        let boxes = plain("- [x] test done **yes**\n- [ ] TODO\n  - [X] sub-item", 80);
        assert!(boxes.contains("[x] test done yes"), "{boxes:?}");
        assert!(boxes.contains("[ ] TODO"));
        assert!(boxes.contains("  - [X] sub-item"));
    }

    #[test]
    fn html_entities_comments_and_escapes_are_plain_text() {
        let html = plain(
            "비교 <kbd>Ctrl</kbd> + <b>Enter</b> and A<br>B &amp; 한글 &lt;신호&gt;.",
            80,
        );
        let flat = html.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(
            flat.contains("비교 Ctrl + Enter and A B & 한글 <신호>."),
            "{flat:?}"
        );
        assert!(!html.contains("<kbd>") && !html.contains("&amp;") && !html.contains("<b>"));
        assert!(style_has("<kbd>Ctrl</kbd>", 80, "Ctrl", |s| s.bold && s.fg.is_some()));
        assert!(style_has("<b>Enter</b>", 80, "Enter", |s| s.bold));
        let spaces = plain("left\u{a0}right &nbsp; &copy; `a\u{a0}b`", 80);
        assert!(spaces.contains("left right"), "{spaces:?}");
        assert!(spaces.contains("©"), "{spaces:?}");
        assert!(spaces.contains("a b"), "{spaces:?}");
        let comment = plain("before\n\n<!-- hidden\nsecond line\n-->\n\nafter", 80);
        assert!(
            comment.contains("before") && comment.contains("after"),
            "{comment:?}"
        );
        assert!(!comment.contains("hidden") && !comment.contains("second line"));
    }

    #[test]
    fn images_links_and_email_keep_destination_addresses() {
        let images = plain("[docs](guide) ![map](x.png) ![](img/y.png) **end**", 80);
        assert!(images.contains("docs (guide)"), "{images:?}");
        assert!(images.contains("map (x.png)"), "{images:?}");
        assert!(images.contains("img/y.png"), "{images:?}");
        assert!(images.contains("end"));
        assert!(!images.contains("!["));
        let email = plain(
            "<reader@example.org> [local file](<src/my files/file.rs>)",
            80,
        );
        let flat = email.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(
            flat.contains("reader@example.org (mailto:reader@example.org)"),
            "{flat:?}"
        );
        assert!(
            flat.contains("local file (src/my files/file.rs)"),
            "{flat:?}"
        );
        let rule = plain("above\n\n---\n\nbelow", 80);
        let lines: Vec<&str> = rule.lines().map(str::trim).collect();
        let at = |needle: &str| lines.iter().position(|l| *l == needle);
        assert!(
            at("above") < at("---") && at("---") < at("below"),
            "{lines:?}"
        );
    }

    #[test]
    fn fenced_code_keeps_its_lines_and_expands_tabs() {
        let indent = plain(
            "```python\nif ready:\n\tstart()\n\tif nested:\n\t\tfinish()\n```",
            80,
        );
        assert!(indent.contains("if ready:"));
        assert!(indent.contains("    start()"), "{indent:?}");
        assert!(indent.contains("        finish()"), "{indent:?}");
        assert!(!indent.contains('\t'));
        let blank_sample = "```text\n\n    block\n\n    next\n\n```";
        let blank = plain(blank_sample, 80);
        assert!(
            blank.contains("block") && blank.contains("next"),
            "{blank:?}"
        );
        let blank_rows = rows(blank_sample, 80);
        assert!(blank_rows.len() >= 3, "an internal blank line stays a row");
        assert!(blank_rows[1].text().trim().is_empty());
        let empty = plain("```\n```", 80);
        assert!(!empty.contains("```"));
        let patch = plain(
            "```diff\n--- old.rs\n+++ new.rs\n@@ -1,1 +1,1 @@\n-old\n+new\n```",
            80,
        );
        assert!(patch.contains("-old") && patch.contains("+new") && patch.contains("@@"));
    }

    #[test]
    fn quotes_nest_and_separate_paragraphs() {
        let quote = plain("> first line\n>\n> > nested **quote**\n>\n> last line", 80);
        assert!(
            quote.contains("first line")
                && quote.contains("nested quote")
                && quote.contains("last line")
        );
        assert!(
            quote.lines().any(|l| l.contains("▌ ▌ nested quote")),
            "{quote:?}"
        );
        let styled = quote.lines().map(str::trim).collect::<Vec<_>>();
        assert!(
            styled.len() >= 3,
            "each paragraph is its own row: {quote:?}"
        );
    }

    #[test]
    fn every_sample_fits_the_pane_at_common_widths() {
        for width in [48usize, 80, 120] {
            for (name, sample) in SAMPLES {
                for row in rows(sample, width) {
                    assert!(
                        style::width(&row.text()) <= width,
                        "{name} at {width}: {:?} is {} cells",
                        row.text(),
                        style::width(&row.text())
                    );
                }
            }
        }
    }
}
