//! Settings: the live configuration, visible and editable in-app.
//! The config file stays the single source of truth: the panel edits
//! it in place through `toml_edit` (comments and unknown keys
//! preserved, see `config::ConfigEdits`), then the workspace reloads
//! the bootstrap and every open chat takes the new config at once,
//! a running turn at its next round. The theme choice is UI state, not
//! configuration: it lives in its own file under the data dir, never
//! in the user's config.toml.

use gpui_kit::component::ThemeMode;
use serde_json::json;
use std::path::PathBuf;

/// One configured endpoint as the panel shows it.
#[derive(Clone)]
pub struct EndpointInfo {
    pub name: String,
    pub model: String,
    /// The selected/default endpoint.
    pub active: bool,
    pub key_resolved: bool,
}

/// A snapshot of the effective configuration, computed once at startup.
#[derive(Clone)]
pub struct SettingsSummary {
    pub endpoints: Vec<EndpointInfo>,
    /// Landlock sandbox for bash children, as resolved (the user's
    /// config, else the repo overlay's, else off).
    pub sandbox: bool,
    /// Where the sandbox setting came from: the label beside the
    /// switch.
    pub sandbox_origin: crate::config::Origin,
    /// Search backend in force ("brave", "searxng", or "none").
    pub search: String,
    /// Long-term memory in force (extraction + dreaming gate) and
    /// where the answer came from, the switch's label beside it.
    pub memory_enabled: bool,
    pub memory_origin: crate::config::Origin,
    /// The dreaming cadence in force (default 7).
    pub memory_dream_days: u64,
    pub memory_auto_apply: gertie_core::memory_turn::AutoTier,
    pub remote: crate::config::RemoteConfig,
    pub mcp_servers: Vec<String>,
    pub skills: usize,
    /// Model-invocable agent type names.
    pub agents: Vec<String>,
    /// New sessions' starting permission mode, as resolved.
    pub default_mode: gertie_core::PermissionMode,
    /// Auto-settle's idle threshold in days (None = off).
    pub auto_settle_days: Option<u64>,
    /// The workspace check in force: Some("") = off, None = inferred.
    pub verify: Option<Option<String>>,
    /// The repo map: on/off and its framing budget (default 500).
    pub repo_map_enabled: bool,
    pub repo_map_budget: usize,
    /// Memory's frozen-index token budget (None = the built-in default).
    pub memory_index_budget: Option<usize>,
    /// Where the config lives, for the "go change it" footer.
    pub config_path: Option<PathBuf>,
}

impl SettingsSummary {
    /// Reads the effective config. Both the config error path and an
    /// empty config degrade to an honest "nothing configured" panel.
    pub fn from_config(config: &crate::config::Config) -> Self {
        let endpoints = config
            .endpoints
            .iter()
            .map(|endpoint| {
                let selected = config
                    .selected_endpoint()
                    .map(|selected| selected.name == endpoint.name)
                    .unwrap_or(false);
                EndpointInfo {
                    name: endpoint.name.clone(),
                    model: endpoint.model.clone(),
                    active: selected,
                    key_resolved: endpoint.resolve().api_key.is_some(),
                }
            })
            .collect();
        let search = config
            .search
            .as_ref()
            .map(|search| search.backend.clone())
            .unwrap_or_else(|| "none".into());
        Self {
            endpoints,
            sandbox: config.security.sandbox_bash.unwrap_or(false),
            // Honest until the bootstrap resolves it against the
            // repo's overlay (it always does, load and reload).
            sandbox_origin: crate::config::Origin::Default,
            memory_enabled: config.memory_enabled(),
            memory_origin: crate::config::Origin::Default,
            memory_dream_days: config.memory_dream_days(),
            memory_auto_apply: config.memory_auto_tier(),
            remote: config.remote.clone(),
            search,
            mcp_servers: config
                .mcp_servers
                .iter()
                .map(|server| server.name.clone())
                .collect(),
            skills: 0, // filled in by bootstrap after discovery
            agents: config
                .agents
                .iter()
                .filter(|agent| agent.invocation == crate::config::Invocation::Model)
                .map(|agent| match &agent.endpoint {
                    // A pinned worker announces where it answers from;
                    // a council seat is meaningless without its endpoint.
                    Some(endpoint) => format!("{}@{}", agent.name, endpoint),
                    None => agent.name.clone(),
                })
                .collect(),
            default_mode: config
                .permissions
                .default_mode
                .unwrap_or(gertie_core::PermissionMode::Supervised),
            auto_settle_days: config.auto_settle_days,
            verify: config.verify.as_ref().map(|verify| verify.command.clone()),
            repo_map_enabled: config
                .repo_map
                .as_ref()
                .and_then(|map| map.enabled)
                .unwrap_or(true),
            repo_map_budget: config
                .repo_map
                .as_ref()
                .and_then(|map| map.budget_tokens)
                .unwrap_or(crate::config::DEFAULT_REPO_MAP_TOKENS),
            memory_index_budget: config
                .memory
                .as_ref()
                .and_then(|memory| memory.index_budget),
            config_path: crate::config::Config::path(),
        }
    }
}

/// UI state (the theme, motion), persisted separately from the user's
/// config.toml.
fn ui_state_path() -> Option<PathBuf> {
    crate::config::Config::data_dir().map(|dir| dir.join("ui.json"))
}

fn read_ui_state(path: &std::path::Path) -> serde_json::Map<String, serde_json::Value> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default()
}

/// Sets one key of the UI state file, keeping the others.
fn store_ui_key(path: &std::path::Path, key: &str, value: serde_json::Value) -> Result<(), String> {
    if let Some(parent) = path.parent()
        && let Err(error) = std::fs::create_dir_all(parent)
    {
        return Err(error.to_string());
    }
    let mut state = read_ui_state(path);
    state.insert(key.to_string(), value);
    std::fs::write(
        path,
        format!(
            "{}\n",
            serde_json::to_string_pretty(&serde_json::Value::Object(state)).unwrap_or_default()
        ),
    )
    .map_err(|error| error.to_string())
}

fn load_theme_from(path: &std::path::Path) -> Option<ThemeMode> {
    match read_ui_state(path).get("theme")?.as_str()? {
        "light" => Some(ThemeMode::Light),
        "dark" => Some(ThemeMode::Dark),
        _ => None,
    }
}

pub fn load_theme() -> Option<ThemeMode> {
    load_theme_from(&ui_state_path()?)
}

fn store_theme_at(path: &std::path::Path, mode: ThemeMode) -> Result<(), String> {
    store_ui_key(path, "theme", json!(mode.name()))
}

fn load_motion_from(path: &std::path::Path) -> bool {
    read_ui_state(path)
        .get("motion")
        .and_then(|value| value.as_bool())
        .unwrap_or(true)
}

/// Whether the small motions play (the breathing ring, the blinking
/// running mark, the pulsing ring head): on unless turned off in Chat
/// settings. gpui has no system reduced-motion query to read.
pub fn load_motion() -> bool {
    ui_state_path().is_none_or(|path| load_motion_from(&path))
}

pub fn store_motion(on: bool) {
    let Some(path) = ui_state_path() else {
        return;
    };
    if let Err(error) = store_ui_key(&path, "motion", json!(on)) {
        eprintln!("warning: could not save the motion choice: {error}");
    }
}

fn load_notify_from(path: &std::path::Path) -> crate::notices::NotifyChoice {
    read_ui_state(path)
        .get("notify")
        .and_then(|value| value.as_str())
        .and_then(crate::notices::NotifyChoice::parse)
        .unwrap_or_default()
}

/// Which desktop notifications go out (#57): all of them unless
/// narrowed in Chat settings.
pub fn load_notify() -> crate::notices::NotifyChoice {
    ui_state_path()
        .map(|path| load_notify_from(&path))
        .unwrap_or_default()
}

pub fn store_notify(choice: crate::notices::NotifyChoice) {
    let Some(path) = ui_state_path() else {
        return;
    };
    if let Err(error) = store_ui_key(&path, "notify", json!(choice.as_str())) {
        eprintln!("warning: could not save the notification choice: {error}");
    }
}

pub fn store_theme(mode: ThemeMode) {
    let Some(path) = ui_state_path() else {
        return;
    };
    if let Err(error) = store_theme_at(&path, mode) {
        eprintln!("warning: could not save the theme choice: {error}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn theme_choice_round_trips_through_the_ui_state_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ui.json");
        assert_eq!(load_theme_from(&path), None, "nothing stored yet");
        store_theme_at(&path, ThemeMode::Light).unwrap();
        assert_eq!(load_theme_from(&path), Some(ThemeMode::Light));
        store_theme_at(&path, ThemeMode::Dark).unwrap();
        assert_eq!(load_theme_from(&path), Some(ThemeMode::Dark));
    }

    #[test]
    fn the_notification_choice_round_trips_and_defaults_to_all() {
        use crate::notices::NotifyChoice;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ui.json");
        assert_eq!(load_notify_from(&path), NotifyChoice::All);
        store_ui_key(&path, "notify", json!("waiting")).unwrap();
        assert_eq!(load_notify_from(&path), NotifyChoice::Waiting);
        store_ui_key(&path, "notify", json!("shout")).unwrap();
        assert_eq!(
            load_notify_from(&path),
            NotifyChoice::All,
            "an unknown word is the default"
        );
    }

    #[test]
    fn motion_and_theme_share_the_file_without_clobbering() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ui.json");
        assert!(load_motion_from(&path), "motion is on by default");
        store_theme_at(&path, ThemeMode::Light).unwrap();
        store_ui_key(&path, "motion", json!(false)).unwrap();
        assert!(!load_motion_from(&path));
        assert_eq!(
            load_theme_from(&path),
            Some(ThemeMode::Light),
            "the theme survives"
        );
        store_theme_at(&path, ThemeMode::Dark).unwrap();
        assert!(!load_motion_from(&path), "and motion survives the theme");
    }
}
