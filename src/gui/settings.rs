//! The desktop settings centre: grouped navigation on the left, one page on the right. Data comes from the same
//! workbench actions the browser page calls (`crate::workbench::Workbench`), run on background threads.
use super::*;
use crate::workbench::{HubApi, Workbench, WorkbenchError};
use fluent_gpui_components::{TypeStyle, toggle_switch};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SettingsTab {
    General,
    Appearance,
    Shortcuts,
    Models,
    Connections,
    Context,
    Mcp,
    Skills,
    Usage,
    Workspaces,
    Trash,
    About,
}

impl SettingsTab {
    pub(super) const ALL: [SettingsTab; 12] = [
        SettingsTab::General,
        SettingsTab::Appearance,
        SettingsTab::Shortcuts,
        SettingsTab::Models,
        SettingsTab::Connections,
        SettingsTab::Context,
        SettingsTab::Mcp,
        SettingsTab::Skills,
        SettingsTab::Usage,
        SettingsTab::Workspaces,
        SettingsTab::Trash,
        SettingsTab::About,
    ];

    pub(super) fn label(self, zh: bool) -> &'static str {
        match (self, zh) {
            (SettingsTab::General, false) => "General",
            (SettingsTab::General, true) => "通用",
            (SettingsTab::Appearance, false) => "Appearance",
            (SettingsTab::Appearance, true) => "外观",
            (SettingsTab::Shortcuts, false) => "Shortcuts",
            (SettingsTab::Shortcuts, true) => "快捷键",
            (SettingsTab::Models, false) => "Models",
            (SettingsTab::Models, true) => "模型",
            (SettingsTab::Connections, false) => "Connections",
            (SettingsTab::Connections, true) => "连接与参数",
            (SettingsTab::Context, false) => "Context",
            (SettingsTab::Context, true) => "上下文",
            (SettingsTab::Mcp, false) => "MCP servers",
            (SettingsTab::Mcp, true) => "MCP 服务",
            (SettingsTab::Skills, false) => "Skills",
            (SettingsTab::Skills, true) => "技能",
            (SettingsTab::Usage, false) => "Usage",
            (SettingsTab::Usage, true) => "用量",
            (SettingsTab::Workspaces, false) => "Workspaces",
            (SettingsTab::Workspaces, true) => "工作空间",
            (SettingsTab::Trash, false) => "Trash",
            (SettingsTab::Trash, true) => "废纸篓",
            (SettingsTab::About, false) => "About",
            (SettingsTab::About, true) => "关于",
        }
    }

    pub(super) fn caption(self, zh: bool) -> Option<&'static str> {
        match (self, zh) {
            (SettingsTab::Mcp, false) => Some("Tools"),
            (SettingsTab::Mcp, true) => Some("工具"),
            (SettingsTab::Usage, false) => Some("Data"),
            (SettingsTab::Usage, true) => Some("数据"),
            (SettingsTab::About, false) => Some("Freehand"),
            (SettingsTab::About, true) => Some("Freehand"),
            _ => None,
        }
    }

    pub(super) fn subtitle(self, zh: bool) -> &'static str {
        match (self, zh) {
            (SettingsTab::General, false) => {
                "How conversations behave, and when Freehand asks for your attention."
            }
            (SettingsTab::General, true) => "会话如何运作，以及 Freehand 何时提醒你。",
            (SettingsTab::Appearance, false) => "Theme, accent colour, material and motion.",
            (SettingsTab::Appearance, true) => "主题、强调色、材质与动效。",
            (SettingsTab::Shortcuts, false) => "Keys for what you do most.",
            (SettingsTab::Shortcuts, true) => "常用操作的快捷键。",
            (SettingsTab::Models, false) => {
                "The model new conversations use, and how Freehand reaches it."
            }
            (SettingsTab::Models, true) => "新会话使用的模型，以及 Freehand 如何连接它。",
            (SettingsTab::Connections, false) => {
                "The services that run your models. Keys stay on this computer."
            }
            (SettingsTab::Connections, true) => "运行模型的服务。密钥只保存在本机。",
            (SettingsTab::Context, false) => {
                "What happens when a long conversation outgrows the model's context window."
            }
            (SettingsTab::Context, true) => "长对话超出模型上下文窗口时的处理方式。",
            (SettingsTab::Mcp, false) => {
                "Tools from MCP servers. The model reaches them from bash with handfree mcp."
            }
            (SettingsTab::Mcp, true) => {
                "来自 MCP 服务器的工具。模型通过 bash 中的 handfree mcp 使用它们。"
            }
            (SettingsTab::Skills, false) => {
                "Instructions you keep for particular kinds of task, read by the model when one matches."
            }
            (SettingsTab::Skills, true) => "为特定任务准备的说明，任务匹配时模型会读取。",
            (SettingsTab::Usage, false) => {
                "What your conversations cost, estimated from the tokens they used."
            }
            (SettingsTab::Usage, true) => "根据用量估算的会话花费。",
            (SettingsTab::Workspaces, false) => {
                "Folders Freehand made so a conversation could work apart from your checkout."
            }
            (SettingsTab::Workspaces, true) => "Freehand 创建的独立工作文件夹。",
            (SettingsTab::Trash, false) => {
                "Deleted conversations, with their history, until you delete them for good."
            }
            (SettingsTab::Trash, true) => "已删除的会话及其历史，直到永久删除。",
            (SettingsTab::About, false) => "Where things are, and the version you are running.",
            (SettingsTab::About, true) => "文件位置与当前版本。",
        }
    }
}

/// Workbench calls run on a thread of their own; these messages bring the results back to the UI thread.
pub(super) enum SettingsMsg {
    Connections(Result<Value, String>),
    Usage(Result<Value, String>),
    Trash(Result<Value, String>),
    Workspaces(Result<Value, String>),
    Skills(Result<(Value, Vec<Value>), String>),
    Health(Result<Value, String>),
    ConnectionModels(Result<Value, String>),
    Action {
        tag: &'static str,
        result: Result<Value, String>,
    },
    McpChecked {
        name: String,
        result: Result<String, String>,
    },
}

/// The hub the embedded workbench talks to: the one open conversation and its folder.
pub(super) struct GuiHub {
    pub cwd: std::sync::Mutex<PathBuf>,
    pub current: std::sync::Mutex<Option<Arc<Controller>>>,
}

impl HubApi for GuiHub {
    fn controller(&self, sid: &str) -> Result<Arc<Controller>, WorkbenchError> {
        let current = self
            .current
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(controller) = current {
            let id = controller
                .dir
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            if id == sid {
                return Ok(controller);
            }
        }
        let dir = crate::home::sessions_dir().join(sid);
        let info = crate::session::info(&dir)
            .ok_or_else(|| WorkbenchError::new("No such session.", 404))?;
        let cwd = info
            .cwd()
            .map(PathBuf::from)
            .filter(|p| p.is_dir())
            .unwrap_or_else(|| self.cwd.lock().unwrap_or_else(|e| e.into_inner()).clone());
        Controller::open(&dir, &cwd).map_err(|error| WorkbenchError::new(error.to_string(), 500))
    }

    fn controllers(&self) -> Vec<Arc<Controller>> {
        self.current
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .into_iter()
            .collect()
    }

    fn listed_sessions(&self) -> Vec<session::SessionInfo> {
        session::all_sessions()
    }

    fn projects(&self, _cwd: &Path) -> Vec<Value> {
        Vec::new()
    }

    fn list_project(&self, _path: &str, _listed: bool) -> Result<String, WorkbenchError> {
        Err(WorkbenchError::new(
            "This is not available in the desktop window.",
            404,
        ))
    }

    fn cwd(&self) -> PathBuf {
        self.cwd.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn credentials(&self) -> Vec<Value> {
        Vec::new()
    }

    fn build(&self) -> String {
        format!("handfree {}", env!("CARGO_PKG_VERSION"))
    }

    fn busy(&self) -> bool {
        self.current
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_some_and(|controller| controller.busy())
    }
}

pub(super) struct SettingsState {
    pub tab: SettingsTab,
    pub tx: Sender<SettingsMsg>,
    pub rx: Receiver<SettingsMsg>,
    pub wb: Arc<Workbench>,
    pub hub: Arc<GuiHub>,
    pub pending: usize,
    pub values: Map<String, Value>,
    pub connections: Value,
    pub connections_loaded: bool,
    pub usage: Value,
    pub usage_days: u32,
    pub usage_loading: bool,
    pub trash: Vec<Value>,
    pub trash_loaded: bool,
    /// Project folders the Trash page has opened. Every project starts collapsed.
    pub trash_open: std::collections::HashSet<String>,
    pub workspaces: Vec<Value>,
    pub workspaces_free: Value,
    pub workspaces_loaded: bool,
    pub user_skills: Vec<Value>,
    pub project_skills: Vec<Value>,
    pub skills_loaded: bool,
    pub health: Value,
    pub selected_connection: String,
    pub connection_preset: Option<Value>,
    pub conn_name: Entity<TextInputState>,
    pub conn_model: Entity<TextInputState>,
    pub conn_base: Entity<TextInputState>,
    pub conn_effort: Entity<TextInputState>,
    pub conn_context: Entity<TextInputState>,
    pub conn_max_output: Entity<TextInputState>,
    pub conn_key: Entity<TextInputState>,
    pub conn_notice: String,
    pub conn_models: Vec<String>,
    pub conn_checking: bool,
    pub mcp_name: Entity<TextInputState>,
    pub mcp_target: Entity<TextInputState>,
    pub mcp_pairs: Entity<TextInputState>,
    pub mcp_output: String,
    pub skill_name: Entity<TextInputState>,
    pub skill_text: Entity<TextInputState>,
    pub skill_notice: String,
    pub editing_skill: String,
    pub general_notice: String,
    pub confirm_trash: Option<String>,
    pub compact_enabled: bool,
    pub compact_threshold: Entity<TextInputState>,
    pub compact_reserve: Entity<TextInputState>,
    pub compact_recent: Entity<TextInputState>,
    pub compact_notice: String,
    pub editor_open: bool,
    pub sidebar_recent_open: bool,
    pub provider_open: bool,
}

impl SettingsState {
    pub(super) fn new(cx: &mut Context<AppState>) -> Self {
        let values = crate::settings::load_settings();
        let compaction = values.get("compaction").cloned().unwrap_or(Value::Null);
        let compact_enabled = compaction["enabled"].as_bool().unwrap_or(true);
        let field =
            |cx: &mut Context<AppState>, text: String| cx.new(|cx| TextInputState::new(text, cx));
        let (tx, rx) = channel();
        let hub = Arc::new(GuiHub {
            cwd: std::sync::Mutex::new(PathBuf::new()),
            current: std::sync::Mutex::new(None),
        });
        let wb = Arc::new(Workbench::new(Arc::clone(&hub) as Arc<dyn HubApi>));
        let num = |value: Option<&Value>| -> String {
            match value {
                Some(Value::Number(n)) => n.to_string(),
                Some(Value::String(s)) => s.clone(),
                _ => String::new(),
            }
        };
        Self {
            tab: SettingsTab::General,
            tx,
            rx,
            wb,
            hub,
            pending: 0,
            values,
            connections: Value::Null,
            connections_loaded: false,
            usage: Value::Null,
            usage_days: 7,
            usage_loading: false,
            trash: Vec::new(),
            trash_loaded: false,
            trash_open: std::collections::HashSet::new(),
            workspaces: Vec::new(),
            workspaces_free: Value::Null,
            workspaces_loaded: false,
            user_skills: Vec::new(),
            project_skills: Vec::new(),
            skills_loaded: false,
            health: Value::Null,
            selected_connection: String::new(),
            connection_preset: None,
            conn_name: field(cx, String::new()),
            conn_model: field(cx, String::new()),
            conn_base: field(cx, String::new()),
            conn_effort: field(cx, String::new()),
            conn_context: field(cx, String::new()),
            conn_max_output: field(cx, String::new()),
            conn_key: field(cx, String::new()),
            conn_notice: String::new(),
            conn_models: Vec::new(),
            conn_checking: false,
            mcp_name: field(cx, String::new()),
            mcp_target: field(cx, String::new()),
            mcp_pairs: field(cx, String::new()),
            mcp_output: String::new(),
            skill_name: field(cx, String::new()),
            skill_text: field(cx, String::new()),
            skill_notice: String::new(),
            editing_skill: String::new(),
            general_notice: String::new(),
            confirm_trash: None,
            compact_enabled,
            compact_threshold: field(cx, num(compaction.get("threshold_tokens"))),
            compact_reserve: field(cx, num(compaction.get("reserve_tokens"))),
            compact_recent: field(cx, num(compaction.get("keep_recent_tokens"))),
            compact_notice: String::new(),
            editor_open: false,
            sidebar_recent_open: false,
            provider_open: false,
        }
    }

    pub(super) fn spawn(
        &mut self,
        work: impl FnOnce(Arc<Workbench>) -> SettingsMsg + Send + 'static,
    ) {
        self.pending += 1;
        let tx = self.tx.clone();
        let wb = Arc::clone(&self.wb);
        std::thread::spawn(move || {
            let _ = tx.send(work(wb));
        });
    }

    pub(super) fn load_connections(&mut self) {
        self.spawn(|wb| {
            SettingsMsg::Connections(
                wb.get("connections", &json!({}))
                    .map_err(|error| error.message),
            )
        });
    }

    pub(super) fn load_usage(&mut self) {
        self.usage_loading = true;
        self.spawn(|wb| {
            SettingsMsg::Usage(wb.get("usage", &json!({})).map_err(|error| error.message))
        });
    }

    pub(super) fn load_trash(&mut self) {
        self.spawn(|wb| {
            SettingsMsg::Trash(wb.get("trash", &json!({})).map_err(|error| error.message))
        });
    }

    pub(super) fn load_workspaces(&mut self) {
        self.spawn(|wb| {
            SettingsMsg::Workspaces(
                wb.get("workspaces", &json!({}))
                    .map_err(|error| error.message),
            )
        });
    }

    pub(super) fn load_skills(&mut self, cwd: PathBuf, trusted: bool) {
        self.spawn(move |wb| {
            let result = (|| -> Result<(Value, Vec<Value>), String> {
                let user = wb
                    .get("skills", &json!({}))
                    .map_err(|error| error.message)?;
                let home_skills = crate::home::home().join("skills");
                let project = crate::skills::skills(&cwd, trusted)
                    .into_iter()
                    .filter(|skill| !skill.path.starts_with(&home_skills))
                    .map(|skill| {
                        json!({
                            "name": skill.name,
                            "description": skill.description,
                            "path": skill.path.display().to_string(),
                        })
                    })
                    .collect::<Vec<Value>>();
                Ok((user, project))
            })();
            SettingsMsg::Skills(result)
        });
    }

    pub(super) fn load_health(&mut self) {
        self.spawn(|wb| {
            SettingsMsg::Health(wb.get("health", &json!({})).map_err(|error| error.message))
        });
    }

    pub(super) fn check_connection_models(&mut self, request: Value) {
        self.conn_checking = true;
        self.conn_notice = "Asking the service for its models…".into();
        self.spawn(move |wb| {
            SettingsMsg::ConnectionModels(
                wb.post("connection-models", &request)
                    .map_err(|error| error.message),
            )
        });
    }

    pub(super) fn post_action(&mut self, tag: &'static str, action: &'static str, data: Value) {
        self.spawn(move |wb| SettingsMsg::Action {
            tag,
            result: wb.post(action, &data).map_err(|error| error.message),
        });
    }

    pub(super) fn check_mcp(&mut self, name: String, spec: Value) {
        self.pending += 1;
        self.mcp_output = format!("Asking {name}…");
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let result = (|| -> Result<String, String> {
                let mut client =
                    crate::mcp::open_client(&name, &spec, std::time::Duration::from_secs(20))
                        .map_err(|error| error.0)?;
                let tools = client.tools().map_err(|error| error.0)?;
                let lines: Vec<String> = tools
                    .iter()
                    .map(|tool| {
                        format!(
                            "{}: {}",
                            tool["name"].as_str().unwrap_or("?"),
                            tool["description"]
                                .as_str()
                                .unwrap_or("")
                                .lines()
                                .next()
                                .unwrap_or("")
                        )
                    })
                    .collect();
                Ok(if lines.is_empty() {
                    "It answers, and offers no tools.".to_string()
                } else {
                    lines.join("\n")
                })
            })();
            let _ = tx.send(SettingsMsg::McpChecked { name, result });
        });
    }

    /// Adds (or replaces) one MCP server in the saved settings; returns what to tell the person.
    pub(super) fn add_mcp(
        &mut self,
        name: &str,
        target: &str,
        pairs: &str,
    ) -> Result<String, String> {
        let name = name.trim();
        if !crate::workbench::is_server_name(name) {
            return Err("A server's name is letters, digits, `_`, `.` and `-`.".into());
        }
        let target = target.trim();
        if target.is_empty() {
            return Err("Give the command that starts the server, or its http(s) address.".into());
        }
        let (_, values) = crate::workbench::parse_mcp("", pairs).map_err(|e| e.message)?;
        let mut spec = Map::new();
        if target.starts_with("http://") || target.starts_with("https://") {
            spec.insert("url".into(), json!(target));
            if !values.is_empty() {
                spec.insert("headers".into(), Value::Object(values));
            }
        } else {
            let (argv, env) = crate::workbench::parse_mcp(target, pairs).map_err(|e| e.message)?;
            if argv.is_empty() {
                return Err(
                    "Give the command that starts the server, or its http(s) address.".into(),
                );
            }
            spec.insert("command".into(), json!(argv[0]));
            spec.insert("args".into(), json!(argv[1..].to_vec()));
            if !env.is_empty() {
                spec.insert("env".into(), Value::Object(env));
            }
        }
        let settings = crate::settings::load_settings();
        let mut servers = settings
            .get("mcp_servers")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        servers.insert(name.to_string(), Value::Object(spec));
        crate::settings::save_setting("mcp_servers", Value::Object(servers))?;
        Ok(format!("{name} added"))
    }

    pub(super) fn remove_mcp(&mut self, name: &str) -> Result<String, String> {
        let settings = crate::settings::load_settings();
        let mut servers = settings
            .get("mcp_servers")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        servers.shift_remove(name);
        crate::settings::save_setting("mcp_servers", Value::Object(servers))?;
        Ok(format!("{name} removed"))
    }
}

fn section_title(text: &str, colors: &FluentThemeColors) -> AnyElement {
    div()
        .pt(px(10.0))
        .text_size(px(15.0))
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .text_color(colors.text_primary)
        .child(SharedString::from(text.to_string()))
        .into_any_element()
}

fn page_intro(title: &str, subtitle: &str, colors: &FluentThemeColors) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .gap(px(4.0))
        .child(
            fluent_text(title.to_string())
                .style(TypeStyle::Title)
                .size(26.0)
                .color(colors.text_primary),
        )
        .child(fluent_text(subtitle.to_string()).size(13.0).secondary())
        .into_any_element()
}

fn row_card(
    title: &str,
    detail: &str,
    control: impl IntoElement,
    colors: &FluentThemeColors,
) -> AnyElement {
    card()
        .child(
            div()
                .w_full()
                .flex()
                .items_center()
                .gap(px(16.0))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .flex_1()
                        .min_w(px(0.0))
                        .child(
                            fluent_text(title.to_string())
                                .style(TypeStyle::BodyStrong)
                                .size(14.0)
                                .color(colors.text_primary),
                        )
                        .child(fluent_text(detail.to_string()).size(12.0).secondary()),
                )
                .child(control),
        )
        .into_any_element()
}

fn notice_line(text: &str, colors: &FluentThemeColors) -> AnyElement {
    if text.is_empty() {
        return div().into_any_element();
    }
    let lowered = text.to_lowercase();
    let color = if lowered.contains("could not")
        || lowered.contains("invalid")
        || lowered.contains("failed")
        || lowered.contains("unknown")
        || lowered.contains("error")
        || lowered.contains("choose")
        || lowered.contains("give ")
        || lowered.contains("use ")
    {
        colors.info_error.icon_fg
    } else {
        colors.text_secondary
    };
    div()
        .w_full()
        .pt(px(2.0))
        .whitespace_normal()
        .child(fluent_text(text.to_string()).size(12.0).color(color))
        .into_any_element()
}

fn label_text(text: &str, colors: &FluentThemeColors) -> AnyElement {
    div()
        .text_size(px(12.0))
        .text_color(colors.text_secondary)
        .child(SharedString::from(text.to_string()))
        .into_any_element()
}

fn form_field(label: &str, input: impl IntoElement, colors: &FluentThemeColors) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .gap(px(4.0))
        .flex_1()
        .min_w(px(160.0))
        .child(label_text(label, colors))
        .child(input)
        .into_any_element()
}

fn set_input(entity: &Entity<TextInputState>, text: &str, cx: &mut Context<AppState>) {
    let text = text.to_string();
    entity.update(cx, |state, cx| state.set_text(text, cx));
}

fn text_of(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        _ => String::new(),
    }
}

impl AppState {
    pub(super) fn open_settings(&mut self, tab: Option<SettingsTab>, cx: &mut Context<Self>) {
        let _ = cx;
        self.view = View::Settings;
        if let Some(tab) = tab {
            self.settings.tab = tab;
        }
        self.settings.values = crate::settings::load_settings();
        self.load_settings_tab();
    }

    pub(super) fn load_settings_tab(&mut self) {
        match self.settings.tab {
            SettingsTab::Models | SettingsTab::Connections => {
                if !self.settings.connections_loaded && self.settings.pending == 0 {
                    self.settings.load_connections();
                }
            }
            SettingsTab::Skills => {
                if !self.settings.skills_loaded {
                    self.settings.load_skills(self.cwd.clone(), self.trusted());
                }
            }
            SettingsTab::Usage => {
                if self.settings.usage.is_null() && !self.settings.usage_loading {
                    self.settings.load_usage();
                }
            }
            SettingsTab::Workspaces => {
                if !self.settings.workspaces_loaded {
                    self.settings.load_workspaces();
                }
            }
            SettingsTab::Trash => {
                if !self.settings.trash_loaded {
                    self.settings.load_trash();
                }
            }
            SettingsTab::About if self.settings.health.is_null() => {
                self.settings.load_health();
            }
            _ => {}
        }
    }

    fn fill_connection_form(
        &mut self,
        cx: &mut Context<Self>,
        id: Option<&str>,
        preset: Option<Value>,
    ) {
        let (name, config, models) = if let Some(id) = id {
            let Some(item) = self.settings.connections["items"]
                .as_array()
                .and_then(|items| items.iter().find(|item| item["id"] == json!(id)))
                .cloned()
            else {
                return;
            };
            let models = item["models"]
                .as_array()
                .map(|list| {
                    list.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            (text_of(&item["name"]), item["config"].clone(), models)
        } else if let Some(preset) = &preset {
            (
                text_of(&preset["name"]),
                preset["config"].clone(),
                Vec::new(),
            )
        } else {
            (String::new(), json!({}), Vec::new())
        };
        self.settings.selected_connection = id.unwrap_or("").to_string();
        self.settings.connection_preset = preset;
        self.settings.conn_models = models;
        set_input(&self.settings.conn_name, &name, cx);
        set_input(&self.settings.conn_model, &text_of(&config["model"]), cx);
        set_input(&self.settings.conn_base, &text_of(&config["api_base"]), cx);
        set_input(
            &self.settings.conn_effort,
            &text_of(&config["reasoning_effort"]),
            cx,
        );
        set_input(
            &self.settings.conn_context,
            &text_of(&config["context_window"]),
            cx,
        );
        set_input(
            &self.settings.conn_max_output,
            &text_of(&config["max_output_tokens"]),
            cx,
        );
        set_input(&self.settings.conn_key, "", cx);
        self.settings.conn_notice.clear();
    }

    pub(super) fn apply_settings_msg(&mut self, msg: SettingsMsg, cx: &mut Context<Self>) {
        self.settings.pending = self.settings.pending.saturating_sub(1);
        match msg {
            SettingsMsg::Connections(result) => match result {
                Ok(value) => {
                    self.settings.connections = value;
                    self.settings.connections_loaded = true;
                    let items = self.settings.connections["items"]
                        .as_array()
                        .cloned()
                        .unwrap_or_default();
                    let keep = !self.settings.selected_connection.is_empty()
                        && items
                            .iter()
                            .any(|item| item["id"] == json!(self.settings.selected_connection));
                    if !keep {
                        let active = self.settings.connections["active"].clone();
                        let pick = items
                            .iter()
                            .find(|item| item["id"] == active)
                            .or_else(|| items.first())
                            .and_then(|item| item["id"].as_str().map(str::to_string));
                        if let Some(id) = pick {
                            self.fill_connection_form(cx, Some(&id), None);
                        } else if items.is_empty() {
                            self.fill_connection_form(cx, None, None);
                        }
                    }
                }
                Err(error) => self.settings.conn_notice = error,
            },
            SettingsMsg::Usage(result) => {
                self.settings.usage_loading = false;
                match result {
                    Ok(value) => self.settings.usage = value,
                    Err(error) => self.settings.conn_notice = error,
                }
            }
            SettingsMsg::Trash(result) => match result {
                Ok(value) => {
                    self.settings.trash = value["items"].as_array().cloned().unwrap_or_default();
                    self.settings.trash_loaded = true;
                }
                Err(error) => self.settings.general_notice = error,
            },
            SettingsMsg::Workspaces(result) => match result {
                Ok(value) => {
                    self.settings.workspaces =
                        value["items"].as_array().cloned().unwrap_or_default();
                    self.settings.workspaces_free = value["free"].clone();
                    self.settings.workspaces_loaded = true;
                }
                Err(error) => self.settings.general_notice = error,
            },
            SettingsMsg::Skills(result) => match result {
                Ok((user, project)) => {
                    self.settings.user_skills =
                        user["items"].as_array().cloned().unwrap_or_default();
                    self.settings.project_skills = project;
                    self.settings.skills_loaded = true;
                }
                Err(error) => self.settings.skill_notice = error,
            },
            SettingsMsg::Health(result) => match result {
                Ok(value) => self.settings.health = value,
                Err(error) => self.settings.conn_notice = error,
            },
            SettingsMsg::ConnectionModels(result) => {
                self.settings.conn_checking = false;
                match result {
                    Ok(value) => {
                        self.settings.conn_models = value["models"]
                            .as_array()
                            .map(|list| {
                                list.iter()
                                    .filter_map(Value::as_str)
                                    .map(str::to_string)
                                    .collect::<Vec<_>>()
                            })
                            .unwrap_or_default();
                        let error = value["models_error"].as_str().unwrap_or("");
                        self.settings.conn_notice = if !error.is_empty() {
                            format!("The service could not be listed: {error}")
                        } else {
                            format!(
                                "{} model(s) available on this connection.",
                                self.settings.conn_models.len()
                            )
                        };
                    }
                    Err(error) => self.settings.conn_notice = error,
                }
            }
            SettingsMsg::Action { tag, result } => match tag {
                "connection-saved" => match result {
                    Ok(value) => {
                        let id = value["id"].as_str().unwrap_or_default().to_string();
                        self.settings.connections_loaded = false;
                        self.settings.load_connections();
                        if !id.is_empty() {
                            self.fill_connection_form(cx, Some(&id), None);
                        }
                        self.settings.conn_notice = "Connection saved.".into();
                    }
                    Err(error) => self.settings.conn_notice = error,
                },
                "connections-changed" => match result {
                    Ok(_) => {
                        self.settings.selected_connection.clear();
                        self.settings.connections_loaded = false;
                        self.settings.load_connections();
                        self.settings.conn_notice = "Connections updated.".into();
                    }
                    Err(error) => self.settings.conn_notice = error,
                },
                "skill-saved" | "skill-removed" => match result {
                    Ok(_) => {
                        self.settings.skills_loaded = false;
                        self.settings.load_skills(self.cwd.clone(), self.trusted());
                        self.request_commands();
                        self.settings.skill_notice = if tag == "skill-removed" {
                            "Skill removed.".into()
                        } else {
                            "Skill saved.".into()
                        };
                    }
                    Err(error) => self.settings.skill_notice = error,
                },
                "trash-changed" => match result {
                    Ok(_) => {
                        self.settings.trash_loaded = false;
                        self.settings.load_trash();
                        self.request_sessions();
                        self.settings.conn_notice = "Trash updated.".into();
                    }
                    Err(error) => self.settings.conn_notice = error,
                },
                "workspaces-changed" => match result {
                    Ok(_) => {
                        self.settings.workspaces_loaded = false;
                        self.settings.load_workspaces();
                        self.settings.general_notice = "Workspace cleaned up.".into();
                    }
                    Err(error) => self.settings.general_notice = error,
                },
                _ => match result {
                    Ok(_) => self.settings.conn_notice = "Saved.".into(),
                    Err(error) => self.settings.conn_notice = error,
                },
            },
            SettingsMsg::McpChecked { name, result } => {
                self.settings.mcp_output = match result {
                    Ok(text) => format!("{name}\n{text}"),
                    Err(error) => format!("{name}: {error}"),
                };
            }
        }
    }
}

impl AppState {
    pub(super) fn render_settings(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.load_settings_tab();
        let theme = cx.fluent_theme().clone();
        let colors = theme.colors.clone();
        let text_primary = colors.text_primary;
        let text_secondary = colors.text_secondary;
        let divider = colors.divider_stroke_default;

        let mut nav = div()
            .w(px(210.0))
            .h_full()
            .flex_shrink_0()
            .flex()
            .flex_col()
            .gap(px(2.0))
            .p(px(14.0))
            .border_r_1()
            .border_color(divider)
            .child(
                div()
                    .px(px(10.0))
                    .pb(px(6.0))
                    .text_size(px(12.0))
                    .text_color(text_secondary)
                    .child(self.tr("Settings", "设置")),
            );
        for tab in SettingsTab::ALL {
            if let Some(caption) = tab.caption(self.lang.is_zh()) {
                nav = nav.child(
                    div()
                        .px(px(10.0))
                        .pt(px(12.0))
                        .pb(px(4.0))
                        .text_size(px(11.0))
                        .text_color(colors.text_tertiary)
                        .child(caption),
                );
            }
            let active = self.settings.tab == tab;
            let view = cx.entity().clone();
            nav = nav.child(
                div()
                    .id(("settings-tab", tab as usize))
                    .w_full()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .px(px(10.0))
                    .py(px(7.0))
                    .rounded(px(6.0))
                    .bg(if active {
                        colors.ctrl_fill_secondary
                    } else {
                        gpui::transparent_black()
                    })
                    .child(div().w(px(3.0)).h(px(14.0)).rounded(px(2.0)).bg(if active {
                        colors.accent_default
                    } else {
                        gpui::transparent_black()
                    }))
                    .child(
                        fluent_text(tab.label(self.lang.is_zh()))
                            .size(13.0)
                            .color(if active { text_primary } else { text_secondary }),
                    )
                    .on_click(move |_, _, cx| {
                        view.update(cx, |app, cx| {
                            app.settings.tab = tab;
                            app.load_settings_tab();
                            cx.notify();
                        });
                    }),
            );
        }

        let mut page = div()
            .w_full()
            .max_w(px(920.0))
            .flex()
            .flex_col()
            .flex_shrink_0()
            .gap(px(12.0))
            .p(px(28.0))
            .child(page_intro(
                self.settings.tab.label(self.lang.is_zh()),
                self.settings.tab.subtitle(self.lang.is_zh()),
                &colors,
            ));
        page = page.child(self.render_settings_page(&colors, cx));
        let body = div().flex().flex_1().min_w(px(0.0)).min_h_0().child(
            scroll_viewer(("handfree-settings-scroll", self.settings.tab as usize))
                .flex_1()
                .child(
                    div()
                        .w_full()
                        .flex()
                        .justify_center()
                        .items_start()
                        .child(page),
                ),
        );
        div()
            .flex()
            .flex_1()
            .min_h_0()
            .w_full()
            .child(nav)
            .child(body)
            .into_any_element()
    }

    fn render_settings_page(
        &mut self,
        colors: &FluentThemeColors,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        match self.settings.tab {
            SettingsTab::General => self.settings_general(colors, cx),
            SettingsTab::Appearance => self.settings_appearance(colors, cx),
            SettingsTab::Shortcuts => self.settings_shortcuts(colors),
            SettingsTab::Models => self.settings_models(colors, cx),
            SettingsTab::Connections => self.settings_connections(colors, cx),
            SettingsTab::Context => self.settings_context(colors, cx),
            SettingsTab::Mcp => self.settings_mcp(colors, cx),
            SettingsTab::Skills => self.settings_skills(colors, cx),
            SettingsTab::Usage => self.settings_usage(colors, cx),
            SettingsTab::Workspaces => self.settings_workspaces(colors, cx),
            SettingsTab::Trash => self.settings_trash(colors, cx),
            SettingsTab::About => self.settings_about(colors),
        }
    }
}

impl AppState {
    pub(super) fn save_setting_value(&mut self, key: &str, value: Value) {
        match crate::settings::save_setting(key, value.clone()) {
            Ok(()) => {
                self.settings.values.insert(key.to_string(), value);
            }
            Err(error) => self.settings.general_notice = error,
        }
    }

    pub(super) fn set_general_toggle(
        &mut self,
        key: &'static str,
        on: bool,
        cx: &mut Context<Self>,
    ) {
        let _ = cx;
        let value = json!(on);
        self.save_setting_value(key, value.clone());
        if let Some(controller) = &self.controller {
            let _ = controller.configure(key, &value);
        }
    }

    fn settings_general(
        &mut self,
        colors: &FluentThemeColors,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let progress_on = self
            .settings
            .values
            .get("progress_updates")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let next_on = self
            .settings
            .values
            .get("next_question")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let view = cx.entity().clone();
        let progress_toggle = toggle_switch("settings-progress")
            .on(progress_on)
            .on_change(move |value, _, cx| {
                view.update(cx, |app, cx| {
                    app.set_general_toggle("progress_updates", value, cx);
                    cx.notify();
                });
            });
        let view = cx.entity().clone();
        let next_toggle = toggle_switch("settings-next-question")
            .on(next_on)
            .on_change(move |value, _, cx| {
                view.update(cx, |app, cx| {
                    app.set_general_toggle("next_question", value, cx);
                    cx.notify();
                });
            });

        let recent_values = [0usize, 5, 10, 20, 30, 50];
        let recent_labels = ["All conversations", "5", "10", "20", "30", "50"];
        let current_recent = self
            .settings
            .values
            .get("sidebar_recent")
            .and_then(Value::as_u64)
            .unwrap_or(10) as usize;
        let recent_index = recent_values
            .iter()
            .position(|n| *n == current_recent)
            .unwrap_or(2);
        let view_open = cx.entity().clone();
        let view_pick = cx.entity().clone();
        let recent_combo = combo_box(
            "settings-sidebar-recent",
            recent_labels
                .iter()
                .map(|label| SharedString::from(*label))
                .collect::<Vec<_>>(),
        )
        .width(170.0)
        .selected(Some(recent_index))
        .open(self.settings.sidebar_recent_open)
        .on_toggle(move |open, _, cx| {
            view_open.update(cx, |app, cx| {
                app.settings.sidebar_recent_open = open;
                cx.notify();
            });
        })
        .on_select(move |index, _, cx| {
            view_pick.update(cx, |app, cx| {
                app.settings.sidebar_recent_open = false;
                if let Some(choice) = recent_values.get(index) {
                    app.save_setting_value("sidebar_recent", json!(*choice));
                    app.request_sessions();
                }
                cx.notify();
            });
        });

        let editors = ["code", "cursor", "windsurf", "zed"];
        let editor_labels = ["VS Code", "Cursor", "Windsurf", "Zed"];
        let current_editor = self
            .settings
            .values
            .get("editor")
            .and_then(Value::as_str)
            .unwrap_or("code")
            .to_string();
        let editor_index = editors
            .iter()
            .position(|name| *name == current_editor)
            .unwrap_or(0);
        let view_open = cx.entity().clone();
        let view_pick = cx.entity().clone();
        let editor_combo = combo_box(
            "settings-editor",
            editor_labels
                .iter()
                .map(|label| SharedString::from(*label))
                .collect::<Vec<_>>(),
        )
        .width(170.0)
        .selected(Some(editor_index))
        .open(self.settings.editor_open)
        .on_toggle(move |open, _, cx| {
            view_open.update(cx, |app, cx| {
                app.settings.editor_open = open;
                cx.notify();
            });
        })
        .on_select(move |index, _, cx| {
            view_pick.update(cx, |app, cx| {
                app.settings.editor_open = false;
                if let Some(choice) = editors.get(index) {
                    app.save_setting_value("editor", json!(*choice));
                }
                cx.notify();
            });
        });

        let notify_on = self
            .settings
            .values
            .get("notify")
            .and_then(Value::as_str)
            .is_none_or(|value| value != "off");
        let view = cx.entity().clone();
        let notify_toggle =
            toggle_switch("settings-notify")
                .on(notify_on)
                .on_change(move |value, _, cx| {
                    view.update(cx, |app, cx| {
                        if value {
                            app.save_setting_value("notify", json!("system"));
                        } else {
                            app.save_setting_value("notify", json!("off"));
                        }
                        cx.notify();
                    });
                });

        div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(section_title(self.tr("Conversation", "对话").as_ref(), colors))
            .child(row_card(
                &self.tr("Progress updates", "进度汇报"),
                &self.tr(
                    "Brief updates before tools, at key findings and when work goes quiet. On by default.",
                    "在调用工具前、有重要发现或持续未汇报时简短更新。默认开启。",
                ),
                progress_toggle,
                colors,
            ))
            .child(row_card(
                &self.tr("Next question", "下一问建议"),
                &self.tr(
                    "A suggested next message after a reply. Tab or → accepts; nothing is sent automatically.",
                    "回复后显示一条下一问建议。按 Tab 或点击采用，不会自动发送。",
                ),
                next_toggle,
                colors,
            ))
            .child(row_card(
                &self.tr("Recent conversations", "最近会话"),
                &self.tr(
                    "Keep the newest N conversations per project in the sidebar; older ones move to Trash, where they can be restored. All conversations disables the limit.",
                    "每个项目侧栏只显示最新的 N 个会话，更早的会移入废纸篓（可恢复）。选择“全部”则不限制。",
                ),
                recent_combo,
                colors,
            ))
            .child(row_card(
                &self.tr("Open files in", "打开文件方式"),
                &self.tr("The editor “Open in editor” uses.", "“在编辑器中打开”使用的编辑器。"),
                editor_combo,
                colors,
            ))
            .child(section_title(self.tr("Notifications", "通知").as_ref(), colors))
            .child(row_card(
                &self.tr("When a reply is ready", "回复完成时"),
                &self.tr(
                    "A notification while you are in another window or conversation.",
                    "当你在其他窗口或会话时发送通知。",
                ),
                notify_toggle,
                colors,
            ))
            .child(notice_line(&self.settings.general_notice, colors))
            .into_any_element()
    }
}

impl AppState {
    fn settings_appearance(
        &mut self,
        colors: &FluentThemeColors,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.fluent_theme().clone();
        let mode_index = match theme.mode {
            ThemeMode::System => 0,
            ThemeMode::Light => 1,
            ThemeMode::Dark => 2,
        };
        let view_open = cx.entity().clone();
        let view_pick = cx.entity().clone();
        let theme_combo = combo_box(
            "settings-mode",
            vec![
                self.tr("System", "跟随系统"),
                self.tr("Light", "浅色"),
                self.tr("Dark", "深色"),
            ],
        )
        .width(170.0)
        .selected(Some(mode_index))
        .open(self.theme_open)
        .on_toggle(move |open, _, cx| {
            view_open.update(cx, |app, cx| {
                app.theme_open = open;
                cx.notify();
            });
        })
        .on_select(move |index, _, cx| {
            let mode = match index {
                1 => ThemeMode::Light,
                2 => ThemeMode::Dark,
                _ => ThemeMode::System,
            };
            view_pick.update(cx, |app, cx| {
                app.theme_open = false;
                FluentTheme::set_mode(mode, cx);
                let _ = crate::settings::save_setting("theme", json!(theme_setting_name(mode)));
                cx.notify();
            });
        });

        let accents = accent_choices();
        let mut accent_row = div().flex().flex_wrap().gap(px(8.0));
        for (index, (name, colour)) in accents.into_iter().enumerate() {
            let view = cx.entity().clone();
            let active = theme.custom_accent == colour;
            accent_row = accent_row.child(
                button(format!("settings-accent-{index}"), name)
                    .style(if active {
                        ButtonStyle::Accent
                    } else {
                        ButtonStyle::Default
                    })
                    .on_click(move |_, cx| {
                        view.update(cx, |_, cx| {
                            FluentTheme::set_accent(colour, cx);
                            let _ = crate::settings::save_setting("gui_accent", json!(index));
                            cx.notify();
                        });
                    }),
            );
        }

        let backdrop_index = if cfg!(target_os = "windows") {
            theme.backdrop.index()
        } else {
            0
        };
        let mut backdrop_choices = vec![self.tr("None (Solid)", "无（纯色）")];
        if cfg!(target_os = "windows") {
            backdrop_choices.extend([
                SharedString::from("Mica"),
                SharedString::from("Mica Alt"),
                SharedString::from("Acrylic"),
                SharedString::from("Acrylic Thin"),
            ]);
        }
        let view_open = cx.entity().clone();
        let view_pick = cx.entity().clone();
        let backdrop_combo = combo_box("settings-backdrop", backdrop_choices)
            .width(190.0)
            .selected(Some(backdrop_index))
            .open(self.backdrop_open)
            .on_toggle(move |open, _, cx| {
                view_open.update(cx, |app, cx| {
                    app.backdrop_open = open;
                    cx.notify();
                });
            })
            .on_select(move |index, window, cx| {
                view_pick.update(cx, |app, cx| {
                    app.backdrop_open = false;
                    let backdrop = supported_backdrop(Backdrop::from_index(index));
                    FluentTheme::set_backdrop(backdrop, window, cx);
                    let _ = crate::settings::save_setting("gui_backdrop", json!(backdrop.index()));
                    cx.notify();
                });
            });

        let current_language = self
            .settings
            .values
            .get("language")
            .and_then(Value::as_str)
            .unwrap_or("auto")
            .to_string();
        let mut language_row = div().flex().items_center().gap(px(6.0));
        for (choice, label) in [
            ("auto", self.tr("System", "跟随系统")),
            ("en", SharedString::from("English")),
            ("zh", SharedString::from("中文")),
        ] {
            let view = cx.entity().clone();
            let active = current_language == choice;
            language_row = language_row.child(
                button(SharedString::from(format!("settings-lang-{choice}")), label)
                    .style(if active {
                        ButtonStyle::Accent
                    } else {
                        ButtonStyle::Subtle
                    })
                    .on_click(move |_, cx| {
                        view.update(cx, |app, cx| {
                            app.lang = match choice {
                                "zh" => Lang::Zh,
                                "en" => Lang::En,
                                _ => super::system_lang(),
                            };
                            app.save_setting_value("language", json!(choice));
                            cx.notify();
                        });
                    }),
            );
        }
        let view_motion = cx.entity().clone();
        let motion_toggle = toggle_switch("settings-motion")
            .on(theme.animations_enabled)
            .on_change(move |value, _, cx| {
                view_motion.update(cx, |app, cx| {
                    FluentTheme::set_animations_enabled(value, cx);
                    let _ = crate::settings::save_setting("gui_motion", json!(value));
                    app.settings.general_notice = "Appearance saved.".into();
                    cx.notify();
                });
            });

        div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(section_title(self.tr("Theme", "主题").as_ref(), colors))
            .child(row_card(
                &self.tr("App theme", "应用主题"),
                &self.tr(
                    "Follow the system, or keep Light or Dark in every window.",
                    "跟随系统，或固定浅色 / 深色。",
                ),
                theme_combo,
                colors,
            ))
            .child(row_card(
                &self.tr("Accent colour", "强调色"),
                &self.tr("Used for highlights, selection and the send button.", "用于高亮、选中状态和发送按钮。"),
                accent_row,
                colors,
            ))
            .child(row_card(
                &self.tr("Language", "语言"),
                &self.tr(
                    "Follow the system (Chinese on a Chinese system, English otherwise), or choose one.",
                    "默认跟随系统（中文系统显示中文，否则英文），也可以手动选择。",
                ),
                language_row,
                colors,
            ))
            .child(section_title(self.tr("Material & motion", "材质与动效").as_ref(), colors))
            .child(row_card(
                &self.tr("Backdrop material", "背景材质"),
                &self.tr(
                    "Mica and Acrylic show through the window; Solid keeps it opaque.",
                    "Mica 与 Acrylic 会透出窗口背景；Solid 保持不透明。",
                ),
                backdrop_combo,
                colors,
            ))
            .child(row_card(
                &self.tr("Fluent motion", "Fluent 动效"),
                &self.tr("Ripple, transitions and caret animations.", "水波纹、过渡与光标动画。"),
                motion_toggle,
                colors,
            ))
            .into_any_element()
    }

    fn settings_shortcuts(&mut self, colors: &FluentThemeColors) -> AnyElement {
        let zh = self.lang.is_zh();
        let rows: [(&str, &str); 9] = [
            (
                "Ctrl+N",
                if zh {
                    "新建会话"
                } else {
                    "New conversation"
                },
            ),
            (
                "Ctrl+K",
                if zh {
                    "搜索会话、项目和页面"
                } else {
                    "Search conversations, projects and pages"
                },
            ),
            (
                "Ctrl+B",
                if zh {
                    "显示或隐藏侧栏"
                } else {
                    "Show or hide the sidebar"
                },
            ),
            (
                "Enter",
                if zh {
                    "发送消息；忙碌时排队到下一轮"
                } else {
                    "Send the message; while busy it queues for the next turn"
                },
            ),
            (
                "Ctrl+Enter",
                if zh {
                    "排队到下一轮发送"
                } else {
                    "Queue the message for the next turn"
                },
            ),
            (
                "Shift+Enter",
                if zh {
                    "输入框内换行"
                } else {
                    "A new line in the composer"
                },
            ),
            (
                "Esc",
                if zh {
                    "停止正在运行的一轮"
                } else {
                    "Stop the running turn"
                },
            ),
            (
                "/",
                if zh {
                    "打开斜杠命令列表"
                } else {
                    "Open the slash command list in the composer"
                },
            ),
            (
                "Ctrl+V",
                if zh {
                    "粘贴文本，或附加剪贴板中的图片/文本"
                } else {
                    "Paste text, or attach an image/text from the clipboard"
                },
            ),
        ];
        let mut list = div().flex().flex_col().gap(px(8.0));
        for (index, (key, detail)) in rows.iter().enumerate() {
            list = list.child(
                div()
                    .id(("shortcut-row", index))
                    .w_full()
                    .flex()
                    .items_center()
                    .gap(px(14.0))
                    .px(px(14.0))
                    .py(px(9.0))
                    .rounded(px(8.0))
                    .bg(colors.ctrl_fill_secondary)
                    .child(
                        div()
                            .w(px(96.0))
                            .flex_shrink_0()
                            .px(px(8.0))
                            .py(px(3.0))
                            .rounded(px(5.0))
                            .border_1()
                            .border_color(colors.divider_stroke_default)
                            .text_size(px(12.0))
                            .font_family("Consolas")
                            .text_color(colors.text_primary)
                            .child(*key),
                    )
                    .child(fluent_text(*detail).size(13.0).color(colors.text_secondary)),
            );
        }
        list.into_any_element()
    }
}

impl AppState {
    fn connection_base_config(&self, cx: &mut Context<Self>) -> Map<String, Value> {
        let selected = self.settings.selected_connection.as_str();
        let existing = !selected.is_empty() && selected != "__new__";
        let mut config = if existing {
            self.settings.connections["items"]
                .as_array()
                .and_then(|items| items.iter().find(|item| item["id"] == json!(selected)))
                .and_then(|item| item["config"].as_object().cloned())
        } else {
            self.settings
                .connection_preset
                .as_ref()
                .and_then(|preset| preset["config"].as_object().cloned())
        }
        .unwrap_or_default();
        config
            .entry("provider".to_string())
            .or_insert_with(|| json!("openai-responses"));
        config
            .entry("auth".to_string())
            .or_insert_with(|| json!("auto"));
        let _ = cx;
        config
    }

    /// The connection form as a config object ready for validation by `connections::mutate`.
    pub(super) fn connection_draft(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Result<Map<String, Value>, String> {
        let mut config = self.connection_base_config(cx);
        let is_new = self.connection_existing_id().is_none();
        if is_new {
            let key_text = self.settings.conn_key.read(cx).text().trim().to_string();
            let provider = config
                .get("provider")
                .and_then(Value::as_str)
                .unwrap_or("openai-responses")
                .to_string();
            let auth = if provider == "anthropic" || !key_text.is_empty() {
                "api_key"
            } else if provider == "openai-responses" {
                "auto"
            } else {
                "none"
            };
            if !matches!(
                config.get("auth").and_then(Value::as_str),
                Some("chatgpt" | "google")
            ) {
                config.insert("auth".into(), json!(auth));
            }
        }
        let pair = |key: &str, text: String| -> Option<(String, Value)> {
            let trimmed = text.trim().to_string();
            if trimmed.is_empty() {
                None
            } else {
                Some((key.to_string(), json!(trimmed)))
            }
        };
        let fields = [
            (
                "model",
                self.settings.conn_model.read(cx).text().to_string(),
                true,
            ),
            (
                "api_base",
                self.settings.conn_base.read(cx).text().to_string(),
                true,
            ),
            (
                "reasoning_effort",
                self.settings.conn_effort.read(cx).text().to_string(),
                true,
            ),
        ];
        for (key, text, _) in fields {
            if let Some((key, value)) = pair(key, text) {
                config.insert(key, value);
            } else {
                config.remove(key);
            }
        }
        for (key, entity) in [
            ("context_window", &self.settings.conn_context),
            ("max_output_tokens", &self.settings.conn_max_output),
        ] {
            let text = entity.read(cx).text().trim().to_string();
            if text.is_empty() {
                config.remove(key);
            } else {
                let number = text
                    .parse::<i64>()
                    .map_err(|_| format!("{key} must be a whole number of tokens."))?;
                config.insert(key.to_string(), json!(number));
            }
        }
        Ok(config)
    }

    fn connection_existing_id(&self) -> Option<String> {
        let selected = self.settings.selected_connection.as_str();
        if selected.is_empty() || selected == "__new__" {
            return None;
        }
        self.settings.connections["items"]
            .as_array()
            .is_some_and(|items| items.iter().any(|item| item["id"] == json!(selected)))
            .then(|| selected.to_string())
    }
}

impl AppState {
    fn settings_models(
        &mut self,
        colors: &FluentThemeColors,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if !self.settings.connections_loaded {
            return div()
                .child(
                    fluent_text(self.tr("Loading connections…", "正在加载连接…"))
                        .size(13.0)
                        .secondary(),
                )
                .into_any_element();
        }
        let active_id = self.settings.connections["active"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let items = self.settings.connections["items"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let active_item = items
            .iter()
            .find(|item| item["id"] == json!(active_id))
            .cloned();
        let model_name = active_item
            .as_ref()
            .map(|item| {
                item["config"]["model"]
                    .as_str()
                    .filter(|m| !m.is_empty())
                    .map(str::to_string)
                    .or_else(|| item["default_model"].as_str().map(str::to_string))
                    .unwrap_or_else(|| self.tr("No model chosen", "未选择模型").to_string())
            })
            .unwrap_or_else(|| self.tr("Not connected", "未连接").to_string());
        let connection_name = active_item
            .as_ref()
            .and_then(|item| item["name"].as_str())
            .unwrap_or("")
            .to_string();
        let provider = active_item
            .as_ref()
            .and_then(|item| item["config"]["provider"].as_str())
            .unwrap_or("")
            .to_string();
        let ready = active_item
            .as_ref()
            .and_then(|item| item["credential"]["ready"].as_bool())
            .unwrap_or(false);
        let mut new_col = div().flex().flex_wrap().gap(px(10.0));
        let mut presets = self.settings.connections["presets"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        if !presets.iter().any(|preset| preset["id"] == "custom") {
            presets.push(json!({
                "id": "custom",
                "name": "Custom compatible service",
                "address": "Any compatible endpoint",
                "config": { "provider": "openai-chat", "auth": "api_key" }
            }));
        }
        for (index, preset) in presets.iter().enumerate() {
            let view = cx.entity().clone();
            let preset_clone = preset.clone();
            let name = {
                let raw = preset["name"].as_str().unwrap_or("Service");
                if preset["id"] == "custom" {
                    self.tr("Custom compatible service", "自定义兼容服务")
                        .to_string()
                } else {
                    raw.to_string()
                }
            };
            let address = preset["address"]
                .as_str()
                .filter(|a| !a.is_empty())
                .unwrap_or("provider default")
                .to_string();
            let initial = name.chars().next().unwrap_or('?').to_string();
            new_col = new_col.child(
                div()
                    .id(("connection-preset", index))
                    .w(px(250.0))
                    .flex()
                    .items_center()
                    .gap(px(12.0))
                    .px(px(14.0))
                    .py(px(11.0))
                    .rounded(px(10.0))
                    .border_1()
                    .border_color(colors.divider_stroke_default)
                    .bg(colors.ctrl_fill_secondary)
                    .child(
                        div()
                            .w(px(32.0))
                            .h(px(32.0))
                            .rounded(px(16.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .bg(colors.card_bg_default)
                            .text_size(px(13.0))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(colors.text_secondary)
                            .child(initial),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(1.0))
                            .flex_1()
                            .min_w(px(0.0))
                            .child(
                                fluent_text(name)
                                    .style(TypeStyle::BodyStrong)
                                    .size(13.0)
                                    .color(colors.text_primary),
                            )
                            .child(fluent_text(address).size(11.0).color(colors.text_tertiary)),
                    )
                    .on_click(move |_, _, cx| {
                        view.update(cx, |app, cx| {
                            app.fill_connection_form(cx, None, Some(preset_clone.clone()));
                            app.settings.selected_connection = "__new__".into();
                            app.settings.tab = SettingsTab::Connections;
                            app.load_settings_tab();
                            cx.notify();
                        });
                    }),
            );
        }
        let mut col = div().flex().flex_col().gap(px(10.0));
        col = col.child(
            card().child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .gap(px(14.0))
                    .child(
                        div()
                            .w(px(40.0))
                            .h(px(40.0))
                            .rounded(px(20.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .bg(colors.accent_default.opacity(0.18))
                            .text_size(px(16.0))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(colors.accent_default)
                            .child(model_name.chars().next().unwrap_or('C').to_string()),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .flex_1()
                            .min_w(px(0.0))
                            .child(
                                fluent_text(self.tr("New conversations use", "新会话将使用"))
                                    .size(12.0)
                                    .secondary(),
                            )
                            .child(
                                fluent_text(model_name)
                                    .style(TypeStyle::BodyStrong)
                                    .size(18.0)
                                    .color(colors.text_primary),
                            )
                            .child(
                                fluent_text(format!(
                                    "{} · {} · {}",
                                    if connection_name.is_empty() {
                                        "Current connection"
                                    } else {
                                        &connection_name
                                    },
                                    if provider.is_empty() {
                                        "not configured"
                                    } else {
                                        &provider
                                    },
                                    if ready {
                                        "ready"
                                    } else {
                                        "needs a key or sign-in"
                                    },
                                ))
                                .size(12.0)
                                .secondary(),
                            ),
                    ),
            ),
        );
        // Configured connections first, each opening its editor; the provider grid below is only templates.
        col = col.child(section_title(
            self.tr("Configured connections", "已配置的连接").as_ref(),
            colors,
        ));
        if items.is_empty() {
            col = col.child(
                card().child(
                    fluent_text(self.tr(
                        "No saved connections yet. Pick a template below to add one.",
                        "还没有已配置的连接，从下方选择一个模板开始添加。",
                    ))
                    .size(13.0)
                    .secondary(),
                ),
            );
        }
        for (index, item) in items.iter().enumerate() {
            let view = cx.entity().clone();
            let id = item["id"].as_str().unwrap_or("").to_string();
            let name = item["name"].as_str().unwrap_or("Connection").to_string();
            let model = item["config"]["model"]
                .as_str()
                .filter(|m| !m.is_empty())
                .unwrap_or("no model");
            let source = item["credential"]["source"].as_str().unwrap_or("");
            let is_active = id == active_id;
            let click_id = id.clone();
            let mut row = div()
                .id(("models-connection", index))
                .w_full()
                .flex()
                .items_center()
                .gap(px(10.0))
                .px(px(14.0))
                .py(px(9.0))
                .rounded(px(8.0))
                .border_1()
                .border_color(if is_active {
                    colors.accent_default
                } else {
                    colors.divider_stroke_default
                })
                .bg(if is_active {
                    colors.ctrl_fill_secondary
                } else {
                    gpui::transparent_black()
                })
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .flex_1()
                        .min_w(px(0.0))
                        .child(
                            fluent_text(name)
                                .style(TypeStyle::BodyStrong)
                                .size(13.0)
                                .color(colors.text_primary),
                        )
                        .child(
                            fluent_text(format!("{model} · {source}"))
                                .size(11.0)
                                .color(colors.text_secondary),
                        ),
                );
            if is_active {
                row = row.child(
                    fluent_text(self.tr("Default", "默认"))
                        .size(11.0)
                        .color(colors.info_success.icon_fg),
                );
            }
            col = col.child(row.on_click(move |_, _, cx| {
                view.update(cx, |app, cx| {
                    app.fill_connection_form(cx, Some(&click_id), None);
                    app.settings.tab = SettingsTab::Connections;
                    app.load_settings_tab();
                    cx.notify();
                });
            }));
        }
        col = col.child(section_title(
            self.tr("Add a connection", "添加连接").as_ref(),
            colors,
        ));
        col = col.child(
            fluent_text(self.tr(
                "Templates — choose a service you have an account for; the form opens next.",
                "模板 —— 选择你有账户的服务，下一步进入连接配置表单。",
            ))
            .size(12.0)
            .secondary(),
        );
        col = col
            .child(
                scroll_viewer("settings-connection-presets")
                    .max_h(360.0)
                    .child(new_col),
            )
            .child(notice_line(&self.settings.conn_notice, colors));
        col.into_any_element()
    }
}

impl AppState {
    fn settings_connections(
        &mut self,
        colors: &FluentThemeColors,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if !self.settings.connections_loaded {
            return div()
                .child(
                    fluent_text(self.tr("Loading connections…", "正在加载连接…"))
                        .size(13.0)
                        .secondary(),
                )
                .into_any_element();
        }
        let active = self.settings.connections["active"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let items = self.settings.connections["items"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let mut col = div().flex().flex_col().gap(px(10.0));
        col = col.child(section_title(
            self.tr("Saved connections", "已保存的连接").as_ref(),
            colors,
        ));
        for (index, item) in items.iter().enumerate() {
            let view = cx.entity().clone();
            let id = item["id"].as_str().unwrap_or("").to_string();
            let name = item["name"].as_str().unwrap_or("Connection").to_string();
            let config = &item["config"];
            let provider = config["provider"].as_str().unwrap_or("openai-responses");
            let base = config["api_base"]
                .as_str()
                .filter(|b| !b.is_empty())
                .unwrap_or("provider default");
            let model = config["model"]
                .as_str()
                .filter(|m| !m.is_empty())
                .unwrap_or("no model");
            let source = item["credential"]["source"].as_str().unwrap_or("");
            let credential = match source {
                "none" => "no key needed",
                "sign-in" => "signed in",
                "environment" => "key from environment",
                "saved" => "key saved",
                _ => "no key yet",
            };
            let is_active = id == active;
            let selected = self.settings.selected_connection == id;
            let initial = name.chars().next().unwrap_or('C').to_string();
            let click_id = id.clone();
            let mut row = div()
                .id(("connection-row", index))
                .w_full()
                .flex()
                .items_center()
                .gap(px(12.0))
                .px(px(14.0))
                .py(px(10.0))
                .rounded(px(8.0))
                .border_1()
                .border_color(if selected {
                    colors.accent_default
                } else {
                    colors.divider_stroke_default
                })
                .bg(if selected {
                    colors.ctrl_fill_secondary
                } else {
                    gpui::transparent_black()
                })
                .child(
                    div()
                        .w(px(32.0))
                        .h(px(32.0))
                        .rounded(px(16.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .bg(colors.card_bg_default)
                        .text_size(px(13.0))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(colors.text_secondary)
                        .child(initial),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .flex_1()
                        .min_w(px(0.0))
                        .child(
                            fluent_text(name)
                                .style(TypeStyle::BodyStrong)
                                .size(14.0)
                                .color(colors.text_primary),
                        )
                        .child(
                            fluent_text(format!("{provider}  {base}  ·  {model}  ·  {credential}"))
                                .size(12.0)
                                .secondary(),
                        ),
                );
            if is_active {
                row = row.child(
                    fluent_text(self.tr("Default", "默认"))
                        .size(11.0)
                        .color(colors.info_success.icon_fg),
                );
            }
            col = col.child(row.on_click(move |_, _, cx| {
                view.update(cx, |app, cx| {
                    app.fill_connection_form(cx, Some(&click_id), None);
                    cx.notify();
                });
            }));
        }
        if items.is_empty() {
            col = col.child(
                card().child(
                    fluent_text(
                        self.tr("No saved connections yet. Pick a service on the Models page, or add one below.", "还没有已保存的连接。在“模型”页选择服务，或在下方添加。").as_ref(),
                    )
                    .size(13.0)
                    .secondary(),
                ),
            );
        }
        let existing = self.connection_existing_id();
        let editing_new = existing.is_none();
        col = col.child(section_title(
            self.tr(
                if editing_new {
                    "Add a connection"
                } else {
                    "Edit connection"
                },
                if editing_new {
                    "添加连接"
                } else {
                    "编辑连接"
                },
            )
            .as_ref(),
            colors,
        ));
        let mut form = div().flex().flex_col().gap(px(10.0)).w_full();
        let is_custom = self.settings.selected_connection == "__new__"
            && self
                .settings
                .connection_preset
                .as_ref()
                .and_then(|preset| preset["id"].as_str())
                == Some("custom");
        if is_custom || editing_new {
            let base_provider = self
                .connection_base_config(cx)
                .get("provider")
                .and_then(Value::as_str)
                .unwrap_or("openai-chat")
                .to_string();
            let options = ["openai-chat", "openai-responses", "anthropic"];
            let labels = [
                "OpenAI compatible (Chat Completions)",
                "OpenAI Responses",
                "Anthropic Messages",
            ];
            let selected_index = options
                .iter()
                .position(|name| *name == base_provider)
                .unwrap_or(0);
            let view_open = cx.entity().clone();
            let view_pick = cx.entity().clone();
            let provider_combo = combo_box(
                "settings-conn-provider",
                labels
                    .iter()
                    .map(|label| SharedString::from(*label))
                    .collect::<Vec<_>>(),
            )
            .width(320.0)
            .selected(Some(selected_index))
            .open(self.settings.provider_open)
            .on_toggle(move |open, _, cx| {
                view_open.update(cx, |app, cx| {
                    app.settings.provider_open = open;
                    cx.notify();
                });
            })
            .on_select(move |index, _, cx| {
                view_pick.update(cx, |app, cx| {
                    app.settings.provider_open = false;
                    let provider = options.get(index).copied().unwrap_or("openai-chat");
                    app.settings
                        .connection_preset
                        .get_or_insert_with(|| json!({ "config": {} }));
                    if let Some(preset) = app.settings.connection_preset.as_mut() {
                        if !preset["config"].is_object() {
                            preset["config"] = json!({});
                        }
                        preset["config"]["provider"] = json!(provider);
                    }
                    cx.notify();
                });
            });
            form = form.child(form_field(
                self.tr("API format", "接口类型").as_ref(),
                provider_combo,
                colors,
            ));
        }
        form = form.child(form_field(
            &self.tr("Name", "名称"),
            text_box("settings-conn-name", self.settings.conn_name.clone())
                .placeholder(self.tr("Connection name", "连接名称"))
                .full_width(),
            colors,
        ));
        form = form.child(
            div()
                .flex()
                .flex_wrap()
                .gap(px(10.0))
                .w_full()
                .child(form_field(
                    &self.tr("Model", "模型"),
                    text_box("settings-conn-model", self.settings.conn_model.clone())
                        .placeholder(self.tr(
                            "Model ID, e.g. auto/deepseek-v4.1-flash",
                            "模型 ID，例如 auto/deepseek-v4.1-flash",
                        ))
                        .full_width(),
                    colors,
                ))
                .child(form_field(
                    &self.tr("API base", "API 地址"),
                    text_box("settings-conn-base", self.settings.conn_base.clone())
                        .placeholder(self.tr(
                            "Leave empty for the provider default",
                            "留空使用服务默认地址",
                        ))
                        .full_width(),
                    colors,
                )),
        );
        form = form.child(
            div()
                .flex()
                .flex_wrap()
                .gap(px(10.0))
                .w_full()
                .child(form_field(
                    &self.tr("Reasoning effort", "推理强度"),
                    text_box("settings-conn-effort", self.settings.conn_effort.clone())
                        .placeholder(self.tr("low, medium or high", "例如 low、medium 或 high"))
                        .full_width(),
                    colors,
                ))
                .child(form_field(
                    &self.tr("Context window (tokens)", "上下文窗口（tokens）"),
                    text_box("settings-conn-context", self.settings.conn_context.clone())
                        .placeholder(self.tr("Optional", "可选"))
                        .full_width(),
                    colors,
                ))
                .child(form_field(
                    &self.tr("Output token limit", "输出 Token 上限"),
                    text_box(
                        "settings-conn-output",
                        self.settings.conn_max_output.clone(),
                    )
                    .placeholder(self.tr("Optional", "可选"))
                    .full_width(),
                    colors,
                )),
        );
        form = form.child(form_field(
            if editing_new {
                "API key"
            } else {
                "API key (leave empty to keep the saved key)"
            },
            text_box("settings-conn-key", self.settings.conn_key.clone())
                .placeholder(self.tr("Stored on this computer only", "只保存在本机"))
                .full_width(),
            colors,
        ));
        if !self.settings.conn_models.is_empty() {
            let mut models = div().flex().flex_wrap().gap(px(6.0)).w_full();
            for (index, model) in self.settings.conn_models.iter().enumerate() {
                let view = cx.entity().clone();
                let model_name = model.clone();
                models = models.child(
                    button(("settings-conn-model", index), truncate_title(model, 46))
                        .subtle()
                        .on_click(move |_, cx| {
                            view.update(cx, |app, cx| {
                                let name = model_name.clone();
                                app.settings.conn_model.update(cx, |state, cx| {
                                    state.set_text(name, cx);
                                });
                                cx.notify();
                            });
                        }),
                );
            }
            form = form.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .child(label_text(
                        self.tr("Available models (click to use)", "可用模型（点击选用）")
                            .as_ref(),
                        colors,
                    ))
                    .child(models),
            );
        }
        col = col.child(card().child(form));
        let view = cx.entity().clone();
        let check_button = button(
            "settings-conn-check",
            self.tr("Check / load models", "检查 / 加载模型"),
        )
        .subtle()
        .on_click(move |_, cx| {
            view.update(cx, |app, cx| {
                match app.connection_existing_id() {
                    Some(id) => app.settings.check_connection_models(json!({ "id": id })),
                    None => match app.connection_draft(cx) {
                        Ok(config) => app
                            .settings
                            .check_connection_models(json!({ "config": Value::Object(config) })),
                        Err(error) => app.settings.conn_notice = error,
                    },
                }
                cx.notify();
            });
        });
        let view = cx.entity().clone();
        let save_button = button("settings-conn-save", self.tr("Save connection", "保存连接"))
            .accent()
            .on_click(move |_, cx| {
                view.update(cx, |app, cx| {
                    let name = app.settings.conn_name.read(cx).text().trim().to_string();
                    if name.is_empty() {
                        app.settings.conn_notice = "Name the connection.".into();
                        cx.notify();
                        return;
                    }
                    match app.connection_draft(cx) {
                        Ok(config) => {
                            let key = app.settings.conn_key.read(cx).text().trim().to_string();
                            let mut request = Map::new();
                            request.insert("operation".into(), json!("save"));
                            if let Some(id) = app.connection_existing_id() {
                                request.insert("id".into(), json!(id));
                            }
                            request.insert("name".into(), json!(name));
                            request.insert("config".into(), Value::Object(config));
                            if !key.is_empty() {
                                request.insert("key".into(), json!(key));
                            }
                            let none_saved = app.settings.connections["items"]
                                .as_array()
                                .is_none_or(Vec::is_empty);
                            if none_saved {
                                request.insert("default".into(), json!(true));
                            }
                            app.settings.post_action(
                                "connection-saved",
                                "connection",
                                Value::Object(request),
                            );
                        }
                        Err(error) => app.settings.conn_notice = error,
                    }
                    cx.notify();
                });
            });
        let mut actions = div()
            .w_full()
            .flex()
            .items_center()
            .flex_wrap()
            .gap(px(8.0))
            .child(check_button)
            .child(save_button);
        if let Some(id) = &existing
            && *id != active
        {
            let view = cx.entity().clone();
            let activate_id = id.clone();
            actions = actions.child(
                button(
                    "settings-conn-activate",
                    self.tr("Use as default", "设为默认"),
                )
                .subtle()
                .on_click(move |_, cx| {
                    let id = activate_id.clone();
                    view.update(cx, |app, cx| {
                        app.settings.post_action(
                            "connections-changed",
                            "connection",
                            json!({ "operation": "activate", "id": id }),
                        );
                        cx.notify();
                    });
                }),
            );
            if *id != active {
                let view = cx.entity().clone();
                let delete_id = id.clone();
                actions = actions.child(
                    button("settings-conn-delete", self.tr("Delete", "删除"))
                        .subtle()
                        .on_click(move |_, cx| {
                            let id = delete_id.clone();
                            view.update(cx, |app, cx| {
                                app.settings.post_action(
                                    "connections-changed",
                                    "connection",
                                    json!({ "operation": "delete", "id": id, "confirm": true }),
                                );
                                cx.notify();
                            });
                        }),
                );
            }
        }
        col = col
            .child(actions)
            .child(notice_line(&self.settings.conn_notice, colors));
        col.into_any_element()
    }
}

impl AppState {
    fn settings_context(
        &mut self,
        colors: &FluentThemeColors,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let view = cx.entity().clone();
        let toggle = toggle_switch("settings-compact-enabled")
            .on(self.settings.compact_enabled)
            .on_change(move |value, _, cx| {
                view.update(cx, |app, cx| {
                    app.settings.compact_enabled = value;
                    cx.notify();
                });
            });
        let view = cx.entity().clone();
        let save = button("settings-compact-save", "Save")
            .accent()
            .on_click(move |_, cx| {
                view.update(cx, |app, cx| {
                    let mut value = Map::new();
                    value.insert("enabled".into(), json!(app.settings.compact_enabled));
                    let mut problem = None;
                    for (key, entity) in [
                        ("threshold_tokens", &app.settings.compact_threshold),
                        ("reserve_tokens", &app.settings.compact_reserve),
                        ("keep_recent_tokens", &app.settings.compact_recent),
                    ] {
                        let text = entity.read(cx).text().trim().to_string();
                        if !text.is_empty() {
                            match text.parse::<i64>() {
                                Ok(number) if number >= 0 => {
                                    value.insert(key.to_string(), json!(number));
                                }
                                _ => problem = Some(format!("{key} must be a whole number.")),
                            }
                        }
                    }
                    if let Some(problem) = problem {
                        app.settings.compact_notice = problem;
                        cx.notify();
                        return;
                    }
                    let value = Value::Object(value);
                    if let Err(error) = crate::compaction::validate(&value) {
                        app.settings.compact_notice = error;
                        cx.notify();
                        return;
                    }
                    app.save_setting_value("compaction", value.clone());
                    if let Some(controller) = &app.controller {
                        let _ = controller.configure("compaction", &value);
                    }
                    app.settings.compact_notice = "Compaction saved.".into();
                    cx.notify();
                });
            });
        let row = |label: &str, entity: Entity<TextInputState>| -> AnyElement {
            form_field(
                label,
                text_box(
                    gpui::ElementId::Name(format!("settings-compact-{label}").into()),
                    entity,
                )
                .placeholder("tokens")
                .full_width(),
                colors,
            )
        };
        div()
            .flex()
            .flex_col()
            .gap(px(10.0))
            .child(row_card(
                &self.tr("Automatic compaction", "自动压缩"),
                &self.tr(
                    "Off: the model manages context itself. On: earlier messages are summarised when the window fills.",
                    "关闭：模型自主管理上下文。开启：上下文将满时总结较早消息并归档原文。",
                ),
                toggle,
                colors,
            ))
            .child(section_title(self.tr("When to compact", "何时压缩").as_ref(), colors))
            .child(
                card().child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap(px(10.0))
                        .w_full()
                        .child(row(
                            self.tr("Trigger threshold", "触发阈值").as_ref(),
                            self.settings.compact_threshold.clone(),
                        ))
                        .child(row(
                            self.tr("Reserve tokens", "预留空间").as_ref(),
                            self.settings.compact_reserve.clone(),
                        ))
                        .child(row(
                            self.tr("Keep recent tokens", "保留最近").as_ref(),
                            self.settings.compact_recent.clone(),
                        )),
                ),
            )
            .child(div().w_full().flex().justify_end().child(save))
            .child(notice_line(&self.settings.compact_notice, colors))
            .into_any_element()
    }

    fn settings_about(&mut self, colors: &FluentThemeColors) -> AnyElement {
        let health = &self.settings.health;
        let home = health["home"].as_str().unwrap_or("").to_string();
        let rows: Vec<(String, String)> = vec![
            (
                self.tr("Version", "版本").to_string(),
                format!(
                    "Freehand {} ({})",
                    health["version"]
                        .as_str()
                        .unwrap_or(env!("CARGO_PKG_VERSION")),
                    self.tr("desktop window", "桌面窗口")
                ),
            ),
            (self.tr("Home", "主目录").to_string(), home.clone()),
            (
                self.tr("Settings file", "配置文件").to_string(),
                crate::settings::settings_path().display().to_string(),
            ),
            (
                self.tr("Conversations", "会话目录").to_string(),
                crate::home::sessions_dir().display().to_string(),
            ),
            (
                self.tr("Build", "构建").to_string(),
                health["build"].as_str().unwrap_or("").to_string(),
            ),
            (
                self.tr("Configuration", "配置").to_string(),
                if health["config_ok"].as_bool().unwrap_or(true) {
                    self.tr("valid", "有效").to_string()
                } else {
                    health["config_error"]
                        .as_str()
                        .unwrap_or("invalid")
                        .to_string()
                },
            ),
        ];
        let mut list = div().flex().flex_col().gap(px(8.0));
        for (index, (label, value)) in rows.into_iter().enumerate() {
            list = list.child(
                div()
                    .id(("about-row", index))
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .px(px(14.0))
                    .py(px(9.0))
                    .rounded(px(8.0))
                    .bg(colors.ctrl_fill_secondary)
                    .child(
                        fluent_text(label)
                            .style(TypeStyle::BodyStrong)
                            .size(13.0)
                            .color(colors.text_primary),
                    )
                    .child(fluent_text(value).size(12.0).color(colors.text_secondary)),
            );
        }
        div()
            .flex()
            .flex_col()
            .gap(px(10.0))
            .child(
                fluent_text(self.tr("One loop, one bash tool, and a transcript the model edits itself.", "一个循环、一个 bash 工具，以及一份模型可自行编辑的记录。"))
                    .size(13.0)
                    .secondary(),
            )
            .child(list)
            .child(
                fluent_text(self.tr("The terminal has the same conversations: handfree -c continues the latest one here, handfree --resume picks one.", "终端里也有同样的会话：handfree -c 继续最近一个，handfree --resume 选择会话。"))
                    .size(12.0)
                    .secondary(),
            )
            .into_any_element()
    }
}

impl AppState {
    fn settings_mcp(&mut self, colors: &FluentThemeColors, cx: &mut Context<Self>) -> AnyElement {
        let servers = crate::mcp::servers(&self.settings.values);
        let mut col = div().flex().flex_col().gap(px(8.0));
        col = col.child(section_title(self.tr("Servers", "服务器").as_ref(), colors));
        if servers.is_empty() {
            col = col.child(
                card().child(
                    fluent_text(self.tr("No MCP servers yet.", "还没有 MCP 服务。"))
                        .size(13.0)
                        .secondary(),
                ),
            );
        }
        for (index, (name, spec)) in servers.iter().enumerate() {
            let target = crate::mcp::describe(spec);
            let view = cx.entity().clone();
            let check_name = name.clone();
            let check_spec = spec.clone();
            let check = button(("settings-mcp-check", index), self.tr("Check", "检查"))
                .subtle()
                .on_click(move |_, cx| {
                    let name = check_name.clone();
                    let spec = check_spec.clone();
                    view.update(cx, |app, cx| {
                        app.settings.check_mcp(name, spec);
                        cx.notify();
                    });
                });
            let view = cx.entity().clone();
            let remove_name = name.clone();
            let remove = button(("settings-mcp-remove", index), self.tr("Remove", "移除"))
                .subtle()
                .on_click(move |_, cx| {
                    view.update(cx, |app, cx| {
                        match app.settings.remove_mcp(&remove_name) {
                            Ok(message) => {
                                app.settings.values = crate::settings::load_settings();
                                app.settings.mcp_output = message;
                            }
                            Err(error) => app.settings.mcp_output = error,
                        }
                        cx.notify();
                    });
                });
            col = col.child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .gap(px(12.0))
                    .px(px(14.0))
                    .py(px(10.0))
                    .rounded(px(8.0))
                    .border_1()
                    .border_color(colors.divider_stroke_default)
                    .bg(colors.ctrl_fill_secondary)
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .flex_1()
                            .min_w(px(0.0))
                            .child(
                                fluent_text(name.clone())
                                    .style(TypeStyle::BodyStrong)
                                    .size(13.0)
                                    .color(colors.text_primary),
                            )
                            .child(fluent_text(target).size(11.0).color(colors.text_secondary)),
                    )
                    .child(check)
                    .child(remove),
            );
        }
        if !self.settings.mcp_output.is_empty() {
            col = col.child(
                card().child(
                    div()
                        .w_full()
                        .whitespace_normal()
                        .font_family("Consolas")
                        .text_size(px(12.0))
                        .text_color(colors.text_primary)
                        .child(SharedString::from(self.settings.mcp_output.clone())),
                ),
            );
        }
        col = col.child(section_title(
            self.tr("Add a server", "添加服务").as_ref(),
            colors,
        ));
        let view = cx.entity().clone();
        let add = button("settings-mcp-add", self.tr("Add server", "添加服务器"))
            .accent()
            .on_click(move |_, cx| {
                view.update(cx, |app, cx| {
                    let name = app.settings.mcp_name.read(cx).text().to_string();
                    let target = app.settings.mcp_target.read(cx).text().to_string();
                    let pairs = app.settings.mcp_pairs.read(cx).text().to_string();
                    match app.settings.add_mcp(&name, &target, &pairs) {
                        Ok(message) => {
                            app.settings.values = crate::settings::load_settings();
                            app.settings
                                .mcp_name
                                .update(cx, |state, cx| state.clear(cx));
                            app.settings
                                .mcp_target
                                .update(cx, |state, cx| state.clear(cx));
                            app.settings
                                .mcp_pairs
                                .update(cx, |state, cx| state.clear(cx));
                            app.settings.mcp_output = message;
                        }
                        Err(error) => app.settings.mcp_output = error,
                    }
                    cx.notify();
                });
            });
        col = col.child(
            card().child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(8.0))
                    .w_full()
                    .child(form_field(
                        "Name",
                        text_box("settings-mcp-name", self.settings.mcp_name.clone())
                            .placeholder("How the model refers to it, e.g. files")
                            .full_width(),
                        colors,
                    ))
                    .child(form_field(
                        "Command or address",
                        text_box("settings-mcp-target", self.settings.mcp_target.clone())
                            .placeholder("npx -y some-mcp-server ~/notes, or https://…")
                            .full_width(),
                        colors,
                    ))
                    .child(form_field(
                        "Environment",
                        text_box("settings-mcp-pairs", self.settings.mcp_pairs.clone())
                            .placeholder("NAME=VALUE pairs (headers for an address)")
                            .full_width(),
                        colors,
                    ))
                    .child(div().flex().justify_end().child(add)),
            ),
        );
        col.into_any_element()
    }
}

impl AppState {
    fn settings_skills(
        &mut self,
        colors: &FluentThemeColors,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if !self.settings.skills_loaded {
            return div()
                .child(
                    fluent_text(self.tr("Loading skills…", "正在加载技能…"))
                        .size(13.0)
                        .secondary(),
                )
                .into_any_element();
        }
        let mut col = div().flex().flex_col().gap(px(8.0));
        let view = cx.entity().clone();
        let new_button = button("settings-skill-new", self.tr("New skill", "新建技能"))
            .subtle()
            .on_click(move |_, cx| {
                view.update(cx, |app, cx| {
                    app.settings.editing_skill.clear();
                    set_input(&app.settings.skill_name, "", cx);
                    let template = "---\nname: new-skill\ndescription: \n---\n\n";
                    let text = template.to_string();
                    app.settings
                        .skill_text
                        .update(cx, |state, cx| state.set_text(text, cx));
                    cx.notify();
                });
            });
        let view_import = cx.entity().clone();
        let import_button = button(
            "settings-skill-import",
            self.tr("Import SKILL.md…", "导入 SKILL.md…"),
        )
        .subtle()
        .on_click(move |_, cx| {
            let receiver = cx.prompt_for_paths(gpui::PathPromptOptions {
                files: true,
                directories: false,
                multiple: false,
                prompt: Some(SharedString::from("Import SKILL.md")),
            });
            let view = view_import.clone();
            cx.spawn(async move |cx| {
                if let Ok(Ok(Some(paths))) = receiver.await
                    && let Some(path) = paths.into_iter().next()
                {
                    match std::fs::read_to_string(&path) {
                        Ok(text) => {
                            view.update(cx, |app, cx| {
                                let folder = path
                                    .parent()
                                    .and_then(|parent| parent.file_name())
                                    .map(|name| name.to_string_lossy().into_owned())
                                    .unwrap_or_default();
                                let lower = text.to_ascii_lowercase();
                                let skill_name = if lower.contains("name:") {
                                    crate::skills::front_matter(&text)
                                        .get("name")
                                        .cloned()
                                        .unwrap_or(folder)
                                } else {
                                    folder
                                };
                                app.settings.editing_skill = skill_name.clone();
                                set_input(&app.settings.skill_name, &skill_name, cx);
                                app.settings
                                    .skill_text
                                    .update(cx, |state, cx| state.set_text(text, cx));
                                app.settings.skill_notice =
                                    "Loaded. Review the contents and press Save skill.".into();
                                cx.notify();
                            });
                        }
                        Err(error) => {
                            view.update(cx, |app, cx| {
                                app.settings.skill_notice =
                                    format!("Could not read the file: {error}");
                                cx.notify();
                            });
                        }
                    }
                }
            })
            .detach();
        });
        col = col.child(
            div()
                .w_full()
                .flex()
                .items_center()
                .justify_between()
                .child(section_title(
                    self.tr("Your skills", "你的技能").as_ref(),
                    colors,
                ))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .child(import_button)
                        .child(new_button),
                ),
        );
        if self.settings.user_skills.is_empty() {
            col = col.child(
                card().child(
                    fluent_text(
                        self.tr("No skills yet. Create one, or place a SKILL.md under ~/.freehand/skills.", "还没有技能。新建一个，或把 SKILL.md 放到技能目录。").as_ref(),
                    )
                    .size(13.0)
                    .secondary(),
                ),
            );
        }
        for (index, skill) in self.settings.user_skills.iter().enumerate() {
            let view = cx.entity().clone();
            let name = skill["name"].as_str().unwrap_or("skill").to_string();
            let text = skill["text"].as_str().unwrap_or("").to_string();
            let path = skill["path"].as_str().unwrap_or("").to_string();
            let selected = self.settings.editing_skill == name;
            let fill_name = name.clone();
            col = col.child(
                div()
                    .id(("skill-row", index))
                    .w_full()
                    .flex()
                    .items_center()
                    .gap(px(12.0))
                    .px(px(14.0))
                    .py(px(9.0))
                    .rounded(px(8.0))
                    .border_1()
                    .border_color(if selected {
                        colors.accent_default
                    } else {
                        colors.divider_stroke_default
                    })
                    .bg(colors.ctrl_fill_secondary)
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .flex_1()
                            .min_w(px(0.0))
                            .child(
                                fluent_text(name)
                                    .style(TypeStyle::BodyStrong)
                                    .size(13.0)
                                    .color(colors.text_primary),
                            )
                            .child(fluent_text(path).size(11.0).color(colors.text_tertiary)),
                    )
                    .on_click(move |_, _, cx| {
                        let name = fill_name.clone();
                        view.update(cx, |app, cx| {
                            app.settings.editing_skill = name.clone();
                            set_input(&app.settings.skill_name, &name, cx);
                            app.settings
                                .skill_text
                                .update(cx, |state, cx| state.set_text(text.clone(), cx));
                            cx.notify();
                        });
                    }),
            );
        }
        if !self.settings.project_skills.is_empty() {
            col = col.child(section_title(
                self.tr("From this project", "来自此项目").as_ref(),
                colors,
            ));
            for (index, skill) in self.settings.project_skills.iter().enumerate() {
                let name = skill["name"].as_str().unwrap_or("skill").to_string();
                let description = skill["description"].as_str().unwrap_or("").to_string();
                col = col.child(
                    div()
                        .id(("project-skill", index))
                        .w_full()
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .px(px(14.0))
                        .py(px(9.0))
                        .rounded(px(8.0))
                        .bg(colors.ctrl_fill_secondary)
                        .child(
                            fluent_text(name)
                                .style(TypeStyle::BodyStrong)
                                .size(13.0)
                                .color(colors.text_primary),
                        )
                        .child(
                            fluent_text(truncate_title(&description, 240))
                                .size(12.0)
                                .color(colors.text_secondary),
                        ),
                );
            }
        }
        col = col.child(section_title(
            self.tr("Edit a skill", "编辑技能").as_ref(),
            colors,
        ));
        let view = cx.entity().clone();
        let save = button("settings-skill-save", self.tr("Save skill", "保存技能"))
            .accent()
            .on_click(move |_, cx| {
                view.update(cx, |app, cx| {
                    let name = app.settings.skill_name.read(cx).text().trim().to_string();
                    let text = app.settings.skill_text.read(cx).text().to_string();
                    if name.is_empty() {
                        app.settings.skill_notice =
                            "Use letters, numbers, dots, underscores or dashes for the skill name."
                                .into();
                    } else {
                        app.settings.post_action(
                            "skill-saved",
                            "skill",
                            json!({ "name": name, "text": text, "replace": true }),
                        );
                    }
                    cx.notify();
                });
            });
        let view = cx.entity().clone();
        let remove = button("settings-skill-remove", self.tr("Remove", "移除"))
            .subtle()
            .on_click(move |_, cx| {
                view.update(cx, |app, cx| {
                    let name = app.settings.skill_name.read(cx).text().trim().to_string();
                    if name.is_empty() {
                        app.settings.skill_notice = "Choose a skill to remove.".into();
                    } else {
                        app.settings.post_action(
                            "skill-removed",
                            "skill",
                            json!({ "name": name, "remove": true, "confirm": true }),
                        );
                    }
                    cx.notify();
                });
            });
        col = col.child(
            card()
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(8.0))
                        .w_full()
                        .child(form_field(
                            &self.tr("Skill name", "技能名称"),
                            text_box("settings-skill-name", self.settings.skill_name.clone())
                                .placeholder("e.g. release-notes")
                                .full_width(),
                            colors,
                        ))
                        .child(form_field(
                            &self.tr("SKILL.md content", "SKILL.md 内容"),
                            text_box("settings-skill-text", self.settings.skill_text.clone())
                                .placeholder("SKILL.md content: front matter (name, description) and instructions")
                                .multiline(true)
                                .full_width(),
                            colors,
                        ))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(8.0))
                                .child(save)
                                .child(remove),
                        ),
                ),
        );
        col.child(notice_line(&self.settings.skill_notice, colors))
            .into_any_element()
    }
}

fn fmt_tokens(value: f64) -> String {
    if value >= 1_000_000_000.0 {
        format!("{:.1}B", value / 1_000_000_000.0)
    } else if value >= 1_000_000.0 {
        format!("{:.1}M", value / 1_000_000.0)
    } else if value >= 1_000.0 {
        format!("{:.1}K", value / 1_000.0)
    } else {
        format!("{}", value as i64)
    }
}

impl AppState {
    fn settings_usage(&mut self, colors: &FluentThemeColors, cx: &mut Context<Self>) -> AnyElement {
        if self.settings.usage.is_null() {
            return div()
                .child(
                    fluent_text(if self.settings.usage_loading {
                        "Loading usage…"
                    } else {
                        "No usage yet."
                    })
                    .size(13.0)
                    .secondary(),
                )
                .into_any_element();
        }
        let now = crate::home::now();
        let cutoff = now - self.settings.usage_days as f64 * 86_400.0;
        let items = self.settings.usage["items"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let rows: Vec<&Value> = items
            .iter()
            .filter(|row| row["updated"].as_f64().unwrap_or(0.0) >= cutoff)
            .collect();
        let sessions = rows.len();
        let mut total_cost = 0.0f64;
        let mut input = 0.0f64;
        let mut output = 0.0f64;
        let mut by_model: Vec<(String, f64, f64, f64)> = Vec::new();
        for row in &rows {
            let known = row["cost_known"].as_bool().unwrap_or(true);
            let cost = row["cost"].as_f64().unwrap_or(0.0);
            if known {
                total_cost += cost;
            }
            let input_tokens = row["input"].as_f64().unwrap_or(0.0);
            let output_tokens = row["output"].as_f64().unwrap_or(0.0);
            input += input_tokens;
            output += output_tokens;
            let model = row["model"]
                .as_str()
                .filter(|m| !m.is_empty())
                .unwrap_or("unknown model")
                .to_string();
            if let Some(entry) = by_model.iter_mut().find(|(name, _, _, _)| *name == model) {
                entry.1 += cost;
                entry.2 += input_tokens;
                entry.3 += output_tokens;
            } else {
                by_model.push((model, cost, input_tokens, output_tokens));
            }
        }
        by_model.sort_by(|a, b| b.1.total_cmp(&a.1));
        let average = if sessions > 0 {
            total_cost / sessions as f64
        } else {
            0.0
        };

        let mut period = div().flex().items_center().gap(px(4.0));
        for (days, label) in [
            (7u32, self.tr("7 days", "7 天")),
            (30, self.tr("30 days", "本月")),
            (365, self.tr("This year", "本年")),
        ] {
            let view = cx.entity().clone();
            let active = self.settings.usage_days == days;
            period = period.child(
                button(("settings-usage-days", days as usize), label)
                    .style(if active {
                        ButtonStyle::Accent
                    } else {
                        ButtonStyle::Subtle
                    })
                    .on_click(move |_, cx| {
                        view.update(cx, |app, cx| {
                            app.settings.usage_days = days;
                            cx.notify();
                        });
                    }),
            );
        }
        let mut col = div().flex().flex_col().gap(px(12.0)).child(
            div()
                .w_full()
                .flex()
                .items_center()
                .justify_between()
                .child(
                    fluent_text(format!(
                        "Estimated cost · last {} days",
                        self.settings.usage_days
                    ))
                    .size(13.0)
                    .secondary(),
                )
                .child(period),
        );
        col = col.child(
            card()
                .child(
                    div()
                        .w_full()
                        .flex()
                        .flex_col()
                        .gap(px(4.0))
                        .child(
                            fluent_text(format!("${total_cost:.2}"))
                                .style(TypeStyle::Display)
                                .size(34.0)
                                .color(colors.text_primary),
                        )
                        .child(
                            fluent_text(format!(
                                "{} · ${average:.2} {}",
                                self.tr("Conversations", "会话"),
                                self.tr("average each", "平均每次")
                            ))
                            .size(12.0)
                            .secondary(),
                        ),
                )
                .child(
                    div()
                        .w_full()
                        .flex()
                        .flex_wrap()
                        .gap(px(24.0))
                        .pt(px(4.0))
                        .child(metric("Sessions", sessions.to_string(), colors))
                        .child(metric("Avg per session", format!("${average:.2}"), colors))
                        .child(metric("Input tokens", fmt_tokens(input), colors))
                        .child(metric("Output tokens", fmt_tokens(output), colors)),
                ),
        );
        if !by_model.is_empty() {
            col = col.child(section_title("By model", colors));
            let max_cost = by_model
                .iter()
                .map(|(_, cost, _, _)| *cost)
                .fold(0.0f64, f64::max)
                .max(0.000_001);
            let mut list = div().flex().flex_col().gap(px(10.0)).w_full();
            for (index, (model, cost, model_input, model_output)) in by_model.iter().enumerate() {
                let ratio = (cost / max_cost).clamp(0.0, 1.0) as f32;
                list = list.child(
                    div()
                        .id(("usage-model", index))
                        .w_full()
                        .flex()
                        .flex_col()
                        .gap(px(4.0))
                        .child(
                            div()
                                .w_full()
                                .flex()
                                .items_center()
                                .justify_between()
                                .child(
                                    fluent_text(truncate_title(model, 56))
                                        .style(TypeStyle::BodyStrong)
                                        .size(13.0)
                                        .color(colors.text_primary),
                                )
                                .child(
                                    fluent_text(format!(
                                        "${cost:.2}  ·  {} in / {} out",
                                        fmt_tokens(*model_input),
                                        fmt_tokens(*model_output)
                                    ))
                                    .size(12.0)
                                    .secondary(),
                                ),
                        )
                        .child(
                            div()
                                .w(px(320.0))
                                .h(px(6.0))
                                .rounded(px(3.0))
                                .bg(colors.ctrl_fill_secondary)
                                .child(
                                    div()
                                        .w(px(320.0 * ratio.max(0.02)))
                                        .h(px(6.0))
                                        .rounded(px(3.0))
                                        .bg(colors.accent_default),
                                ),
                        ),
                );
            }
            col = col.child(card().child(list));
        }
        col.child(
            fluent_text(
                "Local session estimates, not a provider bill or remaining subscription quota.",
            )
            .size(11.0)
            .secondary(),
        )
        .into_any_element()
    }
}

fn metric(label: &str, value: String, colors: &FluentThemeColors) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .gap(px(2.0))
        .child(
            fluent_text(label.to_string())
                .size(11.0)
                .color(colors.text_tertiary),
        )
        .child(
            fluent_text(value)
                .style(TypeStyle::BodyStrong)
                .size(15.0)
                .color(colors.text_primary),
        )
        .into_any_element()
}

impl AppState {
    fn settings_workspaces(
        &mut self,
        colors: &FluentThemeColors,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let view = cx.entity().clone();
        let choose = button(
            "settings-choose-folder",
            self.tr("Choose folder…", "选择文件夹…"),
        )
        .accent()
        .on_click(move |_, cx| {
            view.update(cx, |app, cx| {
                app.choose_folder(cx);
                cx.notify();
            });
        });
        let mut col = div().flex().flex_col().gap(px(10.0));
        col = col.child(section_title(
            self.tr("Working folder", "当前工作文件夹").as_ref(),
            colors,
        ));
        col = col.child(row_card(
            &self.cwd.display().to_string(),
            self.tr(
                "New conversations, Files, Changes and Terminal use this folder.",
                "新会话、文件、改动与终端都使用这个文件夹。",
            )
            .as_ref(),
            choose,
            colors,
        ));
        col = col.child(section_title(
            self.tr("Managed workspaces", "托管的工作空间").as_ref(),
            colors,
        ));
        if !self.settings.workspaces_loaded {
            col = col.child(
                fluent_text(self.tr("Loading workspaces…", "正在加载工作空间…"))
                    .size(13.0)
                    .secondary(),
            );
        } else if self.settings.workspaces.is_empty() {
            col = col.child(
                card().child(
                    fluent_text(self.tr("No managed workspaces yet.", "暂无托管的工作空间。"))
                        .size(13.0)
                        .secondary(),
                ),
            );
        } else {
            for (index, item) in self.settings.workspaces.iter().enumerate() {
                let id = item["id"].as_str().unwrap_or("").to_string();
                let path = item["path"].as_str().unwrap_or("").to_string();
                let files = item["files"].as_u64().unwrap_or(0);
                let bytes = item["bytes"].as_u64().unwrap_or(0);
                let owners = item["owners"].as_array().map_or(0, Vec::len);
                let mut row = div()
                    .id(("workspace-row", index))
                    .w_full()
                    .flex()
                    .items_center()
                    .gap(px(12.0))
                    .px(px(14.0))
                    .py(px(10.0))
                    .rounded(px(8.0))
                    .bg(colors.ctrl_fill_secondary)
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .flex_1()
                            .min_w(px(0.0))
                            .child(
                                fluent_text(id.clone())
                                    .style(TypeStyle::BodyStrong)
                                    .size(13.0)
                                    .color(colors.text_primary),
                            )
                            .child(
                                fluent_text(format!(
                                    "{path}  ·  {files} files  ·  {} MB",
                                    bytes / (1024 * 1024)
                                ))
                                .size(11.0)
                                .color(colors.text_secondary),
                            ),
                    );
                if owners == 0 {
                    let view = cx.entity().clone();
                    let clean_id = id.clone();
                    row = row.child(
                        button(("workspace-clean", index), self.tr("Clean up", "清理"))
                            .subtle()
                            .on_click(move |_, cx| {
                                let id = clean_id.clone();
                                view.update(cx, |app, cx| {
                                    app.settings.post_action(
                                        "workspaces-changed",
                                        "cleanup",
                                        json!({ "id": id, "confirm": id }),
                                    );
                                    cx.notify();
                                });
                            }),
                    );
                } else {
                    row = row.child(
                        fluent_text(format!(
                            "{} {owners}",
                            self.tr("conversations:", "会话数：")
                        ))
                        .size(11.0)
                        .secondary(),
                    );
                }
                col = col.child(row);
            }
        }
        col.child(notice_line(&self.settings.general_notice, colors))
            .into_any_element()
    }

    fn settings_trash(&mut self, colors: &FluentThemeColors, cx: &mut Context<Self>) -> AnyElement {
        if !self.settings.trash_loaded {
            return div()
                .child(
                    fluent_text(self.tr("Loading Trash…", "正在加载废纸篓…"))
                        .size(13.0)
                        .secondary(),
                )
                .into_any_element();
        }
        let mut col = div()
            .w_full()
            .flex()
            .flex_col()
            .flex_shrink_0()
            .gap(px(8.0));
        if self.settings.trash.is_empty() {
            col = col.child(
                card().child(
                    fluent_text(self.tr("Trash is empty.", "废纸篓为空。"))
                        .size(13.0)
                        .secondary(),
                ),
            );
        }
        // One group per project folder, in folder order. Within a project the newest conversation is first.
        let mut groups: std::collections::BTreeMap<String, Vec<Value>> =
            std::collections::BTreeMap::new();
        for item in &self.settings.trash {
            let cwd = item["cwd"].as_str().unwrap_or("").trim().to_string();
            groups.entry(cwd).or_default().push(item.clone());
        }
        for items in groups.values_mut() {
            items.sort_by(|a, b| {
                let key = |v: &Value| match &v["updated"] {
                    Value::Number(n) => n.as_f64().unwrap_or(0.0),
                    Value::String(s) => s.parse::<f64>().unwrap_or(0.0),
                    _ => 0.0,
                };
                key(b)
                    .partial_cmp(&key(a))
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| {
                        b["updated"]
                            .as_str()
                            .unwrap_or("")
                            .cmp(a["updated"].as_str().unwrap_or(""))
                    })
            });
        }
        for (group_index, (cwd, items)) in groups.iter().enumerate() {
            let project = if cwd.is_empty() {
                self.tr("No project", "未指定项目").to_string()
            } else {
                Path::new(cwd)
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .filter(|name| !name.is_empty())
                    .unwrap_or_else(|| cwd.clone())
            };
            let open = self.settings.trash_open.contains(cwd);
            let view = cx.entity().clone();
            let toggle_key = cwd.clone();
            let count = items.len();
            let mut header = div()
                .id(("trash-group", group_index))
                .w_full()
                .flex()
                .flex_shrink_0()
                .items_center()
                .gap(px(10.0))
                .px(px(14.0))
                .py(px(10.0))
                .rounded(px(8.0))
                .bg(colors.ctrl_fill_secondary)
                .cursor_pointer()
                .on_click(move |_, _, cx| {
                    let key = toggle_key.clone();
                    view.update(cx, |app, cx| {
                        if !app.settings.trash_open.remove(&key) {
                            app.settings.trash_open.insert(key);
                        }
                        cx.notify();
                    });
                })
                .child(
                    fluent_text(if open { "▾" } else { "▸" })
                        .size(13.0)
                        .color(colors.text_secondary),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .flex_1()
                        .min_w(px(0.0))
                        .child(
                            fluent_text(project)
                                .style(TypeStyle::BodyStrong)
                                .size(13.0)
                                .color(colors.text_primary),
                        )
                        .child(
                            fluent_text(if cwd.is_empty() {
                                self.tr("No project folder", "没有项目目录").to_string()
                            } else {
                                cwd.clone()
                            })
                            .size(11.0)
                            .color(colors.text_secondary),
                        ),
                )
                .child(
                    fluent_text(format!("{} {count}", self.tr("conversations:", "会话数：")))
                        .size(11.0)
                        .secondary(),
                );
            if !open {
                header = header.child(
                    fluent_text(self.tr("Show", "展开"))
                        .size(11.0)
                        .color(colors.accent_default),
                );
            }
            col = col.child(header);
            if !open {
                continue;
            }
            for (item_index, item) in items.iter().enumerate() {
                let index = group_index * 1000 + item_index;
                let id = item["id"].as_str().unwrap_or("").to_string();
                let title = item["title"]
                    .as_str()
                    .filter(|t| !t.is_empty())
                    .unwrap_or("Conversation")
                    .to_string();
                let updated = item["updated"]
                    .as_str()
                    .filter(|t| !t.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| {
                        item["updated"]
                            .as_f64()
                            .map(|n| format!("{n:.0}"))
                            .unwrap_or_default()
                    });
                let view = cx.entity().clone();
                let restore_id = id.clone();
                let restore = button(("trash-restore", index), self.tr("Restore", "恢复"))
                    .subtle()
                    .on_click(move |_, cx| {
                        let id = restore_id.clone();
                        view.update(cx, |app, cx| {
                            app.settings.post_action(
                                "trash-changed",
                                "restore",
                                json!({ "id": id }),
                            );
                            cx.notify();
                        });
                    });
                let view = cx.entity().clone();
                let purge_id = id.clone();
                let confirming = self.settings.confirm_trash.as_deref() == Some(id.as_str());
                let delete = button(
                    ("trash-delete", index),
                    if confirming {
                        self.tr("Confirm delete", "确认永久删除").to_string()
                    } else {
                        self.tr("Delete permanently", "永久删除").to_string()
                    },
                )
                .subtle()
                .on_click(move |_, cx| {
                    let id = purge_id.clone();
                    view.update(cx, |app, cx| {
                        if app.settings.confirm_trash.as_deref() == Some(id.as_str()) {
                            app.settings.confirm_trash = None;
                            app.settings.post_action(
                                "trash-changed",
                                "purge",
                                json!({ "id": id, "confirm": id }),
                            );
                        } else {
                            app.settings.confirm_trash = Some(id);
                        }
                        cx.notify();
                    });
                });
                let mut line = div()
                    .id(("trash-row", index))
                    .w_full()
                    .flex()
                    .flex_shrink_0()
                    .items_center()
                    .gap(px(12.0))
                    .px(px(14.0))
                    .py(px(10.0))
                    .rounded(px(8.0))
                    .bg(colors.ctrl_fill_secondary)
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .flex_1()
                            .min_w(px(0.0))
                            .child(
                                fluent_text(title)
                                    .style(TypeStyle::BodyStrong)
                                    .size(13.0)
                                    .color(colors.text_primary),
                            ),
                    );
                if !updated.is_empty() {
                    line = line.child(fluent_text(updated).size(11.0).color(colors.text_secondary));
                }
                col = col.child(line.child(restore).child(delete));
            }
        }
        col.child(notice_line(&self.settings.conn_notice, colors))
            .into_any_element()
    }
}
