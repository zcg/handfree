//! `handfree-gui`: the optional desktop window, built from the same `control::Controller` and session files as
//! the terminal and browser interfaces.
//!
//! This is the first (chat) milestone: Fluent theme + title bar + navigation sidebar of sessions, the live
//! conversation log (streamed from `Controller::listen()`), and a composer box. It is compiled only with
//! `--features gui`; the default single binary does not link GPUI or the component library.
mod md;
mod workbench;

use crate::control::Controller;
use crate::session;
use fluent_gpui_components::{
    ActiveFluentTheme, Backdrop, ButtonStyle, DialogButton, DialogResult, FluentTheme,
    FluentThemeColors, NavItem, NavPaneMode, NavigationView, TextInputEvent, TextInputState,
    ThemeMode, TypeStyle, UI_FONT_FAMILY, auto_suggest_box, button, card, checkbox, combo_box,
    content_dialog, fluent_text, font_icon, icon_button, navigation_view, progress_bar, rgb_bytes,
    scroll_viewer, text_box, theme_ripple_overlay, title_bar,
};
use gpui::{
    AnyElement, App, AppContext, Bounds, Context, Entity, Focusable, Hsla, InteractiveElement,
    IntoElement, ParentElement, Render, ScrollHandle, SharedString, StatefulInteractiveElement,
    Styled, Subscription, TitlebarOptions, Window, WindowBounds, WindowOptions, div, px, size,
};
use serde_json::{Map, Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;

#[derive(Clone, Copy, PartialEq, Eq)]
enum View {
    Chat,
    Files,
    Changes,
    Terminal,
    Settings,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Role {
    User,
    Assistant,
    Thought,
    Tool,
    System,
}

#[derive(Clone)]
struct ChatMessage {
    role: Role,
    text: String,
}

#[derive(Clone)]
struct SessionEntry {
    path: PathBuf,
    title: String,
}

pub struct AppState {
    cwd: PathBuf,
    sessions: Vec<SessionEntry>,
    current: Option<PathBuf>,
    controller: Option<Arc<Controller>>,
    events: Option<Receiver<Value>>,
    messages: Vec<ChatMessage>,
    composer: Entity<TextInputState>,
    search: Entity<TextInputState>,
    search_text: String,
    visible_sessions: Vec<SessionEntry>,
    view: View,
    files: Vec<String>,
    files_query: String,
    files_search: Entity<TextInputState>,
    selected_file: Option<String>,
    file_preview: String,
    file_preview_name: String,
    changes_files: Vec<String>,
    changes_patch: String,
    changes_label: String,
    changes_off: Option<String>,
    changes_error: String,
    terminal: Option<Arc<crate::terminals::Terminal>>,
    terminal_output: String,
    terminal_cursor: usize,
    terminal_exit: Option<i32>,
    terminal_starting: bool,
    terminal_input: Entity<TextInputState>,
    expanded: std::collections::HashSet<usize>,
    theme_open: bool,
    backdrop_open: bool,
    provider: String,
    _subscriptions: Vec<Subscription>,
    busy: bool,
    status: String,
    model: String,
    model_options: Vec<String>,
    model_open: bool,
    model_fetching: bool,
    model_tx: Sender<(Vec<String>, Option<String>)>,
    model_rx: Receiver<(Vec<String>, Option<String>)>,
    meta_fetching: bool,
    meta_tx: Sender<Value>,
    meta_rx: Receiver<Value>,
    bg_tx: Sender<workbench::Bg>,
    bg_rx: Receiver<workbench::Bg>,
    effort: String,
    effort_options: Vec<String>,
    effort_open: bool,
    pending_images: Vec<(String, Vec<u8>)>,
    folder_input: Entity<TextInputState>,
    rename_input: Entity<TextInputState>,
    delete_confirm: bool,
    context: String,
    session_title: String,
    assistant_open: bool,
    thought_open: bool,
    tool_open: bool,
    chat_scroll: ScrollHandle,
    terminal_scroll: ScrollHandle,
}

impl AppState {
    fn new(cx: &mut Context<Self>) -> Self {
        let cwd = std::env::current_dir().unwrap_or_default();
        let composer = cx.new(|cx| TextInputState::new("", cx));
        let search = cx.new(|cx| TextInputState::new("", cx));
        let folder_input = cx.new(|cx| TextInputState::new(cwd.display().to_string(), cx));
        let rename_input = cx.new(|cx| TextInputState::new("", cx));
        let files_search = cx.new(|cx| TextInputState::new("", cx));
        let terminal_input = cx.new(|cx| TextInputState::new("", cx));
        let (model_tx, model_rx) = channel();
        let (meta_tx, meta_rx) = channel();
        let (bg_tx, bg_rx) = channel();
        let search_subscription = cx.subscribe(&search, |this, _, event: &TextInputEvent, cx| {
            match event {
                TextInputEvent::Changed(value) | TextInputEvent::Submit(value) => {
                    this.search_text = value.clone();
                }
            }
            cx.notify();
        });
        let composer_subscription =
            cx.subscribe(&composer, |_, _, _event: &TextInputEvent, cx| cx.notify());
        let folder_subscription = cx
            .subscribe(&folder_input, |_, _, _event: &TextInputEvent, cx| {
                cx.notify()
            });
        let rename_subscription = cx
            .subscribe(&rename_input, |_, _, _event: &TextInputEvent, cx| {
                cx.notify()
            });
        let files_search_subscription =
            cx.subscribe(&files_search, |this, _, event: &TextInputEvent, cx| {
                let (TextInputEvent::Changed(value) | TextInputEvent::Submit(value)) = event;
                this.files_query = value.clone();
                cx.notify();
            });
        let terminal_subscription = cx
            .subscribe(&terminal_input, |_, _, _event: &TextInputEvent, cx| {
                cx.notify()
            });
        let mut app = Self {
            cwd: cwd.clone(),
            sessions: Vec::new(),
            visible_sessions: Vec::new(),
            current: None,
            controller: None,
            events: None,
            messages: Vec::new(),
            composer,
            search,
            search_text: String::new(),
            view: View::Chat,
            files: Vec::new(),
            files_query: String::new(),
            files_search,
            selected_file: None,
            file_preview: String::new(),
            file_preview_name: String::new(),
            changes_files: Vec::new(),
            changes_patch: String::new(),
            changes_label: String::new(),
            changes_off: None,
            changes_error: String::new(),
            terminal: None,
            terminal_output: String::new(),
            terminal_cursor: 0,
            terminal_exit: None,
            terminal_starting: false,
            terminal_input,
            expanded: std::collections::HashSet::new(),
            theme_open: false,
            backdrop_open: false,
            provider: String::new(),
            _subscriptions: vec![
                search_subscription,
                composer_subscription,
                folder_subscription,
                rename_subscription,
                files_search_subscription,
                terminal_subscription,
            ],
            busy: false,
            status: String::new(),
            model: String::new(),
            model_options: Vec::new(),
            model_open: false,
            model_fetching: false,
            model_tx,
            model_rx,
            meta_fetching: false,
            meta_tx,
            meta_rx,
            bg_tx,
            bg_rx,
            effort: String::new(),
            effort_options: Vec::new(),
            effort_open: false,
            pending_images: Vec::new(),
            folder_input,
            rename_input,
            delete_confirm: false,
            context: String::new(),
            session_title: "handfree".into(),
            assistant_open: false,
            thought_open: false,
            tool_open: false,
            chat_scroll: ScrollHandle::new(),
            terminal_scroll: ScrollHandle::new(),
        };
        app.refresh_sessions();
        if let Some(path) = app.sessions.first().map(|entry| entry.path.clone()) {
            app.open_session(&path);
        } else {
            app.new_session();
        }
        // Poll the controller's event stream on the foreground executor; `pump` only wakes GPUI when something
        // arrived, so an idle window costs one timer tick every 60ms.
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(60))
                    .await;
                if this
                    .update(cx, |app, cx| {
                        if app.pump() {
                            cx.notify();
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
        app
    }

    fn trusted(&self) -> bool {
        crate::settings::trust(&self.cwd) == Some(true)
    }

    fn refresh_sessions(&mut self) -> Vec<SessionEntry> {
        let mut entries: Vec<SessionEntry> = Vec::new();
        if let Some(current) = &self.current
            && let Some(info) = session::info(current)
        {
            entries.push(SessionEntry {
                path: current.clone(),
                title: self.title_of(&info),
            });
        }
        for info in session::for_cwd(&self.cwd, false) {
            if entries.iter().any(|e| e.path == info.path) {
                continue;
            }
            entries.push(SessionEntry {
                path: info.path.clone(),
                title: self.title_of(&info),
            });
        }
        self.sessions = entries.clone();
        self.visible_sessions = entries.clone();
        entries
    }

    fn title_of(&self, info: &session::SessionInfo) -> String {
        if !info.title.trim().is_empty() {
            info.title.clone()
        } else {
            info.id.clone()
        }
    }

    fn new_session(&mut self) {
        if let Some(controller) = &self.controller
            && controller.busy()
        {
            controller.interrupt();
        }
        match session::create(&self.cwd, true, &Map::new(), self.trusted()) {
            Ok(path) => {
                self.current = Some(path.clone());
                self.expanded.clear();
                self.open_session(&path);
            }
            Err(error) => {
                self.status = format!("Could not start a session: {error}");
                self.messages.push(ChatMessage {
                    role: Role::System,
                    text: self.status.clone(),
                });
            }
        }
    }

    /// Opens a session: the controller starts the agent (transcript, config, provider) and is built on a
    /// background thread; the history and metadata arrive through `bg_rx` / `meta_rx`.
    fn open_session(&mut self, path: &Path) {
        if let Some(controller) = &self.controller
            && controller.busy()
        {
            controller.interrupt();
        }
        self.current = Some(path.to_path_buf());
        self.messages.clear();
        self.events = None;
        self.controller = None;
        self.busy = false;
        self.status.clear();
        self.expanded.clear();
        self.assistant_open = false;
        self.thought_open = false;
        self.tool_open = false;
        let path = path.to_path_buf();
        let cwd = self.cwd.clone();
        self.spawn_bg(move || match Controller::open(&path, &cwd) {
            Ok(controller) => {
                let (receiver, _) = controller.listen();
                let history = controller
                    .page_history("")
                    .map(|(records, _, _)| records)
                    .unwrap_or_default();
                workbench::Bg::Opened {
                    controller,
                    receiver,
                    history,
                }
            }
            Err(error) => workbench::Bg::OpenFailed(error.to_string()),
        });
    }

    /// Requests controller state on a background thread. `Controller::state()` takes the agent lock, which a
    /// running turn holds until it ends; calling it on the UI thread freezes the window for the whole turn.
    fn request_meta(&mut self) {
        if self.meta_fetching {
            return;
        }
        let Some(controller) = self.controller.clone() else {
            return;
        };
        self.meta_fetching = true;
        let sender = self.meta_tx.clone();
        std::thread::spawn(move || {
            let _ = sender.send(controller.state());
        });
    }

    fn apply_state(&mut self, state: &Value) {
        self.model = state["model"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or("no model")
            .to_string();
        self.provider = state["provider"].as_str().unwrap_or_default().to_string();
        self.effort = state["reasoning_effort"]
            .as_str()
            .unwrap_or("none")
            .to_string();
        self.effort_options = state["efforts"]
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        if self.effort_options.is_empty() {
            self.effort_options.push(self.effort.clone());
        }
        if !self.model.is_empty() && !self.model_options.contains(&self.model) {
            self.model_options.insert(0, self.model.clone());
        }
        self.context = match state["context_share"].as_f64() {
            Some(share) => format!("{}% context", (share * 100.0).round() as i64),
            None => state["cost"].as_str().unwrap_or_default().to_string(),
        };
        if let Some(title) = state["title"].as_str().filter(|s| !s.is_empty()) {
            self.session_title = title.to_string();
        } else if let Some(id) = state["id"].as_str() {
            self.session_title = id.to_string();
        }
    }

    fn submit(&mut self, text: String) {
        let text = text.trim().to_string();
        let images = self.pending_images.clone();
        if text.is_empty() && images.is_empty() {
            return;
        }
        let Some(controller) = self.controller.clone() else {
            return;
        };
        let mode = if controller.busy() { "queue" } else { "steer" };
        match controller.send(&text, images, mode) {
            Ok(_) => {
                self.pending_images.clear();
                self.busy = true;
                self.status.clear();
                self.request_meta();
                self.chat_scroll.scroll_to_bottom();
            }
            Err(error) => {
                let text = error.to_string();
                self.status = text.clone();
                self.messages.push(ChatMessage {
                    role: Role::System,
                    text,
                });
            }
        }
    }

    fn stop(&mut self) {
        if let Some(controller) = &self.controller {
            controller.interrupt();
            self.status = "Stopping…".into();
        }
    }

    /// Drains controller events into the message list; true when anything changed.
    fn pump(&mut self) -> bool {
        let mut events = Vec::new();
        if let Some(receiver) = &self.events {
            while let Ok(event) = receiver.try_recv() {
                events.push(event);
            }
        }
        let had_events = !events.is_empty();
        let mut changed = had_events;
        for event in events {
            self.apply_event(event);
        }
        while let Ok((choices, error)) = self.model_rx.try_recv() {
            self.model_fetching = false;
            if !choices.is_empty() {
                self.model_options = choices;
            }
            if let Some(error) = error {
                self.status = format!("Models: {error}");
            }
            changed = true;
        }
        while let Ok(state) = self.meta_rx.try_recv() {
            self.meta_fetching = false;
            self.apply_state(&state);
            changed = true;
        }
        if had_events {
            self.request_meta();
        }
        while let Ok(item) = self.bg_rx.try_recv() {
            if self.apply_bg(item) {
                changed = true;
            }
        }
        if self.poll_terminal() {
            changed = true;
        }
        if changed {
            self.chat_scroll.scroll_to_bottom();
        }
        changed
    }

    fn apply_model(&mut self, name: &str) {
        let name = name.trim().to_string();
        if name.is_empty() {
            return;
        }
        let Some(controller) = self.controller.clone() else {
            return;
        };
        match controller.configure("model", &json!(name)) {
            Ok(()) => {
                self.model = name;
                self.status.clear();
                self.request_meta();
            }
            Err(error) => {
                let text = error.to_string();
                self.status = text.clone();
                self.messages.push(ChatMessage {
                    role: Role::System,
                    text,
                });
            }
        }
    }

    fn apply_effort(&mut self, level: &str) {
        let level = level.trim().to_string();
        if level.is_empty() || level == "none" {
            return;
        }
        let Some(controller) = self.controller.clone() else {
            return;
        };
        match controller.configure("reasoning_effort", &json!(level)) {
            Ok(()) => {
                self.effort = level;
                self.status.clear();
                self.request_meta();
            }
            Err(error) => {
                let text = error.to_string();
                self.status = text.clone();
                self.messages.push(ChatMessage {
                    role: Role::System,
                    text,
                });
            }
        }
    }

    fn request_models(&mut self) {
        if self.model_fetching {
            return;
        }
        let Some(controller) = self.controller.clone() else {
            return;
        };
        self.model_fetching = true;
        let sender = self.model_tx.clone();
        std::thread::spawn(move || {
            let choices = controller.model_choices();
            let _ = sender.send(choices);
        });
    }

    fn attach_clipboard_image(&mut self) {
        if let Some(bytes) = crate::platform::read_clipboard_image() {
            let number = self.pending_images.len() + 1;
            self.pending_images
                .push((format!("Clipboard {number}.png"), bytes));
            self.status = format!("{} image(s) attached", self.pending_images.len());
        } else {
            self.status = "No image on the clipboard".into();
        }
    }

    fn export_markdown(&mut self) {
        let Some(controller) = &self.controller else {
            return;
        };
        let text = crate::export::export_markdown(&controller.dir);
        let name = self
            .current
            .as_ref()
            .and_then(|path| path.file_name())
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "handfree-session".to_string());
        let path = self.cwd.join(format!("{name}.md"));
        match std::fs::write(&path, text) {
            Ok(()) => self.status = format!("Exported to {}", path.display()),
            Err(error) => self.status = format!("Export failed: {error}"),
        }
    }

    fn rename_session(&mut self, title: &str) {
        let title = title.trim();
        if title.is_empty() {
            return;
        }
        let Some(controller) = &self.controller else {
            return;
        };
        match session::set_title(&controller.dir, title) {
            Ok(()) => {
                self.session_title = title.to_string();
                self.refresh_sessions();
                self.status = format!("Renamed to {title}");
            }
            Err(error) => self.status = format!("Rename failed: {error}"),
        }
    }

    fn fork_session(&mut self) {
        let Some(controller) = &self.controller else {
            return;
        };
        match session::fork(&controller.dir) {
            Ok(path) => {
                self.open_session(&path);
                self.status = "Forked into a new session".into();
            }
            Err(error) => self.status = format!("Fork failed: {error}"),
        }
    }

    fn undo_files(&mut self) {
        let Some(controller) = self.controller.clone() else {
            return;
        };
        self.spawn_bg(move || {
            workbench::Bg::Undo(controller.undo().map_err(|error| error.to_string()))
        });
    }

    fn delete_session(&mut self) {
        if let Some(controller) = &self.controller {
            match session::trash(&controller.dir) {
                Ok(_) => {
                    self.controller = None;
                    self.events = None;
                    self.current = None;
                    self.messages.clear();
                    self.refresh_sessions();
                    if let Some(first) = self.sessions.first().map(|entry| entry.path.clone()) {
                        self.open_session(&first);
                    } else {
                        self.new_session();
                    }
                    self.status = "Session moved to Trash".into();
                }
                Err(error) => {
                    let text = format!("Delete failed: {error}");
                    self.status = text.clone();
                    self.messages.push(ChatMessage {
                        role: Role::System,
                        text,
                    });
                }
            }
        }
        self.delete_confirm = false;
    }

    fn set_folder(&mut self, raw: &str) {
        let path = PathBuf::from(raw.trim());
        if !path.is_dir() {
            self.status = format!("Not a folder: {}", raw.trim());
            return;
        }
        if let Some(controller) = &self.controller
            && controller.busy()
        {
            controller.interrupt();
        }
        self.cwd = path;
        self.current = None;
        self.reset_workbench();
        self.refresh_sessions();
        if let Some(first) = self.sessions.first().map(|entry| entry.path.clone()) {
            self.open_session(&first);
        } else {
            self.new_session();
        }
        match self.view {
            View::Files => self.load_files(),
            View::Changes => self.load_changes(),
            View::Terminal => {
                self.ensure_terminal();
                self.poll_terminal();
            }
            _ => {}
        }
        self.status = format!("Folder: {}", self.cwd.display());
    }

    fn close_streams(&mut self) {
        self.assistant_open = false;
        self.thought_open = false;
        self.tool_open = false;
    }

    fn apply_event(&mut self, event: Value) {
        let kind = event["type"].as_str().unwrap_or_default();
        match kind {
            "user" => {
                let text = event["text"].as_str().unwrap_or_default().to_string();
                if !text.is_empty() {
                    self.messages.push(ChatMessage {
                        role: Role::User,
                        text,
                    });
                }
                self.busy = true;
                self.close_streams();
            }
            "text" => {
                let delta = event["delta"].as_str().unwrap_or_default();
                if delta.is_empty() {
                    return;
                }
                if self.assistant_open
                    && let Some(last) = self.messages.last_mut()
                {
                    last.text.push_str(delta);
                    return;
                }
                self.close_streams();
                self.assistant_open = true;
                self.messages.push(ChatMessage {
                    role: Role::Assistant,
                    text: delta.to_string(),
                });
            }
            "reasoning" => {
                let delta = event["delta"].as_str().unwrap_or_default();
                if delta.is_empty() {
                    return;
                }
                if self.thought_open
                    && let Some(last) = self.messages.last_mut()
                {
                    last.text.push_str(delta);
                    return;
                }
                self.close_streams();
                self.thought_open = true;
                self.messages.push(ChatMessage {
                    role: Role::Thought,
                    text: delta.to_string(),
                });
            }
            "tool_start" => {
                let name = event["name"].as_str().unwrap_or("tool");
                let command = event["args"]["command"].as_str().unwrap_or("");
                self.close_streams();
                self.tool_open = true;
                self.messages.push(ChatMessage {
                    role: Role::Tool,
                    text: if command.is_empty() {
                        format!("{name} …")
                    } else {
                        format!("$ {command}")
                    },
                });
            }
            "tool_output" => {
                let delta = event["delta"].as_str().unwrap_or_default();
                if self.tool_open
                    && let Some(last) = self.messages.last_mut()
                    && last.text.len() < 4000
                {
                    last.text.push_str(delta);
                }
            }
            "tool_end" => {
                let ok = event["ok"].as_bool().unwrap_or(true);
                if self.tool_open
                    && let Some(last) = self.messages.last_mut()
                {
                    last.text
                        .push_str(if ok { "\n✓ done" } else { "\n✗ failed" });
                }
                self.tool_open = false;
            }
            "turn_end" => {
                self.busy = false;
                if self.status.starts_with("Stopping") {
                    self.status.clear();
                }
                self.close_streams();
                let status = event["status"].as_str().unwrap_or("replied");
                let summary = event["summary"].as_str().unwrap_or_default();
                if !summary.is_empty() {
                    self.messages.push(ChatMessage {
                        role: Role::System,
                        text: summary.to_string(),
                    });
                } else if status != "replied" {
                    self.messages.push(ChatMessage {
                        role: Role::System,
                        text: format!("Turn ended: {status}"),
                    });
                }
            }
            "stopping" => self.status = "Stopping…".into(),
            "idle" => {
                self.busy = false;
                if self.status.starts_with("Stopping") {
                    self.status.clear();
                }
            }
            "retry" => {
                let reason = event["reason"].as_str().unwrap_or("error");
                self.status = format!("Retrying: {reason}");
            }
            "compaction" => {
                if let Some(note) = event["note"].as_str() {
                    self.messages.push(ChatMessage {
                        role: Role::System,
                        text: note.to_string(),
                    });
                }
            }
            "note" => {
                if let Some(text) = event["text"].as_str() {
                    self.messages.push(ChatMessage {
                        role: Role::System,
                        text: text.to_string(),
                    });
                }
            }
            "title" => {
                if let Some(title) = event["title"].as_str() {
                    self.session_title = title.to_string();
                    self.refresh_sessions();
                }
            }
            "returned" | "unsent" => {
                if let Some(texts) = event["texts"].as_array() {
                    let joined: Vec<&str> = texts.iter().filter_map(Value::as_str).collect();
                    if !joined.is_empty() {
                        self.messages.push(ChatMessage {
                            role: Role::System,
                            text: format!("Not sent: {}", joined.join(" / ")),
                        });
                    }
                }
            }
            _ => {}
        }
    }
}

/// The journal's web/control records as the chat's messages (the same shapes `/api/sessions/:id/history` returns).
fn history_messages(records: Vec<Value>) -> Vec<ChatMessage> {
    let mut messages = Vec::new();
    for record in records {
        let kind = record["type"].as_str().unwrap_or_default();
        let text = match kind {
            "user" | "shared" => record["text"].as_str().unwrap_or_default(),
            "assistant" | "thought" => record["text"].as_str().unwrap_or_default(),
            "tool" => {
                let name = record["name"].as_str().unwrap_or("tool");
                let command = record["args"]["command"].as_str().unwrap_or("");
                let text = if command.is_empty() {
                    format!("{name}")
                } else {
                    format!("$ {command}")
                };
                messages.push(ChatMessage {
                    role: Role::Tool,
                    text,
                });
                continue;
            }
            "finish" => record["summary"].as_str().unwrap_or_default(),
            "turn_end" => record["summary"].as_str().unwrap_or_default(),
            "compaction" => record["note"].as_str().unwrap_or_default(),
            _ => "",
        };
        if text.is_empty() {
            continue;
        }
        let role = match kind {
            "user" | "shared" => Role::User,
            "assistant" => Role::Assistant,
            "thought" => Role::Thought,
            _ => Role::System,
        };
        messages.push(ChatMessage {
            role,
            text: text.to_string(),
        });
    }
    messages
}

impl Render for AppState {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        FluentTheme::sync_window_appearance(window, cx);
        let theme = cx.fluent_theme().clone();
        let colors = &theme.colors;
        let text_primary = colors.text_primary;
        let text_secondary = colors.text_secondary;
        let text_tertiary = colors.text_tertiary;
        let divider = colors.divider_stroke_default;
        let accent = colors.accent_default;
        let surface = theme.surface_transparent;
        let card_bg = if surface {
            colors.solid_background.opacity(0.86)
        } else {
            colors.solid_background
        };

        let next_mode = if theme.is_dark() {
            ThemeMode::Light
        } else {
            ThemeMode::Dark
        };
        let theme_icon = if theme.is_dark() {
            "WeatherSunny"
        } else {
            "WeatherMoon"
        };
        let view_theme = cx.entity().clone();
        let theme_toggle = icon_button("handfree-theme", theme_icon)
            .style(ButtonStyle::Subtle)
            .dim_when_window_inactive(true)
            .on_click(move |window, cx| {
                let origin = window.mouse_position();
                if FluentTheme::set_mode_with_ripple(next_mode, origin, window, cx) {
                    let _ = crate::settings::save_setting(
                        "theme",
                        json!(theme_setting_name(next_mode)),
                    );
                    view_theme.update(cx, |_, cx| cx.notify());
                }
            });
        let subtitle = if self.session_title.trim().is_empty() {
            self.cwd
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| self.cwd.display().to_string())
        } else {
            truncate_title(&self.session_title, 56)
        };
        let tb = title_bar("handfree-titlebar", "handfree")
            .subtitle(subtitle)
            .tall(true)
            .trailing(theme_toggle)
            .on_pane_toggle(|window, cx| NavigationView::toggle_pane("handfree-nav", window, cx))
            .show_pane_toggle(true);

        let needle = self.search_text.trim().to_lowercase();
        let visible: Vec<SessionEntry> = self
            .sessions
            .iter()
            .filter(|entry| needle.is_empty() || entry.title.to_lowercase().contains(&needle))
            .cloned()
            .collect();
        self.visible_sessions = visible.clone();

        // NavigationView reports `NavItem.id` to `on_select` and matches `selected` against it, so every
        // id below is the value compared in the handler (not the Vec index).
        const NAV_NEW: usize = 0;
        const NAV_SESSION_BASE: usize = 100;
        const NAV_FILES: usize = 5001;
        const NAV_CHANGES: usize = 5002;
        const NAV_TERMINAL: usize = 5003;
        const NAV_SETTINGS: usize = 6000;
        let mut nav_items = vec![
            NavItem::item(NAV_NEW, Some("Add"), "New conversation"),
            NavItem::header(1, "Conversations"),
        ];
        for (index, entry) in visible.iter().enumerate().take(200) {
            nav_items.push(NavItem::item(
                NAV_SESSION_BASE + index,
                Some("Message"),
                truncate_title(&entry.title, 34),
            ));
        }
        nav_items.push(NavItem::header(5000, "Workspace"));
        nav_items.push(NavItem::item(NAV_FILES, Some("Folder"), "Files"));
        nav_items.push(NavItem::item(NAV_CHANGES, Some("Edit"), "Changes"));
        nav_items.push(NavItem::item(NAV_TERMINAL, Some("Play"), "Terminal"));
        nav_items.push(NavItem::footer(NAV_SETTINGS, Some("Settings"), "Settings"));

        let session_paths: Vec<PathBuf> = visible.iter().map(|entry| entry.path.clone()).collect();
        let selected_idx = match self.view {
            View::Chat => self
                .current
                .as_ref()
                .and_then(|current| {
                    session_paths
                        .iter()
                        .position(|path| path == current)
                        .map(|index| NAV_SESSION_BASE + index)
                })
                .unwrap_or(NAV_NEW),
            View::Files => NAV_FILES,
            View::Changes => NAV_CHANGES,
            View::Terminal => NAV_TERMINAL,
            View::Settings => NAV_SETTINGS,
        };

        let suggestions: Vec<SharedString> = visible
            .iter()
            .take(120)
            .map(|entry| SharedString::from(truncate_title(&entry.title, 40)))
            .collect();
        let pick_view = cx.entity().clone();
        let pick_paths = session_paths.clone();
        let pick_titles: Vec<String> = visible.iter().map(|entry| entry.title.clone()).collect();
        let search = auto_suggest_box("handfree-search", self.search.clone())
            .placeholder("Search conversations")
            .suggestions(suggestions)
            .on_pick(move |picked, _, cx| {
                if let Some(index) = pick_titles
                    .iter()
                    .position(|title| title == picked.as_ref())
                {
                    if let Some(path) = pick_paths.get(index).cloned() {
                        pick_view.update(cx, |app, cx| {
                            app.view = View::Chat;
                            app.open_session(&path);
                            cx.notify();
                        });
                    }
                }
            });
        let pane_header = div()
            .flex()
            .items_center()
            .gap(px(6.0))
            .px(px(16.0))
            .py(px(10.0))
            .child(
                fluent_text("handfree")
                    .style(TypeStyle::BodyStrong)
                    .size(15.0)
                    .color(text_primary),
            )
            .child(
                fluent_text(format!("v{}", env!("CARGO_PKG_VERSION")))
                    .size(11.0)
                    .secondary(),
            );

        let model_view = cx.entity().clone();
        let model_open_view = cx.entity().clone();
        let model_select_view = cx.entity().clone();
        let model_items: Vec<SharedString> = if self.model_options.is_empty() {
            vec![SharedString::from(self.model.clone())]
        } else {
            self.model_options
                .iter()
                .cloned()
                .map(SharedString::from)
                .collect()
        };
        let model_index = self
            .model_options
            .iter()
            .position(|name| *name == self.model)
            .unwrap_or(0);
        let model_combo = combo_box("handfree-model", model_items)
            .width(220.0)
            .placeholder("Model")
            .selected(Some(model_index))
            .open(self.model_open)
            .on_toggle(move |open, _, cx| {
                model_view.update(cx, |app, cx| {
                    app.model_open = open;
                    if open {
                        app.request_models();
                    }
                    cx.notify();
                });
            })
            .on_select(move |index, _, cx| {
                let _ = model_open_view;
                model_select_view.update(cx, |app, cx| {
                    let name = app.model_options.get(index).cloned();
                    app.model_open = false;
                    if let Some(name) = name {
                        app.apply_model(&name);
                    }
                    cx.notify();
                });
            });
        let effort_items: Vec<SharedString> = if self.effort_options.is_empty() {
            vec![SharedString::from(self.effort.clone())]
        } else {
            self.effort_options
                .iter()
                .cloned()
                .map(SharedString::from)
                .collect()
        };
        let effort_index = self
            .effort_options
            .iter()
            .position(|level| *level == self.effort)
            .unwrap_or(0);
        let effort_open_view = cx.entity().clone();
        let effort_select_view = cx.entity().clone();
        let effort_combo = combo_box("handfree-effort", effort_items)
            .width(120.0)
            .placeholder("Effort")
            .selected(Some(effort_index))
            .open(self.effort_open)
            .on_toggle(move |open, _, cx| {
                effort_open_view.update(cx, |app, cx| {
                    app.effort_open = open;
                    cx.notify();
                });
            })
            .on_select(move |index, _, cx| {
                effort_select_view.update(cx, |app, cx| {
                    let level = app.effort_options.get(index).cloned();
                    app.effort_open = false;
                    if let Some(level) = level {
                        app.apply_effort(&level);
                    }
                    cx.notify();
                });
            });

        let title = if self.session_title.trim().is_empty() {
            "New conversation".to_string()
        } else {
            truncate_title(&self.session_title, 80)
        };
        let mut header_info = div()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .min_w(px(0.0))
            .flex_1()
            .child(
                fluent_text(title)
                    .style(TypeStyle::Title)
                    .size(28.0)
                    .color(text_primary),
            )
            .child(
                fluent_text(self.cwd.display().to_string())
                    .size(13.0)
                    .secondary(),
            );
        if self.busy {
            header_info = header_info.child(progress_bar(0.0).indeterminate(true).width(220.0));
        }
        let mut context_chip = div().flex().items_center().gap(px(12.0));
        if !self.context.is_empty() {
            context_chip =
                context_chip.child(fluent_text(self.context.clone()).size(12.0).secondary());
        }
        let page_header = div()
            .flex()
            .items_start()
            .justify_between()
            .gap(px(16.0))
            .px(px(36.0))
            .pt(px(28.0))
            .pb(px(14.0))
            .child(header_info)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(model_combo)
                    .child(effort_combo)
                    .child(context_chip),
            );

        let mut list = div().w_full().flex().flex_col().gap(px(20.0)).pb(px(8.0));
        if self.messages.is_empty() {
            list = list.child(
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(8.0))
                    .py(px(100.0))
                    .child(
                        fluent_text("What should we work on?")
                            .style(TypeStyle::Subtitle)
                            .size(22.0)
                            .color(text_primary),
                    )
                    .child(
                        fluent_text("Ask a question, describe a task, or paste a screenshot.")
                            .size(13.0)
                            .secondary(),
                    ),
            );
        }
        for (index, message) in self.messages.iter().enumerate() {
            match message.role {
                Role::User => {
                    list = list.child(
                        div().w_full().flex().justify_end().child(
                            div()
                                .max_w(px(680.0))
                                .bg(colors.ctrl_fill_secondary)
                                .rounded(px(12.0))
                                .px(px(14.0))
                                .py(px(10.0))
                                .whitespace_normal()
                                .text_size(px(14.0))
                                .text_color(text_primary)
                                .child(SharedString::from(message.text.clone())),
                        ),
                    );
                }
                Role::Assistant => {
                    let copy_text = message.text.clone();
                    let copy = icon_button(("handfree-copy", index), "Copy")
                        .style(ButtonStyle::Subtle)
                        .width(28.0)
                        .height(28.0)
                        .on_click(move |_, cx| {
                            cx.write_to_clipboard(gpui::ClipboardItem::new_string(
                                copy_text.clone(),
                            ));
                        });
                    let mut body = div().w_full().flex().flex_col().gap(px(8.0)).child(
                        div()
                            .w_full()
                            .flex()
                            .flex_col()
                            .gap(px(6.0))
                            .children(render_markdown(&message.text, text_primary, colors)),
                    );
                    if !message.text.is_empty() {
                        body = body.child(div().flex().child(copy));
                    }
                    list = list.child(
                        div()
                            .w_full()
                            .flex()
                            .flex_col()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(6.0))
                                    .child(font_icon("Message").size(14.0).color(accent))
                                    .child(
                                        fluent_text("handfree").size(12.0).color(text_secondary),
                                    ),
                            )
                            .child(body),
                    );
                }
                Role::Thought | Role::Tool => {
                    let expanded = self.expanded.contains(&index);
                    let fold_view = cx.entity().clone();
                    let label = if message.role == Role::Thought {
                        "Thinking"
                    } else {
                        "Tool"
                    };
                    let summary =
                        truncate_title(message.text.lines().next().unwrap_or_default(), 80);
                    let icon = if message.role == Role::Thought {
                        "Edit"
                    } else {
                        "Play"
                    };
                    let mut fold = div()
                        .w_full()
                        .rounded(px(8.0))
                        .bg(colors.ctrl_fill_secondary)
                        .px(px(12.0))
                        .py(px(8.0))
                        .flex()
                        .flex_col()
                        .gap(px(6.0))
                        .child(
                            div()
                                .id(("handfree-fold", index))
                                .w_full()
                                .flex()
                                .items_center()
                                .gap(px(8.0))
                                .text_size(px(13.0))
                                .text_color(text_secondary)
                                .child(font_icon(icon).size(13.0).color(text_tertiary))
                                .child(fluent_text(label).size(13.0).color(text_secondary))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w(px(0.0))
                                        .overflow_hidden()
                                        .child(fluent_text(summary).size(12.0).secondary()),
                                )
                                .child(
                                    font_icon(if expanded { "ChevronUp" } else { "ChevronDown" })
                                        .size(12.0)
                                        .color(text_tertiary),
                                )
                                .on_click(move |_, _, cx| {
                                    fold_view.update(cx, |app, cx| {
                                        if !app.expanded.remove(&index) {
                                            app.expanded.insert(index);
                                        }
                                        cx.notify();
                                    });
                                }),
                        );
                    if expanded {
                        let body = if message.role == Role::Thought {
                            div()
                                .w_full()
                                .whitespace_normal()
                                .text_size(px(13.0))
                                .text_color(text_secondary)
                                .child(SharedString::from(message.text.clone()))
                        } else {
                            div()
                                .w_full()
                                .whitespace_normal()
                                .font_family("Consolas")
                                .text_size(px(12.0))
                                .text_color(text_primary)
                                .bg(card_bg)
                                .rounded(px(6.0))
                                .p(px(10.0))
                                .child(SharedString::from(message.text.clone()))
                        };
                        fold = fold.child(body);
                    }
                    list = list.child(fold);
                }
                Role::System => {
                    list = list.child(
                        div()
                            .w_full()
                            .whitespace_normal()
                            .child(fluent_text(message.text.clone()).size(12.0).secondary()),
                    );
                }
            }
        }
        let chat = scroll_viewer("handfree-chat")
            .flex_1()
            .px(36.0)
            .scroll_handle(self.chat_scroll.clone())
            .child(
                div()
                    .w_full()
                    .flex()
                    .justify_center()
                    .child(div().w_full().max_w(px(920.0)).py(px(8.0)).child(list)),
            );
        let send_state = cx.entity().clone();
        let send_input = self.composer.clone();
        let composer_box = text_box("handfree-composer", self.composer.clone())
            .placeholder("Message handfree  ·  Shift+Enter for a new line")
            .multiline(true)
            .full_width()
            .on_submit(move |text, _, cx| {
                send_state.update(cx, |app, cx| {
                    app.submit(text);
                    send_input.update(cx, |input, cx| input.clear(cx));
                    cx.notify();
                });
            });
        let click_state = cx.entity().clone();
        let click_input = self.composer.clone();
        let send_button = button("handfree-send", if self.busy { "Queue" } else { "Send" })
            .icon("Send")
            .accent()
            .on_click(move |_, cx| {
                let text = click_state.read(cx).composer.read(cx).text().to_string();
                click_state.update(cx, |app, cx| {
                    app.submit(text);
                    click_input.update(cx, |input, cx| input.clear(cx));
                    cx.notify();
                });
            });
        let attach_view = cx.entity().clone();
        let attach_button = button("handfree-attach", "Attach image")
            .icon("Attach")
            .style(ButtonStyle::Subtle)
            .on_click(move |_, cx| {
                attach_view.update(cx, |app, cx| {
                    app.attach_clipboard_image();
                    cx.notify();
                });
            });
        let mut actions = div().flex().items_center().gap(px(8.0));
        if self.busy {
            let stop_state = cx.entity().clone();
            let stop_button = button("handfree-stop", "Stop")
                .icon("Stop")
                .style(ButtonStyle::Subtle)
                .on_click(move |_, cx| {
                    stop_state.update(cx, |app, cx| {
                        app.stop();
                        cx.notify();
                    });
                });
            actions = actions.child(stop_button);
        }
        actions = actions.child(send_button);
        let composer_card = div()
            .w_full()
            .bg(card_bg)
            .border_1()
            .border_color(divider)
            .rounded(px(12.0))
            .p(px(8.0))
            .flex()
            .flex_col()
            .gap(px(6.0))
            .child(composer_box)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(attach_button)
                    .child(
                        fluent_text("Enter to send  ·  Shift+Enter for a new line")
                            .size(11.0)
                            .secondary(),
                    )
                    .child(div().flex_1())
                    .child(actions),
            );
        let mut composer_children = div()
            .w_full()
            .max_w(px(920.0))
            .flex()
            .flex_col()
            .gap(px(8.0));
        if !self.pending_images.is_empty() {
            let names: Vec<String> = self
                .pending_images
                .iter()
                .map(|(name, _)| name.clone())
                .collect();
            composer_children = composer_children.child(
                fluent_text(format!("Attached: {}", names.join(", ")))
                    .size(12.0)
                    .secondary(),
            );
        }
        if !self.status.is_empty() {
            let lowered = self.status.to_lowercase();
            let is_error = lowered.contains("could not")
                || lowered.contains("failed")
                || lowered.contains("error")
                || lowered.contains("not sent")
                || lowered.contains("no image");
            composer_children =
                composer_children.child(fluent_text(self.status.clone()).size(12.0).color(
                    if is_error {
                        colors.info_error.icon_fg
                    } else {
                        text_secondary
                    },
                ));
        }
        let composer_dock = div()
            .w_full()
            .flex()
            .justify_center()
            .px(px(36.0))
            .pb(px(24.0))
            .child(composer_children.child(composer_card));
        let chat_page = div()
            .flex()
            .flex_col()
            .size_full()
            .min_h(px(0.0))
            .overflow_hidden()
            .child(div().flex_shrink_0().child(page_header))
            .child(chat)
            .child(div().flex_shrink_0().child(composer_dock));
        let content: AnyElement = match self.view {
            View::Chat => chat_page.into_any_element(),
            View::Settings => self.render_settings(window, cx),
            View::Files => div()
                .flex()
                .flex_col()
                .flex_1()
                .min_h_0()
                .p(px(24.0))
                .child(self.render_files(cx))
                .into_any_element(),
            View::Changes => div()
                .flex()
                .flex_col()
                .flex_1()
                .min_h_0()
                .p(px(24.0))
                .child(self.render_changes(cx))
                .into_any_element(),
            View::Terminal => div()
                .flex()
                .flex_col()
                .flex_1()
                .min_h_0()
                .p(px(24.0))
                .child(self.render_terminal(cx))
                .into_any_element(),
        };

        let nav_view = cx.entity().clone();
        let session_paths_select = session_paths.clone();
        let shell = navigation_view("handfree-nav", nav_items, selected_idx)
            .mode(NavPaneMode::Auto)
            .pane_width(280.0)
            .window_title_bar(true)
            .pane_header(pane_header)
            .search(search)
            .content(content)
            .on_select(move |idx, _, cx| {
                nav_view.update(cx, |app, cx| {
                    if idx == NAV_NEW {
                        app.view = View::Chat;
                        app.new_session();
                    } else if idx >= NAV_SESSION_BASE
                        && idx < NAV_SESSION_BASE + session_paths_select.len()
                    {
                        let path = session_paths_select[idx - NAV_SESSION_BASE].clone();
                        app.view = View::Chat;
                        app.open_session(&path);
                    } else if idx == NAV_FILES {
                        app.view = View::Files;
                        app.load_files();
                    } else if idx == NAV_CHANGES {
                        app.view = View::Changes;
                        app.load_changes();
                    } else if idx == NAV_TERMINAL {
                        app.view = View::Terminal;
                        app.ensure_terminal();
                        app.poll_terminal();
                    } else if idx == NAV_SETTINGS {
                        app.view = View::Settings;
                    }
                    cx.notify();
                });
            });

        let delete_dialog_state = cx.entity().clone();
        let delete_dialog = content_dialog("handfree-delete-dialog", "Delete session?")
            .open(self.delete_confirm)
            .primary_text("Delete")
            .close_text("Cancel")
            .default_button(DialogButton::Close)
            .width(440.0)
            .content_height(96.0)
            .body(
                fluent_text(
                    "The session is moved to Trash and can be restored from the browser workbench or the CLI.",
                )
                .size(14.0),
            )
            .on_result(move |result, _, cx| {
                delete_dialog_state.update(cx, |app, cx| {
                    if let DialogResult::Primary = result {
                        app.delete_session();
                    } else {
                        app.delete_confirm = false;
                    }
                    cx.notify();
                });
            });

        div()
            .relative()
            .size_full()
            .bg(theme.window_bg())
            .font_family(UI_FONT_FAMILY)
            .text_color(text_primary)
            .flex()
            .flex_col()
            .child(tb)
            .child(div().flex_1().w_full().overflow_hidden().child(shell))
            .child(delete_dialog)
            .child(theme_ripple_overlay())
    }
}

/// Single-line display title, shortened with an ellipsis so rows never wrap or blow out the sidebar.
fn truncate_title(text: &str, max_chars: usize) -> String {
    let clean = text.replace(['\n', '\r'], " ");
    let clean = clean.trim();
    if clean.chars().count() <= max_chars {
        return clean.to_string();
    }
    let mut out: String = clean.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

impl AppState {
    /// The Fluent Settings page, following the gallery's Settings page: app theme, accent colour, backdrop
    /// material, navigation mode, Fluent motion and an About card. Changes apply live through `FluentTheme`.
    fn render_settings(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.fluent_theme().clone();
        let mode_index = match theme.mode {
            ThemeMode::System => 0,
            ThemeMode::Light => 1,
            ThemeMode::Dark => 2,
        };
        let backdrop_index = theme.backdrop.index();

        let view_mode = cx.entity().clone();
        let view_mode_sel = cx.entity().clone();
        let view_backdrop = cx.entity().clone();
        let view_backdrop_sel = cx.entity().clone();
        let view_anim = cx.entity().clone();

        let accents = accent_choices();
        let mut accent_row = div().flex().flex_wrap().gap(px(8.0));
        for (idx, (name, color)) in accents.into_iter().enumerate() {
            let view = cx.entity().clone();
            accent_row = accent_row.child(
                button(format!("handfree-accent-{idx}"), name)
                    .style(if theme.custom_accent == color {
                        ButtonStyle::Accent
                    } else {
                        ButtonStyle::Default
                    })
                    .on_click(move |_, cx| {
                        FluentTheme::set_accent(color, cx);
                        let _ = crate::settings::save_setting("gui_accent", json!(idx));
                        view.update(cx, |_, cx| cx.notify());
                    }),
            );
        }
        let theme_card = card()
            .child(
                fluent_text("App theme")
                    .style(TypeStyle::BodyStrong)
                    .size(15.0),
            )
            .child(
                fluent_text(format!(
                    "Current resolved appearance: {}",
                    if theme.is_dark() { "Dark" } else { "Light" }
                ))
                .size(13.0)
                .secondary(),
            )
            .child(
                combo_box(
                    "handfree-theme-mode",
                    ["Use system setting", "Light", "Dark"],
                )
                .width(220.0)
                .selected(Some(mode_index))
                .open(self.theme_open)
                .on_toggle(move |open, _, cx| {
                    view_mode.update(cx, |app, cx| {
                        app.theme_open = open;
                        if open {
                            app.backdrop_open = false;
                        }
                        cx.notify();
                    });
                })
                .on_select(move |index, window, cx| {
                    let mode = match index {
                        1 => ThemeMode::Light,
                        2 => ThemeMode::Dark,
                        _ => ThemeMode::System,
                    };
                    let origin = window.mouse_position();
                    FluentTheme::set_mode_with_ripple(mode, origin, window, cx);
                    let _ = crate::settings::save_setting("theme", json!(theme_setting_name(mode)));
                    view_mode_sel.update(cx, |app, cx| {
                        app.theme_open = false;
                        cx.notify();
                    });
                }),
            );

        let accent_card = card()
            .child(
                fluent_text("Accent color")
                    .style(TypeStyle::BodyStrong)
                    .size(15.0),
            )
            .child(accent_row);
        let backdrop_card = card()
            .child(
                fluent_text("Window backdrop material")
                    .style(TypeStyle::BodyStrong)
                    .size(15.0),
            )
            .child(
                combo_box(
                    "handfree-backdrop",
                    [
                        "None (Solid)",
                        "Mica",
                        "Mica Alt",
                        "Acrylic",
                        "Acrylic Thin",
                    ],
                )
                .width(220.0)
                .selected(Some(backdrop_index))
                .open(self.backdrop_open)
                .on_toggle(move |open, _, cx| {
                    view_backdrop.update(cx, |app, cx| {
                        app.backdrop_open = open;
                        if open {
                            app.theme_open = false;
                        }
                        cx.notify();
                    });
                })
                .on_select(move |index, window, cx| {
                    FluentTheme::set_backdrop(Backdrop::from_index(index), window, cx);
                    let _ = crate::settings::save_setting("gui_backdrop", json!(index));
                    view_backdrop_sel.update(cx, |app, cx| {
                        app.backdrop_open = false;
                        cx.notify();
                    });
                }),
            );
        let motion_card = card()
            .child(
                fluent_text("Appearance & motion")
                    .style(TypeStyle::BodyStrong)
                    .size(15.0),
            )
            .child(
                div().flex().flex_wrap().gap(px(20.0)).child(
                    checkbox("handfree-motion", "Enable Fluent motion")
                        .checked(theme.animations_enabled)
                        .on_change(move |value, _, cx| {
                            FluentTheme::set_animations_enabled(value, cx);
                            let _ = crate::settings::save_setting("gui_motion", json!(value));
                            view_anim.update(cx, |_, cx| cx.notify());
                        }),
                ),
            );
        let rename_apply_view = cx.entity().clone();
        let rename_input_entity = self.rename_input.clone();
        let rename_apply = button("handfree-rename-apply", "Rename").on_click(move |_, cx| {
            let title = rename_input_entity.read(cx).text().to_string();
            rename_apply_view.update(cx, |app, cx| {
                app.rename_session(&title);
                app.rename_input.update(cx, |input, cx| input.clear(cx));
                cx.notify();
            });
        });
        let fork_view = cx.entity().clone();
        let fork_button = button("handfree-fork", "Fork session").on_click(move |_, cx| {
            fork_view.update(cx, |app, cx| {
                app.fork_session();
                cx.notify();
            });
        });
        let undo_view = cx.entity().clone();
        let undo_button =
            button("handfree-undo-files", "Undo file changes").on_click(move |_, cx| {
                undo_view.update(cx, |app, cx| {
                    app.undo_files();
                    cx.notify();
                });
            });
        let export_view = cx.entity().clone();
        let export_button =
            button("handfree-export-markdown", "Export Markdown").on_click(move |_, cx| {
                export_view.update(cx, |app, cx| {
                    app.export_markdown();
                    cx.notify();
                });
            });
        let delete_view = cx.entity().clone();
        let delete_button =
            button("handfree-delete-session", "Delete session").on_click(move |_, cx| {
                delete_view.update(cx, |app, cx| {
                    app.delete_confirm = true;
                    cx.notify();
                });
            });
        let session_actions_card = card()
            .child(
                fluent_text("Session")
                    .style(TypeStyle::BodyStrong)
                    .size(15.0),
            )
            .child(
                fluent_text(format!(
                    "{} — files are shared with the terminal and browser page.",
                    if self.session_title.trim().is_empty() {
                        "Current session"
                    } else {
                        self.session_title.as_str()
                    }
                ))
                .size(13.0)
                .secondary(),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        div().w(px(280.0)).child(
                            text_box("handfree-rename", self.rename_input.clone())
                                .placeholder("New session title")
                                .full_width(),
                        ),
                    )
                    .child(rename_apply)
                    .child(fork_button)
                    .child(undo_button)
                    .child(export_button)
                    .child(delete_button),
            );
        let folder_view = cx.entity().clone();
        let folder_input_entity = self.folder_input.clone();
        let folder_card = card()
            .child(
                fluent_text("Working folder")
                    .style(TypeStyle::BodyStrong)
                    .size(15.0),
            )
            .child(
                fluent_text(format!(
                    "Current: {} — sessions below are listed from this folder.",
                    self.cwd.display()
                ))
                .size(13.0)
                .secondary(),
            )
            .child(
                div()
                    .flex()
                    .items_end()
                    .gap(px(8.0))
                    .child(
                        div().w(px(360.0)).child(
                            text_box("handfree-folder", self.folder_input.clone())
                                .placeholder("Project folder path")
                                .full_width(),
                        ),
                    )
                    .child(button("handfree-folder-apply", "Open folder").on_click(
                        move |_, cx| {
                            let path = folder_input_entity.read(cx).text().to_string();
                            folder_view.update(cx, |app, cx| {
                                app.set_folder(&path);
                                cx.notify();
                            });
                        },
                    )),
            );
        let about_card = card()
            .child(fluent_text("About").style(TypeStyle::BodyStrong).size(15.0))
            .child(
                fluent_text(format!(
                    "handfree {} — Rust port of Microsoft FreeHand, with Fluent Design components on GPUI (gpui-fast).",
                    env!("CARGO_PKG_VERSION")
                ))
                .size(13.0)
                .secondary(),
            );
        let page = div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(16.0))
            .p(px(28.0))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .child(fluent_text("Settings").style(TypeStyle::Title).size(28.0))
                    .child(
                        fluent_text(
                            "Appearance, navigation shell, and session files shared with the terminal and page.",
                        )
                        .size(13.0)
                        .secondary(),
                    ),
            )
            .child(theme_card)
            .child(accent_card)
            .child(backdrop_card)
            .child(motion_card)
            .child(session_actions_card)
            .child(folder_card)
            .child(about_card);
        div()
            .flex()
            .flex_col()
            .flex_1()
            .h_full()
            .min_h_0()
            .overflow_hidden()
            .child(
                scroll_viewer("handfree-settings-scroll")
                    .flex_1()
                    .child(page),
            )
            .into_any_element()
    }
}

/// Display blocks of a Markdown reply as Fluent text/card elements: code blocks get a tinted rounded panel,
/// quotes an accent bar, tables a tinted grid of text rows.
fn render_markdown(source: &str, ink: Hsla, colors: &FluentThemeColors) -> Vec<AnyElement> {
    md::blocks(source)
        .into_iter()
        .map(|block| match block {
            md::Block::Heading(level, text) => div()
                .w_full()
                .whitespace_normal()
                .text_color(ink)
                .text_size(px(match level {
                    1 => 20.0,
                    2 => 17.0,
                    _ => 15.0,
                }))
                .child(SharedString::from(text))
                .into_any_element(),
            md::Block::Paragraph(text) => div()
                .w_full()
                .whitespace_normal()
                .text_color(ink)
                .text_size(px(14.0))
                .child(SharedString::from(text))
                .into_any_element(),
            md::Block::Code(code) => div()
                .w_full()
                .whitespace_normal()
                .font_family("Consolas")
                .text_color(ink)
                .text_size(px(13.0))
                .bg(colors.ctrl_fill_tertiary)
                .rounded(px(6.0))
                .p(px(10.0))
                .child(SharedString::from(code))
                .into_any_element(),
            md::Block::Quote(text) => div()
                .w_full()
                .whitespace_normal()
                .text_color(colors.text_secondary)
                .text_size(px(14.0))
                .pl(px(10.0))
                .border_l_1()
                .border_color(colors.accent_default)
                .child(SharedString::from(text))
                .into_any_element(),
            md::Block::List(items) => div()
                .w_full()
                .flex()
                .flex_col()
                .gap(px(2.0))
                .children(items.into_iter().map(|item| {
                    div()
                        .w_full()
                        .whitespace_normal()
                        .text_color(ink)
                        .text_size(px(14.0))
                        .child(SharedString::from(format!("• {item}")))
                }))
                .into_any_element(),
            md::Block::Table(rows) => div()
                .w_full()
                .whitespace_normal()
                .text_color(ink)
                .text_size(px(13.0))
                .bg(colors.subtle_fill_secondary)
                .rounded(px(6.0))
                .p(px(8.0))
                .child(SharedString::from(
                    rows.iter()
                        .map(|row| row.join("  │  "))
                        .collect::<Vec<_>>()
                        .join(
                            "
",
                        ),
                ))
                .into_any_element(),
            md::Block::Rule => div()
                .w_full()
                .h(px(1.0))
                .bg(colors.divider_stroke_default)
                .into_any_element(),
        })
        .collect()
}

/// The accent choices of the gallery's Settings page (Fluent Blue means the system accent).
fn accent_choices() -> [(&'static str, Option<Hsla>); 6] {
    [
        ("Fluent Blue", None),
        ("Teal", Some(rgb_bytes(0x03, 0x83, 0x87))),
        ("Forest", Some(rgb_bytes(0x10, 0x7C, 0x10))),
        ("Plum", Some(rgb_bytes(0x88, 0x17, 0x98))),
        ("Amber", Some(rgb_bytes(0xCA, 0x50, 0x10))),
        ("Crimson", Some(rgb_bytes(0xC4, 0x2B, 0x1C))),
    ]
}

fn setting_theme(settings: &Map<String, Value>) -> ThemeMode {
    match settings.get("theme").and_then(Value::as_str) {
        Some("light") => ThemeMode::Light,
        Some("dark") => ThemeMode::Dark,
        _ => ThemeMode::System,
    }
}

fn theme_setting_name(mode: ThemeMode) -> &'static str {
    match mode {
        ThemeMode::Light => "light",
        ThemeMode::Dark => "dark",
        ThemeMode::System => "auto",
    }
}

fn setting_backdrop(settings: &Map<String, Value>) -> Backdrop {
    let index = settings
        .get("gui_backdrop")
        .and_then(Value::as_u64)
        .unwrap_or(1) as usize;
    Backdrop::from_index(index)
}

fn setting_accent(settings: &Map<String, Value>) -> Option<Hsla> {
    let index = settings
        .get("gui_accent")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    accent_choices().get(index).and_then(|(_, colour)| *colour)
}

fn setting_motion(settings: &Map<String, Value>) -> bool {
    settings
        .get("gui_motion")
        .and_then(Value::as_bool)
        .unwrap_or(true)
}

/// Opens the desktop window. The CLI's `handfree-gui` binary calls this; it returns 0 when the event loop ends.
pub fn run() -> i32 {
    gpui_platform::application().run(|cx: &mut App| {
        fluent_gpui_components::init(cx);
        let saved = crate::settings::load_settings();
        FluentTheme::set_mode(setting_theme(&saved), cx);
        FluentTheme::set_accent(setting_accent(&saved), cx);
        FluentTheme::set_animations_enabled(setting_motion(&saved), cx);
        let bounds = Bounds::centered(None, size(px(1180.0), px(800.0)), cx);
        let backdrop = setting_backdrop(&saved).clamp_supported();
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            window_background: backdrop.to_gpui(),
            titlebar: Some(TitlebarOptions {
                title: Some("handfree".into()),
                appears_transparent: true,
                traffic_light_position: None,
            }),
            window_min_size: Some(size(px(760.0), px(540.0))),
            ..Default::default()
        };
        cx.open_window(options, move |window, cx| {
            FluentTheme::sync_window_appearance(window, cx);
            FluentTheme::set_backdrop_initial(backdrop, window, cx);
            let app = cx.new(AppState::new);
            let focus = app.read(cx).composer.focus_handle(cx);
            window.focus(&focus, cx);
            let observer = app.clone();
            window
                .observe_window_appearance(move |window, cx| {
                    FluentTheme::sync_window_appearance(window, cx);
                    observer.update(cx, |_, cx| cx.notify());
                })
                .detach();
            app
        })
        .detach();
        cx.activate(true);
    });
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn history_records_become_chat_messages() {
        let records = vec![
            json!({"type": "user", "text": "hello"}),
            json!({"type": "thought", "text": "thinking"}),
            json!({"type": "assistant", "text": "hi"}),
            json!({"type": "tool", "name": "bash", "args": {"command": "ls"}}),
            json!({"type": "turn_end", "status": "replied", "summary": ""}),
        ];
        let messages = history_messages(records);
        assert_eq!(messages.len(), 4);
        assert!(messages[0].role == Role::User && messages[0].text == "hello");
        assert!(messages[1].role == Role::Thought && messages[1].text == "thinking");
        assert!(messages[2].role == Role::Assistant && messages[2].text == "hi");
        assert!(messages[3].role == Role::Tool && messages[3].text == "$ ls");
    }

    #[test]
    fn appearance_settings_round_trip() {
        let mut settings = Map::new();
        settings.insert("theme".into(), json!("light"));
        settings.insert("gui_backdrop".into(), json!(4));
        settings.insert("gui_accent".into(), json!(3));
        settings.insert("gui_motion".into(), json!(false));
        assert_eq!(setting_theme(&settings), ThemeMode::Light);
        assert_eq!(setting_backdrop(&settings), Backdrop::AcrylicThin);
        assert_eq!(setting_accent(&settings), accent_choices()[3].1);
        assert!(!setting_motion(&settings));
        assert_eq!(theme_setting_name(ThemeMode::System), "auto");
    }
}
