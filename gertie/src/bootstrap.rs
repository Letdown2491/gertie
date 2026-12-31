//! Shared bootstrap for both fronts, the desktop app and `gertie run`:
//! config, session store, provider, the tool registry (built-ins,
//! skills, web, MCP, agent types), broker, snapshots. Everything that
//! must exist identically no matter which surface you talk to.

use gertie_core::Tool as _;
use gertie_providers::AnyProvider;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::channel;

/// The bootstrap parts a settings save replaces live: the provider
/// (and its fallback chain), the preferred agent endpoint, the status
/// label, and the settings snapshot. Tabs re-read these on apply; MCP
/// connections, the store, and already-built worker agents keep their
/// setup until restart, the label and the panel say so.
#[derive(Clone)]
pub struct Reloaded {
    /// The full config as re-read, the settings editor edits the
    /// real fields, not a summary of them.
    pub config: Arc<crate::config::Config>,
    pub provider: Option<Arc<AnyProvider>>,
    pub agent_endpoint: Option<gertie_providers::Endpoint>,
    pub label: String,

    /// Just the identity, `endpoint · model`, for the footer,
    /// where the capability suffix (skills, agents) and key warnings
    /// would be noise. Headless keeps the full label on stderr.
    pub model_label: String,
    /// Discovered prompt templates, `/name` expands from the
    /// composer. Reload keeps the load-time set (templates don't
    /// depend on endpoint config).
    pub templates: Vec<gertie_tools::templates::Template>,
    pub settings: Arc<crate::settings::SettingsSummary>,
}

/// One chat's own records, read by the tools built for it: which
/// session it has open (worker lineage, `read_session`) and its mode as
/// it is now (workers inherit it, call by call). Each chat has its own:
/// shared, a second chat's turn overwrote the first's, and a worker of a
/// supervised chat could run in another chat's full access.
#[derive(Clone, Default)]
pub struct ChatScopes {
    pub session: gertie_core::SessionScope,
    pub mode: gertie_core::ModeScope,
}

impl ChatScopes {
    pub fn new() -> Self {
        Self::default()
    }
}

pub struct Bootstrap {
    pub config: crate::config::Config,
    /// The `--config` override, if any, reload reads the same file
    /// the original load did.
    pub(crate) config_path: Option<PathBuf>,
    /// Config load/parse failure, if any. The GUI reports it in the
    /// status label (a GUI user never sees stderr); headless treats it
    /// as fatal.
    pub config_error: Option<String>,
    /// The session store. An ephemeral run (`gertie run --ephemeral`)
    /// opens it in-memory: everything downstream (sessions, messages,
    /// FTS, the memory sidecar) works unchanged against a throwaway
    /// store that evaporates when the process exits.
    pub store: Arc<gertie_core::SessionStore>,
    /// Live-reloadable state (provider, agent endpoint, label,
    /// settings), swapped after a settings save.
    pub(crate) reloaded: std::sync::RwLock<Reloaded>,
    pub tools: gertie_core::ToolRegistry,
    /// The tools every chat's registry carries whatever its folder
    /// (web search, history, MCP servers, nostr...), as of the last
    /// settings save: a reload replaces what the config changed.
    pub(crate) shared:
        std::sync::RwLock<std::collections::HashMap<String, Arc<dyn gertie_core::Tool>>>,
    /// The MCP tools among `shared`, and the servers they came from,
    /// so a save that changes the servers can swap them.
    pub(crate) mcp: std::sync::RwLock<(Vec<crate::config::McpServerConfig>, Vec<String>)>,
    pub broker: Arc<gertie_core::PermissionBroker>,
    /// The front's current session, subagent dispatch reads it to link
    /// worker runs to the chat that dispatched them.
    pub session_scope: gertie_core::SessionScope,
    /// The front's active permission mode, the chat sets it per turn,
    /// worker dispatch reads it so workers inherit the posture.
    pub mode_scope: gertie_core::ModeScope,
    /// Whether bash runs inside the Landlock sandbox. Static config,
    /// mirrored into every turn's spec.
    pub sandbox_bash: bool,
    /// The mode new sessions open in (`[permissions] default_mode`).
    pub default_mode: gertie_core::PermissionMode,
    /// The repo's own overlay file, if one loads, re-resolved
    /// against the live config on every reload.
    pub(crate) overlay: Option<crate::config::ProjectOverlay>,
    /// The overlay's load/parse failure, if any, reported in the
    /// label and the doctor, never fatal.
    pub overlay_error: Option<String>,
    pub snapshots: Option<Arc<gertie_core::SnapshotStore>>,
    /// Proposed skills and what became of them (#123). None in an ephemeral
    /// run, which keeps no record to review.
    pub skill_changes: Option<Arc<gertie_core::SkillChangeStore>>,
    pub system_prompt: Option<String>,
    /// The memory index snapshotted at boot for the load-time root.
    pub memory_index: Option<String>,
    /// The shared memory store (both tiers) and the extraction
    /// endpoint name from `[memory]` config. None store = no data dir.
    pub memory: Option<Arc<gertie_core::MemoryStore>>,
    pub memory_extract_provider: Option<Arc<dyn gertie_core::Provider>>,
    /// Session instructions loaded from AGENTS.md files (the
    /// always-layer), resolved for the load-time root. Threads into
    /// every leader session prompt as framing; workers get them in
    /// their brief envelope instead.
    pub instructions: Option<String>,
    /// Human-readable status line: endpoint, warnings, capability counts.
    pub workspace_root: PathBuf,
    /// The label tail that doesn't change on an endpoint switch:
    /// skills, MCP connections, agent types, set up once at load.
    pub(crate) capability_suffix: String,
    pub(crate) skill_count: usize,
    /// The global memory tier every root's store shares (the boot's
    /// override in evals, else the user's).
    pub(crate) memory_global: PathBuf,
    /// Discovered prompt templates, `/name` expansion in the
    /// composer. Load-time setup; reload carries the same set.
    pub templates: Vec<gertie_tools::templates::Template>,
}

/// One root's answers about UI work: the lens and critique its turns
/// run with (#51, #172), and what its mockups may fetch (#175).
#[derive(Clone, Default)]
pub struct RootDesign {
    pub settings: gertie_core::DesignSettings,
    pub mockups: gertie_tools::screenshot::Reach,
}

fn root_design(
    config: &crate::config::Config,
    root: &Path,
    overlay: Option<&crate::config::ProjectOverlay>,
    leader: Option<&gertie_providers::Endpoint>,
) -> RootDesign {
    // The model that would critique: the design agent's own endpoint
    // when a config entry pins one, else the leader's.
    let critic = leader.and_then(|leader| {
        let (types, _) = agent_types(config, leader);
        let target = types
            .into_iter()
            .find(|target| target.agent_type.name == "design")?;
        let endpoint = target.endpoint.as_ref().unwrap_or(leader);
        Some(crate::config::Critic {
            model: endpoint.model.clone(),
            vision: endpoint.vision,
        })
    });
    RootDesign {
        settings: config.resolve_design(
            root,
            overlay,
            critic,
            gertie_tools::screenshot::can_render_pages,
        ),
        mockups: config.resolve_mockup_reach(root, overlay),
    }
}

/// The Slate's tools (#71), over this root's cards.
fn insert_slate_tools(
    map: &mut std::collections::BTreeMap<String, Arc<dyn gertie_core::Tool>>,
    store: &Arc<gertie_core::SessionStore>,
    root: &Path,
) {
    use gertie_tools::slate::{SLATE, START_CARDS, Slate, StartCards};
    let repo = crate::worktree::slate_repo(root);
    map.insert(
        SLATE.into(),
        Arc::new(Slate::new(store.clone(), repo.clone())),
    );
    map.insert(
        START_CARDS.into(),
        Arc::new(StartCards::new(store.clone(), repo)),
    );
}

/// `show`, rendering pages as this root's mockups may (#175).
fn insert_show_tool(
    tools: &mut gertie_core::ToolRegistry,
    root: &Path,
    reach: gertie_tools::screenshot::Reach,
) {
    let map = Arc::get_mut(tools).expect("registry not yet shared");
    map.insert(
        "show".into(),
        Arc::new(gertie_tools::show::Show::new(root).with_reach(reach)),
    );
}

/// Everything a chat needs to move itself to another workspace: the
/// re-rooted registry, the prompt that names it, and the per-root
/// config answers. Built by [`Bootstrap::workspace_for_root`].
pub struct Switched {
    pub tools: gertie_core::ToolRegistry,
    pub system_prompt: Option<String>,
    /// The root's own AGENTS.md text (sanitized), project tier of the
    /// always-layer; the global tier rides the boot's instructions.
    pub instructions: Option<String>,
    /// The memory index for this root, snapshotted at session start.
    pub memory_index: Option<String>,
    pub memory: Option<Arc<gertie_core::MemoryStore>>,
    pub memory_extract_provider: Option<Arc<dyn gertie_core::Provider>>,
    /// The canonicalized root, containment checks and the footer's
    /// word mean the one true path.
    pub workspace_root: PathBuf,
    /// Directory holding the active `config.toml` (for `voice.md`).
    pub config_dir: Option<PathBuf>,
    pub templates: Vec<gertie_tools::templates::Template>,
    /// Whether bash sandboxes in the new root (the live config's
    /// answer, resolved against the *new* root's overlay).
    pub sandbox_bash: bool,
    /// The project check (#40) for the new root: a check command is a
    /// per-project answer, so it moves with the root.
    pub verify: Option<String>,
    /// What this root does about UI: per project, like the check.
    pub design: RootDesign,
    /// Overlay and discovery problems for the new root, the chat
    /// surfaces them as transcript notices, never silently.
    pub warnings: Vec<String>,
}

impl Bootstrap {
    /// Live parts, for readers (tabs clone them per construction).
    pub fn provider(&self) -> Option<Arc<AnyProvider>> {
        self.reloaded.read().unwrap().provider.clone()
    }

    pub fn agent_endpoint(&self) -> Option<gertie_providers::Endpoint> {
        self.reloaded.read().unwrap().agent_endpoint.clone()
    }

    pub fn label(&self) -> String {
        self.reloaded.read().unwrap().label.clone()
    }

    /// The footer identity: just provider · model, no wiring.
    pub fn model_label(&self) -> String {
        self.reloaded.read().unwrap().model_label.clone()
    }

    /// The settle reclaim command in force, the live config's, else
    /// the repo overlay's (your config outranks the project's).
    pub fn settle_command(&self) -> Option<String> {
        self.live_config()
            .resolve_settle_command(self.overlay.as_ref())
            .value
    }

    /// How much the tool definitions coach the selected endpoint's
    /// model (#42), from the live config.
    pub fn tool_guidance(&self) -> gertie_core::ToolGuidance {
        self.live_config()
            .selected_endpoint_config()
            .map(crate::config::EndpointConfig::tool_guidance_in_force)
            .unwrap_or_default()
    }

    /// Whether turns on the selected endpoint start with the workspace
    /// state (#55), from the live config.
    pub fn workspace_state(&self) -> bool {
        self.live_config()
            .selected_endpoint_config()
            .is_none_or(crate::config::EndpointConfig::workspace_state_in_force)
    }

    /// The project check for this workspace (#40), from the live
    /// config.
    pub fn verify_command(&self) -> Option<String> {
        self.live_config().resolve_verify(&self.workspace_root)
    }

    /// What turns here do about UI work, from the live config.
    pub fn design(&self) -> RootDesign {
        root_design(
            &self.live_config(),
            &self.workspace_root,
            self.overlay.as_ref(),
            self.agent_endpoint().as_ref(),
        )
    }

    /// Where every overlay-resolvable setting came from, resolved
    /// against the live config.
    pub fn origins(&self) -> crate::config::Origins {
        self.live_config().resolve_origins(self.overlay.as_ref())
    }

    pub(crate) fn skills_user_dir(&self) -> PathBuf {
        self.config_path
            .as_ref()
            .and_then(|path| path.parent().map(|parent| parent.join("skills")))
            .or_else(|| {
                crate::config::Config::path().map(|path| path.parent().unwrap().join("skills"))
            })
            .unwrap_or_else(|| PathBuf::from(".gertie-skills"))
    }

    fn templates_user_dir(&self) -> PathBuf {
        self.config_path
            .as_ref()
            .and_then(|path| path.parent().map(|parent| parent.join("templates")))
            .or_else(|| {
                crate::config::Config::path().map(|path| path.parent().unwrap().join("templates"))
            })
            .unwrap_or_else(|| PathBuf::from(".gertie-templates"))
    }

    pub fn settings(&self) -> Arc<crate::settings::SettingsSummary> {
        self.reloaded.read().unwrap().settings.clone()
    }

    /// The live config as re-read (a settings save swaps it in).
    pub fn live_config(&self) -> Arc<crate::config::Config> {
        self.reloaded.read().unwrap().config.clone()
    }

    /// A fresh settings editor over the live config.
    /// Whether session-end memory extraction runs: `[memory] enabled`,
    /// default off. Read per use (config can reload).
    /// The turn's round budgets, resolved from config (None = the
    /// loop's built-in defaults).
    /// Whether bash runs in the sandbox, as the config says now.
    pub fn sandbox_on(&self) -> bool {
        self.live_config().sandbox_on(self.overlay.as_ref())
    }

    /// The mode new chats open in, as the config says now.
    pub fn default_mode(&self) -> gertie_core::PermissionMode {
        self.live_config()
            .resolve_default_mode(self.overlay.as_ref())
            .value
    }

    pub fn max_tool_rounds(&self) -> Option<usize> {
        self.live_config().resolve_max_tool_rounds()
    }

    /// The window compaction works against for `window` (the
    /// provider's), capped by the configured ceiling.
    pub fn compaction_window(&self, window: Option<u64>) -> Option<u64> {
        gertie_core::agent_loop::compaction_window(window, self.live_config().resolve_compact_at())
    }

    /// A fresh session map for `root` (#41), None when the map is off.
    /// One per session: it renders on the session's first turn and
    /// freezes.
    pub fn repo_map_for(&self, root: &Path) -> Option<gertie_core::repo_map::SessionMap> {
        let budget = self.live_config().repo_map_budget()?;
        Some(gertie_core::repo_map::SessionMap::new(
            gertie_tools::repo_map::RepoMap::for_root(root),
            budget,
        ))
    }

    /// The map budget the GUI's chats render at, None when off.
    pub fn repo_map_budget(&self) -> Option<usize> {
        self.live_config().repo_map_budget()
    }

    /// The most tokens one turn may spend, None for no limit.
    pub fn max_turn_tokens(&self) -> Option<u64> {
        self.live_config().resolve_max_turn_tokens()
    }

    pub fn grace_rounds(&self) -> Option<usize> {
        self.live_config().resolve_grace_rounds()
    }

    pub fn memory_enabled(&self) -> bool {
        self.live_config().memory_enabled()
    }

    /// The extraction provider for the session-end memory call:
    /// `[memory] extract_endpoint` names an endpoint, absent = the
    /// leader's. None provider = no extraction is possible (the
    /// caller reports a notice, never an error).
    pub fn memory_extract_provider(&self) -> Option<Arc<dyn gertie_core::Provider>> {
        let config = self.live_config();
        if let Some(name) = config
            .memory
            .as_ref()
            .and_then(|memory| memory.extract_endpoint.as_deref())
        {
            let endpoint = config
                .endpoints
                .iter()
                .find(|e| e.name == name && !e.is_image_output())
                .map(|e| e.resolve())?;
            let provider = gertie_providers::AnyProvider::with_endpoints(vec![endpoint]).ok()?;
            return Some(Arc::new(provider));
        }
        // No extraction endpoint of its own: the scout's (#43).
        if let Some(scout) = config.scout_endpoint()
            && let Ok(provider) =
                gertie_providers::AnyProvider::with_endpoints(vec![scout.resolve()])
        {
            return Some(Arc::new(provider));
        }
        // Absent: the session's own endpoint. AnyProvider already
        // unsize-coerces through Arc's target; the map makes it
        // explicit for the trait-object return type.
        self.provider()
            .map(|provider| provider as Arc<dyn gertie_core::Provider>)
    }

    pub fn settings_panel(&self) -> crate::settings_edit::SettingsPanelView {
        let reloaded = self.reloaded.read().unwrap();
        let mut summary = (*reloaded.settings).clone();
        if self.config_path.is_some() {
            summary.config_path = self.config_path.clone();
        }
        let mut panel = crate::settings_edit::SettingsPanelView::new(&reloaded.config, summary);
        panel.set_memory_store(self.memory.clone());
        panel
    }

    /// A copy of the live state, for fanning an apply out to tabs.
    pub fn snapshot(&self) -> Reloaded {
        self.reloaded.read().unwrap().clone()
    }

    /// Rebuilds the live parts from the config file, what a settings
    /// save calls to make endpoint changes apply to open chats without
    /// a restart. MCP servers, sandbox, and existing worker agents are
    /// load-time setup; the label keeps saying what's live.
    /// True when the save changed the MCP servers: the caller then
    /// reconnects them ([`Self::reconnect_mcp`]) off the UI thread,
    /// since a server can take tens of seconds to start.
    pub fn reload(&self) -> Result<bool, String> {
        let config = match &self.config_path {
            Some(path) => crate::config::Config::load_from(path)?,
            None => crate::config::Config::load()?,
        };
        config.register_credentials();
        let endpoint = config.selected_endpoint();
        let model_label = endpoint
            .as_ref()
            .map(|endpoint| format!("{} · {}", endpoint.name, endpoint.model))
            .unwrap_or_else(|| "no endpoint configured".to_string());
        let mut label = model_label.clone();
        for warning in config.key_warnings() {
            label.push_str(&format!(", ⚠ {warning}"));
        }
        label.push_str(&self.capability_suffix);
        let (provider, agent_endpoint) = provider_chain(&config);
        let mut settings = crate::settings::SettingsSummary::from_config(&config);
        // The summary shows what's in force, and from where: the
        // repo's overlay answers where your config is silent.
        let sandbox = config.resolve_sandbox_bash(self.overlay.as_ref());
        settings.sandbox = sandbox.value;
        settings.sandbox_origin = sandbox.origin;
        // Memory's on/off is user-config only (the overlay never
        // carries it: extraction is process, not posture), so the
        // origin is user-config vs default, no overlay resolution.
        settings.memory_enabled = config.memory_enabled();
        settings.memory_dream_days = config.memory_dream_days();
        settings.skills = self.skill_count;
        // A save goes to the file that was loaded (`--config`).
        if self.config_path.is_some() {
            settings.config_path = self.config_path.clone();
        }
        *self.reloaded.write().unwrap() = Reloaded {
            config: Arc::new(config),
            provider,
            agent_endpoint,
            label,
            model_label,
            templates: self.templates.clone(),
            settings: Arc::new(settings),
        };
        // The shared tools the config decides: the search backend now;
        // the MCP servers when they changed, by the caller.
        let config = self.live_config();
        let search = match &config.search {
            Some(search) => search
                .to_backend()
                .unwrap_or_else(|_| gertie_tools::web::WebSearch::unconfigured()),
            None => gertie_tools::web::WebSearch::unconfigured(),
        };
        self.shared
            .write()
            .unwrap()
            .insert("web_search".into(), Arc::new(search));
        let servers_now = format!("{:?}", config.mcp_servers);
        let servers_before = format!("{:?}", self.mcp.read().unwrap().0);
        Ok(servers_now != servers_before)
    }

    /// Connects the MCP servers the config names now and swaps their
    /// tools in for the old ones. Blocking: run it off the UI thread,
    /// then rebuild the chats' registries. Returns what failed.
    pub fn reconnect_mcp(&self) -> Vec<String> {
        let servers = self.live_config().mcp_servers.clone();
        let results = connect_mcp_servers(&servers);
        let mut warnings = Vec::new();
        let mut added: Vec<(String, Arc<dyn gertie_core::Tool>)> = Vec::new();
        for (index, result) in results.into_iter().enumerate() {
            match result {
                Some(Ok(tools)) => {
                    for tool in tools {
                        added.push((tool.name().to_string(), Arc::new(tool)));
                    }
                }
                Some(Err(error)) => warnings.push(error),
                None => warnings.push(format!("mcp {}: no answer", servers[index].name)),
            }
        }
        let mut mcp = self.mcp.write().unwrap();
        let mut shared = self.shared.write().unwrap();
        for name in &mcp.1 {
            shared.remove(name);
        }
        mcp.1 = added.iter().map(|(name, _)| name.clone()).collect();
        mcp.0 = servers;
        shared.extend(added);
        warnings
    }
    /// Builds everything both fronts share. Never exits on its own
    /// except for the one non-negotiable (no session store): callers
    /// decide what their surface does with warnings.
    pub fn load(config_path: Option<&Path>, ephemeral: bool) -> Self {
        let workspace_root = std::env::current_dir().unwrap_or_else(|_| ".".into());
        Self::load_at(config_path, ephemeral, workspace_root, None)
    }

    /// [`load`](Self::load) with the workspace named rather than taken
    /// from the process's working directory: the eval boots one
    /// throwaway fixture per scenario without touching the process CWD.
    /// `global_memory` replaces the user's global tier (the eval's
    /// models must not read or write the real one); None keeps it.
    pub fn load_at(
        config_path: Option<&Path>,
        ephemeral: bool,
        workspace_root: PathBuf,
        global_memory: Option<PathBuf>,
    ) -> Self {
        // Boot profiling, opt-in: GERTIE_BOOT_TRACE=1 prints each
        // stage's duration to stderr. Cold start was slow (the user's
        // report, 2026-11-27); this names the stage that owns the cost.
        let trace = std::env::var("GERTIE_BOOT_TRACE").is_ok();
        let mut stage = std::time::Instant::now();
        let mut mark = |name: &str| {
            if trace {
                eprintln!("boot: {name} {}ms", stage.elapsed().as_millis());
            }
            stage = std::time::Instant::now();
        };
        // First run with the default path: no config file yet means
        // gertie writes a starter of comments and pointers (no endpoint
        // is built in) and says so. An explicit --config override never
        // gets one written.
        let skeleton_note = match config_path {
            None => crate::config::Config::path()
                .and_then(|path| crate::config::Config::ensure_skeleton(&path)),
            Some(_) => None,
        };
        // A config that fails to parse is reported, not silent.
        let loaded = match config_path {
            Some(path) => crate::config::Config::load_from(path).map(Some),
            None => crate::config::Config::load().map(Some),
        };
        let (config, config_error) = match loaded {
            Ok(Some(config)) => (config, None),
            Ok(None) => (crate::config::Config::default(), None),
            Err(error) => (crate::config::Config::default(), Some(error)),
        };
        // Before any tool starts: children never see these (#147).
        config.register_credentials();
        // The workspace is wherever gertie was launched; tools resolve
        // paths against it and checkpoints land beside the session
        // store. The repo's own overlay is found (or not) here,
        // before the label, so its problems surface with the rest.
        let (overlay, overlay_error) = crate::config::Config::load_project_overlay(&workspace_root);
        let endpoint = config.selected_endpoint();
        let model_label = if let Some(error) = &config_error {
            format!("config error, {error}")
        } else {
            endpoint
                .as_ref()
                .map(|endpoint| format!("{} · {}", endpoint.name, endpoint.model))
                .unwrap_or_else(|| "no endpoint configured".to_string())
        };
        // The starter's note is for the status label alone: as the model's
        // name it hid that there is no endpoint, and the empty chat said
        // "Ready." on the one launch where it wasn't.
        let mut label = skeleton_note.unwrap_or_else(|| model_label.clone());
        for warning in config.key_warnings() {
            label.push_str(&format!(", ⚠ {warning}"));
        }
        if let Some(error) = &overlay_error {
            label.push_str(&format!(", ⚠ project overlay: {error}"));
        }
        // Everything appended from here on (skills, MCP, agents) is
        // load-time setup, the reload path reuses it verbatim as the
        // label tail, since only endpoints change live.
        let capability_start = label.len();

        // An ephemeral run gets an in-memory store and never opens the
        // real one, which opening alone would change: a newer Gertie
        // brings an older store up to date.
        let store = match crate::config::Config::data_dir() {
            _ if ephemeral => gertie_core::SessionStore::open(std::path::Path::new(":memory:"))
                .map(Arc::new)
                .map_err(|error| eprintln!("warning: ephemeral store: {error}"))
                .ok(),
            Some(data_dir) => {
                if let Err(error) = std::fs::create_dir_all(&data_dir) {
                    eprintln!("warning: could not create {}: {error}", data_dir.display());
                    None
                } else {
                    // Conversation history is private: keep the directory
                    // to the owner regardless of umask.
                    {
                        use std::os::unix::fs::PermissionsExt;
                        let _ = std::fs::set_permissions(
                            &data_dir,
                            std::fs::Permissions::from_mode(0o700),
                        );
                    }
                    gertie_core::SessionStore::open(&data_dir.join("sessions.db"))
                        .map(Arc::new)
                        .map_err(|error| {
                            eprintln!("warning: could not open session store: {error}")
                        })
                        .ok()
                }
            }
            None => None,
        };
        let Some(store) = store else {
            eprintln!("error: no session store; refusing to run without persistence");
            std::process::exit(1);
        };

        mark("store");
        // The startup sweep: chats idle past the configured days come
        // back settled, state only, never the reclaim command (that
        // runs when a human presses settle). Skipped entirely until
        // something opts in, your config or the repo's overlay.
        let auto_settle = config.resolve_auto_settle_days(overlay.as_ref());
        if let Some(days) = auto_settle.value
            && days > 0
            && let Err(error) = store.settle_idle_sessions(days)
        {
            eprintln!("warning: auto-settle sweep failed: {error}");
        }

        mark("auto-settle");
        let snapshots = crate::config::Config::data_dir().and_then(|data_dir| {
            match gertie_core::SnapshotStore::open(&data_dir.join("snapshots")) {
                Ok(store) => Some(Arc::new(store)),
                Err(error) => {
                    eprintln!("warning: checkpoint store disabled: {error}");
                    None
                }
            }
        });
        // Deleted sessions' checkpoints, swept once per launch on its
        // own thread. Only against the real store: an ephemeral run's
        // in-memory sessions would make every real one look deleted.
        if !ephemeral && let Some(snapshots) = snapshots.clone() {
            let store = store.clone();
            std::thread::spawn(move || {
                let Ok(live) = store.session_ids() else {
                    return;
                };
                if let Err(error) = snapshots.prune(&live) {
                    eprintln!("warning: checkpoint sweep failed: {error}");
                }
            });
        }
        let skill_changes = crate::config::Config::data_dir()
            .filter(|_| !ephemeral)
            .and_then(|data_dir| {
                let dir = data_dir.join("skill-changes");
                match gertie_core::SkillChangeStore::open(&dir, store.clone()) {
                    Ok(changes) => Some(Arc::new(changes)),
                    Err(error) => {
                        eprintln!("warning: skill proposals disabled: {error}");
                        None
                    }
                }
            });
        if let Some(changes) = skill_changes.clone() {
            std::thread::spawn(move || {
                if let Err(error) = changes.retain_rejected(REJECTED_SKILL_DAYS) {
                    eprintln!("warning: skill proposal sweep failed: {error}");
                }
            });
        }
        // Sandbox: opt-in Landlock isolation for bash children,
        // yours, else the repo overlay's, else off.
        let sandbox = config.sandbox_for(&workspace_root, overlay.as_ref());
        let mut tools = gertie_tools::builtin_tools_with(&workspace_root, sandbox);
        without_repo_map(&mut tools, &config);
        insert_image_tool(&mut tools, &config, &workspace_root);
        let design = root_design(
            &config,
            &workspace_root,
            overlay.as_ref(),
            config.chat_chain().first(),
        );
        insert_show_tool(&mut tools, &workspace_root, design.mockups);
        let mut root_independent: Vec<String> = Vec::new();

        // Skills: user dir + project dir (project overrides by name),
        // loaded on demand through load_skill; only the index rides the
        // system prompt. Discovery problems are warnings, never a
        // failed launch. With `--config`, skills live beside that file.
        let skills_user = config_path
            .and_then(|path| path.parent().map(|parent| parent.join("skills")))
            .or_else(|| {
                crate::config::Config::path().map(|path| path.parent().unwrap().join("skills"))
            })
            .unwrap_or_else(|| PathBuf::from(".gertie-skills"));
        let skills_project = workspace_root.join(".gertie/skills");
        // Built-ins materialize before discovery so the writing skill is
        // found this launch. The voice-sample cache derives from the
        // same dir skills live in (beside config.toml).
        let builtin_warnings = materialize_builtin_skills(&skills_user, skills_user.parent());
        let (skills, skill_warnings) =
            gertie_tools::skills::discover(&skills_user, &skills_project);
        let mut skill_warnings = skill_warnings;
        skill_warnings.extend(builtin_warnings);
        let skill_index = gertie_tools::skills::index_prompt(&skills);
        if !skills.is_empty() {
            let count = skills.len();
            Arc::get_mut(&mut tools)
                .expect("registry not yet shared")
                .insert(
                    "load_skill".into(),
                    Arc::new(gertie_tools::skills::LoadSkill::new(&skills)),
                );
            label.push_str(&format!(" · skills×{count}"));
            root_independent.push("load_skill".into());
        }
        for warning in &skill_warnings {
            label.push_str(&format!(", ⚠ {warning}"));
        }

        // Prompt templates: the same two-root convention as skills,
        // `/name` in the composer expands from a file; the builtins
        // /compact and /export are UI-side and always win. Discovery
        // problems are warnings, never a failed launch.
        let templates_user = config_path
            .and_then(|path| path.parent().map(|parent| parent.join("templates")))
            .or_else(|| {
                crate::config::Config::path().map(|path| path.parent().unwrap().join("templates"))
            })
            .unwrap_or_else(|| PathBuf::from(".gertie-templates"));
        let templates_project = workspace_root.join(".gertie/templates");
        let builtin_template_warnings = materialize_builtin_templates(&templates_user);
        let (templates, template_warnings) =
            gertie_tools::templates::discover(&templates_user, &templates_project);
        for warning in builtin_template_warnings.iter().chain(&template_warnings) {
            label.push_str(&format!(", ⚠ {warning}"));
        }

        mark("skills+templates");
        // The system prompt: identity, the one policy paragraph the model
        // must know, the skill index. Terse by the two-loads rule, every
        // line is context paid on every turn.
        let instructions = load_instructions(&workspace_root);
        let system_prompt = system_prompt_for(
            &workspace_root,
            &skill_index,
            instructions.as_deref(),
            skills_user.parent(),
        );

        // Web tools: fetch always (private-network targets gated by
        // the user's config, the model may not choose to open them);
        // search gracefully-disabled unless a backend resolves; history
        // search rides the session store.
        let map = Arc::get_mut(&mut tools).expect("registry not yet shared");
        map.insert(
            "web_fetch".into(),
            Arc::new(gertie_tools::web::WebFetch::new(
                config.resolve_allow_private_fetch(overlay.as_ref()).value,
            )),
        );
        root_independent.push("web_fetch".into());
        let search_tool = match &config.search {
            Some(search) => match search.to_backend() {
                Ok(backend) => backend,
                Err(error) => {
                    label.push_str(&format!(", ⚠ search: {error}"));
                    gertie_tools::web::WebSearch::unconfigured()
                }
            },
            None => gertie_tools::web::WebSearch::unconfigured(),
        };
        map.insert("web_search".into(), Arc::new(search_tool));
        root_independent.push("web_search".into());
        map.insert(
            "search_history".into(),
            Arc::new(gertie_tools::web::SearchHistory::new(store.clone())),
        );
        root_independent.push("search_history".into());
        // Nostr (#108), in the desktop app only: reading runs freely,
        // posting asks every time.
        if let Some(nostr) = gertie_tools::nostr::Nostr::installed() {
            map.insert(
                "nostr_read".into(),
                Arc::new(gertie_tools::nostr::NostrRead::new(nostr.clone())),
            );
            map.insert(
                "nostr_post".into(),
                Arc::new(gertie_tools::nostr::NostrPost::new(nostr)),
            );
            root_independent.push("nostr_read".into());
            root_independent.push("nostr_post".into());
        }

        let (provider, agent_endpoint) = provider_chain(&config);
        // Memory: one store over the repo's tier and the user's global
        // tier, same sidecar as the sessions. Root-independent as
        // registered here; another root (a switch, a worktree tab)
        // re-roots the project tier through workspace_for_root, the
        // global tier stays shared.
        let memory_global = global_memory.unwrap_or_else(memory_global_root);
        let memory = open_memory(&workspace_root, memory_global.clone(), store.clone());
        // Dreaming (#126) no longer rides this sweep: it runs in the
        // chat's quiet time after a turn, so its model calls never
        // compete with the first one.
        mark("memory");
        let memory_index = render_memory_index(&memory);
        let memory_extract_provider: Option<Arc<dyn gertie_core::Provider>> = config
            .memory
            .as_ref()
            .and_then(|memory| memory.extract_endpoint.as_deref())
            .and_then(|name| config.endpoints.iter().find(|e| e.name == name))
            // No extraction endpoint of its own: the scout's (#43).
            .or_else(|| config.scout_endpoint())
            .and_then(|e| gertie_providers::AnyProvider::with_endpoints(vec![e.resolve()]).ok())
            .map(|provider| Arc::new(provider) as Arc<dyn gertie_core::Provider>)
            .or_else(|| {
                provider
                    .clone()
                    .map(|provider| provider as Arc<dyn gertie_core::Provider>)
            });
        for (name, tool) in memory_tools(&memory, config.memory_writes()) {
            map.insert(name.into(), tool);
            root_independent.push(name.into());
        }

        // The structured question: the loop intercepts `ask_user`
        // before any tool's run (the answer rides the permission
        // broker, not a tool result), so this stub exists only so the
        // call resolves in the registry and its schema reaches the
        // model. The description is the discipline: the ask is for
        // genuine decision points, not an escape hatch from thinking.
        map.insert("ask_user".into(), Arc::new(gertie_tools::AskUser));
        root_independent.push("ask_user".into());

        // The status column's feed: the model states its goal and next
        // step, the column shows them (issue #33). Read-only, it runs
        // without a card and costs no extra request.
        map.insert("status".into(), Arc::new(gertie_tools::Status));
        root_independent.push("status".into());

        insert_slate_tools(map, &store, &workspace_root);

        // The plan (#69): the loop keeps it, this carries its schema.
        map.insert(
            gertie_core::PLAN_TOOL.into(),
            Arc::new(gertie_tools::PlanTool),
        );
        root_independent.push(gertie_core::PLAN_TOOL.into());

        // MCP servers connect at startup; a server that won't start is a
        // status-line warning, never a failed launch, gertie's local
        // tools carry the session alone if needed.
        let mut mcp_tool_names: Vec<String> = Vec::new();
        if !config.mcp_servers.is_empty() {
            // MCP servers connect in parallel: startup costs the
            // slowest server's own connect time, not the sum. npm-based
            // servers legitimately take tens of seconds to boot,
            // serially, each added one to the wait. Each thread owns
            // its server's config (cheap clones); answers come back
            // through a channel and apply in config order, so the
            // status label reads the same as a serial connect.
            let servers = &config.mcp_servers;
            let results = connect_mcp_servers(servers);
            let map = Arc::get_mut(&mut tools).expect("registry not yet shared");
            for (index, result) in results.into_iter().enumerate() {
                let server = &servers[index];
                match result.expect("every configured server reports") {
                    Ok(mcp_tools) => {
                        let count = mcp_tools.len();
                        for tool in mcp_tools {
                            mcp_tool_names.push(tool.name().to_string());
                            root_independent.push(tool.name().to_string());
                            map.insert(tool.name().to_string(), Arc::new(tool));
                        }
                        label.push_str(&format!(" · mcp:{}×{count}", server.name));
                    }
                    Err(error) => label.push_str(&format!(", ⚠ {error}")),
                }
            }
        }

        // Constructing the provider spins up its tokio runtime; do it
        // once. Every configured endpoint rides the provider, the
        // selected one first, then same-wire endpoints as fallbacks
        // when an endpoint dies before producing content (model names
        // don't translate across wires, so the chain never switches).
        // The preferred endpoint is kept for agent-type model
        // overrides on the same wire. Built above (the memory
        // extraction provider falls back to it); nothing here rebuilds.

        let broker = Arc::new(gertie_core::PermissionBroker::new());
        let session_scope = gertie_core::SessionScope::new();
        let mode_scope = gertie_core::ModeScope::new();
        let sandbox_bash = config.sandbox_on(overlay.as_ref());
        let default_mode = config.resolve_default_mode(overlay.as_ref()).value;

        // read_session: the model's way back into the record a context
        // compaction selected away. Scoped to the front's open session
        //, the same scope worker dispatch uses for lineage, and
        // read-only, so it auto-runs.
        {
            let map = Arc::get_mut(&mut tools).expect("registry not yet shared");
            map.insert(
                "read_session".into(),
                Arc::new(gertie_tools::web::ReadSession::new(
                    store.clone(),
                    session_scope.clone(),
                )),
            );
            root_independent.push("read_session".into());
        }

        // Agent types: each model-invoked type becomes an agent_{name}
        // tool. Construction order is safe either way, worker registries
        // strip every agent_* tool, so workers can never see each other.
        if let (Some(endpoint), Some(leader_provider)) = (&agent_endpoint, &provider) {
            // The shipped registry first; a config `[[agents]]` entry with
            // a matching name replaces the built-in (and may pin its own
            // model or endpoint), extras are added on top. Built-ins
            // inherit the leader provider.
            let (types, type_warnings) = agent_types(&config, endpoint);
            for warning in type_warnings {
                label.push_str(&format!(", ⚠ {warning}"));
            }
            // Build first (borrowing `tools` immutably), insert after.
            let mut additions: Vec<(String, Arc<dyn gertie_core::Tool>)> = Vec::new();
            for target in &types {
                let (worker_provider, context_window) =
                    match worker_backend(target, endpoint, leader_provider) {
                        Ok(backend) => backend,
                        Err(error) => {
                            label.push_str(&format!(
                                ", ⚠ agent {}: {error}",
                                target.agent_type.name
                            ));
                            continue;
                        }
                    };
                let tool = gertie_core::AgentTool::new(
                    target.agent_type.clone(),
                    worker_provider,
                    &tools,
                    snapshots.clone(),
                    broker.clone(),
                    context_window,
                    workspace_root.clone(),
                    Some(store.clone()),
                    session_scope.clone(),
                    mode_scope.clone(),
                    sandbox_bash,
                )
                .with_memory(config.memory_enabled().then(|| Arc::clone(&memory)))
                .with_verify(config.resolve_verify(&workspace_root))
                .with_design(design.settings.clone())
                .with_scout(scout_model(target));
                match &target.endpoint {
                    Some(pinned) if target.scout => label.push_str(&format!(
                        " · agent:{}@{} (scout)",
                        target.agent_type.name, pinned.name
                    )),
                    Some(pinned) => label.push_str(&format!(
                        " · agent:{}@{}",
                        target.agent_type.name, pinned.name
                    )),
                    None => label.push_str(&format!(" · agent:{}", target.agent_type.name)),
                }
                additions.push((tool.name().to_string(), Arc::new(tool)));
            }
            let map = Arc::get_mut(&mut tools).expect("registry not yet shared");
            for (name, tool) in additions {
                map.insert(name, tool);
            }
        }

        // After the workers' registries are cut: a worker has no chat to
        // show the card in.
        insert_propose_skill(
            &mut tools,
            skill_changes.as_ref(),
            &workspace_root,
            &skills_user,
            &session_scope,
            agent_endpoint.as_ref(),
        );

        // The settings panel's snapshot of the effective config.
        let mut settings = crate::settings::SettingsSummary::from_config(&config);
        settings.skills = skills.len();
        if let Some(path) = config_path {
            settings.config_path = Some(path.to_path_buf());
        }
        let live_config = Arc::new(config.clone());
        // What every chat carries: the root-independent tools, minus
        // the one that reads a chat's own session (each chat builds
        // its own).
        let shared: std::collections::HashMap<String, Arc<dyn gertie_core::Tool>> =
            root_independent
                .iter()
                .filter(|name| name.as_str() != "read_session")
                .filter_map(|name| tools.get(name).map(|tool| (name.clone(), tool.clone())))
                .collect();
        let mcp_names: Vec<String> = shared
            .keys()
            .filter(|name| mcp_tool_names.contains(*name))
            .cloned()
            .collect();
        let mcp_servers = config.mcp_servers.clone();

        let boot = Self {
            config,
            config_path: config_path.map(Path::to_path_buf),
            config_error,
            store,
            capability_suffix: label[capability_start..].to_string(),
            skill_count: skills.len(),
            templates: templates.clone(),
            reloaded: std::sync::RwLock::new(Reloaded {
                config: live_config,
                provider,
                agent_endpoint,
                label,
                model_label,
                templates,
                settings: Arc::new(settings),
            }),
            tools,
            shared: std::sync::RwLock::new(shared),
            mcp: std::sync::RwLock::new((mcp_servers, mcp_names)),
            broker,
            session_scope,
            mode_scope,
            sandbox_bash,
            default_mode,
            overlay,
            overlay_error,
            snapshots,
            skill_changes,
            system_prompt,
            instructions,
            memory_index,
            memory: Some(Arc::clone(&memory)),
            memory_extract_provider,
            workspace_root,
            memory_global,
        };
        mark("memory-index+tools");
        boot
    }
    /// Everything a chat needs to move itself to another workspace:
    /// the re-rooted registry, the prompt that names it, and the
    /// per-root config answers. Built by [`Bootstrap::workspace_for_root`].
    pub fn workspace_for_root(&self, root: &Path, scopes: &ChatScopes) -> Result<Switched, String> {
        let root = root
            .canonicalize()
            .map_err(|error| format!("{}: {error}", root.display()))?;
        let config = self.live_config();
        let (overlay, overlay_error) = crate::config::Config::load_project_overlay(&root);
        let mut warnings = Vec::new();
        if let Some(error) = &overlay_error {
            warnings.push(format!("project overlay: {error}"));
        }

        let sandbox_bash = config.sandbox_on(overlay.as_ref());
        let sandbox = config.sandbox_for(&root, overlay.as_ref());
        let mut tools = gertie_tools::builtin_tools_with(&root, sandbox);
        without_repo_map(&mut tools, &self.live_config());
        insert_image_tool(&mut tools, &self.live_config(), &root);
        let design = root_design(
            &config,
            &root,
            overlay.as_ref(),
            self.agent_endpoint().as_ref(),
        );
        insert_show_tool(&mut tools, &root, design.mockups);
        {
            let map = Arc::get_mut(&mut tools).expect("registry not yet shared");
            for (name, tool) in self.shared.read().unwrap().iter() {
                map.insert(name.clone(), tool.clone());
            }
            insert_slate_tools(map, &self.store, &root);
            // This chat's own window back into its record.
            map.insert(
                "read_session".into(),
                Arc::new(gertie_tools::web::ReadSession::new(
                    self.store.clone(),
                    scopes.session.clone(),
                )),
            );
        }
        // Memory's project tier follows the (possibly new) root; the
        // global tier and the sidecar are the boot's shared state.
        let memory = open_memory(&root, self.memory_global.clone(), self.store.clone());
        let memory_index = render_memory_index(&memory);
        {
            let map = Arc::get_mut(&mut tools).expect("registry not yet shared");
            for (name, tool) in memory_tools(&memory, config.memory_writes()) {
                map.insert(name.into(), tool);
            }
        }

        // Skills: the user dir rides along; the project dir is the new
        // root's. The index and the load_skill tool rebuild from the
        // fresh discovery, the prompt must promise what the registry
        // can deliver.
        let skills_user = self.skills_user_dir();
        let builtin_warnings = materialize_builtin_skills(&skills_user, skills_user.parent());
        let (skills, skill_warnings) =
            gertie_tools::skills::discover(&skills_user, &root.join(".gertie/skills"));
        warnings.extend(skill_warnings);
        warnings.extend(builtin_warnings);
        let skill_index = gertie_tools::skills::index_prompt(&skills);
        if !skills.is_empty() {
            let map = Arc::get_mut(&mut tools).expect("registry not yet shared");
            map.insert(
                "load_skill".into(),
                Arc::new(gertie_tools::skills::LoadSkill::new(&skills)),
            );
        }

        // Templates: the same two-root convention as skills.
        let templates_user = self.templates_user_dir();
        let (templates, template_warnings) =
            gertie_tools::templates::discover(&templates_user, &root.join(".gertie/templates"));
        warnings.extend(template_warnings);

        // The private-fetch gate is the new root's overlay's answer,
        // not the startup one the carried tool captured.
        let map = Arc::get_mut(&mut tools).expect("registry not yet shared");
        map.insert(
            "web_fetch".into(),
            Arc::new(gertie_tools::web::WebFetch::new(
                config.resolve_allow_private_fetch(overlay.as_ref()).value,
            )),
        );

        // Agent tools rebuild against the new base, exactly as a
        // worktree tab's do, a worker dispatched from this chat
        // works in the tree the chat works in.
        if let (Some(endpoint), Some(leader_provider)) = (self.agent_endpoint(), self.provider()) {
            let (types, type_warnings) = agent_types(&config, &endpoint);
            warnings.extend(type_warnings);
            let mut additions: Vec<(String, Arc<dyn gertie_core::Tool>)> = Vec::new();
            for target in &types {
                let (worker_provider, context_window) =
                    match worker_backend(target, &endpoint, &leader_provider) {
                        Ok(backend) => backend,
                        Err(error) => {
                            warnings.push(format!("agent {}: {error}", target.agent_type.name));
                            continue;
                        }
                    };
                let tool = gertie_core::AgentTool::new(
                    target.agent_type.clone(),
                    worker_provider,
                    &tools,
                    self.snapshots.clone(),
                    self.broker.clone(),
                    context_window,
                    root.clone(),
                    Some(self.store.clone()),
                    scopes.session.clone(),
                    scopes.mode.clone(),
                    sandbox_bash,
                )
                .with_memory(config.memory_enabled().then(|| Arc::clone(&memory)))
                .with_verify(config.resolve_verify(&root))
                .with_design(design.settings.clone())
                .with_scout(scout_model(target));
                additions.push((tool.name().to_string(), Arc::new(tool)));
            }
            let map = Arc::get_mut(&mut tools).expect("registry not yet shared");
            for (name, tool) in additions {
                map.insert(name, tool);
            }
        }

        insert_propose_skill(
            &mut tools,
            self.skill_changes.as_ref(),
            &root,
            &skills_user,
            &scopes.session,
            self.agent_endpoint().as_ref(),
        );

        // Instructions: the global tier once, the project tier per
        // root. Each sanitized at the entrance (agent.rs's
        // sanitize_untrusted), 2048 characters per file.
        let global = load_global_instructions();
        let project = load_project_instructions(&root);
        let instructions = join_instructions(global.as_deref(), project.as_deref());
        let system_prompt = system_prompt_for(
            &root,
            &skill_index,
            project.as_deref(),
            skills_user.parent(),
        );
        let verify = config.resolve_verify(&root);
        Ok(Switched {
            verify,
            design,
            tools,
            system_prompt,
            instructions,
            memory_index,
            memory: Some(Arc::clone(&memory)),
            memory_extract_provider: self.memory_extract_provider(),
            workspace_root: root,
            config_dir: self
                .config_path
                .clone()
                .and_then(|p| p.parent().map(|d| d.to_path_buf()))
                .or_else(|| crate::voice::config_dir_for(None)),
            templates,
            sandbox_bash,
            warnings,
        })
    }
}

/// How long a skill proposal the user let go keeps its text.
const REJECTED_SKILL_DAYS: i64 = 30;

/// The tool behind `/learn` (#119), where there is a store to propose to.
fn insert_propose_skill(
    tools: &mut gertie_core::ToolRegistry,
    changes: Option<&Arc<gertie_core::SkillChangeStore>>,
    root: &Path,
    skills_user: &Path,
    session: &gertie_core::SessionScope,
    endpoint: Option<&gertie_providers::Endpoint>,
) {
    let Some(changes) = changes else {
        return;
    };
    Arc::get_mut(tools)
        .expect("registry not yet shared")
        .insert(
            gertie_tools::skills::PROPOSE_SKILL.into(),
            Arc::new(gertie_tools::skills::ProposeSkill::new(
                changes.clone(),
                root,
                skills_user,
                session.clone(),
                endpoint.map_or_else(String::new, |endpoint| endpoint.name.clone()),
            )),
        );
}

/// Connects every configured MCP server in parallel: the wait is the
/// slowest server's own connect time, not the sum (npm-based servers
/// take tens of seconds to boot). Each thread owns its server's config;
/// answers come back in config order. The error text is label-ready.
fn connect_mcp_servers(
    servers: &[crate::config::McpServerConfig],
) -> Vec<Option<Result<Vec<gertie_tools::mcp::McpTool>, String>>> {
    let mut results: Vec<Option<Result<Vec<gertie_tools::mcp::McpTool>, String>>> =
        (0..servers.len()).map(|_| None).collect();
    {
        let (tx, rx) = channel();
        for (index, server) in servers.iter().enumerate() {
            let name = server.name.clone();
            let url = server.url.clone();
            let command = server.command.clone();
            let args = server.args.clone();
            let timeout = server.timeout();
            let env: Vec<(String, String)> = server
                .env
                .iter()
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect();
            let tx = tx.clone();
            let spawned = std::thread::Builder::new()
                .name(format!("mcp-{name}-connect"))
                .spawn(move || {
                    // The error text is label-ready: connect
                    // failures already name the server; the
                    // others are given its name here.
                    let connected = match (&url, &command) {
                        (Some(url), _) => {
                            gertie_tools::mcp::McpClient::connect_url(&name, url, timeout)
                        }
                        (None, Some(command)) => gertie_tools::mcp::McpClient::connect(
                            &name, command, &args, &env, timeout,
                        ),
                        (None, None) => Err(format!("mcp {name}: needs a url or a command")),
                    };
                    let result = match connected {
                        Ok(client) => match Arc::new(client).list_tools() {
                            Ok(mcp_tools) => Ok(mcp_tools),
                            Err(error) => Err(format!("mcp {name}: {error}")),
                        },
                        Err(error) => Err(error),
                    };
                    let _ = tx.send((index, result));
                });
            if let Err(error) = spawned {
                results[index] = Some(Err(format!("mcp {}: {error}", server.name)));
            }
        }
        drop(tx); // the iteration ends when every thread has answered
        for (index, result) in rx {
            results[index] = Some(result);
        }
    }
    results
}

/// One tier pair's store: the project tier under `root`, the shared
/// global tier, the session store's sidecar, synced now. Writers are
/// serialized by the store's own file lock, so every tab's store over
/// one root can write safely.
fn open_memory(
    root: &Path,
    global: PathBuf,
    store: Arc<gertie_core::SessionStore>,
) -> Arc<gertie_core::MemoryStore> {
    let memory = Arc::new(gertie_core::MemoryStore::open(
        root.join(".gertie/memory"),
        global,
        store,
    ));
    memory
        .sync()
        .unwrap_or_else(|error| eprintln!("warning: memory sync: {error}"));
    memory
}

/// The three memory tools over one store, by registry name: the file
/// tool (full or view-only per the endpoint, #42), search, and the
/// structured write path (#35).
fn memory_tools(
    memory: &Arc<gertie_core::MemoryStore>,
    writes: bool,
) -> [(&'static str, Arc<dyn gertie_core::Tool>); 3] {
    [
        ("memory", memory_tool(memory, writes)),
        (
            "search_memory",
            Arc::new(gertie_tools::memory::SearchMemory::new(Arc::clone(memory))),
        ),
        (
            "remember",
            Arc::new(gertie_tools::memory::Remember::new(Arc::clone(memory))),
        ),
    ]
}

/// The memory index, rendered once per boot/switch and frozen: the
/// caller hands the string to every turn of a session and never
/// re-renders mid-session (cache discipline). An empty store renders
/// no index at all: a session without memory pays nothing.
fn render_memory_index(memory: &gertie_core::MemoryStore) -> Option<String> {
    let index = memory.render_index(600);
    (index != "# Memory\n").then_some(index)
}

/// The memory tool for the endpoint in force (#42): full file commands,
/// or view only with remember as the one write path.
/// The repo map off (`[repo_map] enabled = false`) takes its tool with
/// it: a comparison without the map must not keep half of it.
/// Registers `generate_image` when an image endpoint resolves. Root-bound
/// on purpose: the picture is saved under the workspace it was asked for
/// in, so the tool rebuilds with every root rather than riding `shared`
/// like the root-independent web tools. Absent an image endpoint the tool
/// is still registered but [`offered`](gertie_core::Tool::offered) is
/// false, so it never enters a turn's tool list, the same
/// gracefully-disabled shape `web_search` keeps.
fn insert_image_tool(
    tools: &mut gertie_core::ToolRegistry,
    config: &crate::config::Config,
    root: &Path,
) {
    let endpoint =
        config
            .resolve_image_endpoint()
            .map(|endpoint| gertie_tools::imagegen::ImageEndpoint {
                base_url: endpoint.base_url,
                model: endpoint.model,
                api_key: endpoint.api_key,
                wire: endpoint.wire.as_str().to_string(),
            });
    let map = Arc::get_mut(tools).expect("registry not yet shared");
    map.insert(
        "generate_image".into(),
        Arc::new(gertie_tools::imagegen::GenerateImage::new(endpoint, root)),
    );
}

fn without_repo_map(tools: &mut gertie_core::ToolRegistry, config: &crate::config::Config) {
    if config.repo_map_budget().is_none()
        && let Some(map) = Arc::get_mut(tools)
    {
        map.remove("repo_map");
    }
}

fn memory_tool(memory: &Arc<gertie_core::MemoryStore>, writes: bool) -> Arc<dyn gertie_core::Tool> {
    if writes {
        Arc::new(gertie_tools::memory::Memory::new(memory.clone()))
    } else {
        Arc::new(gertie_tools::memory::Memory::view_only(memory.clone()))
    }
}

/// The global memory tier's root. The session store's open has already
/// proved the data dir exists (gertie refuses to run without
/// persistence), so the fallback is unreachable in practice and harmless
/// when reached: a temp dir, never the repo.
fn memory_global_root() -> PathBuf {
    crate::config::Config::data_dir()
        .map(|dir| dir.join("memory"))
        .unwrap_or_else(|| std::env::temp_dir().join("gertie-memory"))
}

/// The always-layer: AGENTS.md files read at session start and
/// injected as framing for every request of the session. The global
/// tier is the user's posture; the project tier is the repo's policy
/// and may arrive from a clone, so both pass through the same
/// sanitizer as MCP and skill text. Absent files are normal; an
/// unreadable one is skipped silently.
fn load_instructions(root: &Path) -> Option<String> {
    join_instructions(
        load_global_instructions().as_deref(),
        load_project_instructions(root).as_deref(),
    )
}

fn load_global_instructions() -> Option<String> {
    let path = crate::config::Config::path()
        .and_then(|config| config.parent().map(|parent| parent.join("AGENTS.md")))?;
    std::fs::read_to_string(&path).ok()
}

fn load_project_instructions(root: &Path) -> Option<String> {
    let canonical = root
        .canonicalize()
        .ok()
        .unwrap_or_else(|| root.to_path_buf());
    let path = canonical.join("AGENTS.md");
    if !path.is_file() {
        return None;
    }
    std::fs::read_to_string(&path).ok()
}

/// Each tier is sanitized and capped on its own (the same
/// `INSTRUCTIONS_CAP` a nested directory file gets), so a long global
/// file never crowds the project's rules out of the join.
fn join_instructions(global: Option<&str>, project: Option<&str>) -> Option<String> {
    let mut joined = String::new();
    for text in [global, project].into_iter().flatten() {
        let clean = gertie_core::agent::sanitize_untrusted(text, gertie_core::INSTRUCTIONS_CAP);
        joined.push_str("## Instructions\n\n");
        joined.push_str(clean.trim_end());
        joined.push('\n');
    }
    if joined.is_empty() {
        return None;
    }
    Some(joined)
}

/// The provider over every configured endpoint (selected first, then
/// same-wire fallbacks), plus the preferred endpoint for agent-type
/// model overrides. Shared by `load` and `reload`, an endpoint
/// switch must produce exactly what a restart would have.
fn provider_chain(
    config: &crate::config::Config,
) -> (Option<Arc<AnyProvider>>, Option<gertie_providers::Endpoint>) {
    let all_endpoints = config.chat_chain();
    let agent_endpoint = all_endpoints.first().cloned();
    let selected_wire = all_endpoints
        .first()
        .map(|endpoint| endpoint.wire.clone())
        .unwrap_or_default();
    let chain: Vec<gertie_providers::Endpoint> = all_endpoints
        .into_iter()
        .filter(|endpoint| endpoint.wire == selected_wire)
        .collect();
    let provider = match chain.first() {
        Some(_) => gertie_providers::AnyProvider::with_endpoints(chain)
            .map(Arc::new)
            .map_err(|error| eprintln!("warning: endpoint setup failed: {error}"))
            .ok(),
        None => None,
    };
    (provider, agent_endpoint)
}

/// An agent type plus the endpoint its worker talks to. `None` = the
/// leader's provider (built-ins, and config agents that pin nothing);
/// `Some` = a dedicated single-endpoint provider, a model override on
/// the leader's endpoint, or a pin to a different configured endpoint
/// (a different provider or wire) entirely.
struct AgentTarget {
    agent_type: gertie_core::AgentType,
    endpoint: Option<gertie_providers::Endpoint>,
    /// Routed to the scout endpoint (#43), not pinned by the user.
    scout: bool,
}

/// The built-in types that run on the scout when one is set (#43):
/// reading and searching, whose reports cite what they found.
const SCOUT_TYPES: [&str; 2] = ["explore", "librarian"];

/// The shipped agent types first; a config `[[agents]]` entry with a
/// matching name replaces the built-in (and may pin its own model or
/// endpoint), extras are added on top. A pin to an endpoint that isn't
/// configured is a warning and the entry is skipped, the built-in
/// keeps its slot, because a council member that silently answers as
/// some other model is worse than a missing one. Warnings come back
/// for the caller to surface.
fn agent_types(
    config: &crate::config::Config,
    leader_endpoint: &gertie_providers::Endpoint,
) -> (Vec<AgentTarget>, Vec<String>) {
    let mut warnings = Vec::new();
    let mut types: Vec<AgentTarget> = gertie_core::builtin_agent_types()
        .into_iter()
        .map(|agent_type| AgentTarget {
            agent_type,
            endpoint: None,
            scout: false,
        })
        .collect();
    // The scout (#43): the built-in reading types run on it, unless a
    // config entry of the same name replaces them below.
    if let Some(scout) = config.scout_endpoint() {
        let scout = scout.resolve();
        for target in &mut types {
            if SCOUT_TYPES.contains(&target.agent_type.name.as_str()) {
                target.endpoint = Some(scout.clone());
                target.scout = true;
            }
        }
    }
    warnings.extend(config.scout_warning());
    // The critic's own endpoint (#172): the built-in agent, elsewhere.
    if let Some(name) = config
        .design
        .as_ref()
        .and_then(|design| design.critic.as_ref())
    {
        let named = config
            .endpoints
            .iter()
            .find(|endpoint| &endpoint.name == name && !endpoint.is_image_output());
        match named {
            Some(endpoint) => {
                for target in &mut types {
                    if target.agent_type.name == "design" {
                        target.endpoint = Some(endpoint.resolve());
                    }
                }
            }
            None => warnings.push(format!(
                "[design] critic {name:?} is not a configured chat endpoint, using the chat's model"
            )),
        }
    }
    for agent in &config.agents {
        if agent.invocation == crate::config::Invocation::User {
            // Registered later, when UI dispatch exists.
            continue;
        }
        let endpoint = match &agent.endpoint {
            Some(name) => match config
                .endpoints
                .iter()
                .find(|e| &e.name == name && !e.is_image_output())
            {
                Some(endpoint_config) => {
                    let mut resolved = endpoint_config.resolve();
                    if let Some(model) = &agent.model {
                        resolved.model = model.clone();
                    }
                    Some(resolved)
                }
                None => {
                    let named = config.endpoints.iter().find(|e| &e.name == name);
                    warnings.push(match named {
                        Some(_) => format!(
                            "agent {}: endpoint {name:?} is an image model, skipping",
                            agent.name
                        ),
                        None => format!(
                            "agent {}: endpoint {name:?} is not configured, skipping",
                            agent.name
                        ),
                    });
                    continue;
                }
            },
            None => agent.model.clone().map(|model| gertie_providers::Endpoint {
                model,
                ..leader_endpoint.clone()
            }),
        };
        let agent_type = gertie_core::AgentType {
            name: agent.name.clone(),
            description: agent.description.clone(),
            system_prompt: agent.prompt.clone().unwrap_or_else(|| {
                "You are a focused subagent. You have your own tools \
                 and context; the leader sees only your final report. \
                 Work exactly within the brief, verify what you build, \
                 and report honestly."
                    .into()
            }),
            tools: agent.tools.clone(),
        };
        let entry = AgentTarget {
            agent_type,
            endpoint,
            scout: false,
        };
        match types.iter_mut().find(|t| t.agent_type.name == agent.name) {
            Some(slot) => *slot = entry,
            None => types.push(entry),
        }
    }
    (types, warnings)
}

/// The scout's model name, for its reports, when the target runs on it.
fn scout_model(target: &AgentTarget) -> Option<String> {
    target
        .scout
        .then(|| {
            target
                .endpoint
                .as_ref()
                .map(|endpoint| endpoint.model.clone())
        })
        .flatten()
}

/// What a dispatched worker talks to: its provider and the context
/// window its compaction should assume. A pinned worker gets exactly
/// its own endpoint, no fallback chain, so a council member fails
/// loudly instead of quietly answering as some other model.
fn worker_backend(
    target: &AgentTarget,
    leader_endpoint: &gertie_providers::Endpoint,
    leader_provider: &Arc<AnyProvider>,
) -> Result<(Arc<dyn gertie_core::Provider>, Option<u64>), String> {
    match &target.endpoint {
        Some(endpoint) => {
            let provider = gertie_providers::AnyProvider::with_endpoints(vec![endpoint.clone()])
                .map_err(|error| error.to_string())?;
            Ok((Arc::new(provider), endpoint.context_window))
        }
        None => Ok((leader_provider.clone(), leader_endpoint.context_window)),
    }
}

/// The voice block: always on, part of every request. This is what
/// keeps chat replies from reading like chatbot output, the writing
/// skill carries the full discipline for kept prose, but a two-line
/// answer never loads a skill, so the default lives here.
const VOICE_SECTION: &str = "## Voice\n\n\
     Write like a person, not a press release. Lead with the answer; keep \
     the reasoning that would change the reader's decision. No staged \
     openers (\"Let's dive in\", \"Great question\") and no closers (\"I \
     hope this helps\"). No \"it's not X, it's Y\" contrasts. No forced \
     triples. No bold labels on list items; headings in sentence case. \
     Plain verbs (is, has, not \"serves as\", \"boasts\"). Specifics beat \
     significance: a fact, never a testament. Vary sentence length. \
     Punctuation rules (dashes, colons) come from the user's voice rules \
     below when present. For prose the reader will keep (docs, READMEs, \
     commit messages, posts), load the writing skill.";

/// The system prompt: identity, the one policy paragraph the model
/// must know, the voice block, the skill index. Terse by the two-loads
/// rule, every line is context paid on every turn.
fn system_prompt_for(
    root: &Path,
    skill_index: &str,
    instructions: Option<&str>,
    user_config_dir: Option<&Path>,
) -> Option<String> {
    // The permission-mode sentence is appended per round by `agent_loop`
    // from the live mode (`permission_mode_prompt`), never hardcoded here.
    let mut prompt = format!(
        "You are Gertie, a coding agent working in {}.\n\
         Write code, run the tests, report plainly.",
        root.display()
    );
    prompt.push_str("\n\n");
    prompt.push_str(VOICE_SECTION);
    if let Some(block) = crate::voice::voice_block(user_config_dir, root) {
        prompt.push_str("\n\n");
        prompt.push_str(&block);
    }
    prompt.push_str("\n\n");
    prompt.push_str(gertie_core::ROUNDS_SECTION);
    // The status tool feeds the live column beside the transcript:
    // without a nudge the model never discovers it (the hand test
    // found NEXT empty on a real session). Call when the goal
    // sharpens or the next step changes, not per-turn boilerplate.
    prompt.push_str(
        "\n\nAs you work, call the `status` tool whenever your goal \
         sharpens or your next step changes (goal: what you're doing \
         and why; next: what you'll do after the current step). It is \
         cheap, read-only, and keeps the user's status column honest; \
         skip it if the goal hasn't changed. Send it in the same reply \
         as your next tool call, never in a reply of its own.",
    );
    if !skill_index.is_empty() {
        prompt.push_str("\n\n");
        prompt.push_str(skill_index);
    }
    if instructions.is_some() {
        prompt.push_str("\n\n");
        prompt.push_str("Instructions loaded from AGENTS.md; they bind this session.");
    }
    Some(prompt)
}

/// The built-in writing skill, embedded at compile time and
/// materialized into the user skills dir on launch, write-if-absent,
/// so from the first run the file is the user's to edit or shadow
/// (a project skill named `writing` overrides it, same rule as for
/// any other skill). Same posture as the starter config.toml.
const WRITING_SKILL: &str = include_str!("skills/writing/SKILL.md");
const COUNCIL_SKILL: &str = include_str!("skills/council/SKILL.md");
const EXPLAIN_TEMPLATE: &str = include_str!("templates/explain.md");
const COMMIT_TEMPLATE: &str = include_str!("templates/commit.md");

/// Writes the built-in templates if absent, same write-if-absent
/// contract as the writing skill: a user edit is theirs, and survives
/// every launch. Returns warnings, never a failed launch.
fn materialize_builtin_templates(templates_user: &Path) -> Vec<String> {
    let mut warnings = Vec::new();
    for (name, contents) in [
        ("explain.md", EXPLAIN_TEMPLATE),
        ("commit.md", COMMIT_TEMPLATE),
    ] {
        let file = templates_user.join(name);
        if file.exists() {
            continue;
        }
        if let Err(error) =
            std::fs::create_dir_all(templates_user).and_then(|_| std::fs::write(&file, contents))
        {
            warnings.push(format!("built-in {name} template: {error}"));
        }
    }
    warnings
}

/// Write-if-absent materialization of one built-in skill directory,
/// same contract as the starter config.toml: the user's edit (or a
/// project shadow) is theirs and survives every launch. Returns
/// warnings, never a failed launch.
fn materialize_skill(skills_user: &Path, name: &str, contents: &str) -> Vec<String> {
    let dir = skills_user.join(name);
    let skill_file = dir.join("SKILL.md");
    if let Err(error) = std::fs::create_dir_all(&dir) {
        return vec![format!("built-in {name} skill: {error}")];
    }
    if !skill_file.exists()
        && let Err(error) = std::fs::write(&skill_file, contents)
    {
        return vec![format!("built-in {name} skill: {error}")];
    }
    vec![]
}

/// Writes the built-in skills if absent. Removes any stale
/// `skills/writing/voice.md` cache copy from before #187: `voice.md` now
/// rides directly in the system prompt so it can never go stale behind a
/// skill the model is not told to load for chat. Returns warnings, never a
/// failed launch.
fn materialize_builtin_skills(skills_user: &Path, user_config_dir: Option<&Path>) -> Vec<String> {
    let _ = user_config_dir;
    let mut warnings = materialize_skill(skills_user, "writing", WRITING_SKILL);
    warnings.extend(materialize_skill(skills_user, "council", COUNCIL_SKILL));

    let cache = skills_user.join("writing/voice.md");
    if let Err(error) = std::fs::remove_file(&cache)
        && error.kind() != std::io::ErrorKind::NotFound
    {
        warnings.push(format!("stale voice sample removal: {error}"));
    }
    warnings
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn the_writing_skill_materializes_once_and_is_the_users_after() {
        let dir = tempdir().unwrap();
        let skills_user = dir.path().join("skills");

        let warnings = materialize_builtin_skills(&skills_user, None);
        assert!(warnings.is_empty(), "{warnings:?}");
        let skill_file = skills_user.join("writing/SKILL.md");
        let first = std::fs::read_to_string(&skill_file).unwrap();
        assert!(first.starts_with("---"), "parse_skill demands frontmatter");
        assert!(first.contains("name: writing"));
        let council_file = skills_user.join("council/SKILL.md");
        assert!(
            council_file.exists()
                && std::fs::read_to_string(&council_file)
                    .unwrap()
                    .contains("name: council"),
            "council materialized alongside"
        );

        // Discovery picks the built-in up like any other skill.
        let (skills, _) =
            gertie_tools::skills::discover(&skills_user, &dir.path().join(".gertie/skills"));
        let writing = skills.iter().find(|skill| skill.name == "writing");
        assert!(writing.is_some(), "built-in writing skill not discovered");
        assert!(!writing.unwrap().description.is_empty());

        // A user edit survives the next launch.
        std::fs::write(&skill_file, "mine").unwrap();
        let warnings = materialize_builtin_skills(&skills_user, None);
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(std::fs::read_to_string(&skill_file).unwrap(), "mine");
    }

    #[test]
    fn materialize_removes_stale_voice_cache_without_creating_one() {
        let dir = tempdir().unwrap();
        let config_dir = dir.path().join("config");
        let skills_user = dir.path().join("skills");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::create_dir_all(skills_user.join("writing")).unwrap();
        let cache = skills_user.join("writing/voice.md");
        std::fs::write(&cache, "old cached voice").unwrap();
        std::fs::write(config_dir.join("voice.md"), "No em dashes.").unwrap();

        let warnings = materialize_builtin_skills(&skills_user, Some(&config_dir));
        assert!(warnings.is_empty(), "{warnings:?}");
        assert!(!cache.exists(), "stale cache removed, never refreshed");

        let prompt =
            system_prompt_for(Path::new("/w"), "", None, Some(config_dir.as_path())).unwrap();
        assert!(prompt.contains("No em dashes."));
        assert!(prompt.contains("## Voice rules from the user"));
    }

    #[test]
    fn the_system_prompt_always_carries_the_voice() {
        assert!(!VOICE_SECTION.contains("at most one per paragraph"));
        let prompt = system_prompt_for(Path::new("/w"), "", None, None).unwrap();
        assert!(prompt.contains("## Voice"));
        assert!(!prompt.contains("## Voice rules from the user"));
        assert!(prompt.contains(gertie_core::ROUNDS_SECTION));

        let prompt =
            system_prompt_for(Path::new("/w"), "## Skills\n\n- **x**, y\n", None, None).unwrap();
        assert!(prompt.contains("## Voice"));
        assert!(prompt.contains("**x**"));
    }

    #[test]
    fn user_and_project_voice_blocks_land_in_order_and_cap_chars() {
        let tmp = tempdir().unwrap();
        let config_dir = tmp.path().join("config");
        let root = tmp.path().join("ws");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::create_dir_all(root.join(".gertie")).unwrap();

        std::fs::write(config_dir.join("voice.md"), "   \n").unwrap();
        std::fs::write(root.join(".gertie/voice.md"), "\n\t").unwrap();
        let plain = system_prompt_for(&root, "", None, Some(&config_dir)).unwrap();
        assert!(!plain.contains("## Voice rules from the user"));

        std::fs::write(
            config_dir.join("voice.md"),
            "No em dashes. Not in prose, not in lists, not in commit messages.\nGo easy on colons.",
        )
        .unwrap();
        std::fs::write(
            root.join(".gertie/voice.md"),
            "project rule: short sentences",
        )
        .unwrap();
        let prompt = system_prompt_for(&root, "", None, Some(&config_dir)).unwrap();
        let u = prompt.find("No em dashes.").unwrap();
        let p = prompt.find("project rule: short sentences").unwrap();
        assert!(u < p);
        assert!(prompt.contains("Go easy on colons."));
        assert!(prompt.contains("overrides the user file above"));

        let big = "é".repeat(crate::voice::VOICE_MAX_CHARS + 50);
        std::fs::write(config_dir.join("voice.md"), &big).unwrap();
        let prompt = system_prompt_for(&root, "", None, Some(&config_dir)).unwrap();
        assert!(prompt.contains("(voice.md truncated)"));
        assert!(!prompt.contains(&big));
    }

    #[test]
    fn instructions_get_a_pointer_in_the_prompt_but_never_contents() {
        let plain = system_prompt_for(Path::new("/w"), "", None, None).unwrap();
        let loaded = system_prompt_for(Path::new("/w"), "", Some("no em dashes"), None).unwrap();
        assert!(!plain.contains("Instructions loaded"));
        assert!(loaded.contains("Instructions loaded from AGENTS.md"));
        // The contents ride the injected block, never the static prompt:
        // the pointer stays byte-stable regardless of what the files say.
        assert!(!loaded.contains("no em dashes"));
    }

    #[test]
    fn the_loader_joins_tiers_and_sanitizes() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();

        // Both absent: nothing.
        assert_eq!(load_instructions(root), None);

        // Project tier only.
        std::fs::write(root.join("AGENTS.md"), "be terse\n").unwrap();
        assert_eq!(
            load_instructions(root).unwrap(),
            "## Instructions\n\nbe terse\n"
        );

        // An unreadable project file is skipped, silently. A
        // directory where the file belongs exercises that arm in any
        // environment (permission bits prove nothing under root, the
        // container's test user, so the chmod route is out).
        std::fs::remove_file(root.join("AGENTS.md")).unwrap();
        std::fs::create_dir(root.join("AGENTS.md")).unwrap();
        assert_eq!(load_instructions(root), None);

        // The global tier is the user's config dir; the join shape is
        // covered through join_instructions directly.
        let joined = join_instructions(Some("global rules"), Some("project rules")).unwrap();
        assert!(joined.starts_with("## Instructions\n\nglobal rules\n"));
        assert!(joined.contains("## Instructions\n\nproject rules\n"));
        // Invisible characters are stripped at the entrance, same as
        // MCP and skill text.
        let dirty = join_instructions(Some("a\u{200B}b"), None).unwrap();
        assert_eq!(dirty, "## Instructions\n\nab\n");
        // The cap is per file: a global file at the cap leaves the
        // project's rules whole.
        let long = "g".repeat(5000);
        let capped = join_instructions(Some(&long), Some("project rules")).unwrap();
        assert!(capped.contains("project rules"));
        assert_eq!(capped.matches('g').count(), gertie_core::INSTRUCTIONS_CAP);
    }

    /// Council seats resolve to their pinned endpoint; a pin to an
    /// endpoint that isn't configured warns and keeps the built-in.
    #[test]
    fn agent_pins_resolve_or_warn() {
        let mut config = crate::config::Config::default();
        config.endpoints.push(crate::config::EndpointConfig {
            stall_timeout_secs: None,
            fallback: None,
            reasoning_effort: None,
            name: "anthropic".into(),
            base_url: "https://api.anthropic.com".into(),
            model: "claude-opus-4-6".into(),
            wire: Some("anthropic".into()),
            api_key: None,
            api_key_env: Some("ANTHROPIC_API_KEY".into()),
            context_window: Some(200_000),
            memory_writes: None,
            tool_guidance: None,
            vision: None,
            workspace_state: None,
            output: None,
        });
        let mut seat = crate::config::AgentConfig {
            name: "council-anthropic".into(),
            description: "Use when a council review runs.".into(),
            invocation: Default::default(),
            model: None,
            endpoint: Some("anthropic".into()),
            prompt: None,
            tools: None,
        };
        config.agents.push(seat.clone());
        seat.name = "review".into(); // replaces the built-in…
        seat.endpoint = Some("nowhere".into()); // …but the pin is broken
        config.agents.push(seat);
        config.agents.push(crate::config::AgentConfig {
            name: "cheap-explore".into(),
            description: "Use for cheap exploration.".into(),
            invocation: Default::default(),
            model: Some("glm-5.3-flash".into()),
            endpoint: None,
            prompt: None,
            tools: None,
        });

        let leader = gertie_providers::Endpoint {
            stall_timeout: None,
            reasoning_effort: None,
            name: "ppq".into(),
            base_url: "https://api.ppq.ai/v1".into(),
            model: "glm-5.3-flash".into(),
            api_key: None,
            context_window: Some(1_000_000),
            wire: Default::default(),
            vision: true,
        };

        let (types, warnings) = agent_types(&config, &leader);

        // The good seat: pinned to its endpoint, wire included.
        let seat = types
            .iter()
            .find(|t| t.agent_type.name == "council-anthropic")
            .expect("seat present");
        let pinned = seat.endpoint.as_ref().expect("seat pinned");
        assert_eq!(pinned.name, "anthropic");
        assert_eq!(pinned.model, "claude-opus-4-6");

        // A model-only override swaps the model on the leader's endpoint.
        let cheap = types
            .iter()
            .find(|t| t.agent_type.name == "cheap-explore")
            .expect("extra present");
        let pinned = cheap.endpoint.as_ref().expect("model pin");
        assert_eq!(pinned.name, "ppq");
        assert_eq!(pinned.model, "glm-5.3-flash");

        // The broken pin: a warning, and the built-in review keeps its
        // slot on the leader's provider, never a silent substitute.
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("agent review") && w.contains("nowhere")),
            "warning names the agent and the endpoint: {warnings:?}"
        );
        let review = types
            .iter()
            .find(|t| t.agent_type.name == "review")
            .expect("built-in kept");
        assert!(review.endpoint.is_none(), "built-in unpinned");
    }

    /// #43: with a scout, the built-in reading types run on it, a
    /// config entry of the same name still wins, and the rest stay on
    /// the leader. Without one, nothing moves.
    #[test]
    fn a_scout_takes_the_reading_workers_and_nothing_else() {
        let leader = gertie_providers::Endpoint {
            stall_timeout: None,
            reasoning_effort: None,
            name: "main".into(),
            base_url: "https://api.example/v1".into(),
            model: "big".into(),
            api_key: None,
            context_window: None,
            wire: Default::default(),
            vision: true,
        };
        let config = |routing: &str, agents: &str| {
            toml::from_str::<crate::config::Config>(&format!(
                "[[endpoints]]\nname = \"main\"\nbase_url = \"https://api.example/v1\"\n\
                 model = \"big\"\n\n[[endpoints]]\nname = \"cheap\"\n\
                 base_url = \"http://127.0.0.1:8080/v1\"\nmodel = \"small\"\n\n{routing}\n{agents}"
            ))
            .unwrap()
        };
        let pinned = |types: &[AgentTarget], name: &str| {
            let target = types
                .iter()
                .find(|target| target.agent_type.name == name)
                .unwrap();
            (
                target
                    .endpoint
                    .as_ref()
                    .map(|endpoint| endpoint.model.clone()),
                target.scout,
            )
        };

        let (types, warnings) = agent_types(
            &config("[routing]\nscout_endpoint = \"cheap\"", ""),
            &leader,
        );
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(pinned(&types, "explore"), (Some("small".into()), true));
        assert_eq!(pinned(&types, "librarian"), (Some("small".into()), true));
        for name in ["plan", "implement", "test", "review", "debug", "research"] {
            assert_eq!(pinned(&types, name), (None, false), "{name}");
        }
        assert_eq!(
            scout_model(
                types
                    .iter()
                    .find(|t| t.agent_type.name == "explore")
                    .unwrap()
            ),
            Some("small".into())
        );

        // The user's own explore replaces the built-in, scout and all.
        let (types, _) = agent_types(
            &config(
                "[routing]\nscout_endpoint = \"cheap\"",
                "[[agents]]\nname = \"explore\"\ndescription = \"mine\"",
            ),
            &leader,
        );
        assert_eq!(pinned(&types, "explore"), (None, false));

        // No scout: exactly as before.
        let (types, warnings) = agent_types(&config("", ""), &leader);
        assert!(warnings.is_empty());
        assert!(
            types
                .iter()
                .all(|target| target.endpoint.is_none() && !target.scout)
        );

        // The critic (#172) moves the design agent whole: its own
        // prompt and its read-only tools come along.
        let (types, warnings) = agent_types(&config("[design]\ncritic = \"cheap\"", ""), &leader);
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(pinned(&types, "design").0.as_deref(), Some("small"));
        assert!(pinned(&types, "explore").0.is_none());
        let critic = types
            .iter()
            .find(|target| target.agent_type.name == "design")
            .unwrap();
        assert!(critic.agent_type.system_prompt.contains("Your report"));
        let tools = critic.agent_type.tools.as_ref().unwrap();
        assert!(!tools.iter().any(|tool| tool == "edit_file"));
        let (types, warnings) = agent_types(&config("[design]\ncritic = \"gone\"", ""), &leader);
        assert!(
            warnings
                .iter()
                .any(|warning| warning.contains("critic \"gone\""))
        );
        assert!(pinned(&types, "design").0.is_none());

        // A scout that names nothing: a warning, and no routing.
        let (types, warnings) =
            agent_types(&config("[routing]\nscout_endpoint = \"gone\"", ""), &leader);
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("scout_endpoint \"gone\""))
        );
        assert!(types.iter().all(|target| !target.scout));
    }
}
