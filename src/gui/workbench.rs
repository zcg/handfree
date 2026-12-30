//! The desktop workbench: Activity, and the project file list the composer's `@` mentions read. They
//! drive the same session/controller APIs as the browser workbench.
use super::*;
use fluent_gpui_components::{TypeStyle, button, fluent_text};
use gpui::{InteractiveElement, StatefulInteractiveElement};

fn quiet_command(program: &str, args: &[&str], cwd: &Path) -> std::process::Command {
    let mut command = std::process::Command::new(program);
    command.args(args).current_dir(cwd);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
}

fn walk_files(dir: &Path, base: &Path, out: &mut Vec<String>) {
    if out.len() >= 4000 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if matches!(
            name.as_str(),
            ".git" | "target" | "node_modules" | ".venv" | "dist" | "build" | "__pycache__"
        ) {
            continue;
        }
        let path = entry.path();
        if path.is_dir() {
            walk_files(&path, base, out);
        } else if let Ok(relative) = path.strip_prefix(base) {
            out.push(relative.to_string_lossy().replace('\\', "/"));
        }
        if out.len() >= 4000 {
            return;
        }
    }
}

fn project_files(cwd: &Path) -> Vec<String> {
    if let Ok(output) = quiet_command(
        "git",
        &["ls-files", "--cached", "--others", "--exclude-standard"],
        cwd,
    )
    .output()
        && output.status.success()
    {
        let text = String::from_utf8_lossy(&output.stdout);
        let files: Vec<String> = text
            .lines()
            .filter(|line| !line.is_empty())
            .take(20_000)
            .map(str::to_string)
            .collect();
        if !files.is_empty() {
            return files;
        }
    }
    let mut out = Vec::new();
    walk_files(cwd, cwd, &mut out);
    out.sort();
    out
}

/// Results of workbench work done off the UI thread: opening a session, the history page, the sessions on
/// disk, the command list, and undo.
pub(super) enum Bg {
    Opened {
        path: PathBuf,
        controller: Arc<Controller>,
        receiver: Receiver<Value>,
        history: Vec<Value>,
        said: String,
        seq: i64,
        /// Whether the controller was already alive in the background (and may be running a turn).
        reused: bool,
    },
    OpenFailed(PathBuf, String),
    History {
        path: PathBuf,
        records: Vec<Value>,
        said: String,
        seq: i64,
    },
    Sessions(Vec<SessionRow>),
    Commands(Vec<(String, String, bool)>),
    Files(Vec<String>),
    Undo(Result<Value, String>),
}

impl AppState {
    /// Runs workbench work on a background thread so the UI thread never blocks on git, disk or a PTY.
    pub(super) fn spawn_bg(&self, work: impl FnOnce() -> Bg + Send + 'static) {
        let sender = self.bg_tx.clone();
        std::thread::spawn(move || {
            let _ = sender.send(work());
        });
    }

    /// The Files, Changes and Terminal panels were removed with the desktop workspace section; what
    /// is left to reset when the folder changes is the list the composer's `@` mentions read.
    pub(super) fn reset_workbench(&mut self) {
        self.files.clear();
        self.files_query.clear();
    }

    pub(super) fn load_files(&mut self) {
        if self.files_loading {
            return;
        }
        self.files_loading = true;
        let cwd = self.cwd.clone();
        self.spawn_bg(move || Bg::Files(project_files(&cwd)));
    }

    /// Applies one finished background result; true when the page should repaint.
    pub(super) fn apply_bg(&mut self, item: Bg) -> bool {
        match item {
            Bg::Opened {
                path,
                controller,
                receiver,
                history,
                said,
                seq,
                reused,
            } => {
                if self.current.as_deref() != Some(path.as_path()) {
                    if reused && !controller.closed() && controller.busy() {
                        // A conversation taken from the background while the person left again: put it back
                        // instead of closing it while its turn still runs.
                        if let Some(old) = self.live.insert(
                            path,
                            LiveSession {
                                controller,
                                events: receiver,
                                busy: true,
                            },
                        ) {
                            old.controller.close();
                        }
                    } else {
                        // A session opened while the person was leaving it: stop its watcher at once so the
                        // controller (and the transcript it parsed) is not kept alive by the thread.
                        controller.close();
                    }
                    return false;
                }
                self.messages = history_messages(history);
                if !said.is_empty() {
                    self.close_streams();
                    self.assistant_open = true;
                    self.messages.push(ChatMessage {
                        role: Role::Assistant,
                        text: said,
                        at: 0.0,
                    });
                }
                if let Some(text) = self.background_drafts.remove(&path) {
                    let next = match self.restore_draft.take() {
                        Some(old) if !old.trim().is_empty() => format!("{text}\n{old}"),
                        _ => text,
                    };
                    self.restore_draft = Some(next);
                }
                self.events = Some(receiver);
                self.event_floor = seq;
                self.busy = controller.busy();
                self.controller = Some(controller);
                self.loading_history = false;
                self.open_session_path = None;
                self.sync_hub();
                self.request_meta();
                self.request_sessions();
                self.follow_bottom();
                true
            }
            Bg::OpenFailed(path, error) => {
                if self.current.as_deref() != Some(path.as_path()) {
                    return false;
                }
                self.loading_history = false;
                self.open_session_path = None;
                self.status = format!("Could not open session: {error}");
                self.messages.push(ChatMessage {
                    role: Role::System,
                    text: self.status.clone(),
                    at: 0.0,
                });
                true
            }
            Bg::History {
                path,
                records,
                said,
                seq,
            } => {
                if self.current.as_deref() != Some(path.as_path()) {
                    return false;
                }
                if seq > 0 && seq < self.event_floor {
                    // A page taken before events already applied here: keep the newer messages.
                    return false;
                }
                if seq > 0 {
                    self.event_floor = self.event_floor.max(seq);
                }
                let mut rebuilt = history_messages(records);
                if !said.is_empty() {
                    rebuilt.push(ChatMessage {
                        role: Role::Assistant,
                        text: said.clone(),
                        at: 0.0,
                    });
                }
                let was_loading = self.loading_history;
                if !was_loading && self.messages == rebuilt {
                    return false;
                }
                let was_at_bottom = self.chat_near_bottom();
                self.messages = rebuilt;
                if !said.is_empty() {
                    self.close_streams();
                    self.assistant_open = true;
                }
                self.md_cache.clear();
                self.loading_history = false;
                self.open_session_path = None;
                if !was_loading && was_at_bottom {
                    self.follow_bottom();
                }
                true
            }
            Bg::Commands(items) => {
                self.commands_fetching = false;
                let changed = self.commands != items;
                self.commands = items;
                changed
            }
            Bg::Sessions(mut rows) => {
                self.sessions_fetching = false;
                if let Some(current) = &self.current
                    && !rows.iter().any(|row| row.path == *current)
                {
                    rows.push(SessionRow {
                        path: current.clone(),
                        title: if self.session_title.trim().is_empty() {
                            "New conversation".to_string()
                        } else {
                            self.session_title.clone()
                        },
                        project: Some(self.cwd.clone()),
                        asked: crate::home::now(),
                        pinned: false,
                        archived: false,
                        busy: self.busy,
                        status: String::new(),
                        keep: true,
                    });
                }
                // A scan can miss the file lock a moment after a turn starts; the window's own live
                // controllers know their conversations are still working.
                if let Some(current) = &self.current
                    && self.busy
                    && let Some(row) = rows.iter_mut().find(|row| row.path == *current)
                {
                    row.busy = true;
                    row.status = "running".into();
                }
                for row in &mut rows {
                    if let Some(live) = self.live.get(&row.path)
                        && live.busy
                    {
                        row.busy = true;
                        row.status = "running".into();
                    }
                }
                let changed = self.sessions != rows;
                self.sessions = rows;
                self.settings.trash_loaded = false;
                changed
            }
            Bg::Files(files) => {
                self.files_loading = false;
                let mut dirs = std::collections::BTreeSet::new();
                for file in &files {
                    let mut at = 0usize;
                    while let Some(pos) = file[at..].find('/') {
                        at += pos + 1;
                        dirs.insert(format!("{}/", &file[..at]));
                    }
                }
                self.file_dirs = dirs.into_iter().collect();
                self.files_lower = files.iter().map(|file| file.to_ascii_lowercase()).collect();
                self.files = files;
                true
            }
            Bg::Undo(result) => {
                match result {
                    Ok(value) => {
                        let label = value["label"].as_str().unwrap_or_default();
                        let count = value["files"].as_array().map_or(0, Vec::len);
                        let summary = if count > 0 && !label.is_empty() {
                            format!(
                                "Restored {count} file(s) to before “{}”.",
                                truncate_title(label, 60)
                            )
                        } else if count > 0 {
                            format!("Restored {count} file(s).")
                        } else {
                            "No file changes to undo.".to_string()
                        };
                        self.status = summary.clone();
                        self.messages.push(ChatMessage {
                            role: Role::System,
                            text: summary,
                            at: 0.0,
                        });
                        self.request_meta();
                        self.load_files();
                    }
                    Err(error) => {
                        let text = error;
                        self.status = text.clone();
                        self.messages.push(ChatMessage {
                            role: Role::System,
                            text,
                            at: 0.0,
                        });
                    }
                }
                true
            }
        }
    }

    /// Activity: conversations that are running, failed or were interrupted, newest first.
    pub(super) fn render_activity(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.fluent_theme().clone();
        let colors = &theme.colors;
        let text_primary = colors.text_primary;
        let text_secondary = colors.text_secondary;
        let text_tertiary = colors.text_tertiary;
        let divider = colors.divider_stroke_default;
        let is_running = |row: &SessionRow| row.busy || row.status == "running";
        let is_failed = |row: &SessionRow| row.status == "error";
        let is_interrupted = |row: &SessionRow| {
            matches!(
                row.status.as_str(),
                "interrupted" | "stopped" | "stopped_usage_limit" | "stopped_refusal"
            )
        };
        let tab = self.activity_tab;
        let rows: Vec<SessionRow> = self
            .sessions
            .iter()
            .filter(|row| match tab {
                0 => is_running(row),
                1 => is_failed(row),
                2 => is_interrupted(row),
                3 => {
                    is_running(row)
                        || is_failed(row)
                        || is_interrupted(row)
                        || row.status.is_empty()
                }
                _ => true,
            })
            .cloned()
            .collect();
        let count = |pred: &dyn Fn(&SessionRow) -> bool| {
            self.sessions.iter().filter(|row| pred(row)).count()
        };
        let counts = [
            count(&is_running),
            count(&is_failed),
            count(&is_interrupted),
            self.sessions.len(),
        ];
        let tabs = [
            self.tr("Running", "运行中"),
            self.tr("Failed", "失败"),
            self.tr("Interrupted", "被中断"),
            self.tr("All", "全部"),
        ];
        let mut tab_row = div().flex().items_center().gap(px(6.0)).pt(px(8.0));
        for (index, label) in tabs.into_iter().enumerate() {
            let view = cx.entity().clone();
            let active = self.activity_tab == index;
            tab_row = tab_row.child(
                button(
                    ("activity-tab", index),
                    SharedString::from(format!("{label}  {}", counts[index])),
                )
                .style(if active {
                    ButtonStyle::Accent
                } else {
                    ButtonStyle::Subtle
                })
                .on_click(move |_, cx| {
                    view.update(cx, |app, cx| {
                        app.activity_tab = index;
                        cx.notify();
                    });
                }),
            );
        }
        let header = div()
            .flex()
            .flex_col()
            .gap(px(2.0))
            .child(
                fluent_text(self.tr("Activity", "活动"))
                    .style(TypeStyle::Title)
                    .size(24.0)
                    .color(text_primary),
            )
            .child(
                fluent_text(self.tr(
                    "Running, failed and interrupted conversations.",
                    "正在运行、失败或被中断的会话。",
                ))
                .size(13.0)
                .secondary(),
            );
        let mut list = div().flex().flex_col().gap(px(8.0)).pt(px(12.0));
        if rows.is_empty() {
            list = list.child(
                div()
                    .w_full()
                    .p(px(14.0))
                    .rounded(px(8.0))
                    .bg(colors.ctrl_fill_secondary)
                    .child(
                        fluent_text(self.tr(
                            "Nothing is running or failed right now.",
                            "当前没有正在运行或失败的会话。",
                        ))
                        .size(13.0)
                        .secondary(),
                    ),
            );
        }
        for row in rows.into_iter().take(100) {
            let view = cx.entity().clone();
            let path = row.path.clone();
            let project = row.project.clone();
            let (label, color) = if row.busy || row.status == "running" {
                (
                    self.tr("Running", "运行中").to_string(),
                    colors.info_success.icon_fg,
                )
            } else if row.status == "error" {
                (
                    self.tr("Failed", "失败").to_string(),
                    colors.info_error.icon_fg,
                )
            } else if row.status.is_empty() {
                (self.tr("Recent", "最近").to_string(), text_tertiary)
            } else {
                (row.status.replace('_', " "), colors.info_warning.icon_fg)
            };
            let project_name = project
                .as_ref()
                .and_then(|p| p.file_name())
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| self.tr("No project", "无项目").to_string());
            list = list.child(
                div()
                    .id(gpui::ElementId::Name(
                        format!("activity-{}", row.path.display()).into(),
                    ))
                    .w_full()
                    .flex()
                    .items_center()
                    .gap(px(12.0))
                    .px(px(14.0))
                    .py(px(10.0))
                    .rounded(px(8.0))
                    .bg(colors.ctrl_fill_secondary)
                    .border_1()
                    .border_color(divider)
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .flex_1()
                            .min_w(px(0.0))
                            .child(
                                fluent_text(truncate_title(&row.title, 70))
                                    .size(14.0)
                                    .color(text_primary),
                            )
                            .child(
                                fluent_text(format!(
                                    "{}  ·  {}",
                                    project_name,
                                    relative_time(row.asked)
                                ))
                                .size(12.0)
                                .color(text_secondary),
                            ),
                    )
                    .child(fluent_text(label).size(12.0).color(color))
                    .on_click(move |_, _, cx| {
                        view.update(cx, |app, cx| {
                            app.view = View::Chat;
                            app.open_session_in(&path, project.as_deref());
                            cx.notify();
                        });
                    }),
            );
        }
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .w_full()
            .p(px(28.0))
            .child(header)
            .child(tab_row)
            .child(scroll_viewer("handfree-activity").flex_1().child(list))
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_files_falls_back_to_a_walk_and_skips_build_folders() {
        let dir = std::env::temp_dir().join(format!("handfree-gui-files-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::create_dir_all(dir.join("target")).unwrap();
        std::fs::write(dir.join("a.txt"), "a").unwrap();
        std::fs::write(dir.join("src/b.rs"), "b").unwrap();
        std::fs::write(dir.join("target/c.rs"), "c").unwrap();
        let files = project_files(&dir);
        assert!(files.contains(&"a.txt".to_string()), "{files:?}");
        assert!(files.contains(&"src/b.rs".to_string()), "{files:?}");
        assert!(
            !files.iter().any(|name| name.starts_with("target/")),
            "{files:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
