//! The settings panel as its own view: a summary of the live config
//! plus an editor over the five sections it owns, endpoints (with
//! keys), the default endpoint, the bash sandbox, MCP servers, and
//! agent types.
//!
//! The file stays the single source of truth: Save runs the edits
//! through `toml_edit`, which preserves the user's comments and any
//! sections the panel doesn't own. Every change applies live: the
//! workspace reloads the bootstrap and rebuilds each open chat's tools
//! and settings, a running turn taking them at its next round, and MCP
//! servers reconnect in the background when they changed.

mod nostr;
pub(crate) mod remote;
mod skills;
use crate::chat::grouped;
use crate::config::{
    AgentConfig, Config, ConfigEdits, EndpointConfig, Invocation, McpServerConfig,
};
use crate::settings::SettingsSummary;
use gpui_kit::TestSupportExt as _;
use gpui_kit::assets::IconName;
use gpui_kit::component::ActiveTheme as _;
use gpui_kit::component::Icon;
use gpui_kit::component::Sizable as _;
use gpui_kit::component::ThemeMode;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, App, Context, Entity, EventEmitter, IntoElement, Render, SharedString, Window, div,
    px,
};
pub use skills::SkillRecord;

/// Emitted after a successful save, the workspace reloads the
/// bootstrap and pushes the new provider into every open tab.
pub enum SettingsEvent {
    Saved,
    /// The page's own close affordance (the ✕ by the nav's caption);
    /// the shell closes the page.
    Dismissed,
}

/// One endpoint as the editor holds it, a plain-data copy of
/// `EndpointConfig` so the form never touches parse types.
#[derive(Clone)]
struct EndpointDraft {
    name: String,
    base_url: String,
    model: String,
    wire: Option<String>,
    api_key: Option<String>,
    api_key_env: Option<String>,
    context_window: Option<u64>,
    reasoning_effort: Option<String>,
    /// Not on the form: carried through so an edit keeps them.
    memory_writes: Option<bool>,
    tool_guidance: Option<String>,
    vision: Option<bool>,
    workspace_state: Option<bool>,
    stall_timeout_secs: Option<u64>,
    /// "image" marks an image-generation model: carried through, never
    /// offered on the form, so a save can't turn a picture model into
    /// a chat one by dropping the field.
    output: Option<String>,
    /// `Some(false)` keeps the endpoint out of the chat's fallbacks.
    fallback: Option<bool>,
}

impl EndpointDraft {
    fn from_config(endpoint: &EndpointConfig) -> Self {
        Self {
            name: endpoint.name.clone(),
            base_url: endpoint.base_url.clone(),
            model: endpoint.model.clone(),
            wire: endpoint.wire.clone(),
            api_key: endpoint.api_key.clone(),
            api_key_env: endpoint.api_key_env.clone(),
            context_window: endpoint.context_window,
            reasoning_effort: endpoint.reasoning_effort.clone(),
            memory_writes: endpoint.memory_writes,
            tool_guidance: endpoint.tool_guidance.clone(),
            vision: endpoint.vision,
            workspace_state: endpoint.workspace_state,
            stall_timeout_secs: endpoint.stall_timeout_secs,
            output: endpoint.output.clone(),
            fallback: endpoint.fallback,
        }
    }

    fn to_config(&self) -> EndpointConfig {
        EndpointConfig {
            // Not on the form: carried through, so a save keeps it.
            stall_timeout_secs: self.stall_timeout_secs,
            name: self.name.trim().to_string(),
            base_url: self.base_url.trim().to_string(),
            model: self.model.trim().to_string(),
            wire: self.wire.clone(),
            api_key: self.api_key.clone(),
            api_key_env: self.api_key_env.clone(),
            context_window: self.context_window,
            reasoning_effort: self.reasoning_effort.clone(),
            memory_writes: self.memory_writes,
            tool_guidance: self.tool_guidance.clone(),
            vision: self.vision,
            workspace_state: self.workspace_state,
            output: self.output.clone(),
            fallback: self.fallback,
        }
    }
}

/// One MCP server as the editor holds it. The form edits every field
/// (#166): the command line splits into `command` and `args`, the
/// environment field into `env`.
#[derive(Clone)]
struct McpDraft {
    name: String,
    url: Option<String>,
    command: Option<String>,
    args: Vec<String>,
    env: std::collections::BTreeMap<String, String>,
    timeout_secs: Option<u64>,
}

impl McpDraft {
    fn from_config(server: &McpServerConfig) -> Self {
        Self {
            name: server.name.clone(),
            url: server.url.clone(),
            command: server.command.clone(),
            args: server.args.clone(),
            env: server.env.clone(),
            timeout_secs: server.timeout_secs,
        }
    }

    fn to_config(&self) -> McpServerConfig {
        McpServerConfig {
            name: self.name.clone(),
            url: self.url.clone(),
            command: self.command.clone(),
            args: self.args.clone(),
            env: self.env.clone(),
            timeout_secs: self.timeout_secs,
        }
    }
}

/// The MCP form's command line, split shell-style into the program and
/// its arguments (#166): `python3 -I "/my path/server.py"` is three
/// words, so a server started through an interpreter fits the form.
/// None when blank.
fn split_command(raw: &str) -> Result<Option<(String, Vec<String>)>, String> {
    if raw.trim().is_empty() {
        return Ok(None);
    }
    let mut words = shlex::split(raw).ok_or("the command has an unclosed quote")?;
    if words.is_empty() {
        return Ok(None);
    }
    let program = words.remove(0);
    Ok(Some((program, words)))
}

/// A program and its arguments as one line the form shows, quoted so
/// [`split_command`] reads it back the same.
fn join_command(program: &str, args: &[String]) -> String {
    shlex::try_join(std::iter::once(program).chain(args.iter().map(String::as_str)))
        .unwrap_or_else(|_| program.to_string())
}

/// The MCP form's environment: `KEY=value` words, shell-style, so a
/// value with spaces is quoted (#166).
fn parse_env(raw: &str) -> Result<std::collections::BTreeMap<String, String>, String> {
    let words = shlex::split(raw).ok_or("the environment has an unclosed quote")?;
    let mut env = std::collections::BTreeMap::new();
    for word in words {
        let (key, value) = word
            .split_once('=')
            .ok_or_else(|| format!("`{word}` isn't KEY=value"))?;
        let valid = key
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
        if !valid {
            return Err(format!("`{key}` isn't a variable name"));
        }
        env.insert(key.to_string(), value.to_string());
    }
    Ok(env)
}

/// The environment as the form shows it, the reverse of [`parse_env`].
fn join_env(env: &std::collections::BTreeMap<String, String>) -> String {
    env.iter()
        .map(|(key, value)| {
            let pair = format!("{key}={value}");
            shlex::try_quote(&pair)
                .map(|quoted| quoted.into_owned())
                .unwrap_or(pair)
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// The MCP form's timeout field: blank is the default, else whole
/// seconds from 1 to 3600.
fn parse_timeout(raw: &str) -> Result<Option<u64>, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(None);
    }
    match raw.parse::<u64>() {
        Ok(secs) if (1..=3600).contains(&secs) => Ok(Some(secs)),
        _ => Err("the timeout is whole seconds, 1 to 3600".into()),
    }
}

/// One agent type as the editor holds it. `invocation` rides along
/// unedited, the form can't create `user` types (UI dispatch doesn't
/// exist yet), but a hand-written one must survive a save.
#[derive(Clone)]
struct AgentDraft {
    name: String,
    description: String,
    invocation: Invocation,
    endpoint: Option<String>,
    model: Option<String>,
    prompt: Option<String>,
    tools: Option<Vec<String>>,
}

impl AgentDraft {
    fn from_config(agent: &AgentConfig) -> Self {
        Self {
            name: agent.name.clone(),
            description: agent.description.clone(),
            invocation: agent.invocation.clone(),
            endpoint: agent.endpoint.clone(),
            model: agent.model.clone(),
            prompt: agent.prompt.clone(),
            tools: agent.tools.clone(),
        }
    }

    fn to_config(&self) -> AgentConfig {
        AgentConfig {
            name: self.name.trim().to_string(),
            description: self.description.trim().to_string(),
            invocation: self.invocation.clone(),
            endpoint: self.endpoint.clone(),
            model: self.model.clone(),
            prompt: self.prompt.clone(),
            tools: self.tools.clone(),
        }
    }
}

/// The endpoint form's text fields, created when the form opens.
struct EndpointForm {
    /// Index into `endpoints`; None = a new endpoint.
    editing: Option<usize>,
    name: Entity<InputState>,
    base_url: Entity<InputState>,
    model: Entity<InputState>,
    wire: Entity<InputState>,
    api_key_env: Entity<InputState>,
    api_key: Entity<InputState>,
    context_window: Entity<InputState>,
    reasoning_effort: Entity<InputState>,
    /// The "image model" switch: form-local, written on Save. On means
    /// the endpoint carries `output = "image"`.
    output_image: bool,
    /// The "fallback" switch: off writes `fallback = false`.
    fallback: bool,
}

/// The MCP form's text fields, created when the form opens (#166).
struct McpForm {
    /// Index into `mcp_servers`; None = a new server.
    editing: Option<usize>,
    name: Entity<InputState>,
    url: Entity<InputState>,
    command: Entity<InputState>,
    env: Entity<InputState>,
    timeout: Entity<InputState>,
}

/// The agent form's text fields, created when the form opens.
struct AgentForm {
    /// Index into `agents`; None = a new agent.
    editing: Option<usize>,
    name: Entity<InputState>,
    description: Entity<InputState>,
    endpoint: Entity<InputState>,
    model: Entity<InputState>,
    tools: Entity<InputState>,
    prompt: Entity<InputState>,
}

pub struct SettingsPanelView {
    summary: SettingsSummary,
    /// Pending edits, the desired next state of the config.
    endpoints: Vec<EndpointDraft>,
    default_endpoint: Option<String>,
    sandbox: bool,
    memory_enabled: bool,
    memory_dream_days: u64,
    memory_auto_apply: gertie_core::memory_turn::AutoTier,
    memory_auto_apply_touched: bool,
    memory_store: Option<std::sync::Arc<gertie_core::MemoryStore>>,
    memory_promotion_lines: Option<Vec<String>>,
    memory_promotion_loading: bool,
    /// Memory's frozen-index budget draft: empty = the panel doesn't
    /// own the key.
    memory_index_budget_draft: String,
    memory_index_budget_input: Option<Entity<InputState>>,
    /// New sessions' starting permission mode.
    default_mode: gertie_core::PermissionMode,
    /// Auto-settle's idle threshold: None = off.
    auto_settle_days: Option<u64>,
    /// The workspace check: the on/off switch and the command draft
    /// (empty = no override, the workspace's inference reads through).
    verify_enabled: bool,
    verify_command_draft: String,
    verify_command_input: Option<Entity<InputState>>,
    /// The repo map: on/off and its framing budget draft.
    repo_map_enabled: bool,
    repo_map_budget_draft: String,
    repo_map_budget_input: Option<Entity<InputState>>,
    /// The search backend: "brave", "searxng", or "none" (off), plus
    /// its two config fields.
    search_backend: String,
    search_base_url_draft: String,
    search_base_url_input: Option<Entity<InputState>>,
    search_key_env_draft: String,
    search_key_env_input: Option<Entity<InputState>>,
    /// The round-budget drafts: raw text, empty = the panel doesn't
    /// own the key (the file's value and the default read through).
    max_tool_rounds_draft: String,
    grace_rounds_draft: String,
    max_tokens_draft: String,
    mcp_servers: Vec<McpDraft>,
    agents: Vec<AgentDraft>,
    /// The Design page: the config's own answers, the chat's folder and
    /// what is in force there, and the changes not saved yet.
    design: crate::config::DesignConfig,
    mockups: crate::config::MockupsConfig,
    project: Option<(std::path::PathBuf, crate::bootstrap::RootDesign)>,
    design_edits: crate::config::DesignEdits,
    /// What this project's new worktrees start with (#22): yours as the
    /// file has it, what the repo asks for, and the three fields.
    worktree: crate::config::WorktreeWorkspace,
    worktree_asked: Vec<String>,
    worktrees: std::collections::BTreeMap<String, crate::config::WorktreeWorkspace>,
    worktree_inputs: Option<[Entity<InputState>; 3]>,
    /// The Nostr page (#108): the pasted bunker link, the last error,
    /// and whether the page follows the login's status yet.
    remote_enabled: bool,
    remote_port_draft: String,
    remote_port_input: Option<Entity<InputState>>,
    remote_device_draft: String,
    remote_device_input: Option<Entity<InputState>>,
    remote_pair_code: Option<String>,
    remote_status: Option<(String, bool)>,
    remote_noscat_result: Option<(String, bool)>,
    remote_noscat_busy: bool,
    remote_watching: bool,
    nostr_bunker_input: Option<Entity<InputState>>,
    nostr_error: Option<String>,
    nostr_watching: bool,
    /// The Skills page (#181).
    skills: skills::SkillsPage,
    form: Option<EndpointForm>,
    /// The endpoint form shows its seldom-used fields too.
    form_more: bool,
    /// Full access was picked for new chats and waits for its yes.
    confirm_full_access: bool,
    agent_form: Option<AgentForm>,
    /// The turn budget fields' inputs, created once.
    max_tool_rounds_input: Option<Entity<InputState>>,
    grace_rounds_input: Option<Entity<InputState>>,
    max_tokens_input: Option<Entity<InputState>>,
    /// The MCP add form's fields, when open.
    mcp_form: Option<McpForm>,
    /// Last save result: (message, is_error).
    status: Option<(String, bool)>,
    /// The section the two-pane page shows; the nav on the page's
    /// left switches it.
    section: SettingsSection,
    /// The endpoint form's model finder (#68): what it is doing or
    /// what it found. Nothing is saved until a model is picked and the
    /// form is saved.
    discovery: Discovery,
    /// The window the form's base url and model reported, once checked.
    form_window: Option<(String, String, Reported)>,
}

use gertie_providers::discover::{Found, Window as Reported};

/// The model finder's state.
#[derive(Clone, Default)]
enum Discovery {
    #[default]
    Idle,
    Busy(&'static str),
    Servers(Vec<Found>),
    Models(String, Vec<String>),
    Failed(String),
}

/// The settings page's sections, in nav order. One shows at a time:
/// the first pass split the config file's real groups across eight
/// near-empty tabs; four sections with substance each is the shape.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SettingsSection {
    Chat,
    Endpoints,
    Memory,
    Tools,
    Skills,
    Design,
    Nostr,
    Remote,
}

impl SettingsSection {
    /// The element id / test handle suffix.
    fn name(self) -> &'static str {
        match self {
            SettingsSection::Chat => "chat",
            SettingsSection::Endpoints => "endpoints",
            SettingsSection::Memory => "memory",
            SettingsSection::Tools => "tools",
            SettingsSection::Skills => "skills",
            SettingsSection::Design => "design",
            SettingsSection::Nostr => "nostr",
            SettingsSection::Remote => "remote",
        }
    }

    /// The nav's label.
    fn label(self) -> &'static str {
        match self {
            SettingsSection::Chat => "Chat",
            SettingsSection::Endpoints => "Endpoints",
            SettingsSection::Memory => "Memory & search",
            SettingsSection::Tools => "Tools & agents",
            SettingsSection::Skills => "Skills",
            SettingsSection::Design => "Design",
            SettingsSection::Nostr => "Nostr",
            SettingsSection::Remote => "Remote access",
        }
    }

    /// The line under the name: what the section holds, so the nav
    /// reads without opening each.
    fn sub(self) -> Option<&'static str> {
        match self {
            SettingsSection::Chat => Some("look, mode, settle, the check"),
            SettingsSection::Endpoints => Some("models and keys"),
            SettingsSection::Memory => Some("remember, web search"),
            SettingsSection::Tools => Some("sandbox, budgets, MCP"),
            SettingsSection::Skills => Some("what changed, undo"),
            SettingsSection::Design => Some("critique, mockups"),
            SettingsSection::Nostr => None,
            SettingsSection::Remote => Some("other devices, pairing, security"),
        }
    }
}

impl SettingsPanelView {
    pub fn new(config: &Config, summary: SettingsSummary) -> Self {
        let initial_auto_apply = summary.memory_auto_apply;
        let mut panel = Self {
            summary,
            endpoints: Vec::new(),
            default_endpoint: None,
            sandbox: false,
            memory_enabled: true,
            memory_dream_days: 7,
            memory_auto_apply: initial_auto_apply,
            memory_auto_apply_touched: false,
            memory_store: None,
            memory_promotion_lines: None,
            memory_promotion_loading: false,
            memory_index_budget_draft: String::new(),
            memory_index_budget_input: None,
            default_mode: gertie_core::PermissionMode::Supervised,
            auto_settle_days: None,
            verify_enabled: true,
            verify_command_draft: String::new(),
            verify_command_input: None,
            repo_map_enabled: true,
            repo_map_budget_draft: String::new(),
            repo_map_budget_input: None,
            search_backend: "none".into(),
            search_base_url_draft: String::new(),
            remote_enabled: config.remote.enabled,
            remote_port_draft: config.remote.port.to_string(),
            remote_port_input: None,
            remote_device_draft: config.remote.device_name.clone().unwrap_or_default(),
            remote_device_input: None,
            remote_pair_code: None,
            remote_status: None,
            remote_noscat_result: None,
            remote_noscat_busy: false,
            remote_watching: false,
            nostr_bunker_input: None,
            nostr_error: None,
            nostr_watching: false,
            skills: Default::default(),
            search_base_url_input: None,
            search_key_env_draft: String::new(),
            search_key_env_input: None,
            max_tool_rounds_draft: String::new(),
            grace_rounds_draft: String::new(),
            max_tokens_draft: String::new(),
            mcp_servers: Vec::new(),
            agents: Vec::new(),
            design: Default::default(),
            mockups: Default::default(),
            project: None,
            design_edits: Default::default(),
            worktree: Default::default(),
            worktree_asked: Vec::new(),
            worktrees: Default::default(),
            worktree_inputs: None,
            form: None,
            agent_form: None,
            max_tool_rounds_input: None,
            grace_rounds_input: None,
            max_tokens_input: None,
            mcp_form: None,
            status: None,
            section: SettingsSection::Endpoints,
            discovery: Discovery::Idle,
            form_window: None,
            form_more: false,
            confirm_full_access: false,
        };
        panel.reset_pending(config);
        panel
    }

    /// One budget field. The input is the source of truth from the
    /// moment it exists: created once (seeded from the config draft,
    /// placeholder naming the built-in default), every render copies
    /// its value into the draft, one direction only. The old
    /// reverse-sync forced the input back to the draft each frame,
    /// which wiped every keystroke before Save could see it.
    /// A budget saves when its edit is done: Enter, or leaving the
    /// field.
    fn budget_event(
        &mut self,
        _input: Entity<InputState>,
        event: &InputEvent,
        cx: &mut Context<Self>,
    ) {
        if matches!(event, InputEvent::PressEnter { .. } | InputEvent::Blur) {
            self.autosave(cx);
        }
    }

    /// One labelled text field backed by a lazily-created input that
    /// seeds from its draft. The slot and draft resolve by id, so a
    /// call site borrows self once. The draft follows the input;
    /// Save reads the drafts (and the budget inputs directly).
    fn text_field(
        &mut self,
        id: &'static str,
        placeholder: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (slot, draft): (&mut Option<Entity<InputState>>, &String) = match id {
            "verify-command" => (&mut self.verify_command_input, &self.verify_command_draft),
            "memory-index-budget" => (
                &mut self.memory_index_budget_input,
                &self.memory_index_budget_draft,
            ),
            "repo-map-budget" => (&mut self.repo_map_budget_input, &self.repo_map_budget_draft),
            "search-base-url" => (&mut self.search_base_url_input, &self.search_base_url_draft),
            "search-key-env" => (&mut self.search_key_env_input, &self.search_key_env_draft),
            "turn-max-rounds" => (&mut self.max_tool_rounds_input, &self.max_tool_rounds_draft),
            "turn-max-tokens" => (&mut self.max_tokens_input, &self.max_tokens_draft),
            "turn-grace-rounds" => (&mut self.grace_rounds_input, &self.grace_rounds_draft),
            _ => unreachable!("unregistered text field {id}"),
        };
        let input = slot
            .get_or_insert_with(|| {
                let state = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
                cx.subscribe(&state, Self::budget_event).detach();
                if !draft.is_empty() {
                    state.update(cx, |state, cx| state.set_value(draft, window, cx));
                }
                state
            })
            .clone();
        // The draft follows the input, one direction only.
        let current = input.read(cx).value().to_string();
        match id {
            "verify-command" => self.verify_command_draft = current,
            "memory-index-budget" => self.memory_index_budget_draft = current,
            "repo-map-budget" => self.repo_map_budget_draft = current,
            "search-base-url" => self.search_base_url_draft = current,
            "search-key-env" => self.search_key_env_draft = current,
            _ => {}
        }
        div()
            .id(id)
            .test_support()
            .w_full()
            .child(well(&input, cx).w_full())
            .into_any_element()
    }

    /// Pending state := the current config. Called on construction and
    /// after a save's live-apply round-trip.
    pub fn set_config(
        &mut self,
        config: &Config,
        summary: SettingsSummary,
        cx: &mut Context<Self>,
    ) {
        self.summary = summary;
        self.reset_pending(config);
        self.form = None;
        self.agent_form = None;
        self.mcp_form = None;
        cx.notify();
    }

    /// The chat's folder, and what its Design settings come to there.
    /// The chat tells the panel when it opens and when either changes.
    pub fn set_project(
        &mut self,
        root: std::path::PathBuf,
        design: crate::bootstrap::RootDesign,
        cx: &mut Context<Self>,
    ) {
        let moved = self.project.as_ref().is_none_or(|(was, _)| *was != root);
        self.project = Some((root, design));
        if moved {
            self.load_worktree();
            self.load_skills();
        }
        cx.notify();
    }

    /// The repo the chat's worktrees come from: the main checkout, for a
    /// chat that is in one of them.
    fn repo(&self) -> Option<std::path::PathBuf> {
        let (root, _) = self.project.as_ref()?;
        Some(crate::worktree::main_checkout(root).unwrap_or_else(|| root.clone()))
    }

    fn load_worktree(&mut self) {
        self.worktree_inputs = None;
        let Some(repo) = self.repo() else {
            return;
        };
        self.worktree = self
            .worktrees
            .get(&crate::config::workspace_key(&repo))
            .cloned()
            .unwrap_or_default();
        self.worktree_asked = Config::load_project_overlay(&repo)
            .0
            .and_then(|overlay| overlay.worktree)
            .map(|asked| [asked.copy, asked.link].concat())
            .unwrap_or_default();
    }

    /// The three fields, when they say something else than the file.
    fn worktree_changes(&self, cx: &App) -> crate::config::WorktreeEdits {
        let said = self.worktree_inputs.as_ref().map(|inputs| {
            let [copy, link, setup] = [0, 1, 2].map(|at| inputs[at].read(cx).value().to_string());
            let list = |typed: String| {
                typed
                    .split(',')
                    .map(|path| path.trim().to_string())
                    .filter(|path| !path.is_empty())
                    .collect()
            };
            crate::config::WorktreeWorkspace {
                copy: list(copy),
                link: list(link),
                setup: Some(setup.trim().to_string()).filter(|setup| !setup.is_empty()),
            }
        });
        crate::config::WorktreeEdits {
            here: self.repo().zip(said.filter(|said| *said != self.worktree)),
        }
    }

    /// What a new worktree of this project starts with (#22).
    fn worktree_card(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let repo = self.repo()?;
        if self.worktree_inputs.is_none() {
            let now = [
                (self.worktree.copy.join(", "), ".env, config/local.toml"),
                (self.worktree.link.join(", "), "node_modules, target"),
                (
                    self.worktree.setup.clone().unwrap_or_default(),
                    "npm install",
                ),
            ];
            self.worktree_inputs = Some(now.map(|(value, placeholder)| {
                let state = cx.new(|cx| {
                    let mut state = InputState::new(window, cx).placeholder(placeholder);
                    if !value.is_empty() {
                        state.set_value(value, window, cx);
                    }
                    state
                });
                cx.subscribe(&state, Self::budget_event).detach();
                state
            }));
        }
        let fields = self.worktree_inputs.clone()?;
        let row = |at: usize, id: &'static str, title: &'static str, note: &str| {
            let field = div()
                .id(id)
                .test_support()
                .w(px(260.))
                .child(well(&fields[at], cx).w_full());
            setting_row(title, Some(note.to_string()), field, cx).into_any_element()
        };
        let rows = vec![
            row(
                0,
                "worktree-copy",
                "Copy these files",
                "Files git ignores, separated by commas. Each worktree gets its own.",
            ),
            row(
                1,
                "worktree-link",
                "Share these folders",
                "Folders git ignores, used by every worktree instead of made again.",
            ),
            row(
                2,
                "worktree-setup",
                "Then run",
                "Once in each new worktree, outside the sandbox. Only you can set this.",
            ),
        ];
        let asked = (!self.worktree_asked.is_empty()).then(|| {
            section_note(
                format!(
                    "The project's own config adds {}.",
                    self.worktree_asked.join(", ")
                ),
                cx,
            )
        });
        Some(
            settings_card("New worktrees", cx)
                .child(section_note(
                    format!(
                        "A worktree chat in {} starts without the files git ignores. Give it \
                         what it needs.",
                        crate::chat::tildify(&repo)
                    ),
                    cx,
                ))
                .child(lined(rows, cx))
                .children(asked)
                .into_any_element(),
        )
    }

    /// The Design page's clicks, and the folder they are about.
    fn design_changes(&self) -> crate::config::DesignEdits {
        crate::config::DesignEdits {
            workspace: self.project.as_ref().map(|(root, _)| root.clone()),
            ..self.design_edits.clone()
        }
    }

    fn reset_pending(&mut self, config: &Config) {
        self.remote_enabled = config.remote.enabled;
        self.remote_port_draft = config.remote.port.to_string();
        self.remote_port_input = None;
        self.remote_device_draft = config.remote.device_name.clone().unwrap_or_default();
        self.remote_device_input = None;
        self.remote_pair_code = None;
        self.remote_noscat_busy = false;
        self.design = config.design.clone().unwrap_or_default();
        self.mockups = config.mockups.clone().unwrap_or_default();
        self.design_edits = Default::default();
        self.worktrees = config
            .worktree
            .as_ref()
            .map(|worktree| worktree.workspaces.clone())
            .unwrap_or_default();
        self.load_worktree();
        self.endpoints = config
            .endpoints
            .iter()
            .map(EndpointDraft::from_config)
            .collect();
        self.default_endpoint = config.default_endpoint.clone();
        // The sandbox draft starts from what's in force (the summary
        // is resolved against the repo's overlay), flipping the
        // switch then saves your own choice into your config, which
        // outranks the overlay from then on.
        self.sandbox = self.summary.sandbox;
        self.memory_enabled = self.summary.memory_enabled;
        self.memory_dream_days = self.summary.memory_dream_days;
        self.memory_auto_apply = self.summary.memory_auto_apply;
        self.memory_auto_apply_touched = false;
        self.default_mode = self.summary.default_mode;
        self.auto_settle_days = self.summary.auto_settle_days;
        self.verify_enabled = self
            .summary
            .verify
            .as_ref()
            .map(|v| v.is_some())
            .unwrap_or(true);
        self.verify_command_draft = self.summary.verify.clone().flatten().unwrap_or_default();
        self.verify_command_input = None;
        self.repo_map_enabled = self.summary.repo_map_enabled;
        self.repo_map_budget_draft =
            if self.summary.repo_map_budget == crate::config::DEFAULT_REPO_MAP_TOKENS {
                String::new()
            } else {
                self.summary.repo_map_budget.to_string()
            };
        self.repo_map_budget_input = None;
        self.memory_index_budget_draft = self
            .summary
            .memory_index_budget
            .map(|budget| budget.to_string())
            .unwrap_or_default();
        self.memory_index_budget_input = None;
        self.search_backend = self.summary.search.clone();
        self.search_base_url_draft = config
            .search
            .as_ref()
            .and_then(|search| search.base_url.clone())
            .unwrap_or_default();
        self.search_base_url_input = None;
        self.search_key_env_draft = config
            .search
            .as_ref()
            .and_then(|search| search.api_key_env.clone())
            .unwrap_or_default();
        self.search_key_env_input = None;
        self.remote_enabled = self.summary.remote.enabled;
        self.remote_port_draft = self.summary.remote.port.to_string();
        self.remote_device_draft = self.summary.remote.device_name.clone().unwrap_or_default();
        self.remote_port_input = None;
        self.remote_device_input = None;
        // The budget drafts pre-fill from the file's keys (absent =
        // empty, the panel doesn't own them). The placeholder shows
        // the built-in default, never a written value: writing the
        // default into every config makes it look chosen. The input
        // entities reset too, so the next render reseeds from the
        // new drafts rather than keeping a stale save's text.
        self.max_tool_rounds_input = None;
        self.grace_rounds_input = None;
        self.max_tokens_input = None;
        self.max_tokens_draft = config
            .resolve_max_turn_tokens()
            .map(|tokens| tokens.to_string())
            .unwrap_or_default();
        self.max_tool_rounds_draft = config
            .turn
            .as_ref()
            .and_then(|t| t.max_tool_rounds)
            .map(|rounds| rounds.to_string())
            .unwrap_or_default();
        self.grace_rounds_draft = config
            .turn
            .as_ref()
            .and_then(|t| t.grace_rounds)
            .map(|rounds| rounds.to_string())
            .unwrap_or_default();
        self.mcp_servers = config
            .mcp_servers
            .iter()
            .map(McpDraft::from_config)
            .collect();
        self.agents = config.agents.iter().map(AgentDraft::from_config).collect();
    }

    /// Opens the endpoint form for `index` (None = add), pre-filled
    /// from the draft.
    fn open_form(&mut self, index: Option<usize>, window: &mut Window, cx: &mut Context<Self>) {
        let draft = index
            .map(|i| self.endpoints[i].clone())
            .unwrap_or(EndpointDraft {
                stall_timeout_secs: None,
                fallback: None,
                name: String::new(),
                base_url: "https://".into(),
                model: String::new(),
                wire: None,
                api_key: None,
                api_key_env: None,
                context_window: None,
                reasoning_effort: None,
                memory_writes: None,
                tool_guidance: None,
                vision: None,
                workspace_state: None,
                output: None,
            });
        let mut field = |value: String, placeholder: &'static str, masked: bool| {
            let state = cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(placeholder)
                    .masked(masked)
            });
            if !value.is_empty() {
                state.update(cx, |state, cx| state.set_value(value.clone(), window, cx));
            }
            state
        };
        let wire = draft.wire.clone().unwrap_or_default();
        let api_key_env = draft.api_key_env.clone().unwrap_or_default();
        let api_key = draft.api_key.clone().unwrap_or_default();
        self.discovery = Discovery::Idle;
        self.form_window = None;
        self.form = Some(EndpointForm {
            editing: index,
            name: field(draft.name.clone(), "name", false),
            base_url: field(draft.base_url.clone(), "https://…/v1", false),
            model: field(draft.model.clone(), "model", false),
            wire: field(wire, "openai | anthropic | replay", false),
            api_key_env: field(api_key_env, "env var, e.g. PPQ_API_KEY", false),
            // A key on screen is a key over the user's shoulder: the
            // input masks, like a password field.
            api_key: field(api_key, "literal key, prefer the env var", true),
            context_window: field(
                draft
                    .context_window
                    .map(|window| window.to_string())
                    .unwrap_or_default(),
                "context window, tokens",
                false,
            ),
            reasoning_effort: field(
                draft.reasoning_effort.clone().unwrap_or_default(),
                "low | medium | high | xhigh | max, blank: the model's default",
                false,
            ),
            output_image: marks_image(draft.output.as_deref()),
            fallback: draft.fallback.unwrap_or(true),
        });
        cx.notify();
    }

    pub fn set_memory_store(&mut self, store: Option<std::sync::Arc<gertie_core::MemoryStore>>) {
        self.memory_store = store;
    }

    /// Reads promotion progress off the UI thread (#185); cleared when
    /// memory is off or no store is attached.
    fn refresh_memory_promotion_if_missing(&mut self, cx: &mut Context<Self>) {
        if self.memory_promotion_lines.is_none() && !self.memory_promotion_loading {
            self.refresh_memory_promotion(cx);
        }
    }

    fn refresh_memory_promotion(&mut self, cx: &mut Context<Self>) {
        if !self.memory_enabled {
            self.memory_promotion_lines = None;
            return;
        }
        let Some(store) = self.memory_store.clone() else {
            self.memory_promotion_lines = None;
            return;
        };
        self.memory_promotion_loading = true;
        cx.spawn(async move |this, cx| {
            let computed = cx
                .background_executor()
                .spawn(async move {
                    let (reviewed, approved, applied, bad) = store.promotion_inputs().ok()?;
                    let mut lines = gertie_core::memory_turn::promotion_progress(
                        reviewed, approved, applied, bad,
                    );
                    if let Some(case) =
                        gertie_core::memory_turn::promotion_case(reviewed, approved, applied, bad)
                    {
                        lines.push(format!("{case}. Turning it on is still your choice here."));
                    }
                    Some(lines)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.memory_promotion_lines = computed;
                this.memory_promotion_loading = false;
                cx.notify();
            });
        })
        .detach();
    }

    /// "Find local models" (#68): the usual ports on 127.0.0.1, off the
    /// UI thread, no key sent. Only ever on this click.
    fn find_local_models(&mut self, cx: &mut Context<Self>) {
        self.discovery = Discovery::Busy("Looking on 127.0.0.1…");
        cx.notify();
        cx.spawn(async move |this, cx| {
            let found = cx
                .background_executor()
                .spawn(async move { gertie_providers::discover::scan() })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.discovery = Discovery::Servers(found);
                cx.notify();
            });
        })
        .detach();
    }

    /// The form's endpoint as typed, key resolved the usual way, for
    /// asking its own server.
    fn form_endpoint(&self, cx: &App) -> Option<gertie_providers::Endpoint> {
        let form = self.form.as_ref()?;
        let read = |entity: &Entity<InputState>| entity.read(cx).value().trim().to_string();
        let option_field = |raw: String| (!raw.is_empty()).then_some(raw);
        let base_url = read(&form.base_url);
        (!base_url.is_empty()).then(|| {
            EndpointConfig {
                stall_timeout_secs: None,
                fallback: None,
                name: read(&form.name),
                base_url,
                model: read(&form.model),
                wire: option_field(read(&form.wire)),
                api_key: option_field(read(&form.api_key)),
                api_key_env: option_field(read(&form.api_key_env)),
                context_window: None,
                reasoning_effort: None,
                memory_writes: None,
                tool_guidance: None,
                vision: None,
                workspace_state: None,
                output: None,
            }
            .resolve()
        })
    }

    /// "List models": the base url's own list, asked with its key, to
    /// that host only.
    fn list_form_models(&mut self, cx: &mut Context<Self>) {
        let Some(endpoint) = self.form_endpoint(cx) else {
            self.discovery = Discovery::Failed("Enter the server's base url first.".into());
            cx.notify();
            return;
        };
        self.discovery = Discovery::Busy("Asking the server for its models…");
        cx.notify();
        cx.spawn(async move |this, cx| {
            let base_url = endpoint.base_url.clone();
            let listed = cx
                .background_executor()
                .spawn(async move {
                    gertie_providers::discover::list_models(
                        &endpoint.base_url,
                        endpoint.api_key.as_deref(),
                    )
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.discovery = match listed {
                    Ok(models) => Discovery::Models(base_url, models),
                    Err(error) => Discovery::Failed(error),
                };
                cx.notify();
            });
        })
        .detach();
    }

    /// Fills the form from a found model. Saves nothing: the form's
    /// Save does.
    fn pick_model(
        &mut self,
        base_url: String,
        model: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(form) = &self.form else { return };
        form.base_url.update(cx, |state, cx| {
            state.set_value(base_url.clone(), window, cx)
        });
        form.model
            .update(cx, |state, cx| state.set_value(model.clone(), window, cx));
        if form.name.read(cx).value().trim().is_empty() {
            let name: String = model
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() {
                        c.to_ascii_lowercase()
                    } else {
                        '-'
                    }
                })
                .collect::<String>()
                .split('-')
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>()
                .join("-");
            form.name.update(cx, |state, cx| {
                state.set_value(format!("local-{name}"), window, cx)
            });
        }
        if form.wire.read(cx).value().trim().is_empty() {
            form.wire.update(cx, |state, cx| {
                state.set_value("openai".to_string(), window, cx)
            });
        }
        self.check_form_window(cx);
    }

    /// Asks the form's server what window it loaded the model with.
    fn check_form_window(&mut self, cx: &mut Context<Self>) {
        let Some(endpoint) = self
            .form_endpoint(cx)
            .filter(|endpoint| !endpoint.model.is_empty())
        else {
            return;
        };
        self.form_window = None;
        cx.spawn(async move |this, cx| {
            let (base_url, model) = (endpoint.base_url.clone(), endpoint.model.clone());
            let window = cx
                .background_executor()
                .spawn(async move {
                    gertie_providers::discover::detect_and_remember(
                        &endpoint.base_url,
                        &endpoint.model,
                        endpoint.api_key.as_deref(),
                    )
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.form_window = Some((base_url, model, window));
                cx.notify();
            });
        })
        .detach();
    }

    /// Reads the form fields back into the pending list.
    fn commit_form(
        &mut self,
        _event: &gpui_kit::ClickEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(form) = &self.form else { return };
        let read = |entity: &Entity<InputState>| entity.read(cx).value().trim().to_string();
        let name = read(&form.name);
        let base_url = read(&form.base_url);
        let model = read(&form.model);
        if name.is_empty() || base_url.is_empty() || model.is_empty() {
            self.status = Some((
                "endpoint needs a name, a base URL, and a model".into(),
                true,
            ));
            cx.notify();
            return;
        }
        let context_window_field = read(&form.context_window);
        let context_window = if context_window_field.is_empty() {
            None
        } else {
            match context_window_field.parse::<u64>() {
                Ok(window) => Some(window),
                Err(_) => {
                    self.status = Some(("context window must be a number of tokens".into(), true));
                    cx.notify();
                    return;
                }
            }
        };
        let effort_field = read(&form.reasoning_effort).to_lowercase();
        let reasoning_effort = if effort_field.is_empty() {
            None
        } else if gertie_providers::Effort::parse(&effort_field).is_some() {
            Some(effort_field)
        } else {
            self.status = Some((
                "reasoning effort must be low, medium, high, xhigh or max".into(),
                true,
            ));
            cx.notify();
            return;
        };
        let option_field = |raw: String| (!raw.is_empty()).then_some(raw);
        let editing = form.editing.and_then(|index| self.endpoints.get(index));
        let draft = EndpointDraft {
            stall_timeout_secs: editing.and_then(|endpoint| endpoint.stall_timeout_secs),
            reasoning_effort,
            name,
            base_url,
            model,
            wire: option_field(read(&form.wire)),
            api_key: option_field(read(&form.api_key)),
            api_key_env: option_field(read(&form.api_key_env)),
            context_window,
            memory_writes: form
                .editing
                .and_then(|index| self.endpoints.get(index))
                .and_then(|endpoint| endpoint.memory_writes),
            tool_guidance: form
                .editing
                .and_then(|index| self.endpoints.get(index))
                .and_then(|endpoint| endpoint.tool_guidance.clone()),
            vision: form
                .editing
                .and_then(|index| self.endpoints.get(index))
                .and_then(|endpoint| endpoint.vision),
            workspace_state: form
                .editing
                .and_then(|index| self.endpoints.get(index))
                .and_then(|endpoint| endpoint.workspace_state),
            output: form.output_image.then(|| "image".to_string()),
            // On is the default, so only off is written.
            fallback: (!form.fallback).then_some(false),
        };
        match form.editing {
            Some(index) => {
                let was = std::mem::replace(&mut self.endpoints[index], draft).name;
                let now = self.endpoints[index].name.clone();
                if was != now {
                    self.endpoint_gone(&was, Some(now));
                }
            }
            None => {
                if self.default_endpoint.is_none() {
                    self.default_endpoint = Some(draft.name.clone());
                }
                self.endpoints.push(draft);
            }
        }
        self.form = None;
        self.autosave(cx);
    }

    /// Adds an endpoint and makes it the default (the first run's own
    /// setup), through the same save as the form. An error leaves the
    /// list as it was.
    pub fn add_endpoint(
        &mut self,
        endpoint: &EndpointConfig,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let before = (self.endpoints.clone(), self.default_endpoint.clone());
        self.endpoints.retain(|draft| draft.name != endpoint.name);
        self.endpoints.push(EndpointDraft::from_config(endpoint));
        self.default_endpoint = Some(endpoint.name.clone());
        self.status = None;
        self.autosave(cx);
        match self.status.take_if(|(_, is_error)| *is_error) {
            Some((error, _)) => {
                (self.endpoints, self.default_endpoint) = before;
                Err(error)
            }
            None => Ok(()),
        }
    }

    /// The critique's model is named by its endpoint: a rename takes
    /// the choice along, a removal gives it back to the chat's.
    fn endpoint_gone(&mut self, was: &str, now: Option<String>) {
        if self.design.critic.as_deref() == Some(was) {
            self.design_edits.critic = Some(now);
        }
    }

    fn remove_endpoint(&mut self, index: usize, cx: &mut Context<Self>) {
        let removed = self.endpoints.remove(index);
        self.endpoint_gone(&removed.name, None);
        if self.default_endpoint.as_deref() == Some(removed.name.as_str()) {
            self.default_endpoint = self.endpoints.first().map(|e| e.name.clone());
        }
        // The form edits by index; keep it pointing at the same draft.
        if let Some(form) = &mut self.form
            && let Some(editing) = form.editing
        {
            match editing.checked_sub(1) {
                Some(_) if editing > index => form.editing = Some(editing - 1),
                _ if editing == index => self.form = None,
                _ => {}
            }
        }
        self.autosave(cx);
    }

    /// Opens the agent form for `index` (None = add), pre-filled from
    /// the draft.
    fn open_agent_form(
        &mut self,
        index: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let draft = index.map(|i| self.agents[i].clone()).unwrap_or(AgentDraft {
            name: String::new(),
            description: String::new(),
            invocation: Invocation::Model,
            endpoint: None,
            model: None,
            prompt: None,
            tools: None,
        });
        let mut field = |value: Option<String>, placeholder: &'static str| {
            let state = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
            if let Some(value) = value
                && !value.is_empty()
            {
                state.update(cx, |state, cx| state.set_value(value, window, cx));
            }
            state
        };
        let joined = |tools: Option<Vec<String>>| tools.map(|tools| tools.join(", "));
        self.agent_form = Some(AgentForm {
            editing: index,
            name: field(Some(draft.name.clone()), "name, e.g. council-anthropic"),
            description: field(
                Some(draft.description.clone()),
                "when the leader should use it",
            ),
            endpoint: field(
                draft.endpoint.clone(),
                "endpoint name, blank = the leader's",
            ),
            model: field(draft.model.clone(), "model override, blank = endpoint's"),
            tools: field(
                joined(draft.tools),
                "allowlist, comma-separated, blank = all",
            ),
            prompt: field(draft.prompt.clone(), "system prompt, blank = default"),
        });
        cx.notify();
    }

    /// Reads the agent form back into the pending list.
    fn commit_agent_form(
        &mut self,
        _event: &gpui_kit::ClickEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(form) = &self.agent_form else { return };
        let read = |entity: &Entity<InputState>| entity.read(cx).value().trim().to_string();
        let name = read(&form.name);
        let description = read(&form.description);
        if name.is_empty() || description.is_empty() {
            self.status = Some(("an agent needs a name and a description".into(), true));
            cx.notify();
            return;
        }
        if name.contains(char::is_whitespace) {
            self.status = Some((
                "agent name must be one word, letters, digits, dashes".into(),
                true,
            ));
            cx.notify();
            return;
        }
        let option_field = |raw: String| (!raw.is_empty()).then_some(raw);
        let tools_field = |raw: String| {
            let tools: Vec<String> = raw
                .split(',')
                .map(|tool| tool.trim().to_string())
                .filter(|tool| !tool.is_empty())
                .collect();
            (!tools.is_empty()).then_some(tools)
        };
        let draft = AgentDraft {
            name,
            description,
            invocation: form
                .editing
                .map(|index| self.agents[index].invocation.clone())
                .unwrap_or(Invocation::Model),
            endpoint: option_field(read(&form.endpoint)),
            model: option_field(read(&form.model)),
            prompt: option_field(read(&form.prompt)),
            tools: tools_field(read(&form.tools)),
        };
        match form.editing {
            Some(index) => self.agents[index] = draft,
            None => self.agents.push(draft),
        }
        self.agent_form = None;
        self.autosave(cx);
    }

    /// Opens the MCP form for `index` (None = add), pre-filled from the
    /// draft (#166).
    fn open_mcp_form(&mut self, index: Option<usize>, window: &mut Window, cx: &mut Context<Self>) {
        let draft = index.and_then(|index| self.mcp_servers.get(index)).cloned();
        let mut field = |value: Option<String>, placeholder: &'static str| {
            let state = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
            if let Some(value) = value
                && !value.is_empty()
            {
                state.update(cx, |state, cx| state.set_value(value, window, cx));
            }
            state
        };
        let command = draft
            .as_ref()
            .and_then(|draft| draft.command.as_ref().map(|c| join_command(c, &draft.args)));
        self.mcp_form = Some(McpForm {
            editing: index,
            name: field(draft.as_ref().map(|d| d.name.clone()), "name"),
            url: field(
                draft.as_ref().and_then(|d| d.url.clone()),
                "url (https://…/mcp)",
            ),
            command: field(command, "or command, e.g. python3 -I /path/server.py"),
            env: field(
                draft.as_ref().map(|d| join_env(&d.env)),
                "KEY=value KEY2=\"with spaces\"",
            ),
            timeout: field(
                draft
                    .as_ref()
                    .and_then(|d| d.timeout_secs)
                    .map(|secs| secs.to_string()),
                "120",
            ),
        });
        cx.notify();
    }

    /// Reads the MCP form back into the pending list.
    fn commit_mcp_form(
        &mut self,
        _event: &gpui_kit::ClickEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(form) = &self.mcp_form else { return };
        let read = |entity: &Entity<InputState>| entity.read(cx).value().trim().to_string();
        let name = read(&form.name);
        let url = read(&form.url);
        let parsed = split_command(&read(&form.command)).and_then(|command| {
            Ok((
                command,
                parse_env(&read(&form.env))?,
                parse_timeout(&read(&form.timeout))?,
            ))
        });
        let (command, env, timeout_secs) = match parsed {
            Ok(parsed) => parsed,
            Err(error) => {
                self.status = Some((format!("mcp server: {error}"), true));
                cx.notify();
                return;
            }
        };
        if name.is_empty() || (url.is_empty() && command.is_none()) {
            self.status = Some(("mcp server needs a name and a url or command".into(), true));
            cx.notify();
            return;
        }
        let (command, args) = match command {
            Some((program, args)) => (Some(program), args),
            None => (None, Vec::new()),
        };
        let draft = McpDraft {
            name,
            url: (!url.is_empty()).then_some(url),
            command,
            args,
            env,
            timeout_secs,
        };
        match form.editing {
            Some(index) => self.mcp_servers[index] = draft,
            None => self.mcp_servers.push(draft),
        }
        self.mcp_form = None;
        self.autosave(cx);
    }

    fn remove_mcp(&mut self, index: usize, cx: &mut Context<Self>) {
        self.mcp_servers.remove(index);
        // The form edits by index; keep it pointing at the same draft.
        if let Some(form) = &mut self.mcp_form
            && let Some(editing) = form.editing
        {
            if editing > index {
                form.editing = Some(editing - 1);
            } else if editing == index {
                self.mcp_form = None;
            }
        }
        self.autosave(cx);
    }

    fn remove_agent(&mut self, index: usize, cx: &mut Context<Self>) {
        self.agents.remove(index);
        // The form edits by index; keep it pointing at the same draft.
        if let Some(form) = &mut self.agent_form
            && let Some(editing) = form.editing
        {
            match editing.checked_sub(1) {
                Some(_) if editing > index => form.editing = Some(editing - 1),
                _ if editing == index => self.agent_form = None,
                _ => {}
            }
        }
        self.autosave(cx);
    }

    /// Theme switch: applies immediately and persists, UI state, kept
    /// out of the user's config.toml.
    fn set_theme(&mut self, mode: ThemeMode, cx: &mut Context<Self>) {
        gpui_kit::component::Theme::change(mode, None, cx);
        crate::settings::store_theme(mode);
        cx.notify();
    }

    /// A committed change: write it now and repaint. Settings save as
    /// they are made (no Save button): switches on click, endpoint,
    /// server and agent forms on their own Save or Add, removals at
    /// once, budgets on Enter or leaving the field.
    fn autosave(&mut self, cx: &mut Context<Self>) {
        self.save(cx);
        cx.notify();
    }

    /// Writes the panel's state through toml_edit and emits Saved so
    /// the workspace reloads the bootstrap live.
    fn save(&mut self, cx: &mut Context<Self>) {
        // The budgets: parsed from the drafts. An empty field is 0,
        // which takes the key out of the file.
        let parse_rounds = |text: &str| -> Result<Option<usize>, String> {
            let text = text.trim();
            if text.is_empty() {
                return Ok(Some(0));
            }
            text.parse::<usize>()
                .map(Some)
                .map_err(|_| format!("{text:?} is not a round count"))
        };
        // A bad number shows the error and saves nothing (the parse
        // runs again below for the value itself; both sides see the
        // same drafts).
        // The inputs are the source of truth while they exist: a
        // click can land before the redraw that syncs the drafts.
        let max_text = self
            .max_tool_rounds_input
            .as_ref()
            .map(|entity| entity.read(cx).value().trim().to_string())
            .unwrap_or_else(|| self.max_tool_rounds_draft.clone());
        let grace_text = self
            .grace_rounds_input
            .as_ref()
            .map(|entity| entity.read(cx).value().trim().to_string())
            .unwrap_or_else(|| self.grace_rounds_draft.clone());
        let max_parsed = parse_rounds(&max_text);
        let grace_parsed = parse_rounds(&grace_text);
        let tokens_text = self
            .max_tokens_input
            .as_ref()
            .map(|entity| entity.read(cx).value().trim().to_string())
            .unwrap_or_else(|| self.max_tokens_draft.clone());
        let tokens_parsed = token_count(&tokens_text);
        let bad = [
            max_parsed.as_ref().err(),
            grace_parsed.as_ref().err(),
            tokens_parsed.as_ref().err(),
        ];
        if let Some(error) = bad.into_iter().flatten().next() {
            self.status = Some((error.clone(), true));
            cx.notify();
            return;
        }
        let Some(path) = self.summary.config_path.clone() else {
            self.status = Some((
                "no config file location, create ~/.config/gertie/config.toml".into(),
                true,
            ));
            cx.notify();
            return;
        };
        let edits = ConfigEdits {
            endpoints: self.endpoints.iter().map(|d| d.to_config()).collect(),
            default_endpoint: self.default_endpoint.clone(),
            sandbox_bash: self.sandbox,
            memory_enabled: self.memory_enabled,
            memory_dream_days: self.memory_dream_days,
            mcp_servers: self.mcp_servers.iter().map(McpDraft::to_config).collect(),
            agents: self.agents.iter().map(|d| d.to_config()).collect(),
            max_tool_rounds: max_parsed.unwrap_or(None),
            grace_rounds: grace_parsed.unwrap_or(None),
            max_turn_tokens: tokens_parsed.ok(),
            // The chat section's choices: always owned by the panel, so
            // they write through every save (the mode as Some(choice),
            // settle as Some(days-or-off), check and map per their
            // switches). Unparseable budget fields above already
            // aborted the save.
            default_mode: Some(Some(self.default_mode)),
            auto_settle_days: Some(self.auto_settle_days),
            verify_enabled: Some(self.verify_enabled),
            verify_command: Some(if self.verify_command_draft.trim().is_empty() {
                None
            } else {
                Some(self.verify_command_draft.trim().to_string())
            }),
            repo_map_enabled: Some(self.repo_map_enabled),
            repo_map_budget: Some(self.repo_map_budget_draft.trim().parse::<usize>().ok()),
            memory_index_budget: Some(self.memory_index_budget_draft.trim().parse::<usize>().ok()),
            memory_auto_apply: self
                .memory_auto_apply_touched
                .then(|| self.memory_auto_apply.as_str().to_string()),
            // The search section's choice: the backend always writes
            // ("none" removes the table), the transport fields only
            // when their backend is active.
            search_backend: self.search_backend.clone(),
            search_base_url: (!self.search_base_url_draft.trim().is_empty())
                .then(|| self.search_base_url_draft.trim().to_string()),
            search_api_key_env: (!self.search_key_env_draft.trim().is_empty())
                .then(|| self.search_key_env_draft.trim().to_string()),
            design: self.design_changes(),
            worktree: self.worktree_changes(cx),
            // Remote's own page writes `[remote]` on its own controls
            // (`RemoteEdits::save`); another page's Save leaves it alone.
            remote: crate::config::RemoteEdits::default(),
        };
        match edits.save(&path) {
            Ok(()) => {
                self.memory_auto_apply_touched = false;
                self.refresh_memory_promotion(cx);
                self.status = Some((
                    "Saved. Applies now, a running turn from its next step.".into(),
                    false,
                ));
                cx.emit(SettingsEvent::Saved);
            }
            Err(error) => self.status = Some((error, true)),
        }
        cx.notify();
    }
}

/// A filled star: the default endpoint's mark.
fn star(color: gpui_kit::Hsla) -> impl IntoElement {
    gpui_kit::canvas(
        |_, _, _| {},
        move |bounds, _, window, _| {
            let (cx, cy) = (
                bounds.origin.x + bounds.size.width * 0.5,
                bounds.origin.y + bounds.size.height * 0.54,
            );
            let outer = bounds.size.width * 0.5;
            let mut path = gpui_kit::PathBuilder::fill();
            let points: Vec<_> = (0..10)
                .map(|at| {
                    let angle = std::f32::consts::PI * (at as f32 / 5. - 0.5);
                    let reach = if at % 2 == 0 { outer } else { outer * 0.42 };
                    gpui_kit::point(cx + reach * angle.cos(), cy + reach * angle.sin())
                })
                .collect();
            path.add_polygon(&points, true);
            if let Ok(path) = path.build() {
                window.paint_path(path, color);
            }
        },
    )
    .size(px(13.))
}

/// "200k" for a context window, or the whole number when it is not a
/// round count of thousands.
fn window_words(tokens: u64) -> String {
    if tokens >= 1_000 && tokens.is_multiple_of(1_000) {
        format!("{}k", tokens / 1_000)
    } else {
        grouped(tokens)
    }
}

/// The frame the endpoint, server and agent rows share.
fn listed_row(id: String, cx: &App) -> gpui_kit::Stateful<gpui_kit::Div> {
    let pal = crate::ink::palette(cx);
    h_flex()
        .id(SharedString::from(id))
        .w_full()
        .px(px(12.))
        .py(px(10.))
        .gap_3()
        .items_center()
        .rounded(px(9.))
        .border_1()
        .border_color(pal.line)
        .cursor_pointer()
        .hover(|row| row.border_color(pal.square_line))
}

/// A listed row's words: its name over where it points.
fn who(name: String, detail: String, cx: &App) -> gpui_kit::Div {
    let pal = crate::ink::palette(cx);
    v_flex()
        .flex_1()
        .min_w_0()
        .gap_0p5()
        .child(
            div()
                .truncate()
                .text_size(px(12.5))
                .text_color(pal.text)
                .child(name),
        )
        .when(!detail.is_empty(), |column| {
            column.child(
                div()
                    .truncate()
                    .font_family(crate::ink::MONO)
                    .text_size(px(11.))
                    .text_color(pal.faint)
                    .child(detail),
            )
        })
}

fn trash_button(id: String) -> Button {
    Button::new(SharedString::from(id))
        .icon(IconName::Trash)
        .xsmall()
        .ghost()
        .tooltip("Remove")
}

/// One endpoint: the default's star, its name over where it points,
/// whether its key is there, and its window.
fn endpoint_row(
    index: usize,
    draft: &EndpointDraft,
    key_resolved: Option<bool>,
    is_default: bool,
    cx: &Context<SettingsPanelView>,
) -> impl IntoElement {
    let pal = crate::ink::palette(cx);
    let (key_note, key_color) = match key_resolved {
        Some(true) => ("key ✓", pal.pass),
        Some(false) => ("no key", pal.text_muted),
        None => ("unsaved", pal.text_muted),
    };
    // A window that is only the server's claim says so: compaction
    // does not run on it.
    let ctx_note = match gertie_providers::WindowSource::of(&draft.to_config().resolve()) {
        gertie_providers::WindowSource::Set(window) => {
            Some(format!("ctx {}", window_words(window)))
        }
        gertie_providers::WindowSource::Detected(window) => {
            Some(format!("ctx {} detected", window_words(window)))
        }
        gertie_providers::WindowSource::Advertised(window) => {
            Some(format!("max {} (not used)", window_words(window)))
        }
        gertie_providers::WindowSource::Unknown => None,
    };
    let chip = |text: String, color: gpui_kit::Hsla| {
        div()
            .flex_shrink_0()
            .font_family(crate::ink::MONO)
            .text_size(px(10.5))
            .text_color(color)
            .child(text)
    };
    listed_row(format!("endpoint-{index}"), cx)
        .on_click(cx.listener(move |this, _, window, cx| {
            this.open_form(Some(index), window, cx);
        }))
        .child(
            div()
                .id(SharedString::from(format!("default-{index}")))
                .test_support()
                .flex_shrink_0()
                .child(star(if is_default { pal.wait } else { pal.control }))
                .tooltip(move |window, cx| {
                    Tooltip::new(if is_default {
                        "Default endpoint"
                    } else {
                        "Make this the default endpoint"
                    })
                    .build(window, cx)
                })
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.default_endpoint = Some(this.endpoints[index].name.clone());
                    this.autosave(cx);
                })),
        )
        .child(who(
            draft.name.clone(),
            format!("{} · {}", draft.base_url, draft.model),
            cx,
        ))
        .child(chip(key_note.to_string(), key_color))
        .children(ctx_note.map(|note| chip(note, pal.text_muted)))
        .children(
            draft
                .output
                .as_deref()
                .is_some_and(|output| output.eq_ignore_ascii_case("image"))
                .then(|| chip("image · generate_image only".to_string(), pal.text_muted)),
        )
        .children(
            (draft.fallback == Some(false) && !marks_image(draft.output.as_deref()))
                .then(|| chip("not a fallback".to_string(), pal.text_muted)),
        )
        .child(
            trash_button(format!("remove-endpoint-{index}")).on_click(cx.listener(
                move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.remove_endpoint(index, cx);
                },
            )),
        )
}

/// One MCP server: its name over its url or command.
fn mcp_row(index: usize, draft: &McpDraft, cx: &Context<SettingsPanelView>) -> impl IntoElement {
    let detail = match (&draft.url, &draft.command) {
        (Some(url), _) => url.clone(),
        (None, Some(command)) => join_command(command, &draft.args),
        (None, None) => String::new(),
    };
    listed_row(format!("mcp-{index}"), cx)
        .tooltip(|window, cx| Tooltip::new("Edit").build(window, cx))
        .on_click(cx.listener(move |this, _, window, cx| {
            this.open_mcp_form(Some(index), window, cx);
        }))
        .child(who(draft.name.clone(), detail, cx))
        .child(
            trash_button(format!("remove-mcp-{index}")).on_click(cx.listener(
                move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.remove_mcp(index, cx);
                },
            )),
        )
}

/// One agent: its name over where it runs. A seat without its endpoint
/// visible is just a name.
fn agent_row(
    index: usize,
    draft: &AgentDraft,
    cx: &Context<SettingsPanelView>,
) -> impl IntoElement {
    let detail = [draft.endpoint.clone(), draft.model.clone()]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" · ");
    let tip = SharedString::from(format!("{}, click to edit", draft.description));
    listed_row(format!("agent-{index}"), cx)
        .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
        .on_click(cx.listener(move |this, _, window, cx| {
            this.open_agent_form(Some(index), window, cx);
        }))
        .child(who(draft.name.clone(), detail, cx))
        .child(
            trash_button(format!("remove-agent-{index}")).on_click(cx.listener(
                move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.remove_agent(index, cx);
                },
            )),
        )
}

/// One settings group: a titled card, the panel's unit of reading.
fn settings_card(title: impl Into<SharedString>, cx: &App) -> gpui_kit::Div {
    let pal = crate::ink::palette(cx);
    v_flex()
        .w_full()
        .flex_shrink_0()
        .gap(px(10.))
        .p(px(12.))
        .rounded(px(10.))
        .border_1()
        .border_color(pal.line)
        .bg(pal.text.opacity(0.02))
        .child(
            div()
                .text_size(px(12.))
                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                .text_color(pal.text)
                .child(title.into()),
        )
}

/// A quiet sentence under a setting.
fn section_note(text: impl Into<SharedString>, cx: &App) -> gpui_kit::Div {
    div()
        .text_size(px(11.))
        .line_height(gpui_kit::relative(1.3))
        .text_color(crate::ink::palette(cx).text_muted)
        .child(text.into())
}

/// One setting: its name over what it does, its control at the right.
fn setting_row(
    title: impl Into<SharedString>,
    note: Option<String>,
    control: impl IntoElement,
    cx: &App,
) -> gpui_kit::Div {
    h_flex()
        .w_full()
        .gap_3()
        .py(px(5.))
        .items_center()
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .gap_0p5()
                .child(
                    div()
                        .text_size(px(12.5))
                        .line_height(gpui_kit::relative(1.25))
                        .text_color(crate::ink::palette(cx).text)
                        .child(title.into()),
                )
                .children(note.map(|note| section_note(note, cx))),
        )
        .child(control)
}

/// Rows of one card, a hairline between them.
fn lined(rows: Vec<AnyElement>, cx: &App) -> gpui_kit::Div {
    let line = crate::ink::palette(cx).rail_line();
    let mut column = v_flex().w_full();
    for (at, row) in rows.into_iter().enumerate() {
        column = column.child(
            div()
                .w_full()
                .when(at > 0, |slot| slot.border_t_1().border_color(line))
                .child(row),
        );
    }
    column
}

/// A token count as people write it: 2000000, 2,000,000, 500k, 1.5M.
/// Empty is 0, no limit.
fn token_count(text: &str) -> Result<u64, String> {
    let plain = text.trim().replace([',', '_', ' '], "").to_lowercase();
    if plain.is_empty() {
        return Ok(0);
    }
    let (number, unit) = match plain.strip_suffix(['k', 'm']) {
        Some(number) if plain.ends_with('k') => (number, 1e3),
        Some(number) => (number, 1e6),
        None => (plain.as_str(), 1.),
    };
    number
        .parse::<f64>()
        .ok()
        .map(|number| number * unit)
        .filter(|count| (0. ..1e15).contains(count))
        .map(|count| count.round() as u64)
        .ok_or_else(|| format!("{text:?} is not a token count, try 2M or 500k"))
}

/// Whether an endpoint's `output` marks it an image model. Matches
/// `EndpointConfig::is_image_output`: "image", any case, and nothing
/// else.
fn marks_image(output: Option<&str>) -> bool {
    output.is_some_and(|output| output.eq_ignore_ascii_case("image"))
}

/// A field for something typed exactly: a path, a name, a number.
pub(crate) fn well(input: &Entity<InputState>, cx: &App) -> gpui_kit::Div {
    let pal = crate::ink::palette(cx);
    h_flex()
        .w_full()
        .h(px(30.))
        .px(px(3.))
        .rounded(px(8.))
        .border_1()
        .border_color(pal.line)
        .bg(pal.well)
        .child(
            Input::new(input)
                .xsmall()
                .appearance(false)
                .w_full()
                .font_family(crate::ink::MONO)
                .text_size(px(12.)),
        )
}

/// A form's line: what the field is at the left, the field at the right.
fn field_row(label: &'static str, input: &Entity<InputState>, cx: &App) -> AnyElement {
    h_flex()
        .w_full()
        .gap_3()
        .py(px(6.))
        .items_center()
        .child(div().flex_1().min_w_0().child(section_note(label, cx)))
        .child(div().flex_1().min_w_0().child(well(input, cx).w_full()))
        .into_any_element()
}

/// A switch in the palette's blue.
fn blue_switch(id: &'static str, on: bool, cx: &App) -> Switch {
    Switch::new(id)
        .checked(on)
        .color(crate::ink::palette(cx).switch_on)
}

/// Where a value comes from, when it is not the built-in default.
fn origin_words(origin: crate::config::Origin) -> Option<String> {
    (origin != crate::config::Origin::Default).then(|| format!("Set by your {}.", origin.as_str()))
}

impl SettingsPanelView {
    /// Jumps the dialog to a section, what the shell does on open so
    /// every visit starts on Chat instead of the last visit's section.
    pub fn show_section(&mut self, section: SettingsSection, cx: &mut Context<Self>) {
        self.section = section;
        self.confirm_full_access = false;
        cx.notify();
    }
}

impl EventEmitter<SettingsEvent> for SettingsPanelView {}

impl SettingsPanelView {
    /// A switch row bound to one field of the panel, saved as it flips.
    fn switch_row(
        &self,
        id: &'static str,
        title: impl Into<SharedString>,
        note: Option<String>,
        on: bool,
        set: fn(&mut Self, bool),
        cx: &Context<Self>,
    ) -> AnyElement {
        let panel = cx.entity().downgrade();
        setting_row(
            title,
            note,
            blue_switch(id, on, cx).on_click(move |checked, _, cx| {
                if let Some(panel) = panel.upgrade() {
                    panel.update(cx, |panel, cx| {
                        set(panel, *checked);
                        panel.autosave(cx);
                    });
                }
            }),
            cx,
        )
        .into_any_element()
    }

    /// A switch row inside the endpoint form: form-local state, written
    /// by the form's own Save, never saved on flip.
    fn form_switch_row(
        &self,
        id: &'static str,
        title: impl Into<SharedString>,
        note: Option<String>,
        on: bool,
        set: fn(&mut EndpointForm, bool),
        cx: &Context<Self>,
    ) -> AnyElement {
        let panel = cx.entity().downgrade();
        setting_row(
            title,
            note,
            blue_switch(id, on, cx).on_click(move |checked, _, cx| {
                if let Some(panel) = panel.upgrade() {
                    panel.update(cx, |panel, cx| {
                        if let Some(form) = panel.form.as_mut() {
                            set(form, *checked);
                        }
                        cx.notify();
                    });
                }
            }),
            cx,
        )
        .into_any_element()
    }

    fn render_chat_section(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let pal = crate::ink::palette(cx);
        // Theme: UI state (ui.json), not config.toml.
        const THEMES: [ThemeMode; 2] = [ThemeMode::Dark, ThemeMode::Light];
        let current = gpui_kit::component::Theme::global(cx).mode;
        let theme_row = setting_row(
            "Theme",
            None,
            crate::ink::segments(
                THEMES.map(|mode| {
                    (
                        SharedString::from(format!("theme-{}", mode.name())),
                        match mode {
                            ThemeMode::Dark => "Dark",
                            ThemeMode::Light => "Light",
                        },
                        current == mode,
                    )
                }),
                |this: &mut Self, at, cx| this.set_theme(THEMES[at], cx),
                cx,
            ),
            cx,
        )
        .into_any_element();
        let motion_row = setting_row(
            "Motion",
            Some("Pulses and settling animations".into()),
            blue_switch("motion-switch", !cx.reduce_motion(), cx)
                .tooltip("The breathing ring, the blinking running mark, the pulsing ring head. Off keeps them still.")
                .on_click(|checked, window, cx| {
                    cx.set_reduce_motion(!*checked);
                    crate::settings::store_motion(*checked);
                    window.refresh();
                    cx.refresh_windows();
                }),
            cx,
        )
        .into_any_element();

        // Desktop notifications (#57): UI state too, read by every
        // window through the process-wide choice.
        const NOTIFY: [crate::notices::NotifyChoice; 3] = [
            crate::notices::NotifyChoice::All,
            crate::notices::NotifyChoice::Waiting,
            crate::notices::NotifyChoice::Off,
        ];
        let notify = crate::notices::choice();
        let notify_row = setting_row(
            "Notifications",
            Some("While Gertie isn't focused: a chat waiting on you, or a turn over 30 seconds ending".into()),
            crate::ink::segments(
                NOTIFY.map(|choice| {
                    (
                        SharedString::from(format!("notify-{}", choice.as_str())),
                        match choice {
                            crate::notices::NotifyChoice::All => "All",
                            crate::notices::NotifyChoice::Waiting => "Waiting",
                            crate::notices::NotifyChoice::Off => "Off",
                        },
                        notify == choice,
                    )
                }),
                |_: &mut Self, at, cx| {
                    crate::notices::set_choice(NOTIFY[at]);
                    crate::settings::store_notify(NOTIFY[at]);
                    cx.notify();
                },
                cx,
            ),
            cx,
        )
        .into_any_element();

        // New sessions' permission mode: the composer's chip overrides
        // per session; this seeds it.
        let modes = [
            (
                gertie_core::PermissionMode::Supervised,
                "Supervised",
                "Every edit and command asks first.",
            ),
            (
                gertie_core::PermissionMode::AcceptEdits,
                "Accept edits",
                "Edits run unasked; commands still ask.",
            ),
            (
                gertie_core::PermissionMode::Auto,
                "Auto (sandboxed)",
                if self.sandbox {
                    "Edits and commands run, filesystem isolated."
                } else {
                    "The sandbox is off, so commands still ask."
                },
            ),
            (
                gertie_core::PermissionMode::FullAccess,
                "Full access",
                "Nothing asks. Reachable here, and confirmed.",
            ),
        ];
        let mode_rows =
            modes
                .map(|(mode, label, meaning)| {
                    let on = self.default_mode == mode;
                    let full = mode == gertie_core::PermissionMode::FullAccess;
                    let confirming = full && self.confirm_full_access;
                    h_flex()
                        .id(SharedString::from(format!(
                            "mode-{mode}",
                            mode = mode.as_str()
                        )))
                        .test_support()
                        .w_full()
                        .py(px(5.))
                        .gap_3()
                        .items_center()
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            // Full access is the one choice that asks again.
                            if full && this.default_mode != mode {
                                this.confirm_full_access = true;
                                cx.notify();
                                return;
                            }
                            this.confirm_full_access = false;
                            this.default_mode = mode;
                            this.autosave(cx);
                        }))
                        .child(div().flex_shrink_0().size(px(15.)).rounded_full().map(
                            |dot| match (on, full) {
                                (true, true) => dot.border(px(5.)).border_color(pal.danger),
                                (true, false) => dot.border(px(5.)).border_color(pal.live),
                                (false, _) => dot.border_1().border_color(pal.control),
                            },
                        ))
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .gap_0p5()
                                .child(
                                    div()
                                        .text_size(px(12.5))
                                        .line_height(gpui_kit::relative(1.25))
                                        .text_color(pal.text)
                                        .child(label),
                                )
                                .child(if confirming {
                                    section_note(
                                    "New chats would edit files and run commands without asking.",
                                    cx,
                                )
                                .text_color(pal.danger)
                                } else {
                                    section_note(meaning, cx)
                                }),
                        )
                        .when(confirming, |row| {
                            row.child(
                                crate::ink::quiet_button(Button::new("confirm-full-no"), false, cx)
                                    .label("Cancel")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.confirm_full_access = false;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                crate::ink::quiet_button(Button::new("confirm-full-yes"), true, cx)
                                    .label("Use full access")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.confirm_full_access = false;
                                        this.default_mode = gertie_core::PermissionMode::FullAccess;
                                        this.autosave(cx);
                                    })),
                            )
                        })
                        .into_any_element()
                })
                .into_iter()
                .collect();

        let check_row = self.switch_row(
            "verify-switch",
            "Run the check",
            Some("Gertie runs the project's check and reports it.".into()),
            self.verify_enabled,
            |panel, on| panel.verify_enabled = on,
            cx,
        );
        let check_field = self.text_field(
            "verify-command",
            "found in the project, or e.g. scripts/build.sh test",
            window,
            cx,
        );

        const DAYS: [Option<u64>; 4] = [None, Some(7), Some(14), Some(30)];
        let settle_days = self.auto_settle_days;
        let settle = crate::ink::segments(
            [
                (DAYS[0], "Off"),
                (DAYS[1], "7 days"),
                (DAYS[2], "14 days"),
                (DAYS[3], "30 days"),
            ]
            .map(|(days, label)| {
                (
                    SharedString::from(format!("settle-{label}")),
                    label,
                    settle_days == days,
                )
            }),
            |this: &mut Self, at, cx| {
                this.auto_settle_days = DAYS[at];
                this.autosave(cx);
            },
            cx,
        );

        vec![
            settings_card("Appearance", cx)
                .child(lined(vec![theme_row, motion_row, notify_row], cx))
                .into_any_element(),
            settings_card("New sessions start in", cx)
                .child(lined(mode_rows, cx))
                .into_any_element(),
            settings_card("Check before a turn ends", cx)
                .child(check_row)
                .child(check_field)
                .into_any_element(),
            settings_card("Settle idle chats", cx)
                .child(setting_row(
                    "Settle after",
                    Some(
                        "On startup: the transcript folds, its worktree is reclaimed. Otherwise you settle a chat by hand."
                            .into(),
                    ),
                    settle,
                    cx,
                ))
                .into_any_element(),
        ]
    }

    fn render_endpoints_section(&mut self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let rows: Vec<AnyElement> = self
            .endpoints
            .iter()
            .enumerate()
            .map(|(index, draft)| {
                let is_default = self.default_endpoint.as_deref() == Some(draft.name.as_str());
                let key_resolved = self
                    .summary
                    .endpoints
                    .iter()
                    .find(|info| info.name == draft.name)
                    .map(|info| info.key_resolved);
                endpoint_row(index, draft, key_resolved, is_default, cx).into_any_element()
            })
            .collect();
        let list = settings_card("Endpoints", cx)
            .when(rows.is_empty(), |card| {
                card.child(section_note("No endpoints yet.", cx))
            })
            .children(rows)
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        crate::ink::quiet_button(Button::new("add-endpoint"), false, cx)
                            .label("Add endpoint")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.open_form(None, window, cx);
                            })),
                    )
                    .child(
                        Button::new("add-local-endpoint")
                            .label("Find local models")
                            .xsmall()
                            .ghost()
                            .text_size(px(11.5))
                            .text_color(crate::ink::palette(cx).text_muted)
                            .tooltip("Look for model servers on this computer (127.0.0.1 only, no keys sent)")
                            .on_click(cx.listener(|this, _, window, cx| {
                                if this.form.is_none() {
                                    this.open_form(None, window, cx);
                                }
                                this.find_local_models(cx);
                            })),
                    ),
            )
            .into_any_element();
        let mut content = vec![list];
        if let Some(form) = &self.form {
            let more = self.form_more;
            let mut rows = vec![
                field_row("name", &form.name, cx),
                field_row("base url", &form.base_url, cx),
                field_row("model", &form.model, cx),
                field_row("key env var", &form.api_key_env, cx),
                field_row("context window", &form.context_window, cx),
            ];
            rows.push(
                self.form_switch_row(
                    "endpoint-image-switch",
                    "image model",
                    Some(
                        "generate_image draws through this endpoint; it never answers a turn, \
                     so it stays out of chat."
                            .into(),
                    ),
                    form.output_image,
                    |form, on| form.output_image = on,
                    cx,
                ),
            );
            if !form.output_image {
                rows.push(
                    self.form_switch_row(
                        "endpoint-fallback-switch",
                        "fallback",
                        Some(
                            "Takes over on its own when the default endpoint fails before it \
                         answers. Off: used only where you choose it."
                                .into(),
                        ),
                        form.fallback,
                        |form, on| form.fallback = on,
                        cx,
                    ),
                );
            }
            if more {
                rows.push(field_row("wire", &form.wire, cx));
                rows.push(field_row(
                    "literal key (written to file)",
                    &form.api_key,
                    cx,
                ));
                rows.push(field_row("reasoning effort", &form.reasoning_effort, cx));
            }
            content.push(
                settings_card(
                    if form.editing.is_some() {
                        "Edit endpoint"
                    } else {
                        "New endpoint"
                    },
                    cx,
                )
                .id("endpoint-form")
                .test_support()
                .child(lined(rows, cx))
                .child(self.render_finder(more, cx))
                .child(self.render_window_note(form, cx))
                .child(
                    h_flex()
                        .gap_2()
                        .child(
                            Button::new("endpoint-more")
                                .label(if more { "Fewer fields" } else { "More fields" })
                                .xsmall()
                                .ghost()
                                .text_size(px(11.5))
                                .text_color(crate::ink::palette(cx).text_muted)
                                .tooltip("The wire, a literal key, reasoning effort, and what the server offers")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.form_more = !this.form_more;
                                    cx.notify();
                                })),
                        )
                        .child(div().flex_1())
                        .child(
                            crate::ink::quiet_button(Button::new("cancel-endpoint"), false, cx)
                                .label("Cancel")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.form = None;
                                    cx.notify();
                                })),
                        )
                        .child(
                            crate::ink::quiet_button(Button::new("commit-endpoint"), true, cx)
                                .label("Save endpoint")
                                .on_click(cx.listener(Self::commit_form)),
                        ),
                )
                .into_any_element(),
            );
        }
        content
    }

    fn render_memory_section(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let remember = self.switch_row(
            "memory-switch",
            "Remember across sessions",
            Some(
                [
                    Some("What a chat learned is proposed when it ends. Restart to apply.".into()),
                    origin_words(self.summary.memory_origin),
                ]
                .into_iter()
                .flatten()
                .collect::<Vec<String>>()
                .join(" "),
            ),
            self.memory_enabled,
            |panel, on| panel.memory_enabled = on,
            cx,
        );
        let dream = self.switch_row(
            "dream-switch",
            if self.memory_dream_days > 0 {
                format!("Consolidate every {} days", self.memory_dream_days)
            } else {
                "Consolidate every 7 days".to_string()
            },
            Some("Suggests merges and retirements in a quiet moment, on one card.".into()),
            self.memory_enabled && self.memory_dream_days > 0,
            |panel, on| panel.memory_dream_days = if on { 7 } else { 0 },
            cx,
        );
        let budget = self.text_field("memory-index-budget", "tokens, or the default", window, cx);
        const AUTO_TIERS: [(&str, gertie_core::memory_turn::AutoTier); 3] = [
            ("off", gertie_core::memory_turn::AutoTier::Off),
            ("links", gertie_core::memory_turn::AutoTier::Links),
            ("adds", gertie_core::memory_turn::AutoTier::Adds),
        ];
        let chosen_tier = self.memory_auto_apply;
        let auto_apply_row = setting_row(
            "Automatic memory writes",
            Some(
                "Off reviews every fact. Links applies links and skips repeats. Adds also applies new facts. Applies to the next proposal.".into(),
            ),
            crate::ink::segments(
                [
                    ("Off", chosen_tier == gertie_core::memory_turn::AutoTier::Off),
                    ("Links", chosen_tier == gertie_core::memory_turn::AutoTier::Links),
                    ("Adds", chosen_tier == gertie_core::memory_turn::AutoTier::Adds),
                ]
                .into_iter()
                .enumerate()
                .map(|(at, (label, on))| {
                    (SharedString::from(format!("memory-auto-apply-{}", AUTO_TIERS[at].0)), label, on)
                })
                .collect::<Vec<_>>(),
                |this: &mut Self, at, cx| {
                    this.memory_auto_apply = AUTO_TIERS[at].1;
                    this.memory_auto_apply_touched = true;
                    this.autosave(cx);
                    this.refresh_memory_promotion(cx);
                },
                cx,
            ),
            cx,
        );
        self.refresh_memory_promotion_if_missing(cx);
        const BACKENDS: [(&str, &str); 3] =
            [("none", "None"), ("brave", "Brave"), ("searxng", "SearXNG")];
        let chosen = self.search_backend.clone();
        let backend = setting_row(
            "Backend",
            Some("What web_search asks. Restart to apply.".into()),
            crate::ink::segments(
                BACKENDS.map(|(backend, label)| {
                    (
                        SharedString::from(format!("search-{backend}")),
                        label,
                        chosen == backend,
                    )
                }),
                |this: &mut Self, at, cx| {
                    this.search_backend = BACKENDS[at].0.to_string();
                    this.autosave(cx);
                },
                cx,
            ),
            cx,
        );
        let search_field = match chosen.as_str() {
            "searxng" => Some(self.text_field(
                "search-base-url",
                "https://searx.example (must allow format=json)",
                window,
                cx,
            )),
            "brave" => Some(self.text_field(
                "search-key-env",
                "env var holding the Brave API key (e.g. BRAVE_API_KEY)",
                window,
                cx,
            )),
            _ => None,
        };
        vec![
            settings_card("Memory", cx)
                .child(lined(
                    vec![
                        remember,
                        dream,
                        auto_apply_row.into_any_element(),
                        setting_row(
                            "Index budget",
                            Some("How much of memory every chat starts with.".into()),
                            div().w(px(220.)).child(budget),
                            cx,
                        )
                        .into_any_element(),
                    ],
                    cx,
                ))
                .children(self.memory_promotion_lines.clone().map(|lines| {
                    v_flex()
                        .gap_1()
                        .px_3()
                        .pb_2()
                        .text_size(px(12.))
                        .text_color(cx.theme().muted_foreground)
                        .children(
                            lines
                                .into_iter()
                                .map(|line| div().child(SharedString::from(line))),
                        )
                }))
                .into_any_element(),
            settings_card("Web search", cx)
                .child(backend)
                .children(search_field)
                .into_any_element(),
        ]
    }

    /// Off, this project, every project: saved as it is picked.
    fn scope_row(
        &self,
        id: &'static str,
        title: &'static str,
        note: &'static str,
        now: crate::config::Scope,
        set: fn(&mut crate::config::DesignEdits, crate::config::Scope),
        cx: &Context<Self>,
    ) -> AnyElement {
        use crate::config::Scope;
        const SCOPES: [(Scope, &str, &str); 3] = [
            (Scope::Off, "off", "Off"),
            (Scope::Here, "here", "This project"),
            (Scope::Everywhere, "everywhere", "Every project"),
        ];
        let choice = crate::ink::segments(
            SCOPES.map(|(scope, name, label)| {
                (
                    SharedString::from(format!("{id}-{name}")),
                    label,
                    scope == now,
                )
            }),
            move |this: &mut Self, at, cx| {
                set(&mut this.design_edits, SCOPES[at].0);
                this.autosave(cx);
            },
            cx,
        );
        setting_row(title, Some(note.into()), choice, cx).into_any_element()
    }

    fn render_design_section(&mut self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        use crate::config::Scope;
        let danger = crate::ink::palette(cx).danger;
        let lens = self.switch_row(
            "design-lens",
            "Design checklist",
            Some(
                "The first time a chat edits a page or component, Gertie is reminded to cover \
                 loading, empty and error states, accessibility, and your project's own styles."
                    .into(),
            ),
            self.design.lens != Some(false),
            |panel, on| panel.design_edits.lens = Some(on),
            cx,
        );
        let (critique, mockups, in_force) = match &self.project {
            Some((root, design)) => (
                self.design.critique_scope(root),
                self.mockups.scope(root),
                Some(design.clone()),
            ),
            None => (Scope::Off, Scope::Off, None),
        };
        let critique_row = self.scope_row(
            "critique",
            "Critique interface changes",
            "Before a turn ends, the design agent looks at what changed. Anything that blocks a \
             person is fixed, once; the rest is listed for you. Each critique uses extra tokens.",
            critique,
            |edits, scope| edits.critique = Some(scope),
            cx,
        );
        let blocked = in_force.as_ref().and_then(|design| {
            if let gertie_core::Critique::Unavailable(reason) = &design.settings.critique {
                Some(reason.clone())
            } else {
                None
            }
        });
        let mut critique_rows = vec![critique_row];
        if let Some(reason) = blocked {
            critique_rows.push(
                div()
                    .id("critique-blocked")
                    .test_support()
                    .py(px(5.))
                    .child(section_note(reason, cx).text_color(danger))
                    .into_any_element(),
            );
        }
        let no_browser = in_force.as_ref().is_some_and(|design| {
            matches!(&design.settings.critique, gertie_core::Critique::AfterUiTurns(look)
                if look.no_browser)
        });
        if no_browser {
            critique_rows.push(
                div()
                    .id("critique-needs")
                    .test_support()
                    .py(px(5.))
                    .child(section_note(
                        "Needs Chrome (or Chromium, Brave, Edge), or a browser MCP.",
                        cx,
                    ))
                    .into_any_element(),
            );
        }
        if critique != Scope::Off {
            critique_rows.push(self.critic_row(cx));
        }
        let mut content = Vec::new();
        // "This project" below, by name: Settings is otherwise about
        // every project.
        if let Some((root, _)) = &self.project {
            content.push(
                section_note(
                    format!("This project is {}.", crate::chat::tildify(root)),
                    cx,
                )
                .into_any_element(),
            );
        }
        let closed_here = mockups == Scope::Everywhere
            && in_force
                .is_some_and(|design| design.mockups == gertie_tools::screenshot::Reach::Offline);
        content.push(
            settings_card("Mockups", cx)
                .child(self.scope_row(
                    "mockups",
                    "Load from the web",
                    "For pages that use Tailwind, web fonts or online images. A page can then \
                     send what it holds to any website. Files outside the project stay out of \
                     reach.",
                    mockups,
                    |edits, scope| edits.mockups = Some(scope),
                    cx,
                ))
                .when(closed_here, |card| {
                    card.child(section_note(
                        "This project's own config keeps its pages offline.",
                        cx,
                    ))
                })
                .into_any_element(),
        );
        content.push(
            settings_card("Critique", cx)
                .child(lined(critique_rows, cx))
                .into_any_element(),
        );
        content.push(
            settings_card("Interface work", cx)
                .child(lens)
                .into_any_element(),
        );
        content
    }

    /// Which model critiques: the chat's, or an endpoint that reads
    /// images.
    fn critic_row(&self, cx: &Context<Self>) -> AnyElement {
        let chosen = self.design.critic.clone();
        let mut choices = h_flex().flex_wrap().justify_end().gap_1();
        let named = self
            .endpoints
            .iter()
            .filter(|draft| !marks_image(draft.output.as_deref()) && draft.vision != Some(false))
            .map(|draft| Some(draft.name.clone()));
        for name in std::iter::once(None).chain(named) {
            let label = name.clone().unwrap_or_else(|| "The chat's".into());
            let id = SharedString::from(format!("critic-{label}"));
            choices = choices.child(
                crate::ink::quiet_button(Button::new(id), name == chosen, cx)
                    .label(label)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.design_edits.critic = Some(name.clone());
                        this.autosave(cx);
                    })),
            );
        }
        setting_row(
            "Model",
            Some("It has to read images.".into()),
            div().max_w(px(260.)).child(choices),
            cx,
        )
        .into_any_element()
    }

    fn render_tools_section(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let sandbox = self.switch_row(
            "sandbox-switch",
            "Isolate commands",
            Some(
                [
                    Some(
                        "Landlock keeps what bash runs inside the workspace. Restart to apply."
                            .into(),
                    ),
                    origin_words(self.summary.sandbox_origin),
                ]
                .into_iter()
                .flatten()
                .collect::<Vec<String>>()
                .join(" "),
            ),
            self.sandbox,
            |panel, on| panel.sandbox = on,
            cx,
        );
        let rounds = self.text_field("turn-max-rounds", "no fixed number", window, cx);
        let tokens = self.text_field("turn-max-tokens", "no limit", window, cx);
        let fixed = !self.max_tool_rounds_draft.trim().is_empty();
        let grace = self.text_field(
            "turn-grace-rounds",
            &format!("{} (default)", gertie_core::DEFAULT_GRACE_ROUNDS),
            window,
            cx,
        );
        let map_budget = self.text_field(
            "repo-map-budget",
            &format!("{} (default)", self.summary.repo_map_budget),
            window,
            cx,
        );
        let map = self.switch_row(
            "repo-map-switch",
            "Send the repo map",
            Some("A ranked map of the code at the start of a chat, and the repo_map tool.".into()),
            self.repo_map_enabled,
            |panel, on| panel.repo_map_enabled = on,
            cx,
        );
        let narrow = |field: AnyElement| div().w(px(150.)).child(field);
        let mut content = vec![
            settings_card("Sandbox", cx)
                .child(sandbox)
                .into_any_element(),
            settings_card("Long work", cx)
                .child(section_note(
                    "Gertie keeps going while it makes progress, and pauses when it starts going \
                     in circles. You can stop it any time, and a paused turn can resume.",
                    cx,
                ))
                .child(lined(
                    std::iter::once(
                        setting_row(
                            "Token limit",
                            Some(
                                "Pause a turn that has used this many, subagents included. 2M or \
                                 500k."
                                    .into(),
                            ),
                            narrow(tokens),
                            cx,
                        )
                        .into_any_element(),
                    )
                    .chain(std::iter::once(
                        setting_row(
                            "Tool rounds",
                            Some("Wrap up after this many, progress or not.".into()),
                            narrow(rounds),
                            cx,
                        )
                        .into_any_element(),
                    ))
                    .chain(fixed.then(|| {
                        setting_row(
                            "Grace rounds",
                            Some("After that, before the turn pauses.".into()),
                            narrow(grace),
                            cx,
                        )
                        .into_any_element()
                    }))
                    .collect(),
                    cx,
                ))
                .into_any_element(),
        ];

        content.extend(self.worktree_card(window, cx));
        content.push(
            settings_card("MCP servers", cx)
                .when(self.mcp_servers.is_empty(), |card| {
                    card.child(section_note("None yet.", cx))
                })
                .children(
                    self.mcp_servers
                        .iter()
                        .enumerate()
                        .map(|(index, draft)| mcp_row(index, draft, cx).into_any_element()),
                )
                .child(
                    h_flex().child(
                        crate::ink::quiet_button(Button::new("add-mcp"), false, cx)
                            .label("Add server")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.open_mcp_form(None, window, cx);
                            })),
                    ),
                )
                .into_any_element(),
        );
        if let Some(form) = &self.mcp_form {
            content.push(
                settings_card(
                    if form.editing.is_some() {
                        "Edit server"
                    } else {
                        "New server"
                    },
                    cx,
                )
                .id("mcp-form")
                .child(lined(
                    vec![
                        field_row("name", &form.name, cx),
                        field_row("url (Streamable HTTP)", &form.url, cx),
                        field_row("or command and arguments (stdio)", &form.command, cx),
                        field_row("environment (stdio)", &form.env, cx),
                        field_row("timeout per call, seconds", &form.timeout, cx),
                    ],
                    cx,
                ))
                .child(
                    h_flex()
                        .gap_2()
                        .justify_end()
                        .child(
                            crate::ink::quiet_button(Button::new("cancel-mcp"), false, cx)
                                .label("Cancel")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.mcp_form = None;
                                    cx.notify();
                                })),
                        )
                        .child(
                            crate::ink::quiet_button(Button::new("commit-mcp"), true, cx)
                                .label("Save server")
                                .on_click(cx.listener(Self::commit_mcp_form)),
                        ),
                )
                .into_any_element(),
            );
        }
        content.push(
            settings_card("Agents", cx)
                .when(self.agents.is_empty(), |card| {
                    card.child(section_note(
                        "None of your own. The built-in ones need no setup.",
                        cx,
                    ))
                })
                .children(
                    self.agents
                        .iter()
                        .enumerate()
                        .map(|(index, draft)| agent_row(index, draft, cx).into_any_element()),
                )
                .child(
                    h_flex().child(
                        crate::ink::quiet_button(Button::new("add-agent"), false, cx)
                            .label("Add agent")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.open_agent_form(None, window, cx);
                            })),
                    ),
                )
                .into_any_element(),
        );
        if let Some(form) = &self.agent_form {
            content.push(
                settings_card(
                    if form.editing.is_some() {
                        "Edit agent"
                    } else {
                        "New agent"
                    },
                    cx,
                )
                .id("agent-form")
                .child(lined(
                    vec![
                        field_row("name", &form.name, cx),
                        field_row("description", &form.description, cx),
                        field_row("endpoint", &form.endpoint, cx),
                        field_row("model override", &form.model, cx),
                        field_row("tool allowlist", &form.tools, cx),
                        field_row("system prompt", &form.prompt, cx),
                    ],
                    cx,
                ))
                .child(
                    h_flex()
                        .gap_2()
                        .justify_end()
                        .child(
                            crate::ink::quiet_button(Button::new("cancel-agent"), false, cx)
                                .label("Cancel")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.agent_form = None;
                                    cx.notify();
                                })),
                        )
                        .child(
                            crate::ink::quiet_button(Button::new("commit-agent"), true, cx)
                                .label("Save agent")
                                .on_click(cx.listener(Self::commit_agent_form)),
                        ),
                )
                .into_any_element(),
            );
        }
        content.push(
            settings_card("Repo map", cx)
                .child(lined(
                    vec![
                        map,
                        setting_row(
                            "Budget",
                            Some("Tokens the map may take.".into()),
                            div().w(px(150.)).child(map_budget),
                            cx,
                        )
                        .into_any_element(),
                    ],
                    cx,
                ))
                .into_any_element(),
        );
        content
    }
}

impl Render for SettingsPanelView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let pal = crate::ink::palette(cx);
        let section = self.section;

        // The nav: one row per section, the active one filled. The
        // content pane shows one section whole.
        let nav = v_flex()
            .id("settings-nav")
            .w(px(150.))
            .h_full()
            .flex_shrink_0()
            .border_r_1()
            .border_color(pal.line)
            .bg(pal.sheet_nav)
            .py(px(14.))
            .px(px(8.))
            .gap_0p5()
            .child(
                div()
                    .px_2()
                    .pb_2()
                    .text_size(px(11.))
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .text_color(pal.text_muted)
                    .child("Settings"),
            )
            .children(
                [
                    SettingsSection::Chat,
                    SettingsSection::Endpoints,
                    SettingsSection::Memory,
                    SettingsSection::Tools,
                    SettingsSection::Skills,
                    SettingsSection::Design,
                    SettingsSection::Nostr,
                    SettingsSection::Remote,
                ]
                .map(|id| {
                    let active = section == id;
                    v_flex()
                        .id(SharedString::from(format!("nav-{}", id.name())))
                        .test_support()
                        .px_2()
                        .py(px(6.))
                        .gap_0p5()
                        .rounded(px(6.))
                        .cursor_pointer()
                        .when(active, |row| row.bg(pal.text.opacity(0.09)))
                        .hover(|row| row.bg(pal.text.opacity(0.06)))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.section = id;
                            if id == SettingsSection::Skills {
                                this.load_skills();
                            }
                            cx.notify();
                        }))
                        .child(
                            div()
                                .text_size(px(12.5))
                                .line_height(gpui_kit::relative(1.25))
                                .text_color(if active { pal.text } else { pal.text_muted })
                                .child(id.label()),
                        )
                        .children(id.sub().map(|sub| {
                            div()
                                .text_size(px(10.5))
                                .line_height(gpui_kit::relative(1.15))
                                .text_color(pal.faint)
                                .child(sub)
                        }))
                }),
            );

        let content = match section {
            SettingsSection::Chat => self.render_chat_section(window, cx),
            SettingsSection::Endpoints => self.render_endpoints_section(cx),
            SettingsSection::Memory => self.render_memory_section(window, cx),
            SettingsSection::Tools => self.render_tools_section(window, cx),
            SettingsSection::Skills => self.render_skills_section(cx),
            SettingsSection::Design => self.render_design_section(cx),
            SettingsSection::Nostr => vec![self.render_nostr(window, cx)],
            SettingsSection::Remote => vec![self.render_remote(window, cx)],
        };

        // What the last save said, above the section, so it reports
        // whichever one shows.
        let status_line = v_flex()
            .px_6()
            .flex_shrink_0()
            .children(self.status.iter().map(|(message, is_error)| {
                div()
                    .pb_2()
                    .text_size(px(11.))
                    .text_color(if *is_error { pal.danger } else { pal.pass })
                    .child(message.clone())
            }));

        let content_column = v_flex()
            .id("settings-content")
            .test_support()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .overflow_y_scroll()
            .child(
                v_flex()
                    .id("settings-column")
                    .test_support()
                    .gap_3()
                    .px_6()
                    .pb(px(18.))
                    .w_full()
                    .children(content),
            );

        // The config-file fact, once, at the pane's foot.
        let foot = h_flex()
            .flex_shrink_0()
            .flex_wrap()
            .px_6()
            .pt(px(10.))
            .pb(px(14.))
            .text_size(px(10.5))
            .text_color(pal.faint)
            .map(|foot| match &self.summary.config_path {
                Some(path) => foot
                    .child("Saved to\u{a0}")
                    .child(
                        div()
                            .font_family(crate::ink::MONO)
                            .text_color(pal.text_muted)
                            .child(crate::chat::tildify(path)),
                    )
                    .child("\u{a0}as you make them; its comments and unknown keys are kept."),
                None => foot.child("no config file location"),
            });

        let close = div()
            .id("settings-close")
            .test_support()
            .flex()
            .items_center()
            .justify_center()
            .size(px(24.))
            .rounded(px(6.))
            .text_color(pal.text_muted)
            .cursor_pointer()
            .hover(|style| style.bg(pal.square_on).text_color(pal.text))
            .on_click(cx.listener(|_, _, _, cx| {
                cx.emit(SettingsEvent::Dismissed);
            }))
            .tooltip(|window, cx| Tooltip::new("Close (esc)").build(window, cx))
            .child(Icon::new(IconName::Close).with_size(px(13.)));
        h_flex()
            .id("settings-panel")
            .test_support()
            .size_full()
            .items_stretch()
            .font_family(crate::ink::SANS)
            .child(nav)
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .bg(pal.sheet)
                    .child(
                        h_flex()
                            .h(px(36.))
                            .flex_shrink_0()
                            .items_center()
                            .justify_end()
                            .px_3()
                            .child(close),
                    )
                    .child(status_line)
                    .child(content_column)
                    .child(foot),
            )
    }
}

/// The most models one server's list shows as buttons.
const MODELS_SHOWN: usize = 30;

impl SettingsPanelView {
    /// The model finder under the model field (#68): its buttons, then
    /// what it is doing or what it found. A found model is a button
    /// that fills the form.
    fn render_finder(&self, buttons: bool, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let note = |text: String, warn: bool| {
            div()
                .text_size(px(11.))
                .text_color(if warn {
                    theme.warning
                } else {
                    theme.muted_foreground
                })
                .child(text)
                .into_any_element()
        };
        let chips = |prefix: String, base_url: &str, models: &[String]| {
            let mut row = h_flex().flex_wrap().gap_1();
            for (index, model) in models.iter().take(MODELS_SHOWN).enumerate() {
                let (base_url, model) = (base_url.to_string(), model.clone());
                row = row.child(
                    Button::new(SharedString::from(format!("{prefix}-{index}")))
                        .label(model.clone())
                        .xsmall()
                        .outline()
                        .tooltip("Use this model: fills the form, saves nothing yet")
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.pick_model(base_url.clone(), model.clone(), window, cx);
                        })),
                );
            }
            if models.len() > MODELS_SHOWN {
                row = row.child(note(
                    format!("and {} more: type the name", models.len() - MODELS_SHOWN),
                    false,
                ));
            }
            row.into_any_element()
        };
        let mut body = v_flex().gap_1();
        match &self.discovery {
            Discovery::Idle => {}
            Discovery::Busy(text) => body = body.child(note(text.to_string(), false)),
            Discovery::Failed(error) => body = body.child(note(error.clone(), true)),
            Discovery::Servers(found) if found.is_empty() => {
                let ports: Vec<String> = gertie_providers::discover::LOCAL_PORTS
                    .iter()
                    .map(|(port, _)| port.to_string())
                    .collect();
                body = body.child(note(
                    format!(
                        "Nothing answered on 127.0.0.1 at {}. Start your model server, or type \
                         its address.",
                        ports.join(", ")
                    ),
                    false,
                ));
            }
            Discovery::Servers(found) => {
                for (index, server) in found.iter().enumerate() {
                    let who = match server.server {
                        Some(name) => name.to_string(),
                        None => format!("the port {} uses by default", server.usual),
                    };
                    body = body.child(note(format!("127.0.0.1:{} · {who}", server.port), false));
                    body = body.child(if server.models.is_empty() {
                        note(
                            "No models listed: load one in the server first.".into(),
                            false,
                        )
                    } else {
                        chips(format!("found-{index}"), &server.base_url, &server.models)
                    });
                }
            }
            Discovery::Models(_, models) if models.is_empty() => {
                body = body.child(note("The server lists no models.".into(), false));
            }
            Discovery::Models(base_url, models) => {
                body = body.child(chips("listed".into(), base_url, models));
            }
        }
        v_flex()
            .gap_1()
            .when(buttons, |column| {
                column.child(
                    h_flex()
                        .gap_1()
                        .child(
                            Button::new("list-models")
                                .label("List models")
                                .xsmall()
                                .ghost()
                                .tooltip("Ask the base url above for its models, with its key")
                                .on_click(cx.listener(|this, _, _, cx| this.list_form_models(cx))),
                        )
                        .child(
                            Button::new("check-window")
                                .label("Check window")
                                .xsmall()
                                .ghost()
                                .tooltip(
                                    "Ask the server what context window it loaded the model with",
                                )
                                .on_click(cx.listener(|this, _, _, cx| this.check_form_window(cx))),
                        ),
                )
            })
            .child(body)
            .into_any_element()
    }

    /// Under the context window field: whether the window is the
    /// user's, detected, only a maximum, or unknown.
    fn render_window_note(&self, form: &EndpointForm, cx: &Context<Self>) -> AnyElement {
        let read = |entity: &Entity<InputState>| entity.read(cx).value().trim().to_string();
        let (base_url, model) = (read(&form.base_url), read(&form.model));
        let text = if !read(&form.context_window).is_empty() {
            Some("Set by you: compaction uses this, whatever the server reports.".to_string())
        } else {
            let checked = self
                .form_window
                .as_ref()
                .filter(|(url, name, _)| *url == base_url && *name == model)
                .map(|(_, _, window)| *window);
            match checked.or_else(|| gertie_providers::discover::detected(&base_url, &model)) {
                Some(Reported::Loaded(window)) => Some(format!(
                    "Detected: {} tokens, what the server loaded the model with. Leave this \
                     empty to use it; Gertie checks again when the model or server changes.",
                    grouped(window)
                )),
                Some(Reported::Advertised(window)) => Some(format!(
                    "The server only reports the model's maximum, {} tokens. Gertie doesn't \
                     use it, since the server may load less: set the window here if you know it.",
                    grouped(window)
                )),
                Some(Reported::Unknown) => Some(
                    "Not detected. Leave empty for the default ceiling, or set the window your \
                     server loads."
                        .to_string(),
                ),
                None => None,
            }
        };
        div()
            .text_size(px(11.))
            .text_color(cx.theme().muted_foreground)
            .children(text)
            .into_any_element()
    }
}

#[cfg(test)]
mod mcp_form_tests {
    use super::*;

    /// #166: an interpreter and its script fit the command field, and
    /// what the form shows reads back the same.
    #[test]
    fn the_command_line_splits_shell_style_and_round_trips() {
        assert_eq!(split_command("  "), Ok(None));
        assert_eq!(
            split_command("python3 -I \"/my path/server.py\""),
            Ok(Some((
                "python3".to_string(),
                vec!["-I".to_string(), "/my path/server.py".to_string()]
            )))
        );
        assert!(split_command("python3 \"unclosed").is_err());
        let args = vec!["-I".to_string(), "/my path/server.py".to_string()];
        let shown = join_command("python3", &args);
        assert_eq!(
            split_command(&shown),
            Ok(Some(("python3".to_string(), args)))
        );
    }

    /// #166: the environment is KEY=value words; a bad name or a word
    /// without = is refused rather than saved.
    #[test]
    fn the_environment_parses_and_round_trips() {
        let env = parse_env("MICHI_DRIVE_TEXT_ONLY=1 GREETING=\"hello there\"").unwrap();
        assert_eq!(
            env.get("MICHI_DRIVE_TEXT_ONLY").map(String::as_str),
            Some("1")
        );
        assert_eq!(env.get("GREETING").map(String::as_str), Some("hello there"));
        assert_eq!(parse_env(&join_env(&env)).unwrap(), env);
        assert!(parse_env("").unwrap().is_empty());
        assert!(parse_env("NOVALUE").is_err());
        assert!(parse_env("1BAD=x").is_err());
    }

    #[test]
    fn the_timeout_is_blank_or_seconds_within_an_hour() {
        assert_eq!(parse_timeout(""), Ok(None));
        assert_eq!(parse_timeout(" 600 "), Ok(Some(600)));
        assert!(parse_timeout("0").is_err());
        assert!(parse_timeout("4000").is_err());
        assert!(parse_timeout("ten").is_err());
    }
}

#[cfg(test)]
mod endpoint_form_tests {
    use super::*;

    /// The switch reads "image" the way the config does, any case, and
    /// nothing else.
    #[test]
    fn a_token_count_reads_as_people_write_it() {
        for (text, count) in [
            ("", 0),
            ("2,000,000", 2_000_000),
            ("500k", 500_000),
            ("1.5M", 1_500_000),
        ] {
            assert_eq!(token_count(text), Ok(count));
        }
        assert!(token_count("lots").is_err() && token_count("-5").is_err());
    }

    #[test]
    fn the_image_switch_reads_only_image() {
        assert!(marks_image(Some("image")));
        assert!(marks_image(Some("IMAGE")));
        assert!(!marks_image(Some("text")));
        assert!(!marks_image(Some("")));
        assert!(!marks_image(None));
    }

    /// A save keeps the output field: an image endpoint stays one, and a
    /// text one stays text, through the draft round-trip.
    #[test]
    fn a_save_keeps_an_image_endpoint_an_image_endpoint() {
        let image = EndpointConfig {
            name: "images".into(),
            base_url: "https://api.example/v1".into(),
            model: "flux".into(),
            output: Some("image".into()),
            wire: Some("openai".into()),
            api_key: None,
            api_key_env: Some("PPQ_API_KEY".into()),
            context_window: None,
            memory_writes: None,
            tool_guidance: None,
            vision: None,
            workspace_state: None,
            stall_timeout_secs: None,
            fallback: None,
            reasoning_effort: None,
        };
        assert_eq!(
            EndpointDraft::from_config(&image).to_config().output,
            Some("image".into())
        );

        let text = EndpointConfig {
            output: None,
            ..image.clone()
        };
        assert_eq!(EndpointDraft::from_config(&text).to_config().output, None);
    }
}
