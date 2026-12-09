//! Skills in the Agent Skills format: a directory with a `SKILL.md` that opens with a name and a description.

use crate::home;
use crate::settings::{git_root, trust};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq)]
pub struct Skill {
    pub name: String,
    pub description: String,
    pub path: PathBuf,
    /// `disable-model-invocation: true` keeps it out of the model's context, as a slash command only.
    pub model_invocation: bool,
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

/// Where skills are looked for: the person's own, then (in a folder they trust) the repository's and cwd's.
pub fn skill_dirs(cwd: &Path, project: bool) -> Vec<PathBuf> {
    let mut dirs = vec![home::home().join("skills")];
    if project {
        let cwd = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
        let mut bases = vec![git_root(&cwd).unwrap_or_else(|| cwd.clone())];
        if bases[0] != cwd {
            bases.push(cwd);
        }
        for base in bases {
            dirs.push(base.join(".agents").join("skills"));
            dirs.push(base.join(".freehand").join("skills"));
        }
    }
    dirs
}

fn char_prefix(text: &str, n: usize) -> String {
    text.chars().take(n).collect()
}

/// One entry per name; a later directory (the project's) replaces an earlier one (the person's).
pub fn skills(cwd: &Path, project: bool) -> Vec<Skill> {
    let mut found: Vec<Skill> = Vec::new();
    for root in skill_dirs(cwd, project) {
        let mut entries: Vec<PathBuf> = fs::read_dir(&root)
            .into_iter()
            .flatten()
            .filter_map(|e| Some(e.ok()?.path()))
            .filter(|dir| dir.is_dir())
            .collect();
        entries.sort();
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
            let skill = Skill {
                name,
                description,
                path: file,
                model_invocation,
            };
            match found.iter_mut().find(|s| s.name == skill.name) {
                Some(slot) => *slot = skill,
                None => found.push(skill),
            }
        }
    }
    found
}

/// The `<skills>` block of a session's first message, or nothing when there are no skills.
pub fn block(cwd: &Path, project: bool) -> Option<String> {
    let listed: Vec<Skill> = skills(cwd, project)
        .into_iter()
        .filter(|s| s.model_invocation)
        .collect();
    if listed.is_empty() {
        return None;
    }
    let rows: Vec<String> = listed
        .iter()
        .map(|s| format!("- {}: {} ({})", s.name, s.description, s.path.display()))
        .collect();
    Some(format!(
        "<skills>\nInstructions the person keeps for particular kinds of task, one file each. Read a file when your \
         task matches its description.\n{}\n</skills>",
        rows.join("\n")
    ))
}

/// `handfree skills`: the skills a session started here would be told about, and where they are looked for.
pub fn run(_args: &[String]) -> i32 {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let trusted = trust(&cwd) == Some(true);
    let found = skills(&cwd, trusted);
    for skill in &found {
        println!(
            "{}  {}\n    {}",
            skill.name,
            char_prefix(&skill.description, 100),
            skill.path.display()
        );
    }
    if found.is_empty() {
        println!(
            "No skills. A skill is a directory with a SKILL.md that opens with `name:` and `description:`, in:"
        );
        for dir in skill_dirs(&cwd, trusted) {
            println!("  {}", dir.display());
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
    fn the_skills_block_lists_name_description_and_path_and_a_later_directory_wins() {
        let scratch = crate::settings::test_home::scratch_home("block");
        let cwd = scratch.dir.join("proj");
        assert_eq!(block(&cwd, true), None);
        let write = |root: PathBuf, text: &str| {
            fs::create_dir_all(root.join("deploy")).unwrap();
            fs::write(root.join("deploy/SKILL.md"), text).unwrap();
        };
        write(
            scratch.dir.join("home/skills"),
            "---\nname: deploy\ndescription: mine\n---",
        );
        write(
            cwd.join(".agents/skills"),
            "---\ndescription:   the   project's\n   way\n---",
        );
        let path = cwd
            .canonicalize()
            .unwrap_or(cwd.clone())
            .join(".agents/skills/deploy/SKILL.md");
        let text = block(&cwd, true).unwrap();
        assert!(
            text.ends_with(&format!(
                "- deploy: the project's way ({})\n</skills>",
                path.display()
            )),
            "{text}"
        );
        assert!(block(&cwd, false).unwrap().contains("- deploy: mine ("));
    }
}

#[cfg(test)]
mod invocation_tests {
    use super::*;

    #[test]
    fn a_skill_that_disables_model_invocation_is_not_in_the_block() {
        let scratch = crate::settings::test_home::scratch_home("manual-skill");
        let cwd = scratch.dir.join("proj");
        let root = scratch.dir.join("home/skills/manual");
        fs::create_dir_all(&root).unwrap();
        fs::write(
            root.join("SKILL.md"),
            "---\nname: manual\ndescription: only by hand\ndisable-model-invocation: true\n---",
        )
        .unwrap();
        assert_eq!(block(&cwd, true), None);
        let found = skills(&cwd, true);
        assert_eq!(found.len(), 1);
        assert!(!found[0].model_invocation);
    }

    #[test]
    fn yes_and_one_disable_it_and_other_values_do_not() {
        for (value, shown) in [
            ("yes", false),
            ("TRUE", false),
            ("1", false),
            ("false", true),
            ("no", true),
        ] {
            let scratch = crate::settings::test_home::scratch_home("skill-flag");
            let cwd = scratch.dir.join("proj");
            let root = scratch.dir.join("home/skills/s");
            fs::create_dir_all(&root).unwrap();
            fs::write(
                root.join("SKILL.md"),
                format!("---\nname: s\ndescription: d\ndisable-model-invocation: {value}\n---"),
            )
            .unwrap();
            assert_eq!(block(&cwd, true).is_some(), shown, "{value}");
        }
    }
}
