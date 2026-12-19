//! `handfree-gui`: the optional desktop window, built from the same `control::Controller` and session files as
//! the terminal and browser interfaces.
//!
//! This is the first (chat) milestone: Fluent theme + title bar + navigation sidebar of sessions, the live
//! conversation log (streamed from `Controller::listen()`), and a composer box. It is compiled only with
//! `--features gui`; the default single binary does not link GPUI or the component library.
mod md;

use crate::control::Controller;
use crate::session;
use fluent_gpui_components::{
    ActiveFluentTheme, Backdrop, ButtonStyle, FluentTheme, FluentThemeColors, InfoBarSeverity,
    NavItem, NavPaneMode, NavigationView, TextInputState, ThemeMode, UI_FONT_FAMILY, button,
    copy_button, expander, icon_button, info_bar, navigation_view, progress_bar, scroll_viewer,
    text_box, theme_ripple_overlay, title_bar,
};
use gpui::{
    AnyElement, App, AppContext, Bounds, Context, Entity, Focusable, Hsla, IntoElement,
    ParentElement, Render, ScrollHandle, SharedString, Styled, TitlebarOptions, Window,
    WindowBounds, WindowOptions, div, px, size,
};
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::Receiver;
use std::time::Duration;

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
    busy: bool,
    status: String,
    model: String,
    context: String,
    session_title: String,
    assistant_open: bool,
    thought_open: bool,
    tool_open: bool,
    chat_scroll: ScrollHandle,
}

impl AppState {
    fn new(cx: &mut Context<Self>) -> Self {
        let cwd = std::env::current_dir().unwrap_or_default();
        let composer = cx.new(|cx| TextInputState::new("", cx));
        let mut app = Self {
            cwd: cwd.clone(),
            sessions: Vec::new(),
            current: None,
            controller: None,
            events: None,
            messages: Vec::new(),
            composer,
            busy: false,
            status: String::new(),
            model: String::new(),
            context: String::new(),
            session_title: "handfree".into(),
            assistant_open: false,
            thought_open: false,
            tool_open: false,
            chat_scroll: ScrollHandle::new(),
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
                cx.background_executor().timer(Duration::from_millis(60)).await;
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

    fn open_session(&mut self, path: &Path) {
        if let Some(controller) = &self.controller
            && controller.busy()
        {
            controller.interrupt();
        }
        match Controller::open(path, &self.cwd) {
            Ok(controller) => {
                let (receiver, _) = controller.listen();
                let history = controller
                    .page_history("")
                    .map(|(records, _, _)| records)
                    .unwrap_or_default();
                self.current = Some(path.to_path_buf());
                self.messages = history_messages(history);
                self.events = Some(receiver);
                self.busy = controller.busy();
                self.status.clear();
                self.assistant_open = false;
                self.thought_open = false;
                self.tool_open = false;
                self.controller = Some(controller);
                self.refresh_meta();
                self.refresh_sessions();
                self.chat_scroll.scroll_to_bottom();
            }
            Err(error) => {
                self.status = format!("Could not open session: {error}");
                self.messages.push(ChatMessage {
                    role: Role::System,
                    text: self.status.clone(),
                });
            }
        }
    }

    fn select_session(&mut self, index: usize) {
        if let Some(entry) = self.sessions.get(index).cloned() {
            self.open_session(&entry.path);
        }
    }

    fn refresh_meta(&mut self) {
        let Some(controller) = &self.controller else {
            return;
        };
        let state = controller.state();
        self.busy = controller.busy() || state["busy"].as_bool().unwrap_or(false);
        self.model = state["model"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or("no model")
            .to_string();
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
        if text.is_empty() {
            return;
        }
        let Some(controller) = self.controller.clone() else {
            return;
        };
        let mode = if controller.busy() { "queue" } else { "steer" };
        match controller.send(&text, Vec::new(), mode) {
            Ok(_) => {
                self.busy = true;
                self.status.clear();
                self.refresh_meta();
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
        if events.is_empty() {
            return false;
        }
        for event in events {
            self.apply_event(event);
        }
        self.refresh_meta();
        self.chat_scroll.scroll_to_bottom();
        true
    }

    fn close_streams(&mut self) {
        self.assistant_open = false;
        self.thought_open = false;
        self.tool_open = false;
    }

    fn selected_index(&self) -> usize {
        let Some(current) = &self.current else {
            return 0;
        };
        self.sessions
            .iter()
            .position(|entry| entry.path == *current)
            .map_or(0, |i| i + 1)
    }
    fn apply_event(&mut self, event: Value) {
        let kind = event["type"].as_str().unwrap_or_default();
        match kind {
            "user" => {
                let text = event["text"].as_str().unwrap_or_default().to_string();
                if !text.is_empty() {
                    self.messages.push(ChatMessage { role: Role::User, text });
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
                    last.text.push_str(if ok { "\n✓ done" } else { "\n✗ failed" });
                }
                self.tool_open = false;
            }
            "turn_end" => {
                self.busy = false;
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
                messages.push(ChatMessage { role: Role::Tool, text });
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
        let bg = theme.window_bg();
        let colors = &theme.colors;
        let text_primary = colors.text_primary;
        let text_secondary = colors.text_secondary;
        let text_tertiary = colors.text_tertiary;
        let divider = colors.divider_stroke_default;
        let card_bg = colors.subtle_fill_secondary;

        let mut nav_items = vec![NavItem::item(0, Some("Add"), "New session")];
        for (index, entry) in self.sessions.iter().enumerate() {
            nav_items.push(NavItem::item(index + 1, Some("Chat"), entry.title.clone()));
        }
        let selected = self.selected_index();
        let nav_view = cx.entity().clone();
        let view_theme = cx.entity().clone();
        let next_mode = if theme.is_dark() { ThemeMode::Light } else { ThemeMode::Dark };
        let theme_icon = if theme.is_dark() { "WeatherSunny" } else { "WeatherMoon" };
        let theme_toggle = icon_button("handfree-theme", theme_icon)
            .style(ButtonStyle::Subtle)
            .on_click(move |window, cx| {
                let origin = window.mouse_position();
                if FluentTheme::set_mode_with_ripple(next_mode, origin, window, cx) {
                    view_theme.update(cx, |_, cx| cx.notify());
                }
            });
        let subtitle = format!(
            "{} · {}",
            if self.model.is_empty() { "handfree" } else { self.model.as_str() },
            self.cwd.display()
        );
        let tb = title_bar("handfree-title", "handfree")
            .subtitle(subtitle)
            .tall(true)
            .show_pane_toggle(true)
            .trailing(theme_toggle)
            .on_pane_toggle(|window, cx| NavigationView::toggle_pane("handfree-nav", window, cx));

        let mut list = div().flex().flex_col().gap(px(14.0)).p(px(24.0)).w_full();
        if self.messages.is_empty() {
            list = list.child(
                div()
                    .text_color(text_tertiary)
                    .child("Start a conversation; the model works with one bash tool."),
            );
        }
        for (index, message) in self.messages.iter().enumerate() {
            let (label, ink) = match message.role {
                Role::User => ("You", text_primary),
                Role::Assistant => ("Model", text_primary),
                Role::Thought => ("Thinking", text_tertiary),
                Role::Tool => ("Bash", text_secondary),
                Role::System => ("Session", text_tertiary),
            };
            let assistant = message.role == Role::Assistant;
            let body = if assistant {
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .children(render_markdown(&message.text, ink, colors))
            } else {
                div()
                    .w_full()
                    .whitespace_normal()
                    .text_size(px(14.0))
                    .text_color(ink)
                    .child(SharedString::from(message.text.clone()))
            };
            let mut head = div()
                .w_full()
                .flex()
                .items_center()
                .justify_between()
                .child(div().text_xs().text_color(text_tertiary).child(label));
            if assistant && !message.text.is_empty() {
                head = head.child(copy_button(
                    ("handfree-copy", index),
                    message.text.clone(),
                ));
            }
            let card = match message.role {
                Role::Tool | Role::Thought => div().w_full().child(
                    expander(("handfree-msg", index), label)
                        .expanded(message.role == Role::Tool)
                        .child(body),
                ),
                Role::User => div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .bg(card_bg)
                    .rounded(px(8.0))
                    .p(px(12.0))
                    .child(head)
                    .child(body),
                _ => div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .child(head)
                    .child(body),
            };
            list = list.child(card);
        }
        let chat = div().flex_1().min_h_0().overflow_hidden().child(
            scroll_viewer("handfree-chat")
                .flex_1()
                .scroll_handle(self.chat_scroll.clone())
                .child(list),
        );
        let status = if !self.status.is_empty() {
            self.status.clone()
        } else if self.busy {
            "Working…".to_string()
        } else if self.context.is_empty() {
            self.model.clone()
        } else {
            format!("{} · {}", self.model, self.context)
        };
        let header = div()
            .flex()
            .items_center()
            .justify_between()
            .px(px(24.0))
            .py(px(12.0))
            .border_b_1()
            .border_color(divider)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .child(
                        div()
                            .text_size(px(18.0))
                            .text_color(text_primary)
                            .child(SharedString::from(self.session_title.clone())),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(text_secondary)
                            .child(SharedString::from(status)),
                    ),
            )
            .child({
                let caption = if self.context.is_empty() {
                    self.model.clone()
                } else {
                    self.context.clone()
                };
                let mut right = div().flex().items_center().gap(px(12.0)).child(
                    div()
                        .text_xs()
                        .text_color(text_tertiary)
                        .child(SharedString::from(caption)),
                );
                if self.busy {
                    right = right.child(progress_bar(0.0).indeterminate(true).width(110.0));
                }
                right
            });
        let send_state = cx.entity().clone();
        let send_input = self.composer.clone();
        let composer_box = text_box("handfree-composer", self.composer.clone())
            .placeholder("Ask anything…")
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
            .accent()
            .on_click(move |_, cx| {
                let text = click_state.read(cx).composer.read(cx).text().to_string();
                click_state.update(cx, |app, cx| {
                    app.submit(text);
                    click_input.update(cx, |input, cx| input.clear(cx));
                    cx.notify();
                });
            });
        let mut buttons = div().flex().items_center().gap(px(8.0)).child(send_button);
        if self.busy {
            let stop_state = cx.entity().clone();
            let stop_button = button("handfree-stop", "Stop")
                .style(ButtonStyle::Subtle)
                .on_click(move |_, cx| {
                    stop_state.update(cx, |app, cx| {
                        app.stop();
                        cx.notify();
                    });
                });
            buttons = buttons.child(stop_button);
        }
        let composer_row = div()
            .flex()
            .items_end()
            .gap(px(10.0))
            .p(px(20.0))
            .border_t_1()
            .border_color(divider)
            .child(div().flex_1().min_w_0().child(composer_box))
            .child(buttons);
        let mut body = div()
            .flex()
            .flex_col()
            .flex_1()
            .h_full()
            .min_h_0()
            .child(header);
        if !self.status.is_empty() {
            body = body.child(
                info_bar("handfree-status", "Status")
                    .message(self.status.clone())
                    .severity(status_severity(&self.status))
                    .open(true)
                    .closable(false),
            );
        }
        body = body.child(chat).child(composer_row);
        let shell = navigation_view("handfree-nav", nav_items, selected)
            .mode(NavPaneMode::Left)
            .pane_width(280.0)
            .window_title_bar(true)
            .content(body)
            .on_select(move |idx, _, cx| {
                nav_view.update(cx, |app, cx| {
                    if idx == 0 {
                        app.new_session();
                    } else {
                        app.select_session(idx - 1);
                    }
                    cx.notify();
                });
            });
        div()
            .relative()
            .size_full()
            .bg(bg)
            .font_family(UI_FONT_FAMILY)
            .text_color(text_primary)
            .flex()
            .flex_col()
            .child(tb)
            .child(div().flex_1().w_full().overflow_hidden().child(shell))
            .child(theme_ripple_overlay())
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
                        .join("
"),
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

fn status_severity(status: &str) -> InfoBarSeverity {
    if status.starts_with("Could not") || status.starts_with("Not sent") {
        InfoBarSeverity::Error
    } else if status.starts_with("Retrying") || status.starts_with("Stopping") {
        InfoBarSeverity::Warning
    } else {
        InfoBarSeverity::Informational
    }
}

/// Opens the desktop window. The CLI's `handfree-gui` binary calls this; it returns 0 when the event loop ends.
pub fn run() -> i32 {
    gpui_platform::application().run(|cx: &mut App| {
        fluent_gpui_components::init(cx);
        let bounds = Bounds::centered(None, size(px(1180.0), px(800.0)), cx);
        let backdrop = Backdrop::Mica.clamp_supported();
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
