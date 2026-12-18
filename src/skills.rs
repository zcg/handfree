//! Skills in the Agent Skills format: a directory with a `SKILL.md` that opens with a name and a description.
//!
//! Skills are collected from every place a person may keep them — the project's own folders, the FreeHand home,
//! and the global homes of the other agent tools (`~/.agents`, `~/.claude`, `~/.codex`) — and then de-duplicated by
//! name, with the project winning. That is what makes a folder's own copy of `deploy` replace a global one instead
//! of appearing twice.

use crate::home;
use crate::settings::{git_root, load_settings, trust};
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

/// Most skills the model's `<skills>` block carries; the rest stay discoverable through `handfree skills`.
const BLOCK_MAX: usize = 60;

/// Where a skill root came from. The order in `skill_roots` is the priority order: the first root to claim a name
/// wins, and later copies are shadowed (shown by `handfree skills --all`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkillRootKind {
    ProjectFreehand,
    ProjectAgents,
    ProjectClaude,
    ProjectCodex,
    FreehandHome,
    GlobalAgents,
    GlobalClaude,
    GlobalCodex,
    Configured,
}

impl SkillRootKind {
    pub fn label(self) -> &'static str {
        match self {
            SkillRootKind::ProjectFreehand => "project .freehand",
            SkillRootKind::ProjectAgents => "project .agents",
            SkillRootKind::ProjectClaude => "project .claude",
            SkillRootKind::ProjectCodex => "project .codex",
            SkillRootKind::FreehandHome => "freehand home",
            SkillRootKind::GlobalAgents => "global .agents",
            SkillRootKind::GlobalClaude => "global .claude",
            SkillRootKind::GlobalCodex => "global .codex",
            SkillRootKind::Configured => "configured",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Skill {
    pub name: String,
    pub description: String,
    pub path: PathBuf,
    /// `disable-model-invocation: true` keeps it out of the model's context, as a slash command only.
    pub model_invocation: bool,
    pub source: SkillRootKind,
}

/// The `key: value` lines between the two `---` lines that open a SKILL.md; a value may be quoted, or run over
/// indented lines after `>` or `|`. Nothing else of YAML is read.
pub fn front_matter(text: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let mut lines = text.lines();
    if lines.next().map(str::trim) != Some("---") {
        return out;
    }
    let mut key: Option<String> = None;
    for line in lines {
        if line.trim() == "---" {
            break;
        }
        if let (Some(key), true) = (&key, line.starts_with([' ', '\t'])) {
            let joined = format!("{} {}", out[key], line.trim());
            out.insert(key.clone(), joined.trim().to_string());
            continue;
        }
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if name.trim().is_empty() || name.trim_start().starts_with('#') {
            continue;
        }
        let value = value.trim();
        let stored = if matches!(value, ">" | "|" | ">-" | "|-") {
            ""
        } else {
            value.trim_matches(['"', '\''])
        };
        out.insert(name.trim().to_string(), stored.to_string());
        key = Some(name.trim().to_string());
    }
    out
}

/// `~`, `~/…`, `$HOME/…` and `%USERPROFILE%/…` expanded against *user*; a relative path against *cwd*.
fn expand_root(raw: &str, cwd: &Path, user: &Path) -> PathBuf {
    let raw = raw.trim();
    if raw == "~" {
        return user.to_path_buf();
    }
    if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\")) {
        return user.join(rest);
    }
    if let Some(rest) = raw
        .strip_prefix("$HOME/")
        .or_else(|| raw.strip_prefix("%USERPROFILE%/"))
    {
        return user.join(rest);
    }
    let path = PathBuf::from(raw);
    if path.is_absolute() {
        path
    } else {
        cwd.join(path)
    }
}

/// `canonicalize` on Windows hands back a `\\?\` verbatim path: it opens fine from Rust, but it reads
/// badly in a prompt and in Git Bash, so the registry stores the ordinary spelling.
fn strip_verbatim(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    if let Some(text) = path.to_str().and_then(|text| text.strip_prefix(VERBATIM)) {
        return PathBuf::from(text);
    }
    path
}

#[cfg(windows)]
const VERBATIM: &str = "\\\\?\\";
fn root_key(path: &Path) -> String {
    let resolved = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let text = resolved.display().to_string();
    if cfg!(windows) {
        text.to_ascii_lowercase()
    } else {
        text
    }
}

/// Every root skills are looked for, in priority order (the first root to claim a name wins).
///
/// Project roots come first — the folder being worked in, then the repository root, each of `.freehand`,
/// `.agents`, `.claude` and `.codex` — then the FreeHand home, the other ecosystems' global homes, and finally
/// roots the person configured in `extra_skill_roots`. A project's skills are included only in a trusted folder.
pub fn skill_roots(cwd: &Path, project: bool) -> Vec<(PathBuf, SkillRootKind)> {
    roots_in(
        cwd,
        project,
        &home::user_home(),
        &home::home(),
        &load_settings(),
    )
}

fn roots_in(
    cwd: &Path,
    project: bool,
    user: &Path,
    freehand: &Path,
    settings: &Map<String, Value>,
) -> Vec<(PathBuf, SkillRootKind)> {
    let mut roots: Vec<(PathBuf, SkillRootKind)> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let add = |path: PathBuf,
               kind: SkillRootKind,
               roots: &mut Vec<(PathBuf, SkillRootKind)>,
               seen: &mut HashSet<String>| {
        if seen.insert(root_key(&path)) {
            roots.push((path, kind));
        }
    };
    if project {
        let cwd = strip_verbatim(cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf()));
        let mut bases = vec![cwd.clone()];
        if let Some(root) = git_root(&cwd) {
            let root = strip_verbatim(root.canonicalize().unwrap_or(root));
            if root != cwd {
                bases.push(root);
            }
        }
        for base in &bases {
            add(
                base.join(".freehand").join("skills"),
                SkillRootKind::ProjectFreehand,
                &mut roots,
                &mut seen,
            );
            add(
                base.join(".agents").join("skills"),
                SkillRootKind::ProjectAgents,
                &mut roots,
                &mut seen,
            );
            add(
                base.join(".claude").join("skills"),
                SkillRootKind::ProjectClaude,
                &mut roots,
                &mut seen,
            );
            add(
                base.join(".codex").join("skills"),
                SkillRootKind::ProjectCodex,
                &mut roots,
                &mut seen,
            );
        }
    }
    add(
        freehand.join("skills"),
        SkillRootKind::FreehandHome,
        &mut roots,
        &mut seen,
    );
    add(
        user.join(".agents").join("skills"),
        SkillRootKind::GlobalAgents,
        &mut roots,
        &mut seen,
    );
    add(
        user.join(".claude").join("skills"),
        SkillRootKind::GlobalClaude,
        &mut roots,
        &mut seen,
    );
    if let Ok(codex_home) = std::env::var("CODEX_HOME")
        && !codex_home.trim().is_empty()
    {
        add(
            expand_root(codex_home.trim(), cwd, user).join("skills"),
            SkillRootKind::GlobalCodex,
            &mut roots,
            &mut seen,
        );
    }
    add(
        user.join(".codex").join("skills"),
        SkillRootKind::GlobalCodex,
        &mut roots,
        &mut seen,
    );
    if let Some(list) = settings.get("extra_skill_roots").and_then(Value::as_array) {
        for entry in list {
            if let Some(raw) = entry.as_str().filter(|v| !v.trim().is_empty()) {
                add(
                    expand_root(raw, cwd, user),
                    SkillRootKind::Configured,
                    &mut roots,
                    &mut seen,
                );
            }
        }
    }
    roots
}

fn char_prefix(text: &str, n: usize) -> String {
    text.chars().take(n).collect()
}

/// Every skill under one root, in name order. A skill is a directory holding `SKILL.md`; the directory name is the
/// fallback when the front matter has no name.
pub fn skills_from(root: &Path, source: SkillRootKind) -> Vec<Skill> {
    let mut entries: Vec<PathBuf> = fs::read_dir(root)
        .into_iter()
        .flatten()
        .filter_map(|e| Some(e.ok()?.path()))
        .filter(|dir| dir.is_dir())
        .collect();
    entries.sort();
    let mut out = Vec::new();
    for dir in entries {
        let file = dir.join("SKILL.md");
        let Ok(bytes) = fs::read(&file) else { continue };
        let meta = front_matter(&char_prefix(&String::from_utf8_lossy(&bytes), 8000));
        let name = meta
            .get("name")
            .filter(|n| !n.is_empty())
            .cloned()
            .unwrap_or_else(|| {
                dir.file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default()
            });
        let description = meta.get("description").map_or(String::new(), |d| {
            char_prefix(&d.split_whitespace().collect::<Vec<_>>().join(" "), 500)
        });
        let model_invocation = meta.get("disable-model-invocation").is_none_or(|v| {
            !matches!(v.trim().to_ascii_lowercase().as_str(), "true" | "yes" | "1")
        });
        out.push(Skill {
            name,
            description,
            path: file,
            model_invocation,
            source,
        });
    }
    out
}

/// Scans every root at once. A machine can hold hundreds of skills (hundreds of `SKILL.md` files, several
/// megabytes read and parsed); done one after another on Windows that is the quarter second a session takes to
/// show its input. The result is in root order, so the priority rule below is unchanged.
fn scan_roots(roots: &[(PathBuf, SkillRootKind)]) -> Vec<(SkillRootKind, Vec<Skill>)> {
    if roots.len() <= 1 {
        return roots
            .iter()
            .map(|(root, kind)| (*kind, skills_from(root, *kind)))
            .collect();
    }
    let handles: Vec<_> = roots
        .iter()
        .map(|(root, kind)| {
            let root = root.clone();
            let kind = *kind;
            std::thread::spawn(move || (kind, skills_from(&root, kind)))
        })
        .collect();
    handles
        .into_iter()
        .map(|h| {
            h.join().unwrap_or_else(|_| {
                // A panic in a scan must not take the session down: that root simply contributes nothing.
                (SkillRootKind::FreehandHome, Vec::new())
            })
        })
        .collect()
}

/// One entry per name; the first root (in `skill_roots` priority order) wins, so a project skill shadows a global
/// one of the same name.
pub fn skills(cwd: &Path, project: bool) -> Vec<Skill> {
    skills_in(&skill_roots(cwd, project))
}

fn skills_in(roots: &[(PathBuf, SkillRootKind)]) -> Vec<Skill> {
    let mut found: Vec<Skill> = Vec::new();
    for (_, skills) in scan_roots(roots) {
        for skill in skills {
            if !found
                .iter()
                .any(|s| s.name.eq_ignore_ascii_case(&skill.name))
            {
                found.push(skill);
            }
        }
    }
    found
}

fn registries_in(roots: &[(PathBuf, SkillRootKind)]) -> Vec<(Skill, Vec<Skill>)> {
    let mut entries: Vec<(Skill, Vec<Skill>)> = Vec::new();
    for (_, skills) in scan_roots(roots) {
        for skill in skills {
            match entries
                .iter_mut()
                .find(|(w, _)| w.name.eq_ignore_ascii_case(&skill.name))
            {
                Some((_, shadowed)) => shadowed.push(skill),
                None => entries.push((skill, Vec::new())),
            }
        }
    }
    entries
}

/// The `<skills>` block of a session's first message, or nothing when there are no skills.
pub fn block(cwd: &Path, project: bool) -> Option<String> {
    block_from(&skills(cwd, project))
}

fn block_from(found: &[Skill]) -> Option<String> {
    let listed: Vec<&Skill> = found.iter().filter(|s| s.model_invocation).collect();
    if listed.is_empty() {
        return None;
    }
    // A machine with a large global registry can hold hundreds of skills. Listing them all would spend more
    // context than most tasks use, so the block carries the highest-priority ones (project first) and says
    // where the rest are; the model can list them with bash when it needs one.
    let mut rows: Vec<String> = listed
        .iter()
        .take(BLOCK_MAX)
        .map(|s| format!("- {}: {} ({})", s.name, s.description, s.path.display()))
        .collect();
    if listed.len() > BLOCK_MAX {
        rows.push(format!(
            "- ... and {} more; `handfree skills` lists them all",
            listed.len() - BLOCK_MAX
        ));
    }
    Some(format!(
        "<skills>\nInstructions the person keeps for particular kinds of task, one file each. Read a file when your \
         task matches its description.\n{}\n</skills>",
        rows.join("\n")
    ))
}

/// `handfree skills [--all] [--roots]`: the skills a session started here would be told about, and where they are
/// looked for. `--all` also lists copies shadowed by a higher-priority root.
pub fn run(args: &[String]) -> i32 {
    let show_all = args.iter().any(|a| a == "--all");
    let show_roots = args.iter().any(|a| a == "--roots");
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let trusted = trust(&cwd) == Some(true);
    let roots = skill_roots(&cwd, trusted);
    if show_roots {
        println!("Looked in, highest priority first:");
        for (root, kind) in &roots {
            println!("  {} ({})", root.display(), kind.label());
        }
        println!();
    }
    let entries = registries_in(&roots);
    for (skill, shadowed) in &entries {
        println!(
            "{}  {}\n    {} ({})",
            skill.name,
            char_prefix(&skill.description, 100),
            skill.path.display(),
            skill.source.label()
        );
        if show_all {
            for lost in shadowed {
                println!(
                    "    shadowed: {} ({})",
                    lost.path.display(),
                    lost.source.label()
                );
            }
        }
    }
    if entries.is_empty() {
        println!(
            "No skills. A skill is a directory with a SKILL.md that opens with `name:` and `description:`, in:"
        );
        for (root, _) in &roots {
            println!("  {}", root.display());
        }
    }
    if !trusted {
        println!("This folder is not trusted, so its own skills are left out.");
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static N: AtomicUsize = AtomicUsize::new(0);

    fn scratch() -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "handfree-skills-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write(root: &Path, dir: &str, text: &str) {
        fs::create_dir_all(root.join(dir)).unwrap();
        fs::write(root.join(dir).join("SKILL.md"), text).unwrap();
    }

    #[test]
    fn front_matter_reads_quoted_and_folded_values() {
        let text = "---\nname: \"deploy\"\n# note: skipped\ndescription: >\n  ship it\n  to prod\nother: 'x'\n---\nbody: not read";
        let meta = front_matter(text);
        assert_eq!(meta["name"], "deploy");
        assert_eq!(meta["description"], "ship it to prod");
        assert_eq!(meta["other"], "x");
        assert!(!meta.contains_key("body"));
        assert!(front_matter("no front matter\nname: x").is_empty());
    }

    #[test]
    fn a_colon_inside_a_value_stays_in_the_value() {
        assert_eq!(
            front_matter("---\ndescription: use when: asked\n---")["description"],
            "use when: asked"
        );
    }

    #[test]
    fn the_project_wins_over_the_freehand_home_and_the_globals() {
        let dir = scratch();
        let cwd = dir.join("proj");
        let home = dir.join("home");
        let user = dir.join("user");
        write(
            &home.join("skills"),
            "deploy",
            "---\nname: deploy\ndescription: mine\n---",
        );
        write(
            &user.join(".claude/skills"),
            "deploy",
            "---\nname: deploy\ndescription: claude's\n---",
        );
        write(
            &cwd.join(".agents/skills"),
            "deploy",
            "---\ndescription: the project's\n---",
        );
        write(
            &user.join(".agents/skills"),
            "review",
            "---\nname: review\ndescription: global only\n---",
        );

        let roots = roots_in(&cwd, true, &user, &home, &Map::new());
        assert_eq!(roots[0].1, SkillRootKind::ProjectFreehand);
        let found = skills_in(&roots);
        let names: Vec<&str> = found.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["deploy", "review"], "one entry per name: {names:?}");
        let deploy = found.iter().find(|s| s.name == "deploy").unwrap();
        assert_eq!(deploy.description, "the project's");
        assert_eq!(deploy.source, SkillRootKind::ProjectAgents);
        let review = found.iter().find(|s| s.name == "review").unwrap();
        assert_eq!(review.source, SkillRootKind::GlobalAgents);

        let registries = registries_in(&roots);
        let (_, shadowed) = registries.iter().find(|(s, _)| s.name == "deploy").unwrap();
        let sources: Vec<SkillRootKind> = shadowed.iter().map(|s| s.source).collect();
        assert!(sources.contains(&SkillRootKind::FreehandHome));
        assert!(sources.contains(&SkillRootKind::GlobalClaude));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn project_roots_are_left_out_unless_the_folder_is_trusted() {
        let dir = scratch();
        let cwd = dir.join("proj");
        let user = dir.join("user");
        write(
            &cwd.join(".claude/skills"),
            "local",
            "---\nname: local\ndescription: here\n---",
        );
        write(
            &user.join(".claude/skills"),
            "global",
            "---\nname: global\ndescription: there\n---",
        );
        let roots = roots_in(&cwd, false, &user, &dir.join("home"), &Map::new());
        let names: Vec<String> = skills_in(&roots).into_iter().map(|s| s.name).collect();
        assert_eq!(names, ["global"]);
        let roots = roots_in(&cwd, true, &user, &dir.join("home"), &Map::new());
        let names: Vec<String> = skills_in(&roots).into_iter().map(|s| s.name).collect();
        assert_eq!(names, ["local", "global"]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_other_ecosystems_and_configured_roots_are_included() {
        let dir = scratch();
        let cwd = dir.join("proj");
        // A relative extra root is joined to the working folder, so the folder has to exist: Linux resolves
        // "proj/../elsewhere" component by component and refuses a missing "proj", while Windows collapses it.
        fs::create_dir_all(&cwd).unwrap();
        let user = dir.join("user");
        let extra = dir.join("elsewhere/skills");
        write(
            &user.join(".codex/skills"),
            "codex",
            "---\nname: codex\ndescription: from codex\n---",
        );
        write(
            &extra,
            "team",
            "---\nname: team\ndescription: configured\n---",
        );
        let mut settings = Map::new();
        settings.insert("extra_skill_roots".into(), json!(["../elsewhere/skills"]));
        let roots = roots_in(&cwd, false, &user, &dir.join("home"), &settings);
        let names: Vec<String> = skills_in(&roots).into_iter().map(|s| s.name).collect();
        assert_eq!(names, ["codex", "team"]);
        let configured = roots
            .iter()
            .find(|(_, k)| *k == SkillRootKind::Configured)
            .unwrap();
        assert_eq!(
            configured.0.canonicalize().unwrap(),
            extra.canonicalize().unwrap()
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_skill_that_disables_model_invocation_is_not_in_the_block() {
        let dir = scratch();
        let root = dir.join("skills");
        write(
            &root,
            "manual",
            "---\nname: manual\ndescription: only by hand\ndisable-model-invocation: true\n---",
        );
        let found = skills_from(&root, SkillRootKind::FreehandHome);
        assert_eq!(block_from(&found), None);
        assert!(!found[0].model_invocation);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn yes_and_one_disable_invocation_and_other_values_do_not() {
        for (value, shown) in [
            ("yes", false),
            ("TRUE", false),
            ("1", false),
            ("false", true),
            ("no", true),
        ] {
            let dir = scratch();
            let root = dir.join("skills");
            write(
                &root,
                "s",
                &format!("---\nname: s\ndescription: d\ndisable-model-invocation: {value}\n---"),
            );
            let found = skills_from(&root, SkillRootKind::FreehandHome);
            assert_eq!(block_from(&found).is_some(), shown, "{value}");
            let _ = fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn the_block_lists_name_description_and_path() {
        let dir = scratch();
        let root = dir.join("skills");
        write(
            &root,
            "deploy",
            "---\nname: deploy\ndescription: ship it\n---",
        );
        let text = block_from(&skills_from(&root, SkillRootKind::FreehandHome)).unwrap();
        assert!(text.contains("- deploy: ship it ("));
        assert!(text.ends_with("</skills>"));
        let _ = fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod block_cap_tests {
    use super::*;

    #[test]
    fn a_large_registry_is_capped_in_the_block_and_says_where_the_rest_are() {
        let dir = std::env::temp_dir().join(format!("handfree-skills-cap-{}", std::process::id()));
        let root = dir.join("skills");
        let _ = fs::remove_dir_all(&dir);
        for i in 0..BLOCK_MAX + 5 {
            let name = format!("s{i:03}");
            fs::create_dir_all(root.join(&name)).unwrap();
            fs::write(
                root.join(&name).join("SKILL.md"),
                format!("---\nname: {name}\ndescription: d\n---"),
            )
            .unwrap();
        }
        let text = block_from(&skills_from(&root, SkillRootKind::FreehandHome)).unwrap();
        assert!(text.contains("and 5 more"), "{text}");
        assert!(
            !text.contains("- s060:"),
            "the cap is the first {BLOCK_MAX}: {text}"
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
