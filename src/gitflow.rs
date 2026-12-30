//! Git actions the person starts from the page's header and composer: the one-click action (commit, push, open a
//! pull request), the branch, and a worktree of its own for a new conversation. Nothing here runs for the model.

use crate::home;
use crate::platform;
use crate::proc::{self, RunError};
use crate::pyjson;
use regex_lite::Regex;
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// How long `gh pr view` is given: it asks the network.
const PR_TIMEOUT_S: u64 = 8;
const PR_TTL_S: f64 = 60.0;
/// `session.GIT` plus what a command started from a page must not do: ask for a password on a terminal that is
/// not there, or take a path pattern for something else.
const GIT: [&str; 5] = [
    "git",
    "-c",
    "core.fsmonitor=false",
    "-c",
    "credential.interactive=false",
];

/// A Git action that was refused or failed. `status` is the HTTP status the page shows (400 unless said otherwise).
#[derive(Debug, Clone)]
pub struct GitError {
    pub message: String,
    pub status: u16,
}

impl GitError {
    fn new(message: impl Into<String>, status: u16) -> GitError {
        GitError {
            message: message.into(),
            status,
        }
    }
}

impl std::fmt::Display for GitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// `require(condition, message, status)`: an error carrying the status the page answers with.
fn require(condition: bool, message: impl Into<String>, status: u16) -> Result<(), GitError> {
    if condition {
        Ok(())
    } else {
        Err(GitError::new(message, status))
    }
}

/// The pull requests looked up so far, by (remote, branch): when each was fetched, and what came back (nothing when
/// the remote has no page for it).
type PrCache = Mutex<HashMap<(String, String), (Instant, Option<Value>)>>;

static PRS: OnceLock<PrCache> = OnceLock::new();

fn prs() -> &'static PrCache {
    PRS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The web page of a GitHub (or GitHub-like) remote, for its compare and pull request pages.
pub fn web_url(remote: &str) -> Option<String> {
    let remote = remote.trim();
    let scp = Regex::new(r"^[\w.-]+@([\w.-]+):([\w./-]+?)(?:\.git)?/?$").ok()?;
    let url =
        Regex::new(r"^(?:https|ssh)://(?:[^@/]+@)?([\w.-]+)(?::\d+)?/([\w./-]+?)(?:\.git)?/?$")
            .ok()?;
    let found = scp.captures(remote).or_else(|| url.captures(remote))?;
    Some(format!(
        "https://{}/{}",
        found.get(1)?.as_str(),
        found.get(2)?.as_str()
    ))
}

/// Runs `command` in `cwd` with the environment a page-started command gets (no `GIT_*`, no prompt for a password),
/// and returns what it wrote; its output is what a failure shows.
fn run(cwd: &Path, program: &str, args: &[&str], timeout: u64) -> Result<String, GitError> {
    let mut command = Command::new(program);
    command.args(args).current_dir(cwd);
    proc::without_git_env(&mut command);
    command
        .env("GIT_LITERAL_PATHSPECS", "1")
        .env("GIT_TERMINAL_PROMPT", "0");
    match proc::output(command, Duration::from_secs(timeout)) {
        Ok(out) => {
            if out.ok() {
                Ok(proc::truncate_chars(&proc::text(&out.stdout), 1_000_000))
            } else {
                let shown = if out.stderr.is_empty() {
                    proc::text(&out.stdout)
                } else {
                    proc::text(&out.stderr)
                };
                let shown = if shown.is_empty() {
                    "The operation failed.".to_string()
                } else {
                    shown
                };
                Err(GitError::new(proc::tail_chars(&shown, 4000), 409))
            }
        }
        Err(RunError::Timeout) => Err(GitError::new(
            "The operation timed out. Check the terminal before trying it again.",
            409,
        )),
        Err(RunError::Io(_)) => Err(GitError::new(
            format!("Could not start {program}. Is it installed?"),
            409,
        )),
    }
}

/// Git in `cwd`; 20 seconds unless a push or a merge is given more.
fn git(cwd: &Path, args: &[&str], timeout: u64) -> Result<String, GitError> {
    let mut all: Vec<&str> = GIT[1..].to_vec();
    all.extend(args.iter().copied());
    run(cwd, GIT[0], &all, timeout)
}

/// Git in `cwd`, or an empty string when it fails: what the fields that only inform the header use. These are
/// reads the header makes by itself, so nothing the repository's config names is run (`workbench::read_git`).
fn try_git(cwd: &Path, args: &[&str]) -> String {
    // names=[]: none of the commands the header reads with converts file contents, so no filter applies
    crate::workbench::read_git(cwd, args, 20, Some(&[]))
        .map(|out| out.trim().to_string())
        .unwrap_or_default()
}

fn from_workbench(e: crate::workbench::WorkbenchError) -> GitError {
    GitError::new(e.message, e.status)
}

/// The repository `cwd` is in, as a resolved path.
fn git_root(cwd: &Path) -> Result<PathBuf, GitError> {
    let out = crate::workbench::read_git(cwd, &["rev-parse", "--show-toplevel"], 20, Some(&[]))
        .map_err(from_workbench)?;
    Ok(proc::realpath(Path::new(out.trim())))
}

fn default_branch(root: &Path, remote: &str) -> String {
    let head = if remote.is_empty() {
        String::new()
    } else {
        try_git(
            root,
            &[
                "symbolic-ref",
                "--quiet",
                "--short",
                &format!("refs/remotes/{remote}/HEAD"),
            ],
        )
    };
    if !head.is_empty() {
        return head.rsplit('/').next().unwrap_or("").to_string();
    }
    let branches: HashSet<String> = try_git(
        root,
        &["for-each-ref", "--format=%(refname:short)", "refs/heads"],
    )
    .lines()
    .map(str::to_string)
    .collect();
    ["main", "master", "trunk"]
        .into_iter()
        .find(|b| branches.contains(*b))
        .unwrap_or_default()
        .to_string()
}

/// The open or last pull request of `branch`, through the GitHub CLI when it is installed and signed in. A
/// minute's cache: the header asks after every turn, and `gh` asks the network.
pub fn pull_request(root: &Path, branch: &str) -> Option<Value> {
    if branch.is_empty() || branch.starts_with('-') || platform::which("gh").is_none() {
        return None;
    }
    let key = (root.to_string_lossy().into_owned(), branch.to_string());
    if let Some((at, found)) = prs().lock().unwrap_or_else(|e| e.into_inner()).get(&key)
        && at.elapsed().as_secs_f64() < PR_TTL_S
    {
        return found.clone();
    }
    let found = run(
        root,
        "gh",
        &["pr", "view", branch, "--json", "number,url,state,title"],
        PR_TIMEOUT_S,
    )
    .ok()
    .and_then(|out| serde_json::from_str::<Value>(&out).ok())
    .filter(|data| {
        data.is_object()
            && data
                .get("url")
                .is_some_and(|u| !u.is_null() && u != &Value::Bool(false))
    })
    .map(|data| {
        let mut row = Map::new();
        for key in ["number", "url", "state", "title"] {
            row.insert(
                key.to_string(),
                data.get(key).cloned().unwrap_or(Value::Null),
            );
        }
        Value::Object(row)
    });
    prs()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(key, (Instant::now(), found.clone()));
    found
}

pub fn forget_pull_request(root: &Path, branch: &str) {
    let key = (root.to_string_lossy().into_owned(), branch.to_string());
    prs().lock().unwrap_or_else(|e| e.into_inner()).remove(&key);
}

fn main_worktree(root: &Path) -> PathBuf {
    let first = try_git(root, &["worktree", "list", "--porcelain"])
        .split('\n')
        .next()
        .unwrap_or("")
        .to_string();
    match first.strip_prefix("worktree ") {
        Some(path) => proc::realpath(Path::new(path)),
        None => root.to_path_buf(),
    }
}

/// What the header and the composer show about the repository `cwd` is in, and the one action offered.
pub fn summary(cwd: &Path, pr: bool) -> Value {
    let root = match git_root(cwd) {
        Ok(root) => root,
        Err(_) => return json!({"repo": false}),
    };
    let branch = try_git(&root, &["branch", "--show-current"]);
    let names = crate::workbench::filters(&root);
    let files: Vec<String> = crate::workbench::status_rows(&root, &names)
        .unwrap_or_default()
        .iter()
        .filter_map(|r| r["path"].as_str().map(str::to_string))
        .collect();
    let remotes: Vec<String> = try_git(&root, &["remote"])
        .lines()
        .map(str::to_string)
        .collect();
    let upstream = try_git(&root, &["rev-parse", "--abbrev-ref", "@{upstream}"]);
    let (mut ahead, mut behind) = (0i64, 0i64);
    if !upstream.is_empty() {
        let counts: Vec<String> = try_git(
            &root,
            &["rev-list", "--left-right", "--count", "HEAD...@{upstream}"],
        )
        .split_whitespace()
        .map(str::to_string)
        .collect();
        if counts.len() == 2 {
            ahead = counts[0].parse().unwrap_or(0);
            behind = counts[1].parse().unwrap_or(0);
        }
    } else if !branch.is_empty() {
        ahead = try_git(&root, &["rev-list", "--count", "HEAD"])
            .parse()
            .unwrap_or(0);
    }
    let remote = if !upstream.is_empty() {
        upstream.split('/').next().unwrap_or("").to_string()
    } else if remotes.iter().any(|r| r == "origin") {
        "origin".to_string()
    } else {
        remotes.first().cloned().unwrap_or_default()
    };
    let base = default_branch(&root, &remote);
    let main = main_worktree(&root);
    let changed: Vec<String> = files.iter().take(20).cloned().collect();
    let mut out = Map::new();
    out.insert("repo".into(), json!(true));
    out.insert("root".into(), json!(root.to_string_lossy()));
    out.insert("branch".into(), json!(branch));
    out.insert("changes".into(), json!(files.len()));
    out.insert("upstream".into(), json!(upstream));
    out.insert("changed".into(), json!(changed));
    out.insert("ahead".into(), json!(ahead));
    out.insert("behind".into(), json!(behind));
    out.insert("remote".into(), json!(remote));
    out.insert("default".into(), json!(base));
    out.insert(
        "web".into(),
        if remote.is_empty() {
            Value::Null
        } else {
            web_url(&try_git(&root, &["remote", "get-url", &remote]))
                .map_or(Value::Null, Value::String)
        },
    );
    out.insert("worktree".into(), json!(main != root));
    out.insert("main".into(), json!(main.to_string_lossy()));
    out.insert("gh".into(), json!(platform::which("gh").is_some()));
    out.insert(
        "branches".into(),
        json!(
            try_git(
                &root,
                &[
                    "for-each-ref",
                    "--sort=-committerdate",
                    "--format=%(refname:short)",
                    "refs/heads"
                ]
            )
            .lines()
            .map(str::to_string)
            .collect::<Vec<_>>()
        ),
    );
    let pull = if pr && !remote.is_empty() && !branch.is_empty() && branch != base {
        pull_request(&root, &branch)
    } else {
        None
    };
    out.insert("pr".into(), pull.unwrap_or(Value::Null));
    let target = if upstream.is_empty() {
        None
    } else {
        crate::workbench::push_target(&root, &branch)
    };
    let push_to = if let Some((remote, reference)) = target {
        format!(
            "{remote}/{}",
            reference.strip_prefix("refs/heads/").unwrap_or(&reference)
        )
    } else if !remote.is_empty() && !branch.is_empty() && upstream.is_empty() {
        format!("{remote}/{branch}")
    } else {
        String::new()
    };
    out.insert("push_to".into(), json!(push_to));
    let mut out = Value::Object(out);
    let quick = quick_action(&out);
    if let Some(map) = out.as_object_mut() {
        map.insert("quick".into(), quick);
    }
    out
}

/// The header's one button, after the state of the branch: what most people do next with it. The person still
/// confirms what it does (a commit asks for its message, a push or a pull request says where it goes).
pub fn quick_action(s: &Value) -> Value {
    let hint = |label: &str, why: &str| json!({"label": label, "action": null, "hint": why});
    let field = |key: &str| s.get(key).cloned().unwrap_or(Value::Null);
    let truthy = |key: &str| crate::config::truthy(&field(key));
    let text = |key: &str| field(key).as_str().unwrap_or_default().to_string();
    let number = |key: &str| field(key).as_f64().unwrap_or(0.0);

    if !truthy("repo") {
        return hint("Commit", "This folder is not a Git repository.");
    }
    if text("branch").is_empty() {
        return hint(
            "Commit",
            "Switch to a branch first (the repository is on a detached HEAD).",
        );
    }
    let open_pr = s
        .get("pr")
        .filter(|p| !p.is_null() && **p != Value::Bool(false))
        .is_some_and(|p| {
            p.get("state")
                .map(|state| pyjson::py_str(state).to_uppercase() == "OPEN")
                .unwrap_or(false)
        });
    let on_default = text("branch") == text("default");
    if number("changes") != 0.0 {
        if text("remote").is_empty() || number("behind") != 0.0 {
            return json!({"label": "Commit", "action": "commit"});
        }
        if open_pr || on_default {
            return json!({"label": "Commit & push", "action": "commit-push"});
        }
        return json!({"label": "Commit, push & PR", "action": "commit-push-pr"});
    }
    if text("remote").is_empty() {
        return hint("Commit", "Nothing to commit, and no remote to push to.");
    }
    if number("behind") != 0.0 && number("ahead") != 0.0 {
        return hint(
            "Sync",
            "The branch and its upstream have diverged: pull or rebase in the terminal.",
        );
    }
    if number("behind") != 0.0 {
        return json!({"label": "Pull", "action": "pull"});
    }
    if number("ahead") != 0.0 {
        if open_pr || on_default {
            return json!({"label": "Push", "action": "push"});
        }
        return json!({"label": "Push & create PR", "action": "push-pr"});
    }
    if open_pr {
        return json!({"label": "View PR", "action": "view-pr"});
    }
    if !on_default && truthy("upstream") {
        return json!({"label": "Create PR", "action": "pr"});
    }
    hint("Up to date", "Nothing to commit or push.")
}

pub fn commit_all(root: &Path, message: &str) -> Result<String, GitError> {
    require(!message.trim().is_empty(), "Write a commit message.", 400)?;
    git(root, &["add", "--all"], 20)?;
    git(
        root,
        &["commit", "-m", &proc::truncate_chars(message, 10000)],
        120,
    )
}

fn valid_remote_text(raw: &str) -> bool {
    let mut chars = raw.chars();
    let head_ok = chars
        .next()
        .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
    head_ok
        && raw.chars().count() <= 200
        && !raw.contains("..")
        && raw
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '/' | '-'))
}

/// A remote the repository has configured, by its exact name: never an option, an empty or an unknown name.
fn remote_name(raw: Option<&Value>, remotes: &[String]) -> Result<String, GitError> {
    let text = raw.and_then(Value::as_str);
    require(
        text.is_some_and(valid_remote_text),
        "Invalid remote name.",
        400,
    )?;
    let name = text.unwrap_or_default().to_string();
    require(
        remotes.iter().any(|r| r == &name),
        "Choose a configured remote.",
        400,
    )?;
    Ok(name)
}

fn configured_remote(raw: &str, remotes: &[String]) -> Result<String, GitError> {
    require(valid_remote_text(raw), "Invalid remote name.", 400)?;
    require(
        remotes.iter().any(|r| r == raw),
        "Choose a configured remote.",
        400,
    )?;
    Ok(raw.to_string())
}

fn valid_branch(root: &Path, name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('-')
        && try_git(root, &["check-ref-format", "--branch", name]) == name
}

/// Where a push of the current branch goes: (branch, remote, remote branch, set upstream). Read from the
/// repository's state alone, so it can be shown before the person confirms and checked again right before.
pub fn push_plan(
    root: &Path,
    upstream: Option<&Value>,
) -> Result<(String, String, String, bool), GitError> {
    let branch = try_git(root, &["branch", "--show-current"]);
    require(
        !branch.is_empty(),
        "Switch to a branch before pushing.",
        400,
    )?;
    require(valid_branch(root, &branch), "Invalid branch name.", 400)?;
    let remotes: Vec<String> = try_git(root, &["remote"])
        .lines()
        .map(str::to_string)
        .collect();
    require(
        !remotes.is_empty(),
        "Add a remote in the Git panel before pushing.",
        400,
    )?;
    if let Some(raw) = upstream {
        return Ok((
            branch.clone(),
            remote_name(Some(raw), &remotes)?,
            branch,
            true,
        ));
    }
    if !try_git(root, &["rev-parse", "--abbrev-ref", "@{upstream}"]).is_empty() {
        let Some((remote, reference)) = crate::workbench::push_target(root, &branch) else {
            return Err(GitError::new(
                "Git's configuration does not name one branch this push would update. Push from a terminal.",
                409,
            ));
        };
        let into = reference
            .strip_prefix("refs/heads/")
            .unwrap_or(&reference)
            .to_string();
        // A branch that tracks another name on its own remote starts tracking the one it is pushed to.
        let merge = try_git(
            root,
            &["config", "--get", &format!("branch.{branch}.merge")],
        );
        let branch_remote = try_git(
            root,
            &["config", "--get", &format!("branch.{branch}.remote")],
        );
        let track = into == branch && merge != reference && remote == branch_remote;
        return Ok((
            branch.clone(),
            configured_remote(&remote, &remotes)?,
            into,
            track,
        ));
    }
    let remote = if remotes.iter().any(|r| r == "origin") {
        "origin".to_string()
    } else {
        remotes[0].clone()
    };
    Ok((
        branch.clone(),
        configured_remote(&remote, &remotes)?,
        branch,
        true,
    ))
}

/// Push the current branch to the one remote branch push_plan() names, as one explicit refspec after `--`: a
/// remote or branch name can never be read as an option, and push.default or a remote's push refspecs cannot
/// widen it. `expect` ("remote/branch", as the confirmation showed it) must still be the target, or nothing is
/// pushed and the person confirms again.
pub fn push(
    root: &Path,
    upstream: Option<&Value>,
    expect: Option<&Value>,
) -> Result<String, GitError> {
    let (branch, remote, into, track) = push_plan(root, upstream)?;
    if let Some(expect) = expect {
        let shown = format!("{remote}/{into}");
        require(
            expect.as_str().is_some_and(|e| e == shown),
            format!(
                "The push target changed to {shown} after you confirmed. Nothing was pushed; check the branch and remote, then push again."
            ),
            409,
        )?;
    }
    require(
        valid_branch(root, &into),
        "Invalid remote branch name.",
        400,
    )?;
    let refspec = format!("refs/heads/{branch}:refs/heads/{into}");
    let mut args: Vec<String> = vec![
        "-c".into(),
        "protocol.ext.allow=never".into(),
        "push".into(),
        "--receive-pack=git-receive-pack".into(),
    ];
    if track {
        args.push("--set-upstream".into());
    }
    args.push("--".into());
    args.push(remote);
    args.push(refspec);
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    git(root, &refs, 120)
}

/// A pull request of the current branch into the default one: with the GitHub CLI when there is one, else the
/// compare page in the browser, where the person writes it.
pub fn create_pr(
    root: &Path,
    title: &str,
    body: &str,
    expect: Option<&Value>,
) -> Result<Value, GitError> {
    let s = summary(root, false);
    let branch = s["branch"].as_str().unwrap_or_default();
    let base = s["default"].as_str().unwrap_or_default();
    require(
        !branch.is_empty() && branch != base,
        format!(
            "Create a branch for this work first: pull requests go into {}.",
            if base.is_empty() {
                "the default branch"
            } else {
                base
            }
        ),
        400,
    )?;
    if !s["upstream"].as_str().is_some_and(|u| !u.is_empty())
        || s["ahead"].as_i64().unwrap_or(0) != 0
    {
        push(root, None, expect)?;
    }
    forget_pull_request(root, branch);
    if s["gh"].as_bool().unwrap_or(false) {
        let mut args: Vec<String> = vec![
            "pr".into(),
            "create".into(),
            "--head".into(),
            branch.to_string(),
        ];
        if !base.is_empty() {
            args.extend(["--base".to_string(), base.to_string()]);
        }
        if !title.trim().is_empty() {
            args.extend([
                "--title".to_string(),
                proc::truncate_chars(title, 300),
                "--body".to_string(),
                proc::truncate_chars(body, 20000),
            ]);
        } else {
            args.push("--fill".to_string());
        }
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let out = run(root, "gh", &refs, 120)?;
        let url = out
            .split_whitespace()
            .rev()
            .find(|w| w.starts_with("https://"))
            .unwrap_or("")
            .to_string();
        return Ok(json!({"url": url, "output": out, "created": true}));
    }
    let web = s["web"].as_str().filter(|w| !w.is_empty()).ok_or_else(|| {
        GitError::new("Install the GitHub CLI (gh), or add a GitHub remote, to open a pull request from here.", 400)
    })?;
    let base_name = if base.is_empty() { "main" } else { base };
    Ok(
        json!({"url": format!("{web}/compare/{}...{}?expand=1", quote(base_name), quote(branch)), "created": false}),
    )
}

pub fn branch_name(raw: &str) -> Result<String, GitError> {
    let name = raw.trim();
    require(!name.is_empty(), "Name the branch.", 400)?;
    require(
        !name.starts_with('-') && name.chars().count() <= 200,
        "Invalid branch name.",
        400,
    )?;
    Ok(name.to_string())
}

/// A worktree of `project`'s repository on a new `branch` (from `base`, else from what is checked out), in
/// ~/.freehand/worktrees/<repository>/: its own files and index, the same history.
pub fn new_worktree(project: &Path, branch: &str, base: &str) -> Result<PathBuf, GitError> {
    let root = git_root(project)?;
    let branch = branch_name(branch)?;
    git(&root, &["check-ref-format", "--branch", &branch], 20)?;
    let existing: HashSet<String> = try_git(
        &root,
        &["for-each-ref", "--format=%(refname:short)", "refs/heads"],
    )
    .lines()
    .map(str::to_string)
    .collect();
    require(
        !existing.contains(&branch),
        format!("A branch named {branch} already exists. Choose another name."),
        409,
    )?;
    if !base.is_empty() {
        require(!base.starts_with('-'), "Invalid base branch.", 400)?;
        git(
            &root,
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("{base}^{{commit}}"),
            ],
            20,
        )?;
    }
    let repository = sanitized(
        &root
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default(),
    );
    let repository = if repository.is_empty() {
        "repository".to_string()
    } else {
        repository
    };
    let parent = home::home().join("worktrees").join(repository);
    std::fs::create_dir_all(&parent)
        .map_err(|e| GitError::new(format!("cannot create {}: {e}", parent.display()), 409))?;
    // A name of its own, so two conversations on branches whose names differ only in punctuation never collide.
    let stamp = format!("{:06x}", (home::now() * 1e9) as u64 % 16_u64.pow(6));
    let target = parent.join(format!(
        "{}-{stamp}",
        proc::truncate_chars(&sanitized(&branch), 60)
    ));
    let mut args: Vec<&str> = vec!["worktree", "add", "-b", &branch];
    let target_text = target.to_string_lossy().into_owned();
    args.push(&target_text);
    if !base.is_empty() {
        args.push(base);
    }
    git(&root, &args, 120)?;
    Ok(proc::realpath(&target))
}

/// Merge the branch of a linked worktree into the branch checked out in the repository's main folder. Refused,
/// not half done, when the main folder has changes of its own; a merge that conflicts is aborted.
pub fn merge_back(worktree: &Path) -> Result<Value, GitError> {
    let root = git_root(worktree)?;
    let main = main_worktree(&root);
    require(
        main != root,
        "This conversation is not in a linked worktree.",
        400,
    )?;
    let branch = try_git(&root, &["branch", "--show-current"]);
    require(!branch.is_empty(), "The worktree is not on a branch.", 400)?;
    require(!branch.starts_with('-'), "Invalid branch name.", 400)?;
    require(
        try_git(&root, &["status", "--porcelain=v1", "--untracked-files=no"]).is_empty(),
        "Commit the worktree's changes first: only commits are merged.",
        409,
    )?;
    let target = try_git(&main, &["branch", "--show-current"]);
    require(
        !target.is_empty(),
        "The main folder is not on a branch.",
        409,
    )?;
    require(
        target != branch,
        "The main folder has this branch checked out already.",
        409,
    )?;
    require(
        try_git(&main, &["status", "--porcelain=v1", "--untracked-files=no"]).is_empty(),
        format!(
            "The main folder ({}) has uncommitted changes. Commit or stash them, then merge again.",
            main.display()
        ),
        409,
    )?;
    match git(&main, &["merge", "--no-ff", "--no-edit", &branch], 120) {
        Ok(out) => Ok(
            json!({"output": out, "into": target, "main": main.to_string_lossy(), "branch": branch}),
        ),
        Err(e) => {
            try_git(&main, &["merge", "--abort"]);
            Err(GitError::new(
                format!(
                    "The merge into {target} conflicts, so it was undone; nothing changed in {}. Merge in a terminal to resolve it.\n\n{}",
                    main.display(),
                    e.message
                ),
                409,
            ))
        }
    }
}

/// `urllib.parse.quote(s, safe="")`: every byte that is not a letter, a digit or `_.-~` as %XX, a space as %20.
fn quote(text: &str) -> String {
    let mut out = String::new();
    for byte in text.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_' | b'.' | b'-' | b'~' => {
                out.push(*byte as char)
            }
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}

/// `re.sub(r"[^A-Za-z0-9_.-]", "-", name)`: what is left of a name for a folder.
fn sanitized(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-') {
                c
            } else {
                '-'
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;

    fn git_in(dir: &Path, args: &[&str]) -> bool {
        Command::new("git")
            .args(args)
            .current_dir(dir)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    #[test]
    fn push_names_only_its_confirmed_target_and_refuses_a_changed_one() {
        if crate::platform::which("git").is_none() {
            return;
        }
        let base = std::env::temp_dir().join(format!(
            "handfree-push-{}-{}",
            std::process::id(),
            home::now() as u64
        ));
        let remote = base.join("remote.git");
        let work = base.join("work");
        fs::create_dir_all(&work).unwrap();
        assert!(git_in(
            &base,
            &["init", "--bare", "-q", remote.to_str().unwrap()]
        ));
        assert!(git_in(&work, &["init", "-q"]));
        let _ = git_in(&work, &["config", "user.email", "t@example.com"]);
        let _ = git_in(&work, &["config", "user.name", "T"]);
        std::fs::write(work.join("a.txt"), "one\n").unwrap();
        let _ = git_in(&work, &["add", "-A"]);
        let _ = git_in(&work, &["commit", "-qm", "init"]);
        let _ = git_in(&work, &["branch", "-M", "main"]);
        let _ = git_in(
            &work,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        );
        assert!(git_in(&work, &["push", "-qu", "origin", "main"]));
        let s = summary(&work, false);
        assert_eq!(s["push_to"], json!("origin/main"));
        let err = push(&work, None, Some(&json!("origin/other"))).unwrap_err();
        assert_eq!(err.status, 409);
        for name in ["--receive-pack=./evil.sh", "-o", "", "unknown"] {
            let err = push_plan(&work, Some(&json!(name))).unwrap_err();
            assert_eq!(err.status, 400, "remote {name:?}");
        }
        std::fs::write(work.join("a.txt"), "two\n").unwrap();
        let _ = git_in(&work, &["add", "-A"]);
        let _ = git_in(&work, &["commit", "-qm", "two"]);
        push(&work, None, Some(&json!("origin/main"))).unwrap();
        let _ = std::fs::remove_dir_all(&base);
    }
}
