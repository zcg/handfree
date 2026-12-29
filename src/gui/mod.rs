//! `handfree-gui`: the optional desktop window, built from the same `control::Controller` and session files as
//! the terminal and browser interfaces.
//!
//! This is the first (chat) milestone: Fluent theme + title bar + navigation sidebar of sessions, the live
//! conversation log (streamed from `Controller::listen()`), and a composer box. It is compiled only with
//! `--features gui`; the default single binary does not link GPUI or the component library.
mod md;
mod settings;
mod workbench;

use crate::control::Controller;
use crate::session;
use fluent_gpui_components::{
    ActiveFluentTheme, Backdrop, ButtonStyle, DialogButton, DialogResult, FluentTheme,
    FluentThemeColors, NavItem, NavPaneMode, NavigationView, TextInputEvent, TextInputState,
    ThemeMode, TypeStyle, UI_FONT_FAMILY, auto_suggest_box, button, card, combo_box,
    content_dialog, fluent_text, font_icon, icon_button, navigation_view, progress_bar, rgb_bytes,
    scroll_viewer, text_box, theme_ripple_overlay, title_bar, with_tooltip,
};
use gpui::{
    AnyElement, App, AppContext, Bounds, Context, Entity, Focusable, Hsla, InteractiveElement,
    IntoElement, ParentElement, QuitMode, Render, ScrollHandle, SharedString,
    StatefulInteractiveElement, Styled, Subscription, TitlebarOptions, Window, WindowBounds,
    WindowOptions, div, linear_color_stop, linear_gradient, px, size,
};
use serde_json::{Map, Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;

#[derive(Clone, Copy, PartialEq, Eq)]
enum View {
    Chat,
    Activity,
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

#[derive(Clone, PartialEq)]
struct ChatMessage {
    role: Role,
    text: String,
    /// Unix seconds when the message was sent (0 when the record carries no time).
    at: f64,
}

/// A file attached to the next message: its text goes into the message fenced under its name, a binary or large
/// file is only referenced by its path, and a large pasted text is kept here instead of flooding the input.
#[derive(Clone)]
struct PendingFile {
    name: String,
    path: Option<PathBuf>,
    text: Option<String>,
}

/// One row of the sidebar, built off the UI thread from the sessions on disk.
#[derive(Clone, PartialEq)]
pub(super) struct SessionRow {
    pub path: PathBuf,
    pub title: String,
    pub project: Option<PathBuf>,
    pub asked: f64,
    pub pinned: bool,
    pub archived: bool,
    pub busy: bool,
    pub status: String,
}

fn scan_sessions() -> Vec<SessionRow> {
    let mut rows: Vec<SessionRow> = Vec::new();
    for info in session::all_sessions() {
        if !info.interactive() {
            continue;
        }
        if info.turns == 0 && !info.has_messages {
            continue;
        }
        let archived = crate::config::truthy(info.data.get("archived").unwrap_or(&Value::Null));
        // A `"project": null` in session.json must not hide `cwd`: the session still belongs to its folder.
        let project = info
            .data
            .get("project")
            .and_then(Value::as_str)
            .filter(|p| !p.is_empty())
            .or_else(|| info.data.get("cwd").and_then(Value::as_str))
            .filter(|p| !p.is_empty())
            .map(|p| PathBuf::from(p.strip_prefix("\\\\?\\").unwrap_or(p)));
        let title = if info.title.trim().is_empty() {
            "New conversation".to_string()
        } else {
            info.title.clone()
        };
        let pinned = crate::config::truthy(info.data.get("pinned").unwrap_or(&Value::Null));
        let busy = crate::workbench::locked(&info.path);
        let ended = std::fs::read_to_string(info.path.join(".state").join("workbench.json"))
            .ok()
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
            .and_then(|value| value["outcome"].as_str().map(str::to_string))
            .unwrap_or_default();
        let meta_status = info
            .meta
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let status = if busy {
            "running".to_string()
        } else if !ended.is_empty() && !matches!(ended.as_str(), "replied" | "done") {
            ended
        } else if meta_status == "running" {
            "interrupted".to_string()
        } else {
            String::new()
        };
        rows.push(SessionRow {
            path: info.path,
            title,
            project,
            asked: info.asked,
            pinned,
            archived,
            busy,
            status,
        });
    }
    rows.sort_by(|a, b| {
        a.archived
            .cmp(&b.archived)
            .then_with(|| b.pinned.cmp(&a.pinned))
            .then_with(|| b.asked.total_cmp(&a.asked))
    });
    rows
}

/// Short relative time for a sidebar row ("5m", "3h", "2d", or a date).
pub(super) fn relative_time(asked: f64) -> String {
    let now = crate::home::now();
    let ago = now - asked;
    if asked <= 0.0 {
        return String::new();
    }
    if ago < 60.0 {
        "now".to_string()
    } else if ago < 3600.0 {
        format!("{}m", (ago / 60.0) as i64)
    } else if ago < 86_400.0 {
        format!("{}h", (ago / 3600.0) as i64)
    } else if ago < 30.0 * 86_400.0 {
        format!("{}d", (ago / 86_400.0) as i64)
    } else {
        // civil date from unix seconds (UTC-shifted to local approximated by system offset through time crate-free math)
        let days = (asked / 86_400.0) as i64;
        let (_, month, day) = civil_from_days(days);
        format!("{month}/{day}")
    }
}

/// Howard Hinnant's civil-from-days algorithm: (year, month 1-12, day 1-31) for days since 1970-01-01.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// A conversation left in the background while another one is open: its controller keeps running its turn and
/// its event stream is drained on every pump tick, so the sidebar status, turn notifications and returned
/// drafts stay current without looking at that conversation.
struct LiveSession {
    controller: Arc<Controller>,
    events: Receiver<Value>,
    busy: bool,
}

pub struct AppState {
    cwd: PathBuf,
    sessions: Vec<SessionRow>,
    sessions_fetching: bool,
    last_sessions_scan: Option<std::time::Instant>,
    expanded_groups: std::collections::HashSet<String>,
    /// Groups whose "Show more" was clicked: shows every session of the group in half-open mode.
    /// Kept apart from `expanded_groups`, which says whether a group is open at all.
    expanded_more: std::collections::HashSet<String>,
    groups_mode: u8,
    waiting: Vec<(String, String)>,
    current: Option<PathBuf>,
    open_session_path: Option<PathBuf>,
    loading_history: bool,
    history_refresh_at: Option<std::time::Instant>,
    history_hashes: std::collections::HashMap<PathBuf, (u64, u64)>,
    controller: Option<Arc<Controller>>,
    events: Option<Receiver<Value>>,
    /// Conversations switched away from whose controllers stay alive, keyed by session folder. Their turns keep
    /// running while another conversation is open, and switching back resumes the live reply.
    live: std::collections::HashMap<PathBuf, LiveSession>,
    /// Texts from failed or stopped background turns that have to return to the composer when their
    /// conversation is opened again.
    background_drafts: std::collections::HashMap<PathBuf, String>,
    /// Newest controller event sequence already reflected in `messages`; older events are skipped.
    event_floor: i64,
    messages: Vec<ChatMessage>,
    md_cache: std::collections::HashMap<usize, Vec<md::Block>>,
    message_limit: usize,
    timeline_bounds: std::rc::Rc<std::cell::RefCell<std::collections::HashMap<usize, f32>>>,
    timeline_hover: Option<usize>,
    /// Shared so the prepaint listener can clear it without updating the entity (which would
    /// schedule another frame from inside prepaint).
    pending_scroll_message: std::rc::Rc<std::cell::Cell<Option<usize>>>,
    scroll_to_bottom_pending: bool,
    composer: Entity<TextInputState>,
    composer_expanded: bool,
    restore_draft: Option<String>,
    window_active: bool,
    turn_ok: bool,
    search: Entity<TextInputState>,
    search_text: String,
    view: View,
    activity_tab: usize,
    settings: settings::SettingsState,
    files: Vec<String>,
    files_lower: Vec<String>,
    file_dirs: Vec<String>,
    files_loading: bool,
    files_query: String,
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
    meta_tx: Sender<(PathBuf, Value)>,
    meta_rx: Receiver<(PathBuf, Value)>,
    bg_tx: Sender<workbench::Bg>,
    bg_rx: Receiver<workbench::Bg>,
    effort: String,
    effort_options: Vec<String>,
    effort_open: bool,
    pending_images: Vec<(String, Vec<u8>)>,
    pending_files: Vec<PendingFile>,
    attachment_preview: Option<(String, String)>,
    commands: Vec<(String, String, bool)>,
    commands_fetching: bool,
    meta_last: Option<std::time::Instant>,
    meta_again: bool,
    slash_open: bool,
    slash_index: usize,
    file_suggest_open: bool,
    file_suggest_index: usize,
    delete_confirm: bool,
    show_archived: bool,
    context: String,
    session_title: String,
    lang: Lang,
    assistant_open: bool,
    thought_open: bool,
    tool_open: bool,
    chat_scroll: ScrollHandle,
}

impl AppState {
    fn new(cx: &mut Context<Self>) -> Self {
        let cwd = std::env::current_dir().unwrap_or_default();
        let composer = cx.new(|cx| TextInputState::new("", cx));
        let search = cx.new(|cx| TextInputState::new("", cx));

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
            cx.subscribe(&composer, |this, _, _event: &TextInputEvent, cx| {
                this.update_composer_suggestions(cx);
                cx.notify();
            });

        let mut app = Self {
            cwd: cwd.clone(),
            sessions: Vec::new(),
            sessions_fetching: false,
            last_sessions_scan: None,
            expanded_groups: std::collections::HashSet::new(),
            expanded_more: std::collections::HashSet::new(),
            groups_mode: 0,
            waiting: Vec::new(),
            current: None,
            open_session_path: None,
            loading_history: false,
            history_refresh_at: None,
            history_hashes: std::collections::HashMap::new(),
            controller: None,
            events: None,
            live: std::collections::HashMap::new(),
            background_drafts: std::collections::HashMap::new(),
            event_floor: 0,
            messages: Vec::new(),
            md_cache: std::collections::HashMap::new(),
            message_limit: 60,
            timeline_bounds: std::rc::Rc::new(std::cell::RefCell::new(
                std::collections::HashMap::new(),
            )),
            timeline_hover: None,
            pending_scroll_message: std::rc::Rc::new(std::cell::Cell::new(None)),
            scroll_to_bottom_pending: true,
            composer,
            composer_expanded: false,
            restore_draft: None,
            window_active: true,
            turn_ok: false,
            search,
            search_text: String::new(),
            view: View::Chat,
            activity_tab: 0,
            settings: settings::SettingsState::new(cx),
            files: Vec::new(),
            files_lower: Vec::new(),
            file_dirs: Vec::new(),
            files_loading: false,
            files_query: String::new(),
            expanded: std::collections::HashSet::new(),
            theme_open: false,
            backdrop_open: false,
            provider: String::new(),
            _subscriptions: vec![search_subscription, composer_subscription],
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
            pending_files: Vec::new(),
            attachment_preview: None,
            commands: Vec::new(),
            commands_fetching: false,
            meta_last: None,
            meta_again: false,
            slash_open: false,
            slash_index: 0,
            file_suggest_open: false,
            file_suggest_index: 0,
            delete_confirm: false,
            show_archived: false,
            context: String::new(),
            session_title: "handfree".into(),
            lang: setting_lang(&crate::settings::load_settings()),
            assistant_open: false,
            thought_open: false,
            tool_open: false,
            chat_scroll: ScrollHandle::new(),
        };
        app.sync_hub();
        app.request_commands();
        app.request_sessions();
        // Start on a fresh empty conversation. The session folder exists only so the first message has somewhere
        // to go; an empty one is hidden from the sidebar and never opened again on its own.
        app.new_session();
        // Poll the controller's event stream on the foreground executor; `pump` only wakes GPUI when something
        // arrived, so an idle window costs one timer tick every 60ms.
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(60))
                    .await;
                if this
                    .update(cx, |app, cx| {
                        if app.pump(cx) {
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

    /// The window's text in the current language: English unless the person (or the system) is on Chinese.
    pub(super) fn tr(&self, en: &'static str, zh: &'static str) -> SharedString {
        SharedString::from(self.lang.t(en, zh))
    }

    fn trusted(&self) -> bool {
        crate::settings::trust(&self.cwd) == Some(true)
    }

    /// Builds the slash command list off the UI thread (it scans skills and command folders), so typing "/"
    /// filters an in-memory list instead of reading disk on every keystroke.
    fn request_commands(&mut self) {
        if self.commands_fetching {
            return;
        }
        self.commands_fetching = true;
        let cwd = self.cwd.clone();
        let trusted = self.trusted();
        let sender = self.bg_tx.clone();
        std::thread::spawn(move || {
            let mut items: Vec<(String, String, bool)> = AppState::GUI_COMMANDS
                .iter()
                .map(|(name, about)| (name.to_string(), about.to_string(), false))
                .collect();
            for command in
                crate::usercommands::available(&cwd, trusted, &AppState::GUI_COMMAND_NAMES)
            {
                items.push((command.name, command.description, true));
            }
            let _ = sender.send(workbench::Bg::Commands(items));
        });
    }

    fn request_sessions(&mut self) {
        if self.sessions_fetching {
            return;
        }
        self.sessions_fetching = true;
        self.last_sessions_scan = Some(std::time::Instant::now());
        self.spawn_bg(|| workbench::Bg::Sessions(scan_sessions()));
    }

    fn new_session(&mut self) {
        // Leave the open conversation running in the background: starting a new one must not stop its turn.
        self.stash_controller();
        match session::create(&self.cwd, true, &Map::new(), self.trusted()) {
            Ok(path) => {
                self.current = None;
                self.loading_history = false;
                self.expanded.clear();
                self.open_session(&path);
            }
            Err(error) => {
                self.status = format!("Could not start a session: {error}");
                self.messages.push(ChatMessage {
                    role: Role::System,
                    text: self.status.clone(),
                    at: 0.0,
                });
            }
        }
    }

    /// Opens the native folder picker and switches the window to the chosen folder.
    fn choose_folder(&mut self, cx: &mut Context<Self>) {
        let receiver = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(SharedString::from("Use this folder")),
        });
        cx.spawn(async move |this, cx| {
            let picked = receiver.await;
            if let Ok(Ok(Some(paths))) = picked
                && let Some(path) = paths.into_iter().next()
            {
                let _ = this.update(cx, |app, cx| {
                    app.use_folder(path);
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// Switches to `path`: the newest conversation there opens, or a new one starts in that folder.
    fn use_folder(&mut self, path: PathBuf) {
        if !path.is_dir() {
            self.status = format!("Not a folder: {}", path.display());
            return;
        }
        // The conversation left behind keeps running in the background, as when switching within a folder.
        self.stash_controller();
        self.cwd = path;
        self.current = None;
        self.reset_workbench();
        self.sync_hub();
        self.request_commands();
        self.request_sessions();
        self.view = View::Chat;
        if let Some(info) = session::for_cwd(&self.cwd, false).into_iter().next() {
            self.open_session(&info.path);
        } else {
            self.new_session();
        }
        self.status = format!("Folder: {}", self.cwd.display());
    }

    /// Keeps the embedded workbench hub pointing at this window's folder and open conversation.
    fn sync_hub(&mut self) {
        if let Ok(mut cwd) = self.settings.hub.cwd.lock() {
            *cwd = self.cwd.clone();
        }
        if let Ok(mut current) = self.settings.hub.current.lock() {
            *current = self.controller.clone();
        }
    }

    /// Opens a session in its own project folder, so a new turn and its `@` file mentions use that folder.
    fn open_session_in(&mut self, path: &Path, project: Option<&Path>) {
        if let Some(project) = project.filter(|folder| folder.is_dir())
            && project != self.cwd
        {
            self.cwd = project.to_path_buf();
            self.reset_workbench();
        }
        self.sync_hub();
        self.open_session(path);
    }

    /// Lets go of the open conversation's controller. `close()` stops its watcher thread, which otherwise
    /// keeps the controller, and the parsed transcript it holds, alive for the rest of the process.
    fn release_controller(&mut self) {
        self.events = None;
        self.loading_history = false;
        self.open_session_path = None;
        if let Some(controller) = self.controller.take() {
            controller.close();
        }
    }

    /// Moves a working conversation to the background instead of stopping it, so another conversation can be
    /// opened while this one keeps running its turn. An idle conversation is closed as before: nothing in it
    /// needs to keep working, and switching back reads its saved history from disk.
    fn stash_controller(&mut self) {
        self.loading_history = false;
        self.open_session_path = None;
        let events = self.events.take();
        let Some(controller) = self.controller.take() else {
            return;
        };
        let Some(path) = self.current.clone() else {
            controller.close();
            return;
        };
        if !controller.busy() {
            controller.close();
            return;
        }
        let events = events.unwrap_or_else(|| controller.listen().0);
        if let Some(old) = self.live.insert(
            path,
            LiveSession {
                controller,
                events,
                busy: true,
            },
        ) {
            old.controller.close();
        }
    }

    /// Opens a session: the controller starts the agent (transcript, config, provider) and is built on a
    /// background thread; the history and metadata arrive through `bg_rx` / `meta_rx`.
    fn open_session(&mut self, path: &Path) {
        // Asking for the session already open is not a reason to restart its controller.
        if self.current.as_deref() == Some(path)
            && (self.controller.is_some() || self.loading_history)
        {
            return;
        }
        // The conversation being left keeps running in the background; switching must not interrupt it.
        self.stash_controller();
        self.current = Some(path.to_path_buf());
        self.loading_history = true;
        self.open_session_path = Some(path.to_path_buf());
        self.sync_hub();
        self.messages.clear();
        self.md_cache.clear();
        self.message_limit = 80;
        self.busy = false;
        self.status.clear();
        self.waiting.clear();
        self.expanded.clear();
        self.assistant_open = false;
        self.thought_open = false;
        self.tool_open = false;
        self.event_floor = 0;
        let path = path.to_path_buf();
        let cwd = self.cwd.clone();
        if let Some(live) = self.live.remove(&path) {
            let controller = live.controller;
            let receiver = live.events;
            self.spawn_bg(move || {
                let (history, said, seq) = opening_page(&controller);
                workbench::Bg::Opened {
                    path,
                    controller,
                    receiver,
                    history,
                    said,
                    seq,
                    reused: true,
                }
            });
            return;
        }
        self.spawn_bg(move || match Controller::open(&path, &cwd) {
            Ok(controller) => {
                controller.skip_watch_history();
                let (receiver, _) = controller.listen();
                let (history, said, seq) = opening_page(&controller);
                workbench::Bg::Opened {
                    path,
                    controller,
                    receiver,
                    history,
                    said,
                    seq,
                    reused: false,
                }
            }
            Err(error) => workbench::Bg::OpenFailed(path, error.to_string()),
        });
    }

    /// Requests controller state on a background thread. `Controller::state()` takes the agent lock, which a
    /// running turn holds until it ends; calling it on the UI thread freezes the window for the whole turn.
    fn request_meta(&mut self) {
        if self.meta_fetching {
            self.meta_again = true;
            return;
        }
        if self
            .meta_last
            .is_some_and(|at| at.elapsed() < Duration::from_millis(400))
        {
            self.meta_again = true;
            return;
        }
        let Some(controller) = self.controller.clone() else {
            return;
        };
        self.meta_fetching = true;
        self.meta_last = Some(std::time::Instant::now());
        let sender = self.meta_tx.clone();
        let path = controller.dir.clone();
        std::thread::spawn(move || {
            let _ = sender.send((path, controller.state()));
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
        self.session_title = state["title"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or("New conversation")
            .to_string();
        self.waiting = state["queued_messages"]
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| {
                        let id = item["id"].as_str().unwrap_or_default().to_string();
                        let text = item["text"].as_str().unwrap_or_default().to_string();
                        (!text.is_empty()).then_some((id, text))
                    })
                    .collect()
            })
            .unwrap_or_default();
    }

    fn push_system(&mut self, text: impl Into<String>) {
        self.messages.push(ChatMessage {
            role: Role::System,
            text: text.into(),
            at: 0.0,
        });
    }

    /// Hands what is typed to the session. Returns true when the composer should be cleared: a message that
    /// could not be sent stays in the input, where it can be sent again.
    fn submit(&mut self, text: String, queue: bool, cx: &mut Context<Self>) -> bool {
        let raw = text.trim().to_string();
        let images = self.pending_images.clone();
        let files = self.pending_files.clone();
        if raw.is_empty() && images.is_empty() && files.is_empty() {
            return false;
        }
        let mut outgoing = raw.clone();
        if outgoing.starts_with('/') && !outgoing.starts_with("//") {
            let rest = &outgoing[1..];
            let mut split = rest.splitn(2, char::is_whitespace);
            let name = split.next().unwrap_or("").to_ascii_lowercase();
            let args = split.next().unwrap_or("").trim().to_string();
            if self.run_slash_command(&name, &args, cx, &mut outgoing) {
                return true;
            }
        } else {
            // Inline skill references anywhere in the message expand like the terminal and browser composer.
            let expanded = crate::usercommands::expand_inline(
                &self.cwd,
                &outgoing,
                self.trusted(),
                &Self::GUI_COMMAND_NAMES,
            );
            if expanded != outgoing {
                outgoing = expanded;
            }
        }
        let Some(controller) = self.controller.clone() else {
            self.status = "No session is open.".into();
            return false;
        };
        let composed = self.compose_with_files(&outgoing);
        let busy = controller.busy();
        let mode = if busy || queue { "queue" } else { "steer" };
        match controller.send(&composed, images, mode) {
            Ok(result) => {
                self.pending_images.clear();
                self.pending_files.clear();
                self.busy = true;
                self.status.clear();
                self.turn_ok = false;
                if result == "queued" {
                    self.push_system(self.tr(
                        "Queued · runs after the current turn",
                        "已排队 · 当前回合结束后发送",
                    ));
                }
                self.request_meta();
                if !busy {
                    self.follow_bottom();
                }
                true
            }
            Err(error) => {
                let text = error.to_string();
                self.status = text.clone();
                self.push_system(text);
                false
            }
        }
    }

    /// Built-in slash commands handled by the window itself, with the one-line help shown under "/".
    /// Lines the composer shows before it needs the expand control.
    const COMPOSER_COLLAPSED_LINES: usize = 6;

    pub(super) const GUI_COMMANDS: [(&'static str, &'static str); 19] = [
        ("new", "start a new conversation in this folder"),
        ("model", "switch the model"),
        ("effort", "reasoning effort among those the model takes"),
        ("status", "what this conversation is doing right now"),
        ("context", "how much of the model's context is used"),
        ("rename", "give this session a title"),
        ("fork", "branch this conversation into a new session"),
        ("export", "save this conversation as Markdown"),
        (
            "undo",
            "put files back as they were before your last message",
        ),
        ("copy", "copy the model's last reply"),
        ("stop", "stop the running turn"),
        ("theme", "dark, light or auto"),
        ("folder", "choose another working folder"),
        ("mcp", "list MCP servers"),
        ("skills", "list the skills this folder has"),
        ("settings", "open these settings"),
        ("pin", "pin or unpin this conversation"),
        ("archive", "archive or unarchive this conversation"),
        ("help", "keys and commands"),
    ];
    const GUI_COMMAND_NAMES: [&'static str; 19] = [
        "new", "model", "effort", "status", "context", "rename", "fork", "export", "undo", "copy",
        "stop", "theme", "folder", "mcp", "skills", "settings", "pin", "archive", "help",
    ];

    /// Every slash command the composer offers: the window's own first, then the message commands (built-in
    /// /init and /review, the person's command files and the folder's skills).
    pub(super) fn slash_command_items(&self) -> Vec<(String, String, bool)> {
        if self.commands.is_empty() {
            return Self::GUI_COMMANDS
                .iter()
                .map(|(name, about)| (name.to_string(), about.to_string(), false))
                .collect();
        }
        self.commands.clone()
    }

    /// Runs a slash command typed into the composer. Returns true when the window handled it (the text is not
    /// sent); false when `outgoing` holds the prompt to send (a message command such as /review or /init).
    fn run_slash_command(
        &mut self,
        name: &str,
        args: &str,
        cx: &mut Context<Self>,
        outgoing: &mut String,
    ) -> bool {
        let reply = |this: &mut Self, text: String| {
            this.status = String::new();
            this.push_system(text);
        };
        match name {
            "pin" => {
                let pinned = self
                    .sessions
                    .iter()
                    .find(|row| self.current.as_deref() == Some(row.path.as_path()))
                    .is_some_and(|row| row.pinned);
                self.set_current_flag("pinned", !pinned);
                true
            }
            "archive" => {
                let archived = self
                    .sessions
                    .iter()
                    .find(|row| self.current.as_deref() == Some(row.path.as_path()))
                    .is_some_and(|row| row.archived);
                self.set_current_flag("archived", !archived);
                true
            }
            "help" => {
                let mut lines = vec!["Keys and commands:".to_string()];
                for (command, about) in Self::GUI_COMMANDS {
                    lines.push(format!("/{command} — {about}"));
                }
                for (command, about, _) in self
                    .slash_command_items()
                    .into_iter()
                    .skip(Self::GUI_COMMANDS.len())
                {
                    lines.push(format!("/{command} — {about} (sent to the model)"));
                }
                reply(self, lines.join("\n"));
                true
            }
            "new" => {
                self.new_session();
                true
            }
            "model" => {
                if args.is_empty() {
                    reply(
                        self,
                        format!(
                            "Model: {} ({}). Usage: /model <name>",
                            self.model, self.provider
                        ),
                    );
                } else {
                    self.apply_model(args);
                }
                true
            }
            "effort" => {
                if args.is_empty() {
                    reply(
                        self,
                        format!(
                            "Reasoning effort: {}. Available: {}",
                            self.effort,
                            self.effort_options.join(", ")
                        ),
                    );
                } else {
                    self.apply_effort(args);
                }
                true
            }
            "theme" => {
                let mode = match args.to_ascii_lowercase().as_str() {
                    "dark" => Some(ThemeMode::Dark),
                    "light" => Some(ThemeMode::Light),
                    "auto" | "system" => Some(ThemeMode::System),
                    _ => None,
                };
                match mode {
                    Some(mode) => {
                        FluentTheme::set_mode(mode, cx);
                        let _ =
                            crate::settings::save_setting("theme", json!(theme_setting_name(mode)));
                        self.status = format!("Theme: {}", theme_setting_name(mode));
                    }
                    None => reply(self, "Usage: /theme dark | light | auto".into()),
                }
                true
            }
            "status" => {
                let busy = if self.busy { "working" } else { "idle" };
                let waiting = if self.waiting.is_empty() {
                    String::new()
                } else {
                    format!(
                        "\nQueued: {}",
                        self.waiting
                            .iter()
                            .map(|(_, text)| truncate_title(text, 40))
                            .collect::<Vec<_>>()
                            .join(" / ")
                    )
                };
                reply(
                    self,
                    format!(
                        "{busy} · {}\nModel: {} ({})\nEffort: {}\nContext: {}\nFolder: {}{waiting}",
                        self.session_title,
                        self.model,
                        self.provider,
                        self.effort,
                        if self.context.is_empty() {
                            "-"
                        } else {
                            &self.context
                        },
                        self.cwd.display()
                    ),
                );
                true
            }
            "context" => {
                reply(
                    self,
                    format!(
                        "Context: {}\nModel: {} · effort {}\nContext window and compaction live under Settings → Context.",
                        if self.context.is_empty() {
                            "unknown"
                        } else {
                            &self.context
                        },
                        self.model,
                        self.effort
                    ),
                );
                true
            }
            "rename" => {
                if args.is_empty() {
                    reply(self, "Usage: /rename <title>".into());
                } else {
                    self.rename_session(args);
                }
                true
            }
            "fork" => {
                self.fork_session();
                true
            }
            "export" => {
                self.export_markdown();
                true
            }
            "undo" => {
                self.undo_files();
                true
            }
            "copy" => {
                if let Some(last) = self
                    .messages
                    .iter()
                    .rev()
                    .find(|message| message.role == Role::Assistant && !message.text.is_empty())
                {
                    cx.write_to_clipboard(gpui::ClipboardItem::new_string(last.text.clone()));
                    self.status = "Copied the last reply.".into();
                } else {
                    reply(self, "Nothing to copy yet.".into());
                }
                true
            }
            "stop" => {
                self.stop();
                true
            }
            "folder" => {
                self.choose_folder(cx);
                true
            }
            "mcp" => {
                let servers = crate::mcp::servers(&self.settings.values);
                let text = if servers.is_empty() {
                    "No MCP servers configured. Add one under Settings → MCP servers.".to_string()
                } else {
                    servers
                        .iter()
                        .map(|(name, spec)| format!("/{name} — {}", crate::mcp::describe(spec)))
                        .collect::<Vec<_>>()
                        .join("\n")
                };
                reply(self, text);
                true
            }
            "skills" => {
                let list = crate::skills::skills(&self.cwd, self.trusted());
                let text = if list.is_empty() {
                    "No skills found for this folder.".to_string()
                } else {
                    list.iter()
                        .map(|skill| format!("{} — {}", skill.name, skill.description))
                        .collect::<Vec<_>>()
                        .join("\n")
                };
                reply(self, text);
                true
            }
            "settings" => {
                self.open_settings(None, cx);
                true
            }
            _ => {
                let full = if args.is_empty() {
                    format!("/{name}")
                } else {
                    format!("/{name} {args}")
                };
                if let Some(expanded) = crate::usercommands::expand(
                    &self.cwd,
                    &full,
                    self.trusted(),
                    &Self::GUI_COMMAND_NAMES,
                ) {
                    *outgoing = expanded;
                    return false;
                }
                if name.is_empty() || name.contains('/') {
                    return false;
                }
                let message = format!(
                    "/{name} is not a command here. Type / to see them, or start with a space to send it to the model as it is."
                );
                self.status = message.clone();
                reply(self, message);
                true
            }
        }
    }

    /// What the composer offers while typing: "/" lists slash commands, "@" lists project files.
    pub(super) fn update_composer_suggestions(&mut self, cx: &mut Context<Self>) {
        let text = self.composer.read(cx).text().to_string();
        let trimmed = text.trim_start();
        if trimmed.starts_with('/')
            && !trimmed.contains(char::is_whitespace)
            && !trimmed.contains('\n')
        {
            let word = trimmed[1..].to_ascii_lowercase();
            self.slash_open = true;
            self.file_suggest_open = false;
            self.slash_index = self
                .slash_index
                .min(self.slash_matches(&word).len().saturating_sub(1));
        } else if let Some((start, query)) = mention_query(&text) {
            let _ = start;
            self.slash_open = false;
            self.file_suggest_open = true;
            if self.files.is_empty() && !self.files_loading {
                self.load_files();
            }
            self.file_suggest_index = self
                .file_suggest_index
                .min(self.file_matches(&query).len().saturating_sub(1));
        } else {
            self.slash_open = false;
            self.file_suggest_open = false;
            self.slash_index = 0;
            self.file_suggest_index = 0;
        }
    }

    pub(super) fn slash_matches(&self, word: &str) -> Vec<(String, String, bool)> {
        self.slash_command_items()
            .into_iter()
            .filter(|(name, _, _)| name.to_ascii_lowercase().starts_with(word))
            .collect()
    }

    pub(super) fn file_matches(&self, query: &str) -> Vec<String> {
        let needle = query.to_ascii_lowercase();
        let mut out: Vec<String> = self
            .file_dirs
            .iter()
            .filter(|dir| needle.is_empty() || dir.to_ascii_lowercase().contains(&needle))
            .take(30)
            .cloned()
            .collect();
        let empty = needle.is_empty();
        let mut matched: Vec<(u8, usize, usize)> = Vec::new();
        for (index, lower) in self.files_lower.iter().enumerate() {
            if !empty && !lower.contains(&needle) {
                continue;
            }
            let rank = if empty {
                0u8
            } else {
                let base = lower.rsplit('/').next().unwrap_or(lower.as_str());
                if base.starts_with(&needle) {
                    0
                } else if lower.starts_with(&needle) {
                    1
                } else {
                    2
                }
            };
            matched.push((rank, lower.len(), index));
            if matched.len() >= 400 && empty {
                break;
            }
        }
        matched.sort_unstable_by_key(|(rank, len, _)| (*rank, *len));
        for (_, _, index) in matched.into_iter().take(50) {
            if let Some(file) = self.files.get(index) {
                out.push(file.clone());
            }
        }
        out.truncate(80);
        out
    }

    /// Accepts the highlighted suggestion: replaces the "/word" or "@query" with the chosen command or path.
    pub(super) fn accept_suggestion(
        &mut self,
        index: Option<usize>,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.slash_open {
            let word = self
                .composer
                .read(cx)
                .text()
                .trim_start()
                .trim_start_matches('/')
                .to_ascii_lowercase();
            let matches = self.slash_matches(&word);
            let Some((name, _, is_message)) =
                matches.get(index.unwrap_or(self.slash_index)).cloned()
            else {
                return false;
            };
            if is_message {
                self.composer
                    .update(cx, |state, cx| state.set_text(format!("/{name} "), cx));
                self.slash_open = false;
                return true;
            }
            self.composer.update(cx, |state, cx| state.clear(cx));
            self.slash_open = false;
            self.slash_index = 0;
            if let Some((command, about)) = Self::GUI_COMMANDS
                .iter()
                .find(|(command, _)| *command == name.as_str())
            {
                let _ = about;
                self.run_slash_command(command, "", cx, &mut String::new());
            } else {
                self.run_slash_command(&name, "", cx, &mut String::new());
            }
            return true;
        }
        if self.file_suggest_open {
            let text = self.composer.read(cx).text().to_string();
            let Some((start, _)) = mention_query(&text) else {
                return false;
            };
            let matches =
                self.file_matches(&mention_query(&text).map(|(_, q)| q).unwrap_or_default());
            let Some(path) = matches
                .get(index.unwrap_or(self.file_suggest_index))
                .cloned()
            else {
                return false;
            };
            let before = &text[..start];
            let after = &text[start..];
            let end = after.find(char::is_whitespace).unwrap_or(after.len());
            let rest = &after[end..];
            let next = format!("{before}@{path} {rest}");
            self.composer
                .update(cx, |state, cx| state.set_text(next, cx));
            self.file_suggest_open = false;
            return true;
        }
        false
    }

    /// Says a turn is done: a system notification or a bell, when the person is in another window and the
    /// `notify` setting allows it. `"off"` silences both; `"bell"` only beeps; anything else notifies.
    fn notify_turn_end(&mut self) {
        let title = self.session_title.clone();
        self.notify_done(&title);
    }

    fn notify_done(&self, session_title: &str) {
        if self.window_active || crate::platform::notify::foreground_owned() {
            return;
        }
        let setting = crate::settings::load_settings()
            .get("notify")
            .and_then(Value::as_str)
            .unwrap_or("system")
            .to_string();
        if setting == "off" {
            return;
        }
        if setting == "bell" {
            crate::platform::notify::beep();
            return;
        }
        let title = if session_title.is_empty() || session_title == "New conversation" {
            "Freehand".to_string()
        } else {
            session_title.to_string()
        };
        let body = self.tr("The model is done.", "模型已完成回复。");
        crate::platform::notify::notify(&title, &body);
    }

    /// Takes a queued message back: removed from the queue; with `edit`, its text goes into the composer so
    /// it can be changed and sent again.
    fn take_back_queued(&mut self, queue_id: &str, text: &str, edit: bool, cx: &mut Context<Self>) {
        let Some(controller) = &self.controller else {
            return;
        };
        match controller.unqueue(text, queue_id) {
            Ok(()) => {
                if queue_id.is_empty() {
                    if let Some(at) = self.waiting.iter().rposition(|(_, t)| t == text) {
                        self.waiting.remove(at);
                    }
                } else {
                    self.waiting.retain(|(id, _)| id != queue_id);
                }
                if edit {
                    let current = self.composer.read(cx).text().to_string();
                    let next = if current.trim().is_empty() {
                        text.to_string()
                    } else {
                        format!(
                            "{text}
{current}"
                        )
                    };
                    self.composer
                        .update(cx, |state, cx| state.set_text(next, cx));
                    self.status.clear();
                } else {
                    self.status = self.tr("Removed from the queue", "已从队列移除").into();
                }
            }
            Err(error) => {
                self.status = error.to_string();
            }
        }
        self.request_meta();
    }

    fn stop(&mut self) {
        if let Some(controller) = &self.controller {
            controller.interrupt();
            self.status = "Stopping…".into();
        }
    }

    /// Drains controller events into the message list; true when anything changed.
    fn pump(&mut self, cx: &mut Context<Self>) -> bool {
        let mut changed = false;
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
        while let Ok((path, state)) = self.meta_rx.try_recv() {
            self.meta_fetching = false;
            if self.current.as_deref() == Some(path.as_path()) {
                self.apply_state(&state);
                changed = true;
            }
        }
        // Background results go first: a freshly opened page sets the event cursor and message list that the
        // events drained immediately after it must build on.
        while let Ok(item) = self.bg_rx.try_recv() {
            if self.apply_bg(item) {
                changed = true;
            }
        }
        let mut events = Vec::new();
        if let Some(receiver) = &self.events {
            while let Ok(event) = receiver.try_recv() {
                events.push(event);
            }
        }
        let had_events = !events.is_empty();
        changed |= had_events;
        // Streaming content only follows the bottom while the person was already there: scrolled up
        // to read earlier messages, the view stays put as new text arrives.
        let was_at_bottom = self.chat_near_bottom();
        for event in events {
            self.apply_event(event);
        }
        if had_events && was_at_bottom && self.view == View::Chat {
            self.follow_bottom();
        }
        if had_events || self.meta_again {
            self.meta_again = false;
            self.request_meta();
        }
        while let Ok(message) = self.settings.rx.try_recv() {
            self.apply_settings_msg(message, cx);
            changed = true;
        }
        if self.drain_background() {
            changed = true;
        }
        if let Some(draft) = self.restore_draft.take() {
            let current = self.composer.read(cx).text().to_string();
            let next = if current.trim().is_empty() {
                draft
            } else {
                format!(
                    "{draft}
{current}"
                )
            };
            self.composer
                .update(cx, |state, cx| state.set_text(next, cx));
            changed = true;
        }
        if self
            .last_sessions_scan
            .is_none_or(|at| at.elapsed() >= Duration::from_secs(45))
        {
            self.request_sessions();
        }
        if self
            .history_refresh_at
            .is_none_or(|at| at.elapsed() >= Duration::from_millis(1200))
        {
            self.request_history_check();
        }
        if self.scroll_to_bottom_pending {
            self.scroll_to_bottom_pending = false;
            self.chat_scroll.scroll_to_bottom();
        }
        changed
    }

    /// Drains the event streams of conversations left in the background. Their turns keep running in their
    /// controllers; this tracks only what the window shows about them: busy state for the sidebar, texts from
    /// failed or stopped turns that go back to the composer, and the finished-turn notification.
    fn drain_background(&mut self) -> bool {
        let paths: Vec<PathBuf> = self.live.keys().cloned().collect();
        let mut changed = false;
        let mut refresh_sessions = false;
        let mut finished: Vec<PathBuf> = Vec::new();
        let mut done: Vec<PathBuf> = Vec::new();
        for path in paths {
            let Some(live) = self.live.get_mut(&path) else {
                continue;
            };
            let mut started = false;
            let mut ended = false;
            let mut title_changed = false;
            while let Ok(event) = live.events.try_recv() {
                match event["type"].as_str().unwrap_or_default() {
                    "user" => {
                        live.busy = true;
                        started = true;
                    }
                    "turn_end" => {
                        live.busy = false;
                        ended = true;
                        let status = event["status"].as_str().unwrap_or("replied");
                        if matches!(status, "replied" | "done") {
                            finished.push(path.clone());
                        }
                    }
                    "idle" => {
                        // The controller's work loop is over: no queued follow-up will start, so this
                        // conversation no longer needs a live controller in the background.
                        live.busy = false;
                        ended = true;
                        done.push(path.clone());
                    }
                    "title" => title_changed = true,
                    "returned" | "unsent" => {
                        let texts: Vec<String> = event["texts"]
                            .as_array()
                            .map(|items| {
                                items
                                    .iter()
                                    .filter_map(Value::as_str)
                                    .map(str::to_string)
                                    .collect()
                            })
                            .unwrap_or_default();
                        if !texts.is_empty() {
                            let entry = self.background_drafts.entry(path.clone()).or_default();
                            if !entry.is_empty() {
                                entry.push('\n');
                            }
                            entry.push_str(&texts.join("\n"));
                            changed = true;
                        }
                    }
                    _ => {}
                }
            }
            if started || ended {
                let busy = live.busy;
                self.set_session_busy(&path, busy);
                refresh_sessions = true;
                changed = true;
            }
            if title_changed {
                refresh_sessions = true;
            }
        }
        for path in done {
            if let Some(live) = self.live.remove(&path) {
                live.controller.close();
                changed = true;
            }
        }
        if refresh_sessions {
            self.request_sessions();
        }
        for path in finished {
            let title = session::info(&path)
                .map(|info| info.title)
                .unwrap_or_default();
            self.notify_done(&title);
        }
        changed
    }

    fn set_session_busy(&mut self, path: &Path, busy: bool) {
        for row in &mut self.sessions {
            if row.path == path {
                row.busy = busy;
                if busy {
                    row.status = "running".into();
                } else if row.status == "running" {
                    row.status.clear();
                }
            }
        }
    }

    /// Asks the chat to follow the newest message on the next pump tick, instead of jumping down on every
    /// metadata or session refresh (which is what made a scrolled-up view spring back).
    fn follow_bottom(&mut self) {
        self.scroll_to_bottom_pending = true;
    }

    /// Whether the chat is at (or very near) its bottom, where a newly arrived message should follow.
    fn chat_near_bottom(&self) -> bool {
        let offset = f32::from(self.chat_scroll.offset().y);
        let max = f32::from(self.chat_scroll.max_offset().y).abs();
        max <= 1.0 || offset <= -max + 48.0
    }

    /// Another interface (the terminal, the browser) may write to the open conversation: when the journal or the
    /// transcript changed since the last look, the history is read again off the UI thread and replaces the list.
    fn request_history_check(&mut self) {
        self.history_refresh_at = Some(std::time::Instant::now());
        if self.loading_history {
            return;
        }
        let Some(dir) = self.current.clone() else {
            return;
        };
        if self.busy || self.view != View::Chat {
            return;
        }
        let stamp = |path: PathBuf| -> Option<(u64, usize)> {
            let meta = std::fs::metadata(path).ok()?;
            let modified = meta
                .modified()
                .ok()?
                .duration_since(std::time::UNIX_EPOCH)
                .ok()?
                .as_nanos() as u64;
            Some((modified, meta.len() as usize))
        };
        let current = (
            stamp(dir.join("log").join("journal.jsonl")),
            stamp(dir.join("transcript.json")),
            stamp(dir.join(".state").join("meta.json")),
        );
        let known = self.history_hashes.get(&dir).copied();
        let encoded = (
            current
                .0
                .map(|(m, l)| m ^ (l as u64).rotate_left(17))
                .unwrap_or(0),
            current
                .1
                .map(|(m, l)| m ^ (l as u64).rotate_left(17))
                .unwrap_or(0)
                ^ current
                    .2
                    .map(|(m, l)| m ^ (l as u64).rotate_left(17))
                    .unwrap_or(0),
        );
        if known == Some(encoded) {
            return;
        }
        self.history_hashes.insert(dir.clone(), encoded);
        let Some(controller) = self.controller.clone() else {
            return;
        };
        let path = dir.clone();
        let sender = self.bg_tx.clone();
        std::thread::spawn(move || {
            // One bounded page (420 journal lines / 512 KB), not the whole session: a large session rebuilt
            // in full on every tick would keep hundreds of megabytes alive between updates. The live reply, when
            // another window is streaming it, comes with the page so reopening mid-reply shows what was written.
            let (records, said, seq) = opening_page(&controller);
            let _ = sender.send(workbench::Bg::History {
                path,
                records,
                said,
                seq,
            });
        });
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
                    at: 0.0,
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
                    at: 0.0,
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

    /// Opens the native file picker and attaches the chosen files (images, text contents, or path references).
    fn attach_files(&mut self, cx: &mut Context<Self>) {
        let receiver = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some(SharedString::from("Attach")),
        });
        cx.spawn(async move |this, cx| {
            let picked = receiver.await;
            if let Ok(Ok(Some(paths))) = picked {
                let _ = this.update(cx, |app, cx| {
                    for path in paths {
                        app.add_attachment(path);
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// Ctrl+V in the composer: an image on the clipboard becomes an attachment, a very large text becomes a
    /// clickable placeholder instead of flooding the input, anything else is left to the normal paste.
    fn paste_into_composer(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let composer_focus = self.composer.read(cx).focus_handle(cx);
        if !composer_focus.is_focused(window) {
            return false;
        }
        if let Some(bytes) = crate::platform::read_clipboard_image() {
            let number = self.pending_images.len() + 1;
            self.attach_image_bytes(format!("Clipboard {number}.png"), bytes);
            cx.notify();
            return true;
        }
        if let Some(item) = cx.read_from_clipboard()
            && let Some(text) = item.text()
            && text.chars().count() > 2000
        {
            self.attach_pasted_text(text);
            cx.notify();
            return true;
        }
        false
    }

    fn attach_image_bytes(&mut self, name: String, bytes: Vec<u8>) {
        if bytes.len() > 20_000_000 {
            self.status = format!("{name} is larger than 20 MB and was not attached.");
            return;
        }
        self.pending_images.push((name.clone(), bytes));
    }

    fn attach_pasted_text(&mut self, text: String) {
        let chars = text.chars().count();
        let name = format!("Pasted text · {chars} chars");
        self.pending_files.push(PendingFile {
            name,
            path: None,
            text: Some(text),
        });
        self.status = format!("Pasted {chars} characters as an attachment; click it to view.");
    }

    fn add_attachment(&mut self, path: PathBuf) {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "file".to_string());
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "gif" | "webp") {
            match std::fs::read(&path) {
                Ok(bytes) => self.attach_image_bytes(name, bytes),
                Err(error) => self.status = format!("Could not read {name}: {error}"),
            }
            return;
        }
        let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        let textish = matches!(
            ext.as_str(),
            "txt"
                | "md"
                | "markdown"
                | "rst"
                | "log"
                | "csv"
                | "tsv"
                | "json"
                | "jsonl"
                | "yaml"
                | "yml"
                | "toml"
                | "ini"
                | "cfg"
                | "conf"
                | "xml"
                | "html"
                | "htm"
                | "css"
                | "js"
                | "mjs"
                | "cjs"
                | "jsx"
                | "ts"
                | "tsx"
                | "py"
                | "rb"
                | "go"
                | "rs"
                | "java"
                | "kt"
                | "swift"
                | "c"
                | "h"
                | "cc"
                | "cpp"
                | "hpp"
                | "cs"
                | "php"
                | "lua"
                | "r"
                | "sql"
                | "sh"
                | "bash"
                | "zsh"
                | "ps1"
                | "bat"
                | "vue"
                | "svelte"
                | "tex"
                | "diff"
                | "patch"
                | "proto"
                | "gradle"
                | "cmake"
        );
        if textish
            && size <= 200_000
            && let Ok(bytes) = std::fs::read(&path)
            && !bytes.contains(&0)
        {
            let text = String::from_utf8_lossy(&bytes).into_owned();
            self.pending_files.push(PendingFile {
                name,
                path: Some(path),
                text: Some(text),
            });
            self.status = format!(
                "{} attachment(s)",
                self.pending_images.len() + self.pending_files.len()
            );
            return;
        }
        self.pending_files.push(PendingFile {
            name,
            path: Some(path),
            text: None,
        });
        self.status = format!(
            "{} attachment(s)",
            self.pending_images.len() + self.pending_files.len()
        );
    }

    /// The text sent to the model: attached text files fenced under their names, other files by their path.
    fn compose_with_files(&self, text: &str) -> String {
        let mut blocks: Vec<String> = Vec::new();
        for file in &self.pending_files {
            if let Some(content) = &file.text {
                let longest = content
                    .match_indices('`')
                    .map(|(at, _)| content[at..].chars().take_while(|c| *c == '`').count())
                    .max()
                    .unwrap_or(0)
                    .max(2);
                let fence = "`".repeat(longest + 1);
                let ext = file
                    .name
                    .rsplit_once('.')
                    .map(|(_, ext)| ext.to_ascii_lowercase())
                    .unwrap_or_default();
                blocks.push(format!(
                    "{}:\n{fence}{}\n{}\n{fence}",
                    file.name,
                    ext,
                    content.trim_end_matches('\n')
                ));
            } else if let Some(path) = &file.path {
                let shown = path.display().to_string();
                if shown.chars().any(char::is_whitespace) {
                    blocks.push(json!(shown).to_string());
                } else {
                    blocks.push(shown);
                }
            }
        }
        let mut parts: Vec<String> = vec![text.trim().to_string()];
        parts.extend(blocks);
        parts
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n")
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

    /// Pins, unpins, archives or unarchives the open conversation (the same flags the browser workbench
    /// writes to `session.json`).
    fn set_current_flag(&mut self, name: &str, on: bool) {
        let Some(dir) = self.current.clone() else {
            return;
        };
        match session::set_flag(&dir, name, on) {
            Ok(()) => {
                self.status = match (name, on) {
                    ("pinned", true) => self.tr("Pinned to the top", "已置顶").to_string(),
                    ("pinned", false) => self.tr("Unpinned", "已取消置顶").to_string(),
                    ("archived", true) => self
                        .tr(
                            "Archived · hidden from the list (see Archived conversations)",
                            "已归档 · 已从列表隐藏（见“已归档会话”）",
                        )
                        .to_string(),
                    _ => self.tr("Unarchived", "已取消归档").to_string(),
                };
                self.request_sessions();
            }
            Err(error) => {
                self.status = format!("Could not update the session: {error}");
            }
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
                self.request_sessions();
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
            let dir = controller.dir.clone();
            if let Some(live) = self.live.remove(&dir) {
                live.controller.close();
            }
            self.background_drafts.remove(&dir);
            match session::trash(&controller.dir) {
                Ok(_) => {
                    self.release_controller();
                    self.current = None;
                    self.sync_hub();
                    self.messages.clear();
                    self.request_sessions();
                    if let Some(info) = session::for_cwd(&self.cwd, false).into_iter().next() {
                        self.open_session(&info.path);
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
                        at: 0.0,
                    });
                }
            }
        }
        self.delete_confirm = false;
    }

    fn close_streams(&mut self) {
        self.assistant_open = false;
        self.thought_open = false;
        self.tool_open = false;
    }

    fn apply_event(&mut self, event: Value) {
        let kind = event["type"].as_str().unwrap_or_default();
        if let Some(seq) = event["seq"].as_i64() {
            // Returned follow-ups exist only as events, never in the history page, so they must still be
            // restored even when the page was taken after them.
            if seq <= self.event_floor && !matches!(kind, "returned" | "unsent") {
                return;
            }
            self.event_floor = self.event_floor.max(seq);
        }
        match kind {
            "user" => {
                let text = event["text"].as_str().unwrap_or_default().to_string();
                if !text.is_empty() {
                    let at = event["at"].as_f64().unwrap_or_else(crate::home::now);
                    self.messages.push(ChatMessage {
                        role: Role::User,
                        text,
                        at,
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
                    if let Some(index) = self.messages.len().checked_sub(1) {
                        self.md_cache.remove(&index);
                    }
                    return;
                }
                self.close_streams();
                self.assistant_open = true;
                self.messages.push(ChatMessage {
                    role: Role::Assistant,
                    text: delta.to_string(),
                    at: 0.0,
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
                    at: 0.0,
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
                    at: crate::home::now(),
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
                let output = event["output"].as_str().unwrap_or_default();
                if let Some(last) = self
                    .messages
                    .iter_mut()
                    .rev()
                    .find(|message| message.role == Role::Tool)
                {
                    let first_line = output.lines().next().unwrap_or("");
                    if !output.trim().is_empty()
                        && (first_line.is_empty() || !last.text.contains(first_line))
                    {
                        if !last.text.ends_with('\n') {
                            last.text.push('\n');
                        }
                        last.text
                            .push_str(truncate_body(output.trim_end(), 2000).as_str());
                    }
                    if !last.text.ends_with('\n') {
                        last.text.push('\n');
                    }
                    last.text.push_str(if ok { "✓ done" } else { "✗ failed" });
                }
                self.tool_open = false;
            }
            "turn_end" => {
                self.busy = false;
                if self.status.starts_with("Stopping") {
                    self.status.clear();
                }
                self.waiting.clear();
                self.request_sessions();
                self.close_streams();
                let status = event["status"].as_str().unwrap_or("replied");
                if matches!(status, "replied" | "done") {
                    self.notify_turn_end();
                }
                let summary = event["summary"].as_str().unwrap_or_default();
                if !summary.is_empty() {
                    self.messages.push(ChatMessage {
                        role: Role::System,
                        text: summary.to_string(),
                        at: 0.0,
                    });
                } else if status != "replied" {
                    self.messages.push(ChatMessage {
                        role: Role::System,
                        text: format!("Turn ended: {status}"),
                        at: 0.0,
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
            "external" => {
                let light = event["light"].as_bool().unwrap_or(false);
                if !light
                    && let Some(items) = event["history"].as_array()
                    && !items.is_empty()
                {
                    let rebuilt = history_messages(items.clone());
                    if rebuilt != self.messages {
                        self.messages = rebuilt;
                        self.md_cache.clear();
                        self.follow_bottom();
                    }
                }
                let done = event["done"].as_bool().unwrap_or(true);
                if done {
                    if self.status.starts_with("Working in another") {
                        self.status.clear();
                    }
                } else {
                    self.status = "Working in another window…".into();
                }
                // Read the bounded page on the next pump tick instead of trusting an unbounded payload.
                self.history_refresh_at = None;
                self.request_sessions();
            }
            "compaction" => {
                if let Some(note) = event["note"].as_str() {
                    self.messages.push(ChatMessage {
                        role: Role::System,
                        text: note.to_string(),
                        at: 0.0,
                    });
                }
            }
            "note" => {
                if let Some(text) = event["text"].as_str() {
                    self.messages.push(ChatMessage {
                        role: Role::System,
                        text: text.to_string(),
                        at: 0.0,
                    });
                }
            }
            "title" => {
                if let Some(title) = event["title"].as_str() {
                    self.session_title = title.to_string();
                    self.request_sessions();
                }
            }
            "delivered" => {
                let text = event["text"].as_str().unwrap_or_default();
                if let Some(at) = self.waiting.iter().position(|(_, t)| t == text) {
                    self.waiting.remove(at);
                }
            }
            "unqueued" => {
                if let Some(state) = event.get("state") {
                    self.apply_state(state);
                }
            }
            "returned" | "unsent" => {
                let texts: Vec<String> = event["texts"]
                    .as_array()
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(Value::as_str)
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
                if !texts.is_empty() {
                    // A follow-up the failed or stopped turn never took is not lost: it goes back into the
                    // composer, where it can be sent again (applied by `pump`, which has the context).
                    let joined = texts.join(
                        "
",
                    );
                    self.restore_draft = Some(joined.clone());
                    self.messages.push(ChatMessage {
                        role: Role::System,
                        text: format!(
                            "Not sent · back in the input: {}",
                            truncate_title(&joined, 160)
                        ),
                        at: 0.0,
                    });
                }
            }
            "queue_changed" => {
                if let Some(state) = event.get("state") {
                    self.apply_state(state);
                }
            }
            _ => {}
        }
    }
}

/// The newest history page paired with the reply still streaming and the controller event cursor that goes with
/// it. Events at or below that cursor are already part of the page and must not be applied again.
fn opening_page(controller: &Controller) -> (Vec<Value>, String, i64) {
    match controller.opening_history(true) {
        Some(page) => (
            page["history"].as_array().cloned().unwrap_or_default(),
            page["said"].as_str().unwrap_or_default().to_string(),
            page["seq"].as_i64().unwrap_or(0),
        ),
        None => (
            controller
                .page_history("")
                .map(|(records, _, _)| records)
                .unwrap_or_default(),
            String::new(),
            0,
        ),
    }
}

/// The journal's web/control records as the chat's messages (the same shapes `/api/sessions/:id/history` returns).
fn history_messages(records: Vec<Value>) -> Vec<ChatMessage> {
    let mut messages: Vec<ChatMessage> = Vec::new();
    for record in records {
        let kind = record["type"].as_str().unwrap_or_default();
        let text = match kind {
            "user" | "shared" => record["text"].as_str().unwrap_or_default(),
            "assistant" | "thought" => record["text"].as_str().unwrap_or_default(),
            "tool" => {
                let name = record["name"].as_str().unwrap_or("tool");
                let command = record["args"]["command"].as_str().unwrap_or("");
                let mut text = if command.is_empty() {
                    name.to_string()
                } else {
                    format!("$ {command}")
                };
                if let Some(output) = record["output"].as_str().filter(|o| !o.trim().is_empty()) {
                    text.push('\n');
                    text.push_str(&truncate_body(output.trim_end(), 2000));
                }
                if record["done"].as_bool() == Some(true) {
                    let ok = record["ok"].as_bool().unwrap_or(true);
                    text.push('\n');
                    text.push_str(if ok { "✓ done" } else { "✗ failed" });
                }
                messages.push(ChatMessage {
                    role: Role::Tool,
                    text,
                    at: record["at"].as_f64().unwrap_or(0.0),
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
        // A turn written in steps (assistant text, reasoning, assistant again) reads as one message of its kind.
        if matches!(role, Role::Assistant | Role::Thought)
            && let Some(last) = messages.last_mut()
            && last.role == role
        {
            last.text.push('\n');
            last.text.push_str(text);
            continue;
        }
        let at = record["at"].as_f64().unwrap_or(0.0);
        messages.push(ChatMessage {
            role,
            text: text.to_string(),
            at,
        });
    }
    messages
}

impl Render for AppState {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.window_active = window.is_window_active();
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
        let tb = title_bar("handfree-titlebar", "Freehand")
            .subtitle(subtitle)
            .tall(true)
            .trailing(theme_toggle)
            .on_pane_toggle(|window, cx| NavigationView::toggle_pane("handfree-nav", window, cx))
            .show_pane_toggle(true);

        let needle = self.search_text.trim().to_lowercase();
        let matches_needle = |row: &SessionRow| -> bool {
            needle.is_empty()
                || row.title.to_lowercase().contains(&needle)
                || row
                    .project
                    .as_ref()
                    .is_some_and(|p| p.to_string_lossy().to_lowercase().contains(&needle))
        };
        let filtered: Vec<SessionRow> = self
            .sessions
            .iter()
            .filter(|row| matches_needle(row) && (self.show_archived || !row.archived))
            .cloned()
            .collect();
        let archived_count = self.sessions.iter().filter(|row| row.archived).count();
        let activity_count = self
            .sessions
            .iter()
            .filter(|row| {
                row.busy
                    || matches!(
                        row.status.as_str(),
                        "error"
                            | "interrupted"
                            | "stopped"
                            | "stopped_usage_limit"
                            | "stopped_refusal"
                    )
            })
            .count();

        // NavigationView reports `NavItem.id` to `on_select` and matches `selected` against it, so every
        // id below is the value compared in the handler (not the Vec index).
        const NAV_NEW: usize = 0;
        const NAV_ACTIVITY: usize = 9;
        const NAV_SESSION_BASE: usize = 100;

        const NAV_SETTINGS: usize = 6000;
        const NAV_OPEN_FOLDER: usize = 5006;
        const NAV_MORE_BASE: usize = 8000;
        const NAV_GROUP_BASE: usize = 9000;
        const NAV_GROUPS_CYCLE: usize = 5007;

        let mut nav_items: Vec<NavItem> = Vec::new();
        nav_items.push(NavItem::item(
            NAV_NEW,
            Some("Add"),
            self.tr("New conversation", "新建会话"),
        ));
        nav_items.push(NavItem::item(
            NAV_ACTIVITY,
            Some("Sync"),
            if activity_count > 0 {
                format!("{}  ·  {activity_count}", self.tr("Activity", "活动"))
            } else {
                self.tr("Activity", "活动").to_string()
            },
        ));
        nav_items.push(NavItem::item(
            NAV_OPEN_FOLDER,
            Some("NewFolder"),
            self.tr("Open folder…", "打开文件夹…"),
        ));
        nav_items.push(NavItem::item(
            NAV_GROUPS_CYCLE,
            Some("View"),
            format!(
                "{}: {}",
                self.tr("Groups", "分组"),
                match self.groups_mode {
                    0 => self.tr("all collapsed", "全部收拢"),
                    2 => self.tr("all expanded", "全部展开"),
                    _ => self.tr("half open", "半展开"),
                }
            ),
        ));

        let mut session_paths: Vec<PathBuf> = Vec::new();
        let mut session_projects: Vec<Option<PathBuf>> = Vec::new();
        let mut more_keys: Vec<String> = Vec::new();
        let mut project_keys: Vec<String> = Vec::new();
        let mut header_id = 1000usize;
        {
            let push_session = |items: &mut Vec<NavItem>,
                                paths: &mut Vec<PathBuf>,
                                projects: &mut Vec<Option<PathBuf>>,
                                row: &SessionRow| {
                let index = paths.len();
                paths.push(row.path.clone());
                projects.push(row.project.clone());
                let age = relative_time(row.asked);
                let label = if age.is_empty() {
                    truncate_title(&row.title, 38)
                } else {
                    format!("{}  ·  {age}", truncate_title(&row.title, 30))
                };
                let mut item = NavItem::item(NAV_SESSION_BASE + index, Some("Message"), label);
                if row.archived {
                    item.icon = Some(SharedString::from("archive"));
                    item.tooltip = Some(self.tr(
                        "Archived · hidden from the list unless archived sessions are shown",
                        "已归档 · 未显示归档会话时不在列表中",
                    ));
                } else if row.busy || row.status == "running" {
                    // Running: a green activity glyph with a hint, not a check mark (which reads as "done").
                    item.icon = Some(SharedString::from("Sync"));
                    item.icon_color = Some(colors.info_success.icon_bg);
                    item.tooltip = Some(self.tr(
                        "Running now · a turn is in progress",
                        "正在运行 · 有回合正在进行",
                    ));
                } else if row.status == "error" {
                    item.icon = Some(SharedString::from("Warning"));
                    item.icon_color = Some(colors.info_error.icon_bg);
                    item.tooltip = Some(self.tr("Last turn failed", "上一回合失败"));
                } else if !row.status.is_empty() {
                    item.icon = Some(SharedString::from("Warning"));
                    item.icon_color = Some(colors.info_warning.icon_bg);
                    item.tooltip = Some(self.tr("Last turn was interrupted", "上一回合被中断"));
                } else if row.pinned {
                    item.icon = Some(SharedString::from("Pin"));
                    item.icon_color = Some(colors.text_secondary);
                }
                items.push(item);
            };
            let pinned: Vec<SessionRow> =
                filtered.iter().filter(|row| row.pinned).cloned().collect();
            if !pinned.is_empty() {
                nav_items.push(NavItem::header(header_id, self.tr("Pinned", "已置顶")));
                header_id += 1;
                for row in pinned.iter().take(20) {
                    push_session(
                        &mut nav_items,
                        &mut session_paths,
                        &mut session_projects,
                        row,
                    );
                }
            }
            let loose: Vec<SessionRow> = filtered
                .iter()
                .filter(|row| !row.pinned && row.project.is_none())
                .cloned()
                .collect();
            let mut groups: Vec<(PathBuf, Vec<SessionRow>)> = Vec::new();
            for row in filtered.iter().filter(|row| !row.pinned) {
                let Some(project) = row.project.as_ref() else {
                    continue;
                };
                if let Some((_, list)) = groups.iter_mut().find(|(path, _)| path == project) {
                    list.push(row.clone());
                } else {
                    groups.push((project.clone(), vec![row.clone()]));
                }
            }
            let mode = self.groups_mode;
            if !loose.is_empty() || groups.is_empty() {
                nav_items.push(NavItem::header(header_id, self.tr("Conversations", "会话")));
                header_id += 1;
                let expanded = mode == 2 || self.expanded_more.contains("loose");
                let shown = if expanded {
                    loose.len()
                } else {
                    loose.len().min(4)
                };
                for row in loose.iter().take(shown) {
                    push_session(
                        &mut nav_items,
                        &mut session_paths,
                        &mut session_projects,
                        row,
                    );
                }
                if loose.len() > shown {
                    let id = NAV_MORE_BASE + more_keys.len();
                    more_keys.push("loose".to_string());
                    nav_items.push(NavItem::item(
                        id,
                        Some("ChevronDown"),
                        format!("{} {}", self.tr("Show more", "再显示"), loose.len() - shown),
                    ));
                }
            }
            if !groups.is_empty() {
                nav_items.push(NavItem::header(header_id, self.tr("Projects", "项目")));
                for (project, rows) in &groups {
                    let name = project
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| project.display().to_string());
                    let key = project.to_string_lossy().to_string();
                    let expanded = match mode {
                        0 => false,
                        2 => true,
                        _ => self.expanded_groups.contains(&key),
                    };
                    let id = NAV_GROUP_BASE + project_keys.len();
                    project_keys.push(key.clone());
                    let mut group = NavItem::item(
                        id,
                        Some("Folder"),
                        format!("{}  ({})", truncate_title(&name, 26), rows.len()),
                    );
                    group.has_children = true;
                    group.expanded = expanded;
                    nav_items.push(group);
                    if expanded {
                        let shown = if mode == 2 || self.expanded_more.contains(&key) {
                            rows.len()
                        } else {
                            rows.len().min(5)
                        };
                        for row in rows.iter().take(shown) {
                            let index = session_paths.len();
                            session_paths.push(row.path.clone());
                            session_projects.push(row.project.clone());
                            let age = relative_time(row.asked);
                            let label = if age.is_empty() {
                                truncate_title(&row.title, 36)
                            } else {
                                format!("{}  ·  {age}", truncate_title(&row.title, 28))
                            };
                            let mut child = NavItem::child(NAV_SESSION_BASE + index, label);
                            if row.archived {
                                child.icon = Some(SharedString::from("archive"));
                            } else if row.busy || row.status == "running" {
                                child.icon = Some(SharedString::from("Sync"));
                                child.icon_color = Some(colors.info_success.icon_bg);
                                child.tooltip = Some(self.tr(
                                    "Running now · a turn is in progress",
                                    "正在运行 · 有回合正在进行",
                                ));
                            } else if row.status == "error" {
                                child.icon = Some(SharedString::from("Warning"));
                                child.icon_color = Some(colors.info_error.icon_bg);
                                child.tooltip = Some(self.tr("Last turn failed", "上一回合失败"));
                            } else if !row.status.is_empty() {
                                child.icon = Some(SharedString::from("Warning"));
                                child.icon_color = Some(colors.info_warning.icon_bg);
                                child.tooltip =
                                    Some(self.tr("Last turn was interrupted", "上一回合被中断"));
                            }
                            nav_items.push(child);
                        }
                        if rows.len() > shown {
                            let more = NAV_MORE_BASE + more_keys.len();
                            more_keys.push(key);
                            nav_items.push(NavItem::item(
                                more,
                                Some("ChevronDown"),
                                format!(
                                    "{} {}",
                                    self.tr("Show more", "再显示"),
                                    rows.len() - shown
                                ),
                            ));
                        }
                    }
                }
            }
        }
        if archived_count > 0 {
            const NAV_ARCHIVED_TOGGLE: usize = 5008;
            let mut toggle = NavItem::item(
                NAV_ARCHIVED_TOGGLE,
                Some(if self.show_archived {
                    "Hide"
                } else {
                    "archive"
                }),
                if self.show_archived {
                    self.tr("Hide archived", "隐藏已归档")
                } else {
                    SharedString::from(format!(
                        "{} ({archived_count})",
                        self.tr("Archived conversations", "已归档会话")
                    ))
                },
            );
            toggle.tooltip = Some(self.tr(
                "Archived sessions are hidden from the list; show them here to unarchive or reopen",
                "归档的会话不在列表中显示；在这里展开后可取消归档或重新打开",
            ));
            nav_items.push(toggle);
        }
        nav_items.push(NavItem::footer(
            NAV_SETTINGS,
            Some("Settings"),
            self.tr("Settings", "设置"),
        ));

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
            View::Activity => NAV_ACTIVITY,
            View::Settings => NAV_SETTINGS,
        };

        let suggestions: Vec<SharedString> = filtered
            .iter()
            .take(120)
            .map(|entry| SharedString::from(truncate_title(&entry.title, 40)))
            .collect();
        let pick_view = cx.entity().clone();
        let pick_rows: Vec<SessionRow> = filtered.iter().take(120).cloned().collect();
        let search = auto_suggest_box("handfree-search", self.search.clone())
            .placeholder(self.tr("Search conversations", "搜索会话"))
            .suggestions(suggestions)
            .on_pick(move |picked, _, cx| {
                if let Some(row) = pick_rows
                    .iter()
                    .find(|row| truncate_title(&row.title, 40) == picked.as_ref())
                    .cloned()
                {
                    pick_view.update(cx, |app, cx| {
                        app.view = View::Chat;
                        app.open_session_in(&row.path, row.project.as_deref());
                        cx.notify();
                    });
                }
            });
        let brand_logo = div()
            .w(px(22.0))
            .h(px(22.0))
            .rounded(px(6.0))
            .bg(linear_gradient(
                120.0,
                linear_color_stop(rgb_bytes(255, 138, 42), 0.0),
                linear_color_stop(rgb_bytes(122, 77, 255), 0.55),
            ))
            .flex()
            .items_center()
            .justify_center()
            .text_size(px(13.0))
            .font_weight(gpui::FontWeight::BOLD)
            .text_color(colors.text_on_accent_primary)
            .child("F");
        let pane_header = div()
            .flex()
            .items_center()
            .gap(px(8.0))
            .px(px(16.0))
            .py(px(10.0))
            .child(brand_logo)
            .child(
                fluent_text("Freehand")
                    .style(TypeStyle::BodyStrong)
                    .size(16.0)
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
            .width(190.0)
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
            .width(100.0)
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

        let title =
            if self.session_title.trim().is_empty() || self.session_title == "New conversation" {
                self.tr("New conversation", "新建会话").to_string()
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
        let current_row = self
            .current
            .as_ref()
            .and_then(|path| self.sessions.iter().find(|row| row.path == *path))
            .cloned();
        let pinned_now = current_row.as_ref().is_some_and(|row| row.pinned);
        let archived_now = current_row.as_ref().is_some_and(|row| row.archived);
        let pin_view = cx.entity().clone();
        let pin_button = icon_button("handfree-pin", if pinned_now { "Unpin" } else { "Pin" })
            .style(ButtonStyle::Subtle)
            .on_click(move |_, cx| {
                pin_view.update(cx, |app, cx| {
                    app.set_current_flag("pinned", !pinned_now);
                    cx.notify();
                });
            });
        let archive_view = cx.entity().clone();
        let archive_button = icon_button(
            "handfree-archive",
            if archived_now { "Hide" } else { "archive" },
        )
        .style(ButtonStyle::Subtle)
        .on_click(move |_, cx| {
            archive_view.update(cx, |app, cx| {
                app.set_current_flag("archived", !archived_now);
                cx.notify();
            });
        });
        let delete_view = cx.entity().clone();
        let delete_button = icon_button("handfree-delete", "Delete")
            .style(ButtonStyle::Subtle)
            .on_click(move |_, cx| {
                delete_view.update(cx, |app, cx| {
                    app.delete_confirm = true;
                    cx.notify();
                });
            });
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
                    .gap(px(4.0))
                    .child(context_chip)
                    .child(pin_button)
                    .child(archive_button)
                    .child(delete_button),
            );

        let show_welcome = self.messages.is_empty() && self.waiting.is_empty();
        let pick_folder_view = cx.entity().clone();
        let hero_logo = div()
            .w(px(64.0))
            .h(px(64.0))
            .rounded(px(16.0))
            .bg(linear_gradient(
                120.0,
                linear_color_stop(rgb_bytes(255, 138, 42), 0.0),
                linear_color_stop(rgb_bytes(122, 77, 255), 0.55),
            ))
            .flex()
            .items_center()
            .justify_center()
            .text_size(px(36.0))
            .font_weight(gpui::FontWeight::BOLD)
            .text_color(colors.text_on_accent_primary)
            .child("F");
        let mut list = div().w_full().flex().flex_col().gap(px(20.0)).pb(px(8.0));
        if show_welcome {
            list = list.child(
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(10.0))
                    .pt(px(150.0))
                    .pb(px(40.0))
                    .child(hero_logo)
                    .child(
                        fluent_text("Freehand")
                            .style(TypeStyle::Display)
                            .size(46.0)
                            .color(text_primary),
                    )
                    .child(
                        fluent_text(self.tr("Give the model a freehand!", "让模型放手去做！"))
                            .style(TypeStyle::BodyLarge)
                            .size(18.0)
                            .color(accent),
                    )
                    .child(
                        div()
                            .id("handfree-welcome-folder")
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .px(px(10.0))
                            .py(px(5.0))
                            .rounded(px(8.0))
                            .border_1()
                            .border_color(divider)
                            .child(font_icon("Folder").size(13.0).color(text_secondary))
                            .child(
                                fluent_text(format!(
                                    "{}  {}",
                                    self.tr("Working in", "当前文件夹"),
                                    self.cwd.display()
                                ))
                                .size(12.0)
                                .color(text_secondary),
                            )
                            .child(font_icon("ChevronDown").size(11.0).color(text_tertiary))
                            .on_click(move |_, _, cx| {
                                pick_folder_view.update(cx, |app, cx| {
                                    app.choose_folder(cx);
                                    cx.notify();
                                });
                            }),
                    ),
            );
        }
        // Markdown is parsed once per finished assistant message; the message still streaming is drawn as plain
        // text until the next event closes it, so a token never reparses the whole reply.
        let message_total = self.messages.len();
        let start_index = message_total.saturating_sub(self.message_limit.max(20));
        // Only the messages on screen keep parsed blocks; older ones are dropped so memory stays bounded.
        self.md_cache
            .retain(|index, _| *index >= start_index && *index < message_total);
        for index in start_index..message_total {
            let message = &self.messages[index];
            if message.role != Role::Assistant || self.md_cache.contains_key(&index) {
                continue;
            }
            let streaming = self.assistant_open && index + 1 == message_total;
            if !streaming && !message.text.is_empty() {
                self.md_cache.insert(index, md::blocks(&message.text));
            }
        }
        if start_index > 0 {
            let earlier_view = cx.entity().clone();
            list = list.child(
                button(
                    "handfree-show-earlier",
                    format!("Show {start_index} earlier messages"),
                )
                .subtle()
                .on_click(move |_, cx| {
                    earlier_view.update(cx, |app, cx| {
                        let total = app.messages.len();
                        app.message_limit = if app.message_limit >= total {
                            total + 60
                        } else {
                            app.message_limit + 60
                        };
                        cx.notify();
                    });
                }),
            );
        }
        for (offset, message) in self.messages[start_index..].iter().enumerate() {
            let index = start_index + offset;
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
                    let mut body = if let Some(blocks) = self.md_cache.get(&index) {
                        div().w_full().flex().flex_col().gap(px(8.0)).child(
                            div()
                                .w_full()
                                .flex()
                                .flex_col()
                                .gap(px(6.0))
                                .children(render_blocks(blocks, text_primary, colors)),
                        )
                    } else {
                        div().w_full().flex().flex_col().gap(px(8.0)).child(
                            div()
                                .w_full()
                                .whitespace_normal()
                                .text_size(px(14.0))
                                .text_color(text_primary)
                                .child(SharedString::from(message.text.clone())),
                        )
                    };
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
                        self.tr("Thinking", "思考")
                    } else {
                        self.tr("Tool", "工具")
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
        for (index, (id, text)) in self.waiting.iter().cloned().enumerate() {
            let edit_view = cx.entity().clone();
            let edit_id = id.clone();
            let edit_text = text.clone();
            let remove_view = cx.entity().clone();
            let remove_id = id.clone();
            let remove_text = text.clone();
            let actions = div()
                .flex()
                .items_center()
                .gap(px(4.0))
                .child(
                    icon_button(("queue-edit", index), "Edit")
                        .style(ButtonStyle::Subtle)
                        .on_click(move |_, cx| {
                            edit_view.update(cx, |app, cx| {
                                app.take_back_queued(&edit_id, &edit_text, true, cx);
                                cx.notify();
                            });
                        }),
                )
                .child(
                    icon_button(("queue-delete", index), "Delete")
                        .style(ButtonStyle::Subtle)
                        .on_click(move |_, cx| {
                            remove_view.update(cx, |app, cx| {
                                app.take_back_queued(&remove_id, &remove_text, false, cx);
                                cx.notify();
                            });
                        }),
                );
            list = list.child(
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .items_end()
                    .gap(px(3.0))
                    .child(
                        div()
                            .max_w(px(680.0))
                            .rounded(px(12.0))
                            .border_1()
                            .border_color(divider)
                            .px(px(14.0))
                            .py(px(10.0))
                            .whitespace_normal()
                            .text_size(px(14.0))
                            .text_color(text_secondary)
                            .child(SharedString::from(text.clone())),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .child(
                                fluent_text(if index + 1 == self.waiting.len() {
                                    self.tr(
                                        "Queued · runs after the current turn",
                                        "已排队 · 当前回合结束后发送",
                                    )
                                } else {
                                    self.tr("Queued", "已排队")
                                })
                                .size(11.0)
                                .secondary(),
                            )
                            .child(actions),
                    ),
            );
        }
        let timeline_bounds = self.timeline_bounds.clone();
        let timeline_base = (show_welcome as usize) + (start_index > 0) as usize;
        let timeline_marks: Vec<(usize, f64, String)> = self
            .messages
            .iter()
            .enumerate()
            .filter(|(_, message)| message.role == Role::User)
            .map(|(index, message)| (index, message.at, truncate_title(&message.text, 90)))
            .collect();
        let scroll_for_marks = self.chat_scroll.clone();
        let pending_scroll = self.pending_scroll_message.clone();
        let list = list.on_children_prepainted(move |children, window, _cx| {
            let Some(first) = children.first() else {
                return;
            };
            let top = f32::from(first.origin.y);
            let mut map = timeline_bounds.borrow_mut();
            map.clear();
            for (k, bounds) in children.iter().enumerate().skip(timeline_base) {
                map.insert(
                    k - timeline_base + start_index,
                    f32::from(bounds.origin.y) - top,
                );
            }
            if let Some(target) = pending_scroll.get()
                && let Some(delta) = map.get(&target).copied()
            {
                let max = f32::from(scroll_for_marks.max_offset().y).abs();
                let y = (-delta + 12.0).clamp(-max, 0.0);
                scroll_for_marks.set_offset(gpui::point(px(0.0), px(y)));
                // The request is served once: left set, every repaint jumped back here and the view
                // could not be scrolled or dragged at all. This frame laid its content out at the old
                // offset, so ask for one more frame to draw the jumped position.
                pending_scroll.set(None);
                window.request_animation_frame();
            }
        });
        let timeline_rail: AnyElement = if timeline_marks.is_empty() {
            div().into_any_element()
        } else {
            let mut rail = div()
                .id("handfree-timeline-rail")
                .absolute()
                .left(px(10.0))
                .top(px(8.0))
                .bottom(px(8.0))
                .w(px(24.0))
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .items_center()
                .gap(px(3.0))
                .py(px(6.0));
            for (message_index, _at, _excerpt) in timeline_marks.iter().cloned() {
                let hovered = self.timeline_hover == Some(message_index);
                let view_enter = cx.entity().clone();
                let view_leave = cx.entity().clone();
                let view_click = cx.entity().clone();
                let bounds_for_click = self.timeline_bounds.clone();
                let row = div()
                    .id(("timeline-mark", message_index))
                    .w(px(24.0))
                    .h(px(10.0))
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        div()
                            .w(if hovered { px(8.0) } else { px(5.0) })
                            .h(if hovered { px(8.0) } else { px(5.0) })
                            .rounded(px(4.0))
                            .bg(if hovered {
                                accent
                            } else {
                                colors.text_tertiary.opacity(0.55)
                            }),
                    )
                    .on_hover(move |over, _, cx| {
                        if *over {
                            view_enter.update(cx, |app, cx| {
                                app.timeline_hover = Some(message_index);
                                cx.notify();
                            });
                        } else {
                            view_leave.update(cx, |app, cx| {
                                if app.timeline_hover == Some(message_index) {
                                    app.timeline_hover = None;
                                    cx.notify();
                                }
                            });
                        }
                    })
                    .on_click(move |_, _, cx| {
                        let delta = bounds_for_click.borrow().get(&message_index).copied();
                        view_click.update(cx, |app, cx| {
                            match delta {
                                Some(delta) => {
                                    let max = f32::from(app.chat_scroll.max_offset().y).abs();
                                    let y = (-delta + 12.0).clamp(-max, 0.0);
                                    app.chat_scroll.set_offset(gpui::point(px(0.0), px(y)));
                                }
                                None => {
                                    // The message is outside the rendered window: widen it so it is
                                    // laid out, then jump there on the frame that draws it.
                                    let needed =
                                        app.messages.len().saturating_sub(message_index) + 5;
                                    app.message_limit = app.message_limit.max(needed);
                                    app.pending_scroll_message.set(Some(message_index));
                                }
                            }
                            app.timeline_hover = None;
                            cx.notify();
                        });
                    });
                rail = rail.child(row);
            }
            rail.into_any_element()
        };
        let timeline_preview: AnyElement = self
            .timeline_hover
            .and_then(|index| self.messages.get(index))
            .map(|message| {
                let time_text = if message.at > 0.0 {
                    let local = crate::home::local_time(message.at);
                    if self.lang.is_zh() {
                        format!(
                            "{}月{}日 {:02}:{:02}",
                            local.month, local.day, local.hour, local.minute
                        )
                    } else {
                        format!("{} {:02}:{:02}", local.date(), local.hour, local.minute)
                    }
                } else {
                    String::new()
                };
                div()
                    .absolute()
                    .left(px(40.0))
                    .top(px(56.0))
                    .w(px(340.0))
                    .rounded(px(10.0))
                    .border_1()
                    .border_color(divider)
                    .bg(card_bg)
                    .p(px(10.0))
                    .flex()
                    .flex_col()
                    .gap(px(3.0))
                    .child(fluent_text(time_text).size(11.0).color(text_tertiary))
                    .child(
                        div()
                            .w_full()
                            .whitespace_normal()
                            .text_size(px(12.5))
                            .text_color(text_primary)
                            .child(SharedString::from(truncate_title(&message.text, 240))),
                    )
                    .into_any_element()
            })
            .unwrap_or_else(|| div().into_any_element());
        let chat = div()
            .relative()
            .flex()
            .flex_col()
            .flex_1()
            .min_h(px(0.0))
            .w_full()
            .overflow_hidden()
            .child(
                div().flex().flex_col().flex_1().min_h(px(0.0)).child(
                    scroll_viewer("handfree-chat")
                        .flex_1()
                        .px(36.0)
                        .scroll_handle(self.chat_scroll.clone())
                        .child(
                            div()
                                .w_full()
                                .flex()
                                .justify_center()
                                .child(div().w_full().max_w(px(920.0)).py(px(8.0)).child(list)),
                        ),
                ),
            )
            .child(timeline_rail)
            .child(timeline_preview);
        let send_state = cx.entity().clone();
        let send_input = self.composer.clone();
        let composer_box = text_box("handfree-composer", self.composer.clone())
            .placeholder(self.tr(
                "Ask anything, or describe a task",
                "问点什么，或描述一个任务",
            ))
            .multiline(true)
            .max_lines(if self.composer_expanded { 18 } else { 6 })
            .full_width()
            .on_submit_with_modifiers(move |text, queue, _, cx| {
                send_state.update(cx, |app, cx| {
                    if (app.slash_open && !text.contains(char::is_whitespace))
                        || app.file_suggest_open
                    {
                        app.accept_suggestion(None, cx);
                    } else if app.submit(text, queue, cx) {
                        send_input.update(cx, |input, cx| input.clear(cx));
                    }
                    cx.notify();
                });
            });
        let click_state = cx.entity().clone();
        let click_input = self.composer.clone();
        let send_button = button(
            "handfree-send",
            if self.busy {
                self.tr("Queue", "排队")
            } else {
                self.tr("Send", "发送")
            },
        )
        .icon("Send")
        .accent()
        .on_click(move |_, cx| {
            let text = click_state.read(cx).composer.read(cx).text().to_string();
            click_state.update(cx, |app, cx| {
                if (app.slash_open && !text.contains(char::is_whitespace)) || app.file_suggest_open
                {
                    app.accept_suggestion(None, cx);
                } else if app.submit(text, app.busy, cx) {
                    click_input.update(cx, |input, cx| input.clear(cx));
                }
                cx.notify();
            });
        });
        let attach_view = cx.entity().clone();
        let attach_button = icon_button("handfree-attach", "Add")
            .style(ButtonStyle::Subtle)
            .on_click(move |_, cx| {
                attach_view.update(cx, |app, cx| {
                    app.attach_files(cx);
                    cx.notify();
                });
            });
        // The composer only grows past its collapsed height (6 lines) when the text needs more, so
        // the expand control is shown only then; otherwise it did nothing visible.
        let show_expand = {
            let text = self.composer.read(cx).text();
            let width =
                (f32::from(window.viewport_size().width) - 280.0 - 72.0).clamp(200.0, 920.0);
            fluent_gpui_components::multiline_row_count(window, text, width)
                > Self::COMPOSER_COLLAPSED_LINES
        };
        let expand_view = cx.entity().clone();
        let expand_button = icon_button(
            "handfree-expand",
            if self.composer_expanded {
                "ChevronDown"
            } else {
                "ChevronUp"
            },
        )
        .style(ButtonStyle::Subtle)
        .on_click(move |_, cx| {
            expand_view.update(cx, |app, cx| {
                app.composer_expanded = !app.composer_expanded;
                cx.notify();
            });
        });
        let expand_button = if show_expand {
            with_tooltip(
                "handfree-expand-tip",
                expand_button,
                self.tr(
                    if self.composer_expanded {
                        "Show fewer lines"
                    } else {
                        "Show more lines"
                    },
                    if self.composer_expanded {
                        "收起输入框"
                    } else {
                        "展开输入框"
                    },
                ),
            )
            .into_any_element()
        } else {
            div().into_any_element()
        };
        let mut actions = div().flex().items_center().gap(px(8.0));
        if self.busy {
            let stop_state = cx.entity().clone();
            let stop_button = button("handfree-stop", self.tr("Stop", "停止"))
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
        // ---- attachments: image thumbnails, text/large-paste chips that open a preview, file path chips ----
        let mut attachment_row = div()
            .w_full()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(8.0));
        for (index, (name, _bytes)) in self.pending_images.iter().enumerate() {
            let view_remove = cx.entity().clone();
            attachment_row = attachment_row.child(
                div()
                    .id(("attach-image", index))
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .px(px(10.0))
                    .py(px(5.0))
                    .rounded(px(8.0))
                    .border_1()
                    .border_color(divider)
                    .bg(colors.ctrl_fill_secondary)
                    .child(font_icon("Attach").size(12.0).color(text_secondary))
                    .child(
                        fluent_text(truncate_title(name, 30))
                            .size(12.0)
                            .color(text_primary),
                    )
                    .child(
                        div()
                            .id(("attach-image-remove", index))
                            .flex()
                            .items_center()
                            .justify_center()
                            .w(px(16.0))
                            .h(px(16.0))
                            .rounded(px(4.0))
                            .child(font_icon("Cancel").size(10.0).color(text_tertiary))
                            .on_click(move |_, _, cx| {
                                cx.stop_propagation();
                                view_remove.update(cx, |app, cx| {
                                    if index < app.pending_images.len() {
                                        app.pending_images.remove(index);
                                    }
                                    cx.notify();
                                });
                            }),
                    ),
            );
        }
        for (index, file) in self.pending_files.iter().enumerate() {
            let view_remove = cx.entity().clone();
            let view_preview = cx.entity().clone();
            let label = truncate_title(&file.name, 38);
            let has_text = file.text.is_some();
            let preview_name = file.name.clone();
            let preview_body = file
                .text
                .clone()
                .or_else(|| file.path.as_ref().map(|path| path.display().to_string()))
                .unwrap_or_default();
            attachment_row = attachment_row.child(
                div()
                    .id(("attach-file", index))
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .px(px(10.0))
                    .py(px(5.0))
                    .rounded(px(8.0))
                    .border_1()
                    .border_color(divider)
                    .bg(colors.ctrl_fill_secondary)
                    .child(font_icon("OpenFile").size(12.0).color(text_secondary))
                    .child(fluent_text(label).size(12.0).color(text_primary))
                    .child(
                        fluent_text(if has_text { "contents" } else { "path" })
                            .size(10.0)
                            .secondary(),
                    )
                    .child(
                        div()
                            .id(("attach-file-remove", index))
                            .flex()
                            .items_center()
                            .justify_center()
                            .w(px(16.0))
                            .h(px(16.0))
                            .rounded(px(4.0))
                            .child(font_icon("Cancel").size(10.0).color(text_tertiary))
                            .on_click(move |_, _, cx| {
                                cx.stop_propagation();
                                view_remove.update(cx, |app, cx| {
                                    if index < app.pending_files.len() {
                                        app.pending_files.remove(index);
                                    }
                                    cx.notify();
                                });
                            }),
                    )
                    .on_click(move |_, _, cx| {
                        view_preview.update(cx, |app, cx| {
                            app.attachment_preview =
                                Some((preview_name.clone(), preview_body.clone()));
                            cx.notify();
                        });
                    }),
            );
        }
        let attachment_row = if self.pending_images.is_empty() && self.pending_files.is_empty() {
            div()
        } else {
            attachment_row
        };

        // ---- suggestions above the composer: slash commands and @project files ----
        let mut suggestion_list = div()
            .w_full()
            .max_w(px(920.0))
            .rounded(px(10.0))
            .border_1()
            .border_color(divider)
            .bg(card_bg)
            .p(px(6.0))
            .flex()
            .flex_col()
            .gap(px(2.0));
        let mut show_suggestions = false;
        if self.slash_open {
            let word = self
                .composer
                .read(cx)
                .text()
                .trim_start()
                .trim_start_matches('/')
                .to_ascii_lowercase();
            let matches = self.slash_matches(&word);
            for (index, (name, about, is_message)) in matches.iter().enumerate() {
                let view = cx.entity().clone();
                let active = index == self.slash_index;
                suggestion_list = suggestion_list.child(
                    div()
                        .id(("slash-suggest", index))
                        .w_full()
                        .flex()
                        .items_center()
                        .gap(px(10.0))
                        .px(px(10.0))
                        .py(px(6.0))
                        .rounded(px(6.0))
                        .bg(if active {
                            colors.ctrl_fill_secondary
                        } else {
                            gpui::transparent_black()
                        })
                        .child(
                            div()
                                .w(px(140.0))
                                .flex_shrink_0()
                                .text_size(px(13.0))
                                .font_family("Consolas")
                                .text_color(text_primary)
                                .child(SharedString::from(format!("/{name}"))),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.0))
                                .text_size(px(12.0))
                                .text_color(text_secondary)
                                .child(SharedString::from(truncate_title(about, 80))),
                        )
                        .child(
                            fluent_text(if *is_message { "message" } else { "command" })
                                .size(10.0)
                                .color(text_tertiary),
                        )
                        .on_click(move |_, _, cx| {
                            view.update(cx, |app, cx| {
                                app.accept_suggestion(Some(index), cx);
                                cx.notify();
                            });
                        }),
                );
            }
            show_suggestions = !matches.is_empty();
        } else if self.file_suggest_open {
            let text = self.composer.read(cx).text().to_string();
            let query = mention_query(&text).map(|(_, q)| q).unwrap_or_default();
            let matches = self.file_matches(&query);
            for (index, path) in matches.iter().take(60).enumerate() {
                let view = cx.entity().clone();
                let active = index == self.file_suggest_index;
                suggestion_list = suggestion_list.child(
                    div()
                        .id(("file-suggest", index))
                        .w_full()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .px(px(10.0))
                        .py(px(6.0))
                        .rounded(px(6.0))
                        .bg(if active {
                            colors.ctrl_fill_secondary
                        } else {
                            gpui::transparent_black()
                        })
                        .child(font_icon("OpenFile").size(12.0).color(text_tertiary))
                        .child(
                            fluent_text(truncate_title(path, 90))
                                .size(12.0)
                                .color(text_primary),
                        )
                        .on_click(move |_, _, cx| {
                            view.update(cx, |app, cx| {
                                app.accept_suggestion(Some(index), cx);
                                cx.notify();
                            });
                        }),
                );
            }
            show_suggestions = !matches.is_empty();
        }

        let composer_card = div()
            .w_full()
            .bg(card_bg)
            .border_1()
            .border_color(divider)
            .rounded(px(16.0))
            .px(px(12.0))
            .pt(px(10.0))
            .pb(px(8.0))
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(composer_box)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .child(attach_button)
                    .child(expand_button)
                    .child(div().flex_1().min_w(px(0.0)))
                    .child(model_combo)
                    .child(effort_combo)
                    .child(actions),
            );
        let mut composer_children = div()
            .w_full()
            .max_w(px(920.0))
            .flex()
            .flex_col()
            .gap(px(8.0));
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
                        colors.info_error.icon_bg
                    } else {
                        text_secondary
                    },
                ));
        }
        if show_suggestions {
            composer_children = composer_children.child(
                scroll_viewer("composer-suggestions")
                    .max_h(280.0)
                    .child(suggestion_list),
            );
        }
        let composer_children = composer_children
            .child(attachment_row)
            .child(composer_card)
            .child(
                fluent_text(self.tr(
                    "Enter to send  ·  Ctrl+Enter to queue  ·  Shift+Enter for a new line",
                    "Enter 发送  ·  Ctrl+Enter 排队  ·  Shift+Enter 换行",
                ))
                .size(11.0)
                .secondary(),
            );
        let composer_dock = div()
            .w_full()
            .flex()
            .justify_center()
            .px(px(36.0))
            .pb(px(20.0))
            .child(composer_children);
        let mut chat_page = div()
            .flex()
            .flex_col()
            .size_full()
            .min_h(px(0.0))
            .overflow_hidden();
        if !show_welcome {
            chat_page = chat_page.child(div().flex_shrink_0().child(page_header));
        }
        let chat_page = chat_page
            .child(chat)
            .child(div().flex_shrink_0().child(composer_dock));
        let content: AnyElement = match self.view {
            View::Chat => chat_page.into_any_element(),
            View::Activity => self.render_activity(cx),
            View::Settings => self.render_settings(window, cx),
        };

        let nav_view = cx.entity().clone();
        let session_paths_select = session_paths.clone();
        let session_projects_select = session_projects.clone();
        let more_keys_select = more_keys.clone();
        let project_keys_select = project_keys.clone();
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
                        app.history_refresh_at = None;
                        app.new_session();
                    } else if idx == NAV_ACTIVITY {
                        app.view = View::Activity;
                    } else if idx >= NAV_SESSION_BASE
                        && idx < NAV_SESSION_BASE + session_paths_select.len()
                    {
                        let at = idx - NAV_SESSION_BASE;
                        let path = session_paths_select[at].clone();
                        let project = session_projects_select[at].clone();
                        app.view = View::Chat;
                        app.history_refresh_at = None;
                        app.open_session_in(&path, project.as_deref());
                    } else if idx >= NAV_MORE_BASE && idx < NAV_MORE_BASE + more_keys_select.len() {
                        // Shows the rest of the group; it must not touch `expanded_groups`, which is
                        // what keeps the group itself open.
                        let key = more_keys_select[idx - NAV_MORE_BASE].clone();
                        app.expanded_more.insert(key);
                    } else if idx == 5008 {
                        app.show_archived = !app.show_archived;
                    } else if idx == NAV_OPEN_FOLDER {
                        app.choose_folder(cx);
                    } else if idx == NAV_GROUPS_CYCLE {
                        app.groups_mode = (app.groups_mode + 1) % 3;
                        app.expanded_more.clear();
                        if app.groups_mode != 1 {
                            app.expanded_groups.clear();
                        }
                    } else if idx >= NAV_GROUP_BASE
                        && idx < NAV_GROUP_BASE + project_keys_select.len()
                    {
                        let key = project_keys_select[idx - NAV_GROUP_BASE].clone();
                        if app.groups_mode == 2 {
                            // From all-expanded, closing one group keeps the others open.
                            app.groups_mode = 1;
                            app.expanded_groups.clear();
                            for other in &project_keys_select {
                                if other != &key {
                                    app.expanded_groups.insert(other.clone());
                                }
                            }
                        } else if app.groups_mode == 0 {
                            app.groups_mode = 1;
                            app.expanded_groups.clear();
                            app.expanded_groups.insert(key);
                        } else if !app.expanded_groups.remove(&key) {
                            app.expanded_groups.insert(key);
                        }
                    } else if idx == NAV_SETTINGS {
                        app.open_settings(None, cx);
                    }
                    cx.notify();
                });
            });

        let preview_overlay: AnyElement = if let Some((name, body)) = &self.attachment_preview {
            let view = cx.entity().clone();
            let shown = truncate_body(body, 60_000);
            div()
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .bg(gpui::hsla(0.0, 0.0, 0.0, 0.45))
                .child(
                    div()
                        .w_full()
                        .max_w(px(760.0))
                        .max_h(px(620.0))
                        .rounded(px(12.0))
                        .border_1()
                        .border_color(divider)
                        .bg(card_bg)
                        .flex()
                        .flex_col()
                        .overflow_hidden()
                        .child(
                            div()
                                .flex_shrink_0()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap(px(12.0))
                                .px(px(16.0))
                                .py(px(10.0))
                                .border_b_1()
                                .border_color(divider)
                                .child(
                                    fluent_text(truncate_title(name, 70))
                                        .style(TypeStyle::BodyStrong)
                                        .size(14.0)
                                        .color(text_primary),
                                )
                                .child(
                                    button("attachment-preview-close", "Close")
                                        .subtle()
                                        .on_click(move |_, cx| {
                                            view.update(cx, |app, cx| {
                                                app.attachment_preview = None;
                                                cx.notify();
                                            });
                                        }),
                                ),
                        )
                        .child(
                            scroll_viewer("attachment-preview-scroll").flex_1().child(
                                div()
                                    .w_full()
                                    .p(px(16.0))
                                    .font_family("Consolas")
                                    .text_size(px(12.0))
                                    .text_color(text_primary)
                                    .whitespace_normal()
                                    .child(SharedString::from(shown)),
                            ),
                        ),
                )
                .into_any_element()
        } else {
            div().into_any_element()
        };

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
            .child(preview_overlay)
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

fn truncate_body(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_string();
    }
    let mut out: String = text.chars().take(limit).collect();
    out.push_str(
        "
… (truncated)",
    );
    out
}

/// Display blocks of a Markdown reply as Fluent text/card elements: code blocks get a tinted rounded panel,
/// quotes an accent bar, tables a tinted grid of text rows.
fn render_blocks(blocks: &[md::Block], ink: Hsla, colors: &FluentThemeColors) -> Vec<AnyElement> {
    blocks
        .iter()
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
                .child(text.clone())
                .into_any_element(),
            md::Block::Paragraph(text) => div()
                .w_full()
                .whitespace_normal()
                .text_color(ink)
                .text_size(px(14.0))
                .child(text.clone())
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
                .child(code.clone())
                .into_any_element(),
            md::Block::Quote(text) => div()
                .w_full()
                .whitespace_normal()
                .text_color(colors.text_secondary)
                .text_size(px(14.0))
                .pl(px(10.0))
                .border_l_1()
                .border_color(colors.accent_default)
                .child(text.clone())
                .into_any_element(),
            md::Block::List(items) => div()
                .w_full()
                .flex()
                .flex_col()
                .gap(px(2.0))
                .children(items.iter().map(|item| {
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
                        .map(|row| {
                            row.iter()
                                .map(|cell| cell.as_ref())
                                .collect::<Vec<_>>()
                                .join("  │  ")
                        })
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

/// The window's language: Chinese for a Chinese system, English otherwise; the person can choose either.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Lang {
    En,
    Zh,
}

impl Lang {
    pub(super) fn is_zh(self) -> bool {
        matches!(self, Lang::Zh)
    }

    /// Picks the first candidate whose language is Chinese.
    pub(super) fn t(self, en: &'static str, zh: &'static str) -> String {
        if self.is_zh() {
            zh.to_string()
        } else {
            en.to_string()
        }
    }
}

/// The system UI language as a short tag ("zh", "en"), from the Windows user locale or the POSIX environment.
fn system_lang() -> Lang {
    #[cfg(windows)]
    {
        let id = unsafe { windows_sys::Win32::Globalization::GetUserDefaultUILanguage() };
        if (id & 0x3ff) == 0x04 {
            return Lang::Zh;
        }
        return Lang::En;
    }
    #[allow(unreachable_code)]
    {
        for key in ["LC_ALL", "LC_MESSAGES", "LANG"] {
            if let Ok(value) = std::env::var(key)
                && !value.is_empty()
            {
                return if value.to_ascii_lowercase().starts_with("zh") {
                    Lang::Zh
                } else {
                    Lang::En
                };
            }
        }
        Lang::En
    }
}

fn setting_lang(settings: &Map<String, Value>) -> Lang {
    match settings.get("language").and_then(Value::as_str) {
        Some("zh") => Lang::Zh,
        Some("en") => Lang::En,
        _ => system_lang(),
    }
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
    supported_backdrop(Backdrop::from_index(index))
}

/// Mica and Acrylic are Windows 11 DWM materials. Requesting one elsewhere makes the window
/// transparent with nothing behind it (on macOS the desktop shows through), so only Windows
/// uses the saved material and every other platform paints a solid surface.
fn supported_backdrop(backdrop: Backdrop) -> Backdrop {
    if cfg!(target_os = "windows") {
        backdrop.clamp_supported()
    } else {
        Backdrop::None
    }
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
    let application = gpui_platform::application().with_quit_mode(QuitMode::LastWindowClosed);
    application.run(|cx: &mut App| {
        fluent_gpui_components::init(cx);
        let saved = crate::settings::load_settings();
        FluentTheme::set_mode(setting_theme(&saved), cx);
        FluentTheme::set_accent(setting_accent(&saved), cx);
        FluentTheme::set_animations_enabled(setting_motion(&saved), cx);
        let bounds = Bounds::centered(None, size(px(1180.0), px(800.0)), cx);
        let backdrop = setting_backdrop(&saved);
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
            let keys = app.downgrade();
            cx.intercept_keystrokes(move |event, window, cx| {
                let key = &event.keystroke;
                let ctrl = key.modifiers.control || key.modifiers.platform;
                if !ctrl || key.modifiers.alt {
                    return;
                }
                if key.key.eq_ignore_ascii_case("n") {
                    if let Some(app) = keys.upgrade() {
                        app.update(cx, |app, cx| {
                            app.view = View::Chat;
                            app.new_session();
                            cx.notify();
                        });
                        cx.stop_propagation();
                    }
                } else if key.key.eq_ignore_ascii_case("k") {
                    if let Some(app) = keys.upgrade() {
                        let focus = app.read(cx).search.focus_handle(cx);
                        window.focus(&focus, cx);
                        cx.stop_propagation();
                    }
                } else if key.key.eq_ignore_ascii_case("b") {
                    NavigationView::toggle_pane("handfree-nav", window, cx);
                    cx.stop_propagation();
                } else if key.key == "," {
                    if let Some(app) = keys.upgrade() {
                        app.update(cx, |app, cx| {
                            app.open_settings(None, cx);
                            cx.notify();
                        });
                        cx.stop_propagation();
                    }
                } else if key.key.eq_ignore_ascii_case("v")
                    && let Some(app) = keys.upgrade()
                {
                    let handled = app.update(cx, |app, cx| app.paste_into_composer(window, cx));
                    if handled {
                        cx.stop_propagation();
                    }
                }
            })
            .detach();
            let keys = app.downgrade();
            cx.observe_keystrokes(move |event, _window, cx| {
                let key = &event.keystroke;
                if key.modifiers.control || key.modifiers.alt || key.modifiers.platform {
                    return;
                }
                let Some(app) = keys.upgrade() else {
                    return;
                };
                match key.key.as_str() {
                    "up" => {
                        app.update(cx, |app, cx| {
                            if app.slash_open {
                                app.slash_index = app.slash_index.saturating_sub(1);
                                cx.notify();
                            } else if app.file_suggest_open {
                                app.file_suggest_index = app.file_suggest_index.saturating_sub(1);
                                cx.notify();
                            }
                        });
                    }
                    "down" => {
                        app.update(cx, |app, cx| {
                            if app.slash_open {
                                let word = app
                                    .composer
                                    .read(cx)
                                    .text()
                                    .trim_start()
                                    .trim_start_matches('/')
                                    .to_ascii_lowercase();
                                let count = app.slash_matches(&word).len();
                                if count > 0 {
                                    app.slash_index = (app.slash_index + 1).min(count - 1);
                                }
                                cx.notify();
                            } else if app.file_suggest_open {
                                let text = app.composer.read(cx).text().to_string();
                                let query =
                                    mention_query(&text).map(|(_, q)| q).unwrap_or_default();
                                let count = app.file_matches(&query).len();
                                if count > 0 {
                                    app.file_suggest_index =
                                        (app.file_suggest_index + 1).min(count - 1);
                                }
                                cx.notify();
                            }
                        });
                    }
                    "tab" => {
                        app.update(cx, |app, cx| {
                            if app.accept_suggestion(None, cx) {
                                cx.notify();
                            }
                        });
                    }
                    "escape" => {
                        app.update(cx, |app, cx| {
                            if app.slash_open || app.file_suggest_open {
                                app.slash_open = false;
                                app.file_suggest_open = false;
                                cx.notify();
                            } else if app.attachment_preview.is_some() {
                                app.attachment_preview = None;
                                cx.notify();
                            } else if app.busy {
                                app.stop();
                                cx.notify();
                            }
                        });
                    }
                    _ => {}
                }
            })
            .detach();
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

/// The active "@query" mention at the end of the composer text: byte offset where "@" starts, and the query.
fn mention_query(text: &str) -> Option<(usize, String)> {
    let bytes = text.as_bytes();
    let mut at = None;
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index] == b'@' && (index == 0 || bytes[index - 1].is_ascii_whitespace()) {
            at = Some(index);
        }
        index += 1;
    }
    let start = at?;
    let query = &text[start + 1..];
    if query.contains(char::is_whitespace) || query.contains('@') {
        return None;
    }
    Some((start, query.to_string()))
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
    fn mention_query_finds_the_active_at_mention() {
        assert_eq!(mention_query("@src"), Some((0, "src".to_string())));
        assert_eq!(
            mention_query("look at @src/lib"),
            Some((8, "src/lib".to_string()))
        );
        assert_eq!(mention_query("mail a@b"), None);
        assert_eq!(mention_query("@src done"), None);
    }

    #[test]
    fn truncate_title_keeps_single_lines() {
        assert_eq!(
            truncate_title(
                "a
b", 10
            ),
            "a b"
        );
        assert!(truncate_title("abcdefghij", 5).ends_with('…'));
    }

    #[test]
    fn civil_dates_match_unix_days() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(19_723), (2024, 1, 1));
    }

    #[test]
    fn history_coalesces_steps_and_shows_tool_output() {
        let records = vec![
            json!({"type": "user", "text": "go"}),
            json!({"type": "assistant", "text": "first"}),
            json!({"type": "assistant", "text": "second"}),
            json!({"type": "thought", "text": "why"}),
            json!({"type": "thought", "text": "more"}),
            json!({"type": "tool", "name": "bash", "args": {"command": "ls"}, "done": true, "ok": true, "output": "a
b"}),
        ];
        let messages = history_messages(records);
        assert_eq!(messages.len(), 4);
        assert_eq!(
            messages[1].text,
            "first
second"
        );
        assert_eq!(
            messages[2].text,
            "why
more"
        );
        assert!(messages[3].text.contains(
            "a
b"
        ));
        assert!(messages[3].text.contains("✓ done"));
    }

    #[test]
    fn appearance_settings_round_trip() {
        let mut settings = Map::new();
        settings.insert("theme".into(), json!("light"));
        settings.insert("gui_backdrop".into(), json!(4));
        settings.insert("gui_accent".into(), json!(3));
        settings.insert("gui_motion".into(), json!(false));
        assert_eq!(setting_theme(&settings), ThemeMode::Light);
        if cfg!(target_os = "windows") {
            assert_eq!(setting_backdrop(&settings), Backdrop::AcrylicThin);
        } else {
            assert_eq!(setting_backdrop(&settings), Backdrop::None);
        }
        assert_eq!(setting_accent(&settings), accent_choices()[3].1);
        assert!(!setting_motion(&settings));
        assert_eq!(theme_setting_name(ThemeMode::System), "auto");
    }
}
