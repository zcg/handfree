//! Slash commands that are messages: the person's own (a Markdown file each), the skills by name, and two that come
//! with the program (/init, /review). Typed as `/name more words`, they send their text to the model with the words
//! put in at `$ARGUMENTS` (or after it).
//!
//! Where they are looked for, a later one replacing an earlier one of the same name:
//!   ~/.freehand/commands/NAME.md                 the person's own
//!   <repository>/.freehand/commands/NAME.md      the project's, in a folder the person trusts

use crate::home;
use crate::settings::git_root;
use crate::skills::{front_matter, skills};
use std::fs;
use std::path::{Path, PathBuf};

const BUILTIN: [(&str, &str, &str); 2] = [
    (
        "init",
        "write an AGENTS.md for this repository",
        "Look through this repository and write an AGENTS.md at its root for coding agents that work here: how to \
         set it up, build, lint and run the tests (the exact commands), how the code is laid out, and the \
         conventions and rules that matter here. Keep it short and specific to this repository. If there is an \
         AGENTS.md already, improve it rather than starting over.\n\n$ARGUMENTS",
    ),
    (
        "review",
        "review the uncommitted changes",
        "Review my uncommitted changes (`git diff` and `git diff --staged`, and new files) as a careful reviewer \
         would: bugs, missed cases, and anything that does not do what it seems to mean, most important first, each \
         with the file and line. Do not change any file.\n\n$ARGUMENTS",
    ),
];

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Kind {
    Builtin,
    File,
    Skill,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Command {
    pub name: String,
    pub description: String,
    pub kind: Kind,
    pub path: Option<PathBuf>,
}

fn is_valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    let tail = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-';
    chars
        .next()
        .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && name.chars().count() <= 40
        && chars.all(tail)
}

fn char_prefix(text: &str, n: usize) -> String {
    text.chars().take(n).collect()
}

fn one_line(text: &str, n: usize) -> String {
    char_prefix(&text.split_whitespace().collect::<Vec<_>>().join(" "), n)
}

pub fn command_dirs(cwd: &Path, project: bool) -> Vec<PathBuf> {
    let mut dirs = vec![home::home().join("commands")];
    if project {
        let cwd = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
        let mut bases = vec![git_root(&cwd).unwrap_or_else(|| cwd.clone())];
        if bases[0] != cwd {
            bases.push(cwd);
        }
        dirs.extend(
            bases
                .into_iter()
                .map(|base| base.join(".freehand").join("commands")),
        );
    }
    dirs
}

fn without_front_matter(text: &str) -> String {
    let lines: Vec<&str> = text.lines().collect();
    if lines.first().map(|l| l.trim()) == Some("---")
        && let Some(end) = lines[1..].iter().position(|l| l.trim() == "---")
    {
        return lines[end + 2..].join("\n");
    }
    text.to_string()
}

fn first_line(text: &str) -> String {
    without_front_matter(text)
        .lines()
        .find(|l| !l.trim().is_empty())
        .map(|l| l.trim().trim_start_matches('#').trim().to_string())
        .unwrap_or_default()
}

fn upsert(found: &mut Vec<Command>, command: Command) {
    match found.iter_mut().find(|c| c.name == command.name) {
        Some(slot) => *slot = command,
        None => found.push(command),
    }
}

/// Each command, sorted by name. Names in `taken` (the program's own commands) are left out: those keep their meaning.
pub fn available(cwd: &Path, project: bool, taken: &[&str]) -> Vec<Command> {
    let mut found: Vec<Command> = Vec::new();
    for (name, about, _) in BUILTIN {
        upsert(
            &mut found,
            Command {
                name: name.into(),
                description: about.into(),
                kind: Kind::Builtin,
                path: None,
            },
        );
    }
    for skill in skills(cwd, project) {
        let name = skill.name.to_lowercase();
        if is_valid_name(&name) {
            let about = char_prefix(&skill.description, 200);
            let description = if about.is_empty() {
                "a skill".to_string()
            } else {
                about
            };
            upsert(
                &mut found,
                Command {
                    name,
                    description,
                    kind: Kind::Skill,
                    path: Some(skill.path),
                },
            );
        }
    }
    for root in command_dirs(cwd, project) {
        let mut files: Vec<PathBuf> = fs::read_dir(&root)
            .into_iter()
            .flatten()
            .filter_map(|e| Some(e.ok()?.path()))
            .filter(|f| f.extension().is_some_and(|e| e == "md") && f.is_file())
            .collect();
        files.sort();
        for file in files {
            let name = file
                .file_stem()
                .map(|s| s.to_string_lossy().to_lowercase())
                .unwrap_or_default();
            if !is_valid_name(&name) {
                continue;
            }
            let Ok(bytes) = fs::read(&file) else { continue };
            let text = char_prefix(&String::from_utf8_lossy(&bytes), 20_000);
            let about = front_matter(&text)
                .get("description")
                .filter(|d| !d.is_empty())
                .cloned();
            let about = about.unwrap_or_else(|| first_line(&text));
            upsert(
                &mut found,
                Command {
                    name,
                    description: one_line(&about, 200),
                    kind: Kind::File,
                    path: Some(file),
                },
            );
        }
    }
    found.retain(|c| !taken.iter().any(|t| t.trim_start_matches('/') == c.name));
    found.sort_by(|a, b| a.name.cmp(&b.name));
    found
}

/// Hide code from both completion and expansion, including unfinished fenced and inline examples while typing.
pub fn prose(text: &str) -> String {
    if !text.contains('`') && !text.contains("~~~") {
        return text.to_string();
    }
    let nl = char::from(10).to_string();
    let mut lines = Vec::new();
    let mut fence: Option<char> = None;
    let mut fence_len = 0usize;
    let mut ticks = String::new();
    for line in text.split(char::from(10)) {
        if let Some(ch) = fence {
            let marker = line.trim();
            if marker.len() >= fence_len && marker.chars().all(|c| c == ch) {
                fence = None;
                fence_len = 0;
            }
            lines.push(String::new());
            continue;
        }
        let lead = line.trim_start();
        let opener = lead.chars().next().filter(|c| *c == '`' || *c == '~');
        if let Some(ch) = opener {
            let run = lead.chars().take_while(|c| *c == ch).count();
            if run >= 3 {
                fence = Some(ch);
                fence_len = run;
                ticks.clear();
                lines.push(String::new());
                continue;
            }
        }
        let mut out = String::new();
        let mut rest = line;
        loop {
            let Some(pos) = rest.find('`') else {
                if ticks.is_empty() {
                    out.push_str(rest);
                }
                break;
            };
            let before = &rest[..pos];
            if ticks.is_empty() {
                out.push_str(before);
            }
            let run_len = rest[pos..].chars().take_while(|c| *c == '`').count();
            let run: String = std::iter::repeat_n('`', run_len).collect();
            rest = &rest[pos + run.len()..];
            if ticks == run {
                ticks.clear();
            } else if ticks.is_empty() {
                ticks = run;
            }
        }
        lines.push(out);
    }
    lines.join(&nl)
}

/// Skill names referenced as `/name` in prose (outside code), in first-seen order, lowercased.
pub fn inline_names(text: &str) -> Vec<String> {
    let visible = prose(text);
    let chars: Vec<char> = visible.chars().collect();
    let mut out: Vec<String> = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '/' && (i == 0 || chars[i - 1].is_whitespace()) {
            let mut j = i + 1;
            let mut name = String::new();
            while j < chars.len() && name.len() < 40 {
                let ch = chars[j];
                let ok = if name.is_empty() {
                    ch.is_ascii_alphanumeric()
                } else {
                    ch.is_ascii_alphanumeric() || ch == '_' || ch == '-'
                };
                if !ok {
                    break;
                }
                name.push(ch.to_ascii_lowercase());
                j += 1;
            }
            if !name.is_empty() {
                let boundary = j >= chars.len()
                    || !(chars[j].is_alphanumeric() || matches!(chars[j], '_' | '/' | '.' | '-'));
                if boundary {
                    if !out.contains(&name) {
                        out.push(name);
                    }
                    i = j;
                    continue;
                }
            }
        }
        i += 1;
    }
    out
}

fn with_skills(
    text: &str,
    names: &[String],
    commands: &[Command],
    leading: Option<&str>,
) -> String {
    let note = |name: &str| -> Option<String> {
        let path = commands
            .iter()
            .find(|c| c.kind == Kind::Skill && c.name == name)?
            .path
            .as_ref()?;
        Some(format!(
            "Use the `{name}` skill: read {} first and follow it.",
            path.display()
        ))
    };
    let notes: Vec<String> = names
        .iter()
        .filter(|n| Some(n.as_str()) != leading)
        .filter_map(|n| note(n))
        .collect();
    let mut text = text.to_string();
    if let Some(name) = leading
        && let Some(head) = note(name)
    {
        text = format!("{head}\n\n{text}").trim_end().to_string();
    }
    if notes.is_empty() {
        text
    } else {
        format!("{}\n\n{}", text.trim_end(), notes.join("\n"))
    }
}

/// Expand inline `/skill` references anywhere in a message, skipping code examples.
pub fn expand_inline(cwd: &Path, text: &str, project: bool, taken: &[&str]) -> String {
    let names = if text.contains('/') {
        inline_names(text)
    } else {
        Vec::new()
    };
    if names.is_empty() {
        return text.to_string();
    }
    with_skills(text, &names, &available(cwd, project, taken), None)
}

/// The message a `/name words` stands for, or the inline skill-expanded text, or `None` when no such command is here.
pub fn expand(cwd: &Path, text: &str, project: bool, taken: &[&str]) -> Option<String> {
    let trimmed = text.trim();
    if !trimmed.starts_with('/') {
        return Some(expand_inline(cwd, text, project, taken));
    }
    let (head, rest) = trimmed.split_once(' ').unwrap_or((trimmed, ""));
    let name = head.strip_prefix('/')?.to_lowercase();
    let args = rest.trim();
    let commands = available(cwd, project, taken);
    let command = commands.iter().find(|c| c.name == name)?;
    if command.kind == Kind::Skill {
        return Some(with_skills(
            args,
            &inline_names(trimmed),
            &commands,
            Some(&name),
        ));
    }
    let body = match (command.kind, &command.path) {
        (Kind::Builtin, _) => BUILTIN.iter().find(|(n, _, _)| *n == name)?.2.to_string(),
        (Kind::File, Some(path)) => {
            without_front_matter(&String::from_utf8_lossy(&fs::read(path).ok()?))
        }
        _ => return None,
    };
    let body = if body.contains("$ARGUMENTS") {
        body.replace("$ARGUMENTS", args)
    } else if args.is_empty() {
        body
    } else {
        format!("{}\n\n{args}", body.trim_end())
    };
    Some(body.trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::test_home::scratch_home;

    /// A path as the skill registry spells it: absolute, without Windows' verbatim prefix.
    #[allow(clippy::needless_return)] // the return is needed on Windows and the fall-through on Unix
    fn absolute(path: &Path) -> PathBuf {
        #[cfg(windows)]
        {
            let text = path
                .canonicalize()
                .unwrap_or_else(|_| path.to_path_buf())
                .to_string_lossy()
                .into_owned();
            return PathBuf::from(text.strip_prefix(r"\\?\").unwrap_or(&text));
        }
        #[cfg(not(windows))]
        {
            path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
        }
    }

    #[test]
    fn commands_come_from_files_skills_and_the_program_and_expand_with_their_arguments() {
        let scratch = scratch_home("commands");
        let mine = scratch.dir.join("home/commands");
        fs::create_dir_all(&mine).unwrap();
        fs::write(
            mine.join("fix-issue.md"),
            "---\ndescription: fix a GitHub issue\n---\nFix issue $ARGUMENTS, with a test.",
        )
        .unwrap();
        fs::write(mine.join("Bad Name.md"), "ignored").unwrap();
        let project = scratch.dir.join("proj");
        fs::create_dir_all(project.join(".freehand/commands")).unwrap();
        fs::write(
            project.join(".freehand/commands/fix-issue.md"),
            "# The project's own\nFix it the project's way.",
        )
        .unwrap();
        fs::create_dir_all(project.join(".agents/skills/deploy")).unwrap();
        fs::write(
            project.join(".agents/skills/deploy/SKILL.md"),
            "---\nname: deploy\ndescription: ship it\n---\nsteps",
        )
        .unwrap();

        let names: Vec<Command> = available(&project, true, &["/review"]);
        let listed: Vec<&str> = names.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(
            listed,
            ["deploy", "fix-issue", "init"],
            "/review is taken; a bad name is not a command"
        );
        let fix = names.iter().find(|c| c.name == "fix-issue").unwrap();
        assert_eq!(
            fix.description, "The project's own",
            "the project's replaces the person's"
        );

        assert_eq!(
            expand(&project, "/fix-issue 42", true, &[]).unwrap(),
            "# The project's own\nFix it the project's way.\n\n42"
        );
        assert_eq!(
            expand(&project, "/fix-issue 42", false, &[]).unwrap(),
            "Fix issue 42, with a test."
        );
        // The registry spells a skill's path from the folder made absolute, without canonicalize's Windows
        // verbatim prefix. A temporary folder may be reached by a short name (RUNNER~1 on a CI runner), so both
        // sides are made absolute the same way.
        let project = absolute(&project);
        let skill = project
            .join(".agents")
            .join("skills")
            .join("deploy")
            .join("SKILL.md");
        let expanded = expand(&project, "/deploy staging", true, &[]).unwrap();
        assert!(
            expanded.contains(&format!("{} first", skill.display())),
            "expected {} in {expanded:?}",
            skill.display()
        );
        assert!(
            expand(&project, "/deploy", false, &[]).is_none(),
            "an untrusted folder's skills stay out"
        );
        assert!(
            expand(&project, "/init", false, &[])
                .unwrap()
                .starts_with("Look through this repository")
        );
        assert!(
            expand(&project, "/review", false, &[])
                .unwrap()
                .contains("Do not change any file.")
        );
        assert!(expand(&project, "/nothing here", false, &[]).is_none());
        assert_eq!(
            expand(&project, "no slash", false, &[]).as_deref(),
            Some("no slash"),
            "ordinary messages come back unchanged"
        );
        assert_eq!(
            inline_names(
                "a /deploy /Deploy
`b` /x-y"
            ),
            vec!["deploy", "x-y"]
        );
        assert!(inline_names("show `run /deploy now`").is_empty());
        assert!(
            inline_names(
                "example
~~~~
```
 /deploy
~~~~"
            )
            .is_empty()
        );
        let inline = expand(&project, "please /deploy staging", true, &[]).unwrap();
        assert!(inline.starts_with("please /deploy staging"));
        assert_eq!(inline.matches("Use the `deploy` skill").count(), 1);
    }
}
