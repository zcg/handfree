//! Optional syntax highlighting for fenced code blocks, behind the `syntax` cargo feature.
//!
//! syntect supplies the grammars (via two-face); this module only maps innermost scopes to a handful of semantic
//! roles, bounds the work (64 KiB of code, 4096-byte lines, 2000 lines) and caches the role rows so re-rendering a
//! reply does not reparse it. Unknown languages and oversized blocks return `None`, and the caller draws plain code.
use super::Style;
use crate::style::Palette;
use std::sync::{LazyLock, Mutex};
use syntect::easy::ScopeRangeIterator;
use syntect::parsing::{ParseState, Scope, ScopeStack, SyntaxSet};

const MAX_BYTES: usize = 64 * 1024;
const MAX_LINE: usize = 4096;
const MAX_ROWS: usize = 2000;
const MAX_CACHED: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Role {
    Text,
    Code,
    Key,
    String,
    Number,
    Comment,
    Added,
    Removed,
    Error,
}

static SET: LazyLock<SyntaxSet> = LazyLock::new(two_face::syntax::extra_newlines);

static ROLES: LazyLock<Vec<(Scope, Role)>> = LazyLock::new(|| {
    use Role::*;
    [
        ("comment", Comment),
        ("string", String),
        ("constant.character", String),
        ("constant.numeric", Number),
        ("constant.language", Number),
        ("keyword.operator.word", Key),
        ("keyword.operator.logical.word", Key),
        ("keyword", Key),
        ("storage", Key),
        ("entity.name.tag", Key),
        ("markup.inserted", Added),
        ("markup.deleted", Removed),
        ("meta.diff.header.from-file", Removed),
        ("meta.diff.header.to-file", Added),
        ("meta.diff.range", Key),
        ("invalid.illegal", Error),
        ("entity.name.function", Code),
        ("entity.name", Code),
        ("entity.other.attribute-name", Code),
        ("support.function", Code),
        ("support.type", Code),
        ("variable.function", Code),
        ("meta.annotation", Code),
        ("meta.function-call.identifier", Code),
        ("source", Text),
    ]
    .into_iter()
    .filter_map(|(name, role)| Some((Scope::new(name).ok()?, role)))
    .collect()
});

fn language(info: &str) -> Option<String> {
    let tag = info.split_whitespace().next()?.to_ascii_lowercase();
    if tag.len() > 64 {
        return None;
    }
    Some(match tag.as_str() {
        "text" | "plaintext" | "txt" | "default" => return None,
        "python3" | "py3" | "python" => "py".into(),
        "shell" | "bash" | "zsh" => "sh".into(),
        "csharp" | "c#" => "cs".into(),
        "patch" => "diff".into(),
        "jsx" => "tsx".into(),
        "mjs" | "cjs" => "js".into(),
        "mts" | "cts" => "ts".into(),
        other => other.to_string(),
    })
}

fn role(stack: &ScopeStack) -> Role {
    for scope in stack.as_slice().iter().rev() {
        if let Some((_, role)) = ROLES.iter().find(|(prefix, _)| prefix.is_prefix_of(*scope)) {
            return *role;
        }
    }
    Role::Text
}

type CachedRow = Vec<(Role, String)>;
type CachedBlock = Vec<CachedRow>;
static CACHE: LazyLock<Mutex<Vec<(String, CachedBlock)>>> =
    LazyLock::new(|| Mutex::new(Vec::new()));

/// Highlights `lines` as `lang` into styled runs, or `None` when the language is unknown, the block exceeds the
/// work bounds, or syntect cannot parse it (the caller then draws plain code).
pub fn highlight(lang: &str, lines: &[&str], p: &Palette) -> Option<Vec<Vec<(Style, String)>>> {
    let tag = language(lang)?;
    if lines.len() > MAX_ROWS || lines.len() > 2000 {
        return None;
    }
    let source = lines.join("\n");
    if source.len() > MAX_BYTES || lines.iter().any(|l| l.len() > MAX_LINE) {
        return None;
    }
    let key = format!("{tag}\n{source}");
    let rows = {
        let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, rows)) = cache.iter().find(|(k, _)| *k == key) {
            rows.clone()
        } else {
            let rows = parse(&tag, lines)?;
            if cache.len() >= MAX_CACHED {
                cache.remove(0);
            }
            cache.push((key, rows.clone()));
            rows
        }
    };
    let paint = |role: Role| -> Style {
        match role {
            Role::Text | Role::Code => Style::fg(p.code),
            Role::Key => Style::fg(p.accent),
            Role::String => Style::fg(p.str_),
            Role::Number => Style::fg(p.num),
            Role::Comment => Style {
                fg: Some(p.dim.to_string()),
                italic: true,
                ..Style::default()
            },
            Role::Added => Style::fg(p.add),
            Role::Removed => Style::fg(p.del),
            Role::Error => Style::fg(p.err),
        }
    };
    Some(
        rows.into_iter()
            .map(|row| {
                row.into_iter()
                    .map(|(role, text)| (paint(role), text))
                    .collect()
            })
            .collect(),
    )
}

fn push(row: &mut Vec<(Role, String)>, role: Role, text: &str) {
    if text.is_empty() {
        return;
    }
    if let Some((last_role, last_text)) = row.last_mut()
        && *last_role == role
    {
        last_text.push_str(text);
        return;
    }
    row.push((role, text.to_string()));
}

fn parse(tag: &str, lines: &[&str]) -> Option<Vec<Vec<(Role, String)>>> {
    let set = &*SET;
    let syntax = set
        .find_syntax_by_token(tag)
        .or_else(|| set.find_syntax_by_extension(tag))?;
    let mut state = ParseState::new(syntax);
    let mut stack = ScopeStack::new();
    let mut out = Vec::with_capacity(lines.len());
    for line in lines {
        if line.len() > MAX_LINE {
            return None;
        }
        let mut text = (*line).to_string();
        text.push('\n');
        let ops = state.parse_line(&text, set).ok()?;
        let mut row: Vec<(Role, String)> = Vec::new();
        let mut pos = 0usize;
        let mut current = Role::Text;
        for (range, op) in ScopeRangeIterator::new(&ops, &text) {
            let start = range.start.min(line.len());
            let end = range.end.min(line.len());
            if start > pos {
                push(&mut row, current, &line[pos..start]);
                pos = start;
            }
            stack.apply(op).ok()?;
            if stack.as_slice().len() > 128 {
                return None;
            }
            current = role(&stack);
            if end > pos {
                push(&mut row, current, &line[pos..end]);
                pos = end;
            }
        }
        if pos < line.len() {
            push(&mut row, current, &line[pos..]);
        }
        out.push(row);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::style;

    fn role_of(rows: &[Vec<(Style, String)>], token: &str) -> Option<String> {
        let p = &style::DARK;
        let _ = p;
        for row in rows {
            for (_, text) in row {
                if text.contains(token) {
                    return Some(text.clone());
                }
            }
        }
        None
    }

    #[test]
    fn rust_keywords_strings_and_comments_get_semantic_colours() {
        let p = &style::DARK;
        let lines = ["fn main() {", "    let x = \"hi\"; // c", "}"];
        let roles = parse("rust", &lines).expect("rust grammar");
        let joined: Vec<String> = roles
            .iter()
            .map(|r| r.iter().map(|x| x.1.clone()).collect())
            .collect();
        assert_eq!(joined, lines);
        let mut flat = Vec::new();
        for row in &roles {
            for (role, text) in row {
                flat.push((*role, text.as_str()));
            }
        }
        assert!(
            flat.iter()
                .any(|(r, t)| *r == Role::Key && t.contains("fn")),
            "{flat:?}"
        );
        assert!(
            flat.iter()
                .any(|(r, t)| *r == Role::String && t.contains("\"hi\"")),
            "{flat:?}"
        );
        assert!(
            flat.iter()
                .any(|(r, t)| *r == Role::Comment && t.contains("// c")),
            "{flat:?}"
        );
        let styled = highlight("rust", &lines, p).expect("highlighted");
        assert!(role_of(&styled, "fn").is_some());
        // The keyword uses the accent colour, not plain code colour.
        let (st, _) = styled[0]
            .iter()
            .find(|(_, t)| t.contains("fn"))
            .expect("fn token");
        assert_eq!(st.fg.as_deref(), Some(p.accent));
    }

    #[test]
    fn unknown_plain_or_oversized_blocks_fall_back_to_plain_text() {
        let p = &style::DARK;
        assert!(highlight("text", &["hello"], p).is_none());
        assert!(highlight("no-such-language", &["hello"], p).is_none());
        let huge = "x".repeat(MAX_LINE + 1);
        assert!(highlight("rust", &[&huge], p).is_none());
        assert!(highlight("rust", &["fn main() {}"], p).is_some());
    }
}
