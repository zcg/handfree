//! Small Markdown block parser for the desktop window: pulldown-cmark events become display blocks (headings,
//! paragraphs, code, quotes, lists, tables, rules) that GPUI renders as Fluent cards. Inline marks are already
//! resolved to text; a later milestone can keep spans for coloured inline code/bold.
use gpui::SharedString;
use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};

/// A display block. Text is a `SharedString` so the cached blocks clone cheaply on every paint.
#[derive(Debug, Clone, PartialEq)]
pub enum Block {
    Heading(u8, SharedString),
    Paragraph(SharedString),
    Code(SharedString),
    Quote(SharedString),
    List(Vec<SharedString>),
    Table(Vec<Vec<SharedString>>),
    Rule,
}

pub fn blocks(source: &str) -> Vec<Block> {
    let options = Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH;
    let mut out: Vec<Block> = Vec::new();
    let mut text = String::new();
    let mut heading: Option<u8> = None;
    let mut list: Option<Vec<SharedString>> = None;
    let mut item: Option<String> = None;
    let mut code: Option<String> = None;
    let mut quote = 0usize;
    let mut table: Option<Vec<Vec<SharedString>>> = None;
    let mut row: Option<Vec<SharedString>> = None;
    let mut cell = String::new();
    let mut keycap = 0usize;
    for event in Parser::new_ext(source, options) {
        match event {
            Event::Start(Tag::Heading { level, .. }) => {
                text.clear();
                heading = Some(match level {
                    pulldown_cmark::HeadingLevel::H1 => 1,
                    pulldown_cmark::HeadingLevel::H2 => 2,
                    pulldown_cmark::HeadingLevel::H3 => 3,
                    pulldown_cmark::HeadingLevel::H4 => 4,
                    pulldown_cmark::HeadingLevel::H5 => 5,
                    pulldown_cmark::HeadingLevel::H6 => 6,
                });
            }
            Event::End(TagEnd::Heading(_)) => {
                let title = text.trim().to_string();
                text.clear();
                if !title.is_empty() {
                    out.push(Block::Heading(heading.take().unwrap_or(1), title.into()));
                }
                heading = None;
            }
            Event::Start(Tag::Paragraph) => text.clear(),
            Event::End(TagEnd::Paragraph) => {
                if item.is_some() {
                    continue;
                }
                let body = text.trim().to_string();
                text.clear();
                if body.is_empty() {
                    continue;
                }
                if quote > 0 {
                    out.push(Block::Quote(body.into()));
                } else {
                    out.push(Block::Paragraph(body.into()));
                }
            }
            Event::Start(Tag::BlockQuote(_)) => {
                quote += 1;
                text.clear();
            }
            Event::End(TagEnd::BlockQuote(_)) => {
                quote = quote.saturating_sub(1);
            }
            Event::Start(Tag::CodeBlock(_)) => {
                code = Some(String::new());
            }
            Event::End(TagEnd::CodeBlock) => {
                let body = code.take().unwrap_or_default();
                out.push(Block::Code(body.trim_end_matches('\n').to_string().into()));
            }
            Event::Start(Tag::List(_)) => {
                list = Some(Vec::new());
            }
            Event::End(TagEnd::List(_)) => {
                if let Some(items) = list.take() {
                    out.push(Block::List(items));
                }
            }
            Event::Start(Tag::Item) => {
                item = Some(String::new());
            }
            Event::End(TagEnd::Item) => {
                if let (Some(items), Some(body)) = (&mut list, item.take()) {
                    let body = body.trim().to_string();
                    if !body.is_empty() {
                        items.push(body.into());
                    }
                }
            }
            Event::Start(Tag::Table(_)) => {
                table = Some(Vec::new());
            }
            Event::End(TagEnd::Table) => {
                if let Some(rows) = table.take() {
                    out.push(Block::Table(rows));
                }
            }
            Event::Start(Tag::TableRow | Tag::TableHead) => {
                row = Some(Vec::new());
            }
            Event::End(TagEnd::TableRow | TagEnd::TableHead) => {
                if let (Some(rows), Some(line)) = (&mut table, row.take()) {
                    rows.push(line);
                }
            }
            Event::Start(Tag::TableCell) => cell.clear(),
            Event::End(TagEnd::TableCell) => {
                if let Some(line) = &mut row {
                    line.push(cell.trim().to_string().into());
                }
                cell.clear();
            }
            Event::Code(s) | Event::Text(s) => {
                let s = s.to_string();
                if let Some(body) = &mut code {
                    body.push_str(&s);
                } else if row.is_some() {
                    cell.push_str(&s);
                } else if let Some(body) = &mut item {
                    body.push_str(&s);
                } else {
                    text.push_str(&s);
                }
            }
            Event::InlineHtml(raw) | Event::Html(raw) => {
                let tag = raw.trim().to_ascii_lowercase();
                if tag == "<kbd>" {
                    keycap += 1;
                } else if tag == "</kbd>" {
                    keycap = keycap.saturating_sub(1);
                } else if matches!(tag.as_str(), "<br>" | "<br/>" | "<br />") {
                    if let Some(body) = &mut code {
                        body.push('\n');
                    } else if row.is_some() {
                        cell.push('\n');
                    } else if let Some(body) = &mut item {
                        body.push('\n');
                    } else {
                        text.push('\n');
                    }
                }
            }
            Event::SoftBreak => {
                if let Some(body) = &mut code {
                    body.push('\n');
                } else if row.is_some() {
                    cell.push(' ');
                } else if let Some(body) = &mut item {
                    body.push(' ');
                } else {
                    text.push(' ');
                }
            }
            Event::HardBreak => {
                if row.is_some() {
                    cell.push('\n');
                } else if let Some(body) = &mut item {
                    body.push('\n');
                } else {
                    text.push('\n');
                }
            }
            Event::Rule => out.push(Block::Rule),
            _ => {}
        }
    }
    let _ = heading;
    let _ = keycap;
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headings_paragraphs_lists_and_code_blocks_are_separate() {
        let blocks = blocks(
            "# Title\n\nHello **bold** world.\n\n- one\n- two\n\n```rust\nfn main() {}\n```",
        );
        assert_eq!(
            blocks,
            vec![
                Block::Heading(1, "Title".into()),
                Block::Paragraph("Hello bold world.".into()),
                Block::List(vec!["one".into(), "two".into()]),
                Block::Code("fn main() {}".into()),
            ]
        );
    }

    #[test]
    fn quotes_tables_and_rules_survive() {
        let blocks = blocks("> quoted\n\n| A | B |\n|---|---|\n| 1 | 2 |\n\n---");
        assert_eq!(blocks[0], Block::Quote("quoted".into()));
        assert_eq!(
            blocks[1],
            Block::Table(vec![
                vec!["A".into(), "B".into()],
                vec!["1".into(), "2".into()]
            ])
        );
        assert_eq!(blocks[2], Block::Rule);
    }
}
