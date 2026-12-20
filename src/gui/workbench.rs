//! Desktop workbench panels: project files with a read-only preview, the last turn's checkpoint changes with
//! undo, and a basic PTY terminal. They drive the same session/controller APIs as the browser workbench.
use super::*;
use crate::terminals::Terminal;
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

fn read_text_file(path: &Path) -> Result<String, String> {
    let meta = std::fs::metadata(path).map_err(|e| e.to_string())?;
    if meta.len() > 512 * 1024 {
        return Err(format!(
            "File is too large to preview ({} bytes).",
            meta.len()
        ));
    }
    let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
    if bytes.contains(&0) {
        return Err("Binary file — preview is not available.".into());
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn clean_terminal_output(raw: &str) -> String {
    let stripped = crate::tui::ansi::strip_sequences(raw);
    let stripped = stripped.replace("\r\n", "\n");
    let mut out = String::with_capacity(stripped.len());
    let mut line = String::new();
    for ch in stripped.chars() {
        match ch {
            '\n' => {
                out.push_str(&line);
                out.push('\n');
                line.clear();
            }
            '\r' => line.clear(),
            '\t' => line.push_str("    "),
            c if c.is_control() => {}
            c => line.push(c),
        }
    }
    out.push_str(&line);
    out
}

/// Results of workbench work done off the UI thread: `git ls-files`, checkpoint diffs, undo, PTY startup.
pub(super) enum Bg {
    Opened {
        path: PathBuf,
        controller: Arc<Controller>,
        receiver: Receiver<Value>,
        history: Vec<Value>,
    },
    OpenFailed(PathBuf, String),
    History {
        path: PathBuf,
        records: Vec<Value>,
    },
    Sessions(Vec<SessionRow>),
    Commands(Vec<(String, String, bool)>),
    Files(Vec<String>),
    Preview {
        name: String,
        result: Result<String, String>,
    },
    Changes(Result<Value, String>),
    Undo(Result<Value, String>),
    Terminal(Result<Arc<Terminal>, String>),
    TerminalWritten(Result<(), String>),
}

impl AppState {
    /// Runs workbench work on a background thread so the UI thread never blocks on git, disk or a PTY.
    pub(super) fn spawn_bg(&self, work: impl FnOnce() -> Bg + Send + 'static) {
        let sender = self.bg_tx.clone();
        std::thread::spawn(move || {
            let _ = sender.send(work());
        });
    }

    pub(super) fn reset_workbench(&mut self) {
        if let Some(terminal) = self.terminal.take() {
            terminal.close();
        }
        self.files.clear();
        self.files_query.clear();
        self.selected_file = None;
        self.file_preview.clear();
        self.file_preview_name.clear();
        self.changes_files.clear();
        self.changes_patch.clear();
        self.changes_label.clear();
        self.changes_off = None;
        self.changes_error.clear();
        self.terminal_output.clear();
        self.terminal_cursor = 0;
        self.terminal_exit = None;
        self.terminal_starting = false;
    }

    pub(super) fn load_files(&mut self) {
        if self.files_loading {
            return;
        }
        self.files_loading = true;
        let cwd = self.cwd.clone();
        self.spawn_bg(move || Bg::Files(project_files(&cwd)));
    }

    pub(super) fn open_file(&mut self, name: &str) {
        let path = self.cwd.join(name);
        self.selected_file = Some(name.to_string());
        self.file_preview_name = name.to_string();
        self.file_preview = "Loading…".into();
        let name = name.to_string();
        self.spawn_bg(move || Bg::Preview {
            name: name.clone(),
            result: read_text_file(&path),
        });
    }

    pub(super) fn load_changes(&mut self) {
        let Some(controller) = self.controller.clone() else {
            self.changes_files.clear();
            self.changes_patch.clear();
            self.changes_error = "No session is open.".into();
            return;
        };
        self.spawn_bg(move || {
            Bg::Changes(
                controller
                    .changes(None, None)
                    .map_err(|error| error.to_string()),
            )
        });
    }

    pub(super) fn ensure_terminal(&mut self) {
        if self.terminal.is_some() || self.terminal_starting {
            return;
        }
        self.terminal_starting = true;
        let cwd = self.cwd.clone();
        self.spawn_bg(move || match Terminal::open(&cwd, "gui") {
            Ok(terminal) => {
                terminal.resize(30, 100);
                Bg::Terminal(Ok(Arc::new(terminal)))
            }
            Err(error) => Bg::Terminal(Err(error)),
        });
    }

    /// Applies one finished background result; true when the page should repaint.
    pub(super) fn apply_bg(&mut self, item: Bg) -> bool {
        match item {
            Bg::Opened {
                path,
                controller,
                receiver,
                history,
            } => {
                if self.current.as_deref() != Some(path.as_path()) {
                    // A session opened while the person was leaving it: stop its watcher at once so the
                    // controller (and the transcript it parsed) is not kept alive by the thread.
                    controller.close();
                    return false;
                }
                self.messages = history_messages(history);
                self.events = Some(receiver);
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
            Bg::History { path, records } => {
                if self.current.as_deref() != Some(path.as_path()) {
                    return false;
                }
                let rebuilt = history_messages(records);
                let was_loading = self.loading_history;
                if !was_loading && self.messages == rebuilt {
                    return false;
                }
                let was_at_bottom = self.chat_near_bottom();
                self.messages = rebuilt;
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
                    });
                }
                let changed = self.sessions != rows;
                self.sessions = rows;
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
                if self
                    .selected_file
                    .as_ref()
                    .is_some_and(|name| !self.files.contains(name))
                {
                    self.selected_file = None;
                    self.file_preview.clear();
                    self.file_preview_name.clear();
                }
                true
            }
            Bg::Preview { name, result } => {
                if self.selected_file.as_deref() != Some(name.as_str()) {
                    return false;
                }
                self.file_preview = match result {
                    Ok(text) => text,
                    Err(error) => format!("Cannot preview {name}: {error}"),
                };
                true
            }
            Bg::Changes(result) => {
                match result {
                    Ok(value) => {
                        self.changes_error.clear();
                        self.changes_off = value["off"].as_str().map(str::to_string);
                        self.changes_label =
                            value["label"].as_str().unwrap_or_default().to_string();
                        self.changes_patch =
                            value["patch"].as_str().unwrap_or_default().to_string();
                        self.changes_files = value["files"]
                            .as_array()
                            .map(|items| {
                                items
                                    .iter()
                                    .map(|item| {
                                        if let Some(path) = item["path"].as_str() {
                                            let status = item["status"].as_str().unwrap_or("M");
                                            format!("{status}  {path}")
                                        } else {
                                            item.as_str().unwrap_or_default().to_string()
                                        }
                                    })
                                    .filter(|line| !line.is_empty())
                                    .collect()
                            })
                            .unwrap_or_default();
                    }
                    Err(error) => {
                        self.changes_files.clear();
                        self.changes_patch.clear();
                        self.changes_error = error;
                    }
                }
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
                        self.load_changes();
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
            Bg::Terminal(result) => {
                self.terminal_starting = false;
                match result {
                    Ok(terminal) => {
                        self.terminal = Some(terminal);
                        self.terminal_output.clear();
                        self.terminal_cursor = 0;
                        self.terminal_exit = None;
                        self.poll_terminal();
                    }
                    Err(error) => self.status = format!("Terminal: {error}"),
                }
                true
            }
            Bg::TerminalWritten(result) => {
                match result {
                    Ok(()) => {
                        self.poll_terminal();
                    }
                    Err(error) => self.status = format!("Terminal: {error}"),
                }
                true
            }
        }
    }

    /// Drains new PTY output into `terminal_output`; true when it changed.
    pub(super) fn poll_terminal(&mut self) -> bool {
        let Some(terminal) = self.terminal.clone() else {
            return false;
        };
        let data = terminal.read(self.terminal_cursor);
        let mut changed = false;
        if data["reset"].as_bool() == Some(true) {
            self.terminal_output.clear();
            changed = true;
        }
        let output = data["output"].as_str().unwrap_or_default();
        if !output.is_empty() {
            let cleaned = clean_terminal_output(output);
            if !cleaned.is_empty() {
                self.terminal_output.push_str(&cleaned);
                let count = self.terminal_output.chars().count();
                if count > 200_000 {
                    let skip = count - 200_000;
                    self.terminal_output = self.terminal_output.chars().skip(skip).collect();
                }
                changed = true;
            }
        }
        self.terminal_cursor = data["cursor"].as_u64().unwrap_or(0) as usize;
        self.terminal_exit = data["exit"].as_i64().map(|code| code as i32);
        if changed {
            self.terminal_scroll.scroll_to_bottom();
        }
        changed
    }

    pub(super) fn terminal_send(&mut self, command: &str) {
        if self.terminal.is_none() {
            self.ensure_terminal();
        }
        let Some(terminal) = self.terminal.clone() else {
            return;
        };
        let input = format!("{}\r", command.trim_end_matches(['\r', '\n']));
        self.spawn_bg(move || Bg::TerminalWritten(terminal.write(&input)));
    }

    pub(super) fn close_terminal(&mut self) {
        if let Some(terminal) = self.terminal.take() {
            terminal.close();
        }
        self.terminal_exit = Some(0);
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

    fn workbench_header(
        &self,
        title: SharedString,
        subtitle: String,
        colors: &FluentThemeColors,
        actions: impl IntoElement,
    ) -> AnyElement {
        div()
            .w_full()
            .flex()
            .items_start()
            .justify_between()
            .gap(px(16.0))
            .px(px(32.0))
            .pt(px(26.0))
            .pb(px(14.0))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .min_w(px(0.0))
                    .flex_1()
                    .child(
                        fluent_text(title)
                            .style(TypeStyle::Title)
                            .size(26.0)
                            .color(colors.text_primary),
                    )
                    .child(fluent_text(subtitle).size(13.0).secondary()),
            )
            .child(div().flex().items_center().gap(px(8.0)).child(actions))
            .into_any_element()
    }

    fn empty_state(
        &self,
        icon: &'static str,
        text: String,
        colors: &FluentThemeColors,
    ) -> AnyElement {
        card()
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(8.0))
                    .py(px(26.0))
                    .child(font_icon(icon).size(26.0).color(colors.text_tertiary))
                    .child(fluent_text(text).size(13.0).color(colors.text_secondary)),
            )
            .into_any_element()
    }

    pub(super) fn render_files(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.fluent_theme().clone();
        let colors = &theme.colors;
        let text_primary = colors.text_primary;
        let text_secondary = colors.text_secondary;
        let divider = colors.divider_stroke_default;
        let query = self.files_query.trim().to_lowercase();
        let mut list = div().flex().flex_col().gap(px(2.0)).p(px(8.0));
        let mut shown = 0usize;
        for (index, name) in self.files.iter().enumerate() {
            if !query.is_empty() && !name.to_lowercase().contains(&query) {
                continue;
            }
            if shown >= 1500 {
                break;
            }
            shown += 1;
            let view = cx.entity().clone();
            let path = name.clone();
            let selected = self.selected_file.as_deref() == Some(name.as_str());
            let is_dir = name.ends_with('/');
            let mut row = div()
                .id(("handfree-file", index))
                .w_full()
                .flex()
                .items_center()
                .gap(px(8.0))
                .px(px(10.0))
                .py(px(5.0))
                .rounded(px(6.0))
                .child(
                    font_icon(if is_dir { "Folder" } else { "OpenFile" })
                        .size(13.0)
                        .color(colors.text_tertiary),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .overflow_hidden()
                        .text_size(px(13.0))
                        .text_color(if selected {
                            text_primary
                        } else {
                            text_secondary
                        })
                        .child(SharedString::from(name.clone())),
                );
            if selected {
                row = row.bg(colors.subtle_fill_secondary);
            }
            row = row.on_click(move |_, _, cx| {
                view.update(cx, |app, cx| {
                    if !is_dir {
                        app.open_file(&path);
                    }
                    cx.notify();
                });
            });
            list = list.child(row);
        }
        let refresh_view = cx.entity().clone();
        let refresh = button("handfree-files-refresh", self.tr("Refresh", "刷新"))
            .subtle()
            .on_click(move |_, cx| {
                refresh_view.update(cx, |app, cx| {
                    app.load_files();
                    cx.notify();
                });
            });
        let search = text_box("handfree-files-search", self.files_search.clone())
            .placeholder(self.tr("Filter files", "筛选文件"))
            .full_width();
        let header = self.workbench_header(
            self.tr("Files", "文件"),
            format!(
                "{} {} · {}",
                self.files.len(),
                self.tr("files", "个文件"),
                self.cwd.display()
            ),
            colors,
            refresh,
        );
        let left = div()
            .w(px(320.0))
            .h_full()
            .flex_shrink_0()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .p(px(8.0))
            .border_r_1()
            .border_color(divider)
            .child(search)
            .child(if self.files_loading && self.files.is_empty() {
                div()
                    .p(px(12.0))
                    .child(
                        fluent_text(self.tr("Reading project files…", "正在读取项目文件…"))
                            .size(12.0)
                            .secondary(),
                    )
                    .into_any_element()
            } else if shown == 0 {
                div()
                    .p(px(12.0))
                    .child(
                        fluent_text(self.tr("No matching files", "没有匹配的文件"))
                            .size(12.0)
                            .secondary(),
                    )
                    .into_any_element()
            } else {
                scroll_viewer("handfree-files-list")
                    .flex_1()
                    .child(list)
                    .into_any_element()
            });
        let preview_title = if self.file_preview_name.is_empty() {
            self.tr("Select a file to preview", "选择一个文件以预览")
                .to_string()
        } else {
            self.file_preview_name.clone()
        };
        let preview = div()
            .flex_1()
            .min_w(px(0.0))
            .h_full()
            .flex()
            .flex_col()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .px(px(16.0))
                    .py(px(10.0))
                    .border_b_1()
                    .border_color(divider)
                    .child(font_icon("OpenFile").size(14.0).color(colors.text_tertiary))
                    .child(
                        fluent_text(preview_title)
                            .style(TypeStyle::BodyStrong)
                            .size(13.0)
                            .color(text_primary),
                    ),
            )
            .child(if self.file_preview.is_empty() {
                div()
                    .flex_1()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        fluent_text(self.tr(
                            "Choose a file on the left to read it here.",
                            "在左侧选择文件后在此查看内容。",
                        ))
                        .size(13.0)
                        .secondary(),
                    )
                    .into_any_element()
            } else {
                scroll_viewer("handfree-file-preview")
                    .flex_1()
                    .child(
                        div()
                            .w_full()
                            .p(px(16.0))
                            .font_family("Consolas")
                            .text_size(px(12.0))
                            .text_color(text_primary)
                            .whitespace_normal()
                            .child(SharedString::from(self.file_preview.clone())),
                    )
                    .into_any_element()
            });
        div()
            .flex()
            .flex_col()
            .size_full()
            .min_h(px(0.0))
            .child(header)
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_h(px(0.0))
                    .overflow_hidden()
                    .child(left)
                    .child(preview),
            )
            .into_any_element()
    }

    /// One line of a unified diff, tinted by its kind: additions green, deletions red, hunks accent, files bold.
    fn diff_line(&self, line: &str, colors: &FluentThemeColors) -> AnyElement {
        let (fg, bg) =
            if line.starts_with("+++") || line.starts_with("---") || line.starts_with("diff ") {
                (colors.text_secondary, gpui::transparent_black())
            } else if line.starts_with("@@") {
                (colors.accent_default, colors.ctrl_fill_secondary)
            } else if line.starts_with('+') {
                (
                    colors.info_success.icon_fg,
                    colors.info_success.bg.opacity(0.28),
                )
            } else if line.starts_with('-') {
                (
                    colors.info_error.icon_fg,
                    colors.info_error.bg.opacity(0.28),
                )
            } else {
                (colors.text_primary, gpui::transparent_black())
            };
        div()
            .w_full()
            .px(px(8.0))
            .rounded(px(3.0))
            .bg(bg)
            .font_family("Consolas")
            .text_size(px(12.0))
            .text_color(fg)
            .whitespace_normal()
            .child(SharedString::from(line.to_string()))
            .into_any_element()
    }

    pub(super) fn render_changes(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.fluent_theme().clone();
        let colors = &theme.colors;
        let text_secondary = colors.text_secondary;
        let divider = colors.divider_stroke_default;
        let refresh_view = cx.entity().clone();
        let refresh = button("handfree-changes-refresh", self.tr("Refresh", "刷新"))
            .subtle()
            .on_click(move |_, cx| {
                refresh_view.update(cx, |app, cx| {
                    app.load_changes();
                    cx.notify();
                });
            });
        let undo_view = cx.entity().clone();
        let undo = button(
            "handfree-changes-undo",
            self.tr("Undo file changes", "撤销文件改动"),
        )
        .accent()
        .on_click(move |_, cx| {
            undo_view.update(cx, |app, cx| {
                app.undo_files();
                cx.notify();
            });
        });
        let header = self.workbench_header(
            self.tr("Changes", "改动"),
            if self.changes_label.is_empty() {
                self.tr(
                    "The last turn's checkpoint and the files it touched.",
                    "上一轮的检查点及它改动的文件。",
                )
                .to_string()
            } else {
                format!(
                    "{}: {}",
                    self.tr("Checkpoint", "检查点"),
                    self.changes_label
                )
            },
            colors,
            div().child(refresh).child(undo),
        );
        let notice = if let Some(off) = &self.changes_off {
            Some(off.clone())
        } else if !self.changes_error.is_empty() {
            Some(self.changes_error.clone())
        } else if self.changes_files.is_empty() && self.changes_patch.is_empty() {
            Some(
                self.tr(
                    "No checkpoint for this session yet. Send a message to create one.",
                    "此会话还没有检查点，发送一条消息即可创建。",
                )
                .to_string(),
            )
        } else {
            None
        };
        let body = if let Some(notice) = notice {
            div()
                .flex_1()
                .min_h(px(0.0))
                .p(px(32.0))
                .child(self.empty_state("Edit", notice, colors))
                .into_any_element()
        } else {
            let mut list = div().flex().flex_col().gap(px(2.0)).p(px(8.0));
            for (index, name) in self.changes_files.iter().enumerate() {
                let (status, path) = name.split_once("  ").unwrap_or(("M", name.as_str()));
                let status_color = match status {
                    "A" => colors.info_success.icon_fg,
                    "D" => colors.info_error.icon_fg,
                    _ => colors.info_warning.icon_fg,
                };
                list = list.child(
                    div()
                        .id(("handfree-change", index))
                        .w_full()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .px(px(10.0))
                        .py(px(5.0))
                        .rounded(px(6.0))
                        .child(
                            div()
                                .w(px(18.0))
                                .flex_shrink_0()
                                .text_size(px(12.0))
                                .font_family("Consolas")
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(status_color)
                                .child(SharedString::from(status.to_string())),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.0))
                                .overflow_hidden()
                                .font_family("Consolas")
                                .text_size(px(12.0))
                                .text_color(text_secondary)
                                .child(SharedString::from(path.to_string())),
                        ),
                );
            }
            let left = div()
                .w(px(300.0))
                .h_full()
                .flex_shrink_0()
                .flex()
                .flex_col()
                .border_r_1()
                .border_color(divider)
                .child(
                    div()
                        .px(px(14.0))
                        .py(px(8.0))
                        .text_size(px(12.0))
                        .text_color(colors.text_tertiary)
                        .child(format!(
                            "{} {}",
                            self.changes_files.len(),
                            self.tr("file(s) changed", "个文件有改动")
                        )),
                )
                .child(scroll_viewer("handfree-changes-list").flex_1().child(list));
            let mut lines = div().flex().flex_col().gap(px(1.0)).p(px(12.0));
            for line in self.changes_patch.lines() {
                lines = lines.child(self.diff_line(line, colors));
            }
            let patch = div()
                .flex_1()
                .min_w(px(0.0))
                .h_full()
                .flex()
                .flex_col()
                .child(
                    div()
                        .px(px(14.0))
                        .py(px(8.0))
                        .text_size(px(12.0))
                        .text_color(colors.text_tertiary)
                        .child(self.tr("Patch", "补丁")),
                )
                .child(
                    scroll_viewer("handfree-changes-patch")
                        .flex_1()
                        .child(lines),
                );
            div()
                .flex()
                .flex_1()
                .min_h(px(0.0))
                .overflow_hidden()
                .child(left)
                .child(patch)
                .into_any_element()
        };
        div()
            .flex()
            .flex_col()
            .size_full()
            .min_h(px(0.0))
            .child(header)
            .child(body)
            .into_any_element()
    }

    pub(super) fn render_terminal(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.fluent_theme().clone();
        let colors = &theme.colors;
        let text_primary = colors.text_primary;
        let text_secondary = colors.text_secondary;
        let divider = colors.divider_stroke_default;
        let card_bg = if theme.surface_transparent {
            colors.solid_background.opacity(0.86)
        } else {
            colors.solid_background
        };
        let status = match (self.terminal.as_ref(), self.terminal_exit) {
            (Some(_), Some(code)) => format!("{} ({code})", self.tr("exited", "已退出")),
            (Some(_), None) => self.tr("running", "运行中").to_string(),
            (None, _) => self.tr("not started", "未启动").to_string(),
        };
        let restart_view = cx.entity().clone();
        let restart = button("handfree-term-restart", self.tr("Restart", "重启"))
            .subtle()
            .on_click(move |_, cx| {
                restart_view.update(cx, |app, cx| {
                    app.close_terminal();
                    app.ensure_terminal();
                    cx.notify();
                });
            });
        let close_view = cx.entity().clone();
        let close = button("handfree-term-close", self.tr("Close", "关闭"))
            .subtle()
            .on_click(move |_, cx| {
                close_view.update(cx, |app, cx| {
                    app.close_terminal();
                    cx.notify();
                });
            });
        let header = self.workbench_header(
            self.tr("Terminal", "终端"),
            format!(
                "{} · {} · {}",
                status,
                self.cwd.display(),
                self.tr(
                    "basic PTY shell (not a full screen emulator)",
                    "基础 PTY shell（非完整终端模拟器）"
                )
            ),
            colors,
            div().child(restart).child(close),
        );
        let mut output_body = div()
            .w_full()
            .p(px(14.0))
            .font_family("Consolas")
            .text_size(px(12.5))
            .text_color(text_primary)
            .whitespace_normal();
        if self.terminal_output.is_empty() {
            output_body = output_body.child(
                fluent_text(if self.terminal.is_some() {
                    self.tr(
                        "Terminal is ready. Type a command below.",
                        "终端已就绪，在下方输入命令。",
                    )
                } else {
                    self.tr("Starting the shell…", "正在启动 shell…")
                })
                .size(12.0)
                .color(text_secondary),
            );
        } else {
            output_body = output_body.child(SharedString::from(self.terminal_output.clone()));
        }
        let output = div()
            .flex_1()
            .min_h(px(0.0))
            .w_full()
            .rounded(px(10.0))
            .border_1()
            .border_color(divider)
            .bg(card_bg)
            .overflow_hidden()
            .child(
                scroll_viewer("handfree-terminal")
                    .flex_1()
                    .scroll_handle(self.terminal_scroll.clone())
                    .child(output_body),
            );
        let send_view = cx.entity().clone();
        let send_input = self.terminal_input.clone();
        let command_box = text_box("handfree-terminal-input", self.terminal_input.clone())
            .placeholder(self.tr(
                "Command; Enter runs it in the PTY",
                "输入命令，回车在 PTY 中执行",
            ))
            .full_width()
            .on_submit(move |text, _, cx| {
                send_view.update(cx, |app, cx| {
                    app.terminal_send(&text);
                    send_input.update(cx, |input, cx| input.clear(cx));
                    cx.notify();
                });
            });
        let run_view = cx.entity().clone();
        let run_input = self.terminal_input.clone();
        let run = button("handfree-terminal-run", self.tr("Run", "运行"))
            .accent()
            .on_click(move |_, cx| {
                let text = run_input.read(cx).text().to_string();
                run_view.update(cx, |app, cx| {
                    app.terminal_send(&text);
                    run_input.update(cx, |input, cx| input.clear(cx));
                    cx.notify();
                });
            });
        let row = div()
            .w_full()
            .flex()
            .items_end()
            .gap(px(8.0))
            .pt(px(4.0))
            .child(div().flex_1().min_w(px(0.0)).child(command_box))
            .child(run);
        div()
            .flex()
            .flex_col()
            .size_full()
            .min_h(px(0.0))
            .child(header)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h(px(0.0))
                    .gap(px(8.0))
                    .px(px(32.0))
                    .pb(px(22.0))
                    .child(output)
                    .child(row),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_output_loses_controls_and_carriage_return_rewrites() {
        let raw = "\u{1b}[31mred\u{1b}[0m\r\nnext\rover\t.";
        assert_eq!(clean_terminal_output(raw), "red\nover    .");
    }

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
