//! CommonMark with tables and strikethrough to HTML, formatted like markdown-it (raw HTML escaped, not passed through),
//! so exported pages match the ones the Python tool writes.
use pulldown_cmark::{Alignment, CodeBlockKind, Event, LinkType, Options, Parser, Tag, TagEnd};

pub fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            c => out.push(c),
        }
    }
    out
}

/// Percent-encodes what a URL may not hold, keeping existing `%XX` escapes (markdown-it's `normalizeLink`).
fn encode_url(url: &str) -> String {
    let bytes = url.as_bytes();
    let mut out = String::new();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        let keep = b.is_ascii_alphanumeric() || b";/?:@&=+$,-_.!~*'()#".contains(&b);
        if keep {
            out.push(b as char);
        } else if b == b'%'
            && bytes.get(i + 1).is_some_and(u8::is_ascii_hexdigit)
            && bytes.get(i + 2).is_some_and(u8::is_ascii_hexdigit)
        {
            out.push('%');
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
        i += 1;
    }
    out
}

fn link_allowed(url: &str, image: bool) -> bool {
    let low = url.trim().to_ascii_lowercase();
    let bad = ["vbscript:", "javascript:", "file:", "data:"]
        .iter()
        .any(|p| low.starts_with(p));
    !bad || (image
        && [
            "data:image/gif",
            "data:image/png",
            "data:image/jpeg",
            "data:image/webp",
        ]
        .iter()
        .any(|p| low.starts_with(p)))
}

fn is_inline_start(event: &Event) -> bool {
    matches!(
        event,
        Event::Text(_)
            | Event::Code(_)
            | Event::SoftBreak
            | Event::HardBreak
            | Event::InlineHtml(_)
            | Event::InlineMath(_)
            | Event::DisplayMath(_)
            | Event::FootnoteReference(_)
            | Event::Start(
                Tag::Emphasis
                    | Tag::Strong
                    | Tag::Strikethrough
                    | Tag::Link { .. }
                    | Tag::Image { .. }
            )
    )
}

fn alignment(a: Alignment) -> &'static str {
    match a {
        Alignment::None => "",
        Alignment::Left => " style=\"text-align:left\"",
        Alignment::Center => " style=\"text-align:center\"",
        Alignment::Right => " style=\"text-align:right\"",
    }
}

struct Image {
    url: String,
    title: String,
    alt: String,
}

/// Whether the event is part of a paragraph's inline content (opening or closing).
fn is_inline(event: &Event) -> bool {
    is_inline_start(event)
        || matches!(
            event,
            Event::End(
                TagEnd::Emphasis
                    | TagEnd::Strong
                    | TagEnd::Strikethrough
                    | TagEnd::Link
                    | TagEnd::Image
            )
        )
}

pub fn render(source: &str) -> String {
    let options = Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH;
    let spans: Vec<(Event, std::ops::Range<usize>)> = Parser::new_ext(source, options)
        .into_offset_iter()
        .collect();
    let events: Vec<Event> = spans.iter().map(|(e, _)| e.clone()).collect();
    let mut out = String::new();
    let mut aligns: Vec<Alignment> = vec![];
    let mut cell = 0usize;
    let mut in_head = false;
    let mut image: Option<Image> = None;
    let mut link_open: Vec<bool> = vec![];
    let mut in_item = 0usize;
    let mut prev_inline = false;
    let mut tildes: Vec<bool> = vec![];
    let mut code_start = 0;
    let mut indented_code = false;
    for (i, event) in events.iter().enumerate() {
        let gap = |tag: TagEnd| match events.get(i + 1) {
            Some(n) if is_inline_start(n) => "",
            Some(Event::End(e)) if *e == tag => "",
            _ => "\n",
        };
        if let Some(img) = image.as_mut() {
            match event {
                Event::Text(t) | Event::Code(t) => img.alt.push_str(t),
                Event::SoftBreak | Event::HardBreak => img.alt.push('\n'),
                Event::End(TagEnd::Image) => {
                    let title = if img.title.is_empty() {
                        String::new()
                    } else {
                        format!(" title=\"{}\"", escape(&img.title))
                    };
                    out.push_str(&format!(
                        "<img src=\"{}\" alt=\"{}\"{title} />",
                        escape(&img.url),
                        escape(&img.alt)
                    ));
                    image = None;
                }
                _ => {}
            }
            prev_inline = true;
            continue;
        }
        let block_start = matches!(
            event,
            Event::Start(
                Tag::List(_)
                    | Tag::BlockQuote(_)
                    | Tag::CodeBlock(_)
                    | Tag::Heading { .. }
                    | Tag::Table(_)
                    | Tag::HtmlBlock
            ) | Event::Rule
        );
        // markdown-it hides a tight item's paragraph and starts the next block on a new line.
        if block_start
            && in_item > 0
            && prev_inline
            && !matches!(event, Event::Start(Tag::CodeBlock(_)))
        {
            out.push('\n');
        }
        match event {
            Event::Start(Tag::Paragraph) => {
                out.push_str("<p>");
                out.push_str(gap(TagEnd::Paragraph));
            }
            Event::End(TagEnd::Paragraph) => out.push_str("</p>\n"),
            Event::Start(Tag::Heading { level, .. }) => {
                out.push_str(&format!(
                    "<h{}>{}",
                    *level as usize,
                    gap(TagEnd::Heading(*level))
                ));
            }
            Event::End(TagEnd::Heading(level)) => {
                out.push_str(&format!("</h{}>\n", *level as usize))
            }
            Event::Start(Tag::BlockQuote(kind)) => {
                out.push_str(&format!("<blockquote>{}", gap(TagEnd::BlockQuote(*kind))))
            }
            Event::End(TagEnd::BlockQuote(_)) => out.push_str("</blockquote>\n"),
            Event::Start(Tag::CodeBlock(kind)) => {
                code_start = out.len();
                indented_code = matches!(kind, CodeBlockKind::Indented);
                let lang = match kind {
                    CodeBlockKind::Fenced(info) => {
                        info.split_whitespace().next().unwrap_or("").to_string()
                    }
                    CodeBlockKind::Indented => String::new(),
                };
                if lang.is_empty() {
                    out.push_str("<pre><code>");
                } else {
                    out.push_str(&format!("<pre><code class=\"language-{}\">", escape(&lang)));
                }
            }
            Event::End(TagEnd::CodeBlock) => {
                if indented_code
                    && out.len() > code_start
                    && !out.ends_with('\n')
                    && !out.ends_with('>')
                {
                    out.push('\n');
                }
                out.push_str("</code></pre>\n");
            }
            Event::Start(Tag::List(start)) => match start {
                Some(n) if *n != 1 => out.push_str(&format!("<ol start=\"{n}\">\n")),
                Some(_) => out.push_str("<ol>\n"),
                None => out.push_str("<ul>\n"),
            },
            Event::End(TagEnd::List(ordered)) => {
                out.push_str(if *ordered { "</ol>\n" } else { "</ul>\n" })
            }
            Event::Start(Tag::Item) => {
                in_item += 1;
                out.push_str(&format!("<li>{}", gap(TagEnd::Item)));
            }
            Event::End(TagEnd::Item) => {
                in_item -= 1;
                out.push_str("</li>\n");
            }
            Event::Start(Tag::Table(a)) => {
                aligns = a.clone();
                out.push_str("<table>\n");
            }
            Event::End(TagEnd::Table) => out.push_str(if out.ends_with("</thead>\n") {
                "</table>\n"
            } else {
                "</tbody>\n</table>\n"
            }),
            Event::Start(Tag::TableHead) => {
                in_head = true;
                cell = 0;
                out.push_str("<thead>\n<tr>\n");
            }
            Event::End(TagEnd::TableHead) => {
                in_head = false;
                out.push_str("</tr>\n</thead>\n");
                if matches!(events.get(i + 1), Some(Event::Start(Tag::TableRow))) {
                    out.push_str("<tbody>\n");
                }
            }
            Event::Start(Tag::TableRow) => {
                cell = 0;
                out.push_str("<tr>\n");
            }
            Event::End(TagEnd::TableRow) => out.push_str("</tr>\n"),
            Event::Start(Tag::TableCell) => {
                let align = aligns.get(cell).copied().map_or("", alignment);
                out.push_str(&format!("<{}{align}>", if in_head { "th" } else { "td" }));
            }
            Event::End(TagEnd::TableCell) => {
                cell += 1;
                out.push_str(&format!("</{}>\n", if in_head { "th" } else { "td" }));
            }
            Event::Start(Tag::Emphasis) => out.push_str("<em>"),
            Event::End(TagEnd::Emphasis) => out.push_str("</em>"),
            Event::Start(Tag::Strong) => out.push_str("<strong>"),
            Event::End(TagEnd::Strong) => out.push_str("</strong>"),
            Event::Start(Tag::Strikethrough) => {
                // markdown-it only knows `~~`; pulldown-cmark also takes a single `~`.
                let double = source[spans[i].1.clone()].starts_with("~~");
                tildes.push(double);
                out.push_str(if double { "<s>" } else { "~" });
            }
            Event::End(TagEnd::Strikethrough) => out.push_str(if tildes.pop() == Some(true) {
                "</s>"
            } else {
                "~"
            }),
            Event::Start(Tag::Link {
                link_type,
                dest_url,
                title,
                ..
            }) => {
                let url = if *link_type == LinkType::Email {
                    format!("mailto:{dest_url}")
                } else {
                    dest_url.to_string()
                };
                let allowed = link_allowed(&url, false);
                link_open.push(allowed);
                if !allowed {
                    out.push('[');
                } else {
                    let title = if title.is_empty() {
                        String::new()
                    } else {
                        format!(" title=\"{}\"", escape(title))
                    };
                    out.push_str(&format!(
                        "<a href=\"{}\"{title}>",
                        escape(&encode_url(&url))
                    ));
                }
            }
            Event::End(TagEnd::Link) => {
                if link_open.pop() == Some(true) {
                    out.push_str("</a>");
                } else {
                    // markdown-it refuses an unsafe URL and leaves the link as text.
                    let raw = &source[spans[i].1.clone()];
                    out.push_str(&escape(raw.rfind("](").map_or("]", |at| &raw[at..])));
                }
            }
            Event::Start(Tag::Image {
                dest_url, title, ..
            }) => {
                let url = if link_allowed(dest_url, true) {
                    encode_url(dest_url)
                } else {
                    String::new()
                };
                image = Some(Image {
                    url,
                    title: title.to_string(),
                    alt: String::new(),
                });
            }
            Event::Start(Tag::HtmlBlock) => out.push_str("<p>"),
            Event::End(TagEnd::HtmlBlock) => {
                while out.ends_with('\n') {
                    out.pop();
                }
                out.push_str("</p>\n");
            }
            Event::Html(text) | Event::InlineHtml(text) => out.push_str(&escape(text)),
            Event::Text(text) => out.push_str(&escape(text)),
            Event::Code(text) => out.push_str(&format!("<code>{}</code>", escape(text))),
            Event::SoftBreak => out.push('\n'),
            Event::HardBreak => out.push_str("<br />\n"),
            Event::Rule => out.push_str("<hr />\n"),
            _ => {}
        }
        prev_inline = is_inline(event);
    }
    out
}
