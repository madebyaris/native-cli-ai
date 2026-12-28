use crate::pricing::ModelPricing;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::env;
use std::path::{Path, PathBuf};

/// Top-level configuration, merged from global, workspace, env, and CLI sources.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct NcaConfig {
    pub provider: ProviderConfig,
    pub model: ModelConfig,
    pub permissions: PermissionConfig,
    pub session: SessionConfig,
    pub harness: HarnessConfig,
    pub mcp: McpConfig,
    pub memory: MemoryConfig,
    pub hooks: HookConfig,
    pub web: WebConfig,
    /// Where screen recordings are saved.
    #[serde(default)]
    pub recording: RecordingConfig,
    /// CLI/TUI preferences (e.g. external editor).
    #[serde(default)]
    pub ui: UiConfig,
    /// Price per model id, used for cost estimates. Overrides the built-in table.
    #[serde(default)]
    pub pricing: BTreeMap<String, ModelPricing>,
}

impl NcaConfig {
    /// Load config from defaults, global file, workspace file, and environment.
    pub fn load() -> Result<Self, ConfigError> {
        let workspace_root = env::current_dir().map_err(|source| ConfigError::Io {
            action: "read current directory",
            path: PathBuf::from("."),
            source,
        })?;
        Self::load_for_workspace(&workspace_root)
    }

    /// Load config for an explicit workspace root.
    pub fn load_for_workspace(workspace_root: &Path) -> Result<Self, ConfigError> {
        let config = Self::load_for_workspace_readonly(workspace_root)?;

        // Best-effort migrate legacy project/.nca and ~/.nca into the product home.
        if let Err(err) = migrate_workspace_data_if_needed(workspace_root) {
            tracing::warn!(error = %err, "workspace data migration skipped");
        }

        Ok(config)
    }

    /// Same merge order as [`Self::load_for_workspace`], without creating cache
    /// directories or copying legacy data. Used by read-only CLI commands.
    pub fn load_for_workspace_readonly(workspace_root: &Path) -> Result<Self, ConfigError> {
        let mut config = Self::default();

        if let Some(path) = global_config_path_for_load()
            && path.exists()
        {
            let partial = load_partial(&path)?;
            config.merge(partial);
        }

        let local_path = workspace_config_path(workspace_root);
        if local_path.exists() {
            let partial = load_partial(&local_path)?;
            config.merge(partial);
        }

        config.apply_env();
        Ok(config)
    }

    /// Load config without migrating workspace data.
    pub fn load_readonly() -> Result<Self, ConfigError> {
        let workspace_root = env::current_dir().map_err(|source| ConfigError::Io {
            action: "read current directory",
            path: PathBuf::from("."),
            source,
        })?;
        Self::load_for_workspace_readonly(&workspace_root)
    }

    /// Load only the persisted global config file layered over defaults.
    pub fn load_global_file() -> Result<Self, ConfigError> {
        let mut config = Self::default();
        if let Some(path) = global_config_path_for_load()
            && path.exists()
        {
            let partial = load_partial(&path)?;
            config.merge(partial);
        }
        Ok(config)
    }

    /// Load only the persisted workspace-local config layered over defaults.
    pub fn load_workspace_file(workspace_root: &Path) -> Result<Self, ConfigError> {
        let mut config = Self::default();
        let local_path = workspace_config_path(workspace_root);
        if local_path.exists() {
            let partial = load_partial(&local_path)?;
            config.merge(partial);
        }
        Ok(config)
    }

    /// Save the full config as the user's global defaults.
    pub fn save_global(&self) -> Result<(), ConfigError> {
        let path = global_config_path_for_save().ok_or(ConfigError::NoHomeDir)?;
        save_config_to_path(self, &path)
    }

    /// Save the full config as the workspace-local override file.
    pub fn save_workspace_file(&self, workspace_root: &Path) -> Result<(), ConfigError> {
        let path = workspace_config_path(workspace_root);
        save_config_to_path(self, &path)
    }

    /// Remove the workspace-local config file, if present.
    pub fn clear_workspace_file(workspace_root: &Path) -> Result<(), ConfigError> {
        let path = workspace_config_path(workspace_root);
        if !path.exists() {
            return Ok(());
        }
        std::fs::remove_file(&path).map_err(|source| ConfigError::Io {
            action: "remove config file",
            path,
            source,
        })
    }

    fn merge(&mut self, partial: PartialNcaConfig) {
        let provider_changed = partial.provider.is_some();
        let explicit_model_override = partial
            .model
            .as_ref()
            .and_then(|model| model.default_model.as_ref())
            .is_some();
        if let Some(provider) = partial.provider {
            self.provider.merge(provider);
        }

        if let Some(model) = partial.model {
            self.model.merge(model);
        }

        if let Some(permissions) = partial.permissions {
            self.permissions.merge(permissions);
        }

        if let Some(session) = partial.session {
            self.session.merge(session);
        }
        if let Some(harness) = partial.harness {
            self.harness.merge(harness);
        }
        if let Some(mcp) = partial.mcp {
            self.mcp.merge(mcp);
        }
        if let Some(memory) = partial.memory {
            self.memory.merge(memory);
        }
        if let Some(hooks) = partial.hooks {
            self.hooks.merge(hooks);
        }
        if let Some(web) = partial.web {
            self.web.merge(web);
        }
        if let Some(ui) = partial.ui {
            self.ui.merge(ui);
        }
        if let Some(recording) = partial.recording {
            self.recording.merge(recording);
        }
        if let Some(pricing) = partial.pricing {
            self.pricing.extend(pricing);
        }

        if explicit_model_override {
            self.provider
                .set_model_for_default(self.model.default_model.clone());
        }

        if provider_changed || explicit_model_override {
            self.sync_default_model_from_provider();
        }
    }

    fn apply_env(&mut self) {
        let env_val =
            |key: &str| -> Option<String> { env::var(key).ok().filter(|v| !v.trim().is_empty()) };

        if let Some(provider) = env_val("NCA_DEFAULT_PROVIDER") {
            self.provider.default = ProviderKind::from_env(&provider);
            self.sync_default_model_from_provider();
        }

        if let Some(model) = env_val("NCA_MODEL") {
            self.apply_model_override(&model);
        }

        if let Some(api_key) = env_val("MINIMAX_API_KEY") {
            self.provider.minimax.api_key = Some(api_key);
        }

        if let Some(base_url) = env_val("MINIMAX_BASE_URL") {
            self.provider.minimax.base_url = base_url;
        }

        if let Some(model) = env_val("MINIMAX_MODEL") {
            self.provider.minimax.model = model;
        }

        if let Some(api_key) = env_val("OPENAI_API_KEY") {
            self.provider.openai.api_key = Some(api_key);
        }

        if let Some(base_url) = env_val("OPENAI_BASE_URL") {
            self.provider.openai.base_url = base_url;
        }

        if let Some(model) = env_val("OPENAI_MODEL") {
            self.provider.openai.model = model;
        }

        if let Some(api_key) = env_val("ANTHROPIC_API_KEY") {
            self.provider.anthropic.api_key = Some(api_key);
        }

        if let Some(base_url) = env_val("ANTHROPIC_BASE_URL") {
            self.provider.anthropic.base_url = base_url;
        }

        if let Some(model) = env_val("ANTHROPIC_MODEL") {
            self.provider.anthropic.model = model;
        }

        if let Some(api_key) = env_val("OPENROUTER_API_KEY") {
            self.provider.openrouter.api_key = Some(api_key);
        }

        if let Some(base_url) = env_val("OPENROUTER_BASE_URL") {
            self.provider.openrouter.base_url = base_url;
        }

        if let Some(model) = env_val("OPENROUTER_MODEL") {
            self.provider.openrouter.model = model;
        }

        if let Some(site_url) = env_val("OPENROUTER_SITE_URL") {
            self.provider.openrouter.site_url = Some(site_url);
        }

        if let Some(app_name) = env_val("OPENROUTER_APP_NAME") {
            self.provider.openrouter.app_name = Some(app_name);
        }

        if let Some(api_key) = env_val("TRUSTEDROUTER_API_KEY") {
            self.provider.trustedrouter.api_key = Some(api_key);
        }

        if let Some(base_url) = env_val("TRUSTEDROUTER_BASE_URL") {
            self.provider.trustedrouter.base_url = base_url;
        }

        if let Some(model) = env_val("TRUSTEDROUTER_MODEL") {
            self.provider.trustedrouter.model = model;
        }

        if let Some(api_key) = env_val("CUSTOM_PROVIDER_API_KEY") {
            self.provider.custom.api_key = Some(api_key);
        }

        if let Some(base_url) = env_val("CUSTOM_PROVIDER_BASE_URL") {
            self.provider.custom.base_url = base_url;
        }

        if let Some(model) = env_val("CUSTOM_PROVIDER_MODEL") {
            self.provider.custom.model = model;
        }

        if let Some(api_key) = env_val("DASHSCOPE_API_KEY").or_else(|| env_val("ALIBABA_API_KEY")) {
            self.provider.alibaba.api_key = Some(api_key);
        }

        if let Some(base_url) =
            env_val("DASHSCOPE_BASE_URL").or_else(|| env_val("ALIBABA_BASE_URL"))
        {
            self.provider.alibaba.base_url = base_url;
        }

        if let Some(model) = env_val("DASHSCOPE_MODEL").or_else(|| env_val("ALIBABA_MODEL")) {
            self.provider.alibaba.model = model;
        }
        if let Some(base_url) = env_val("COMMAND_CODE_BASE_URL") {
            self.provider.commandcode.base_url = base_url;
        }
        if let Some(model) = env_val("COMMAND_CODE_MODEL") {
            self.provider.commandcode.model = model;
        }
        if let Some(raw) = env_val("CUSTOM_PROVIDER_COMPATIBILITY")
            && let Some(compatibility) = ProviderCompatibility::from_cli_name(&raw)
        {
            self.provider.custom.compatibility = compatibility;
        }

        if let Some(memory_path) = env_val("NCA_MEMORY_PATH") {
            self.memory.file_path = PathBuf::from(memory_path);
        }

        if let Some(timeout_secs) = env_val("NCA_WEB_TIMEOUT_SECS")
            && let Ok(timeout_secs) = timeout_secs.parse()
        {
            self.web.timeout_secs = timeout_secs;
        }

        if let Some(max_fetch_chars) = env_val("NCA_WEB_MAX_FETCH_CHARS")
            && let Ok(max_fetch_chars) = max_fetch_chars.parse()
        {
            self.web.max_fetch_chars = max_fetch_chars;
        }

        self.sync_default_model_from_provider();
    }

    pub fn apply_model_override(&mut self, raw_model: &str) {
        let resolved = self.model.resolve_alias(raw_model);
        self.provider.set_model_for_default(resolved);
        self.sync_default_model_from_provider();
    }

    /// Switch the default LLM provider and keep `default_model` aligned with that provider's model field.
    pub fn set_default_provider(&mut self, provider: ProviderKind) {
        self.provider.default = provider;
        self.sync_default_model_from_provider();
    }

    /// Set the API key stored in config for a provider (workspace save may persist it).
    /// Note: Command Code keys are environment-only and are never persisted in config.
    pub fn set_provider_api_key(&mut self, provider: ProviderKind, key: impl Into<String>) {
        let key = key.into();
        match provider {
            ProviderKind::MiniMax => self.provider.minimax.api_key = Some(key),
            ProviderKind::OpenAi => self.provider.openai.api_key = Some(key),
            ProviderKind::Anthropic => self.provider.anthropic.api_key = Some(key),
            ProviderKind::OpenRouter => self.provider.openrouter.api_key = Some(key),
            ProviderKind::TrustedRouter => self.provider.trustedrouter.api_key = Some(key),
            ProviderKind::Custom => self.provider.custom.api_key = Some(key),
            ProviderKind::Alibaba => self.provider.alibaba.api_key = Some(key),
            ProviderKind::CommandCode => {
                // Env-only by design: COMMAND_CODE_API_KEY must never be stored in config.
            }
        }
    }

    pub fn set_provider_base_url(&mut self, provider: ProviderKind, base_url: impl Into<String>) {
        let base_url = base_url.into();
        match provider {
            ProviderKind::MiniMax => self.provider.minimax.base_url = base_url,
            ProviderKind::OpenAi => self.provider.openai.base_url = base_url,
            ProviderKind::Anthropic => self.provider.anthropic.base_url = base_url,
            ProviderKind::OpenRouter => self.provider.openrouter.base_url = base_url,
            ProviderKind::TrustedRouter => self.provider.trustedrouter.base_url = base_url,
            ProviderKind::Custom => self.provider.custom.base_url = base_url,
            ProviderKind::Alibaba => self.provider.alibaba.base_url = base_url,
            ProviderKind::CommandCode => self.provider.commandcode.base_url = base_url,
        }
    }

    /// Return a copy of this config safe to print or serialize to logs/stdout:
    /// any inline API keys are replaced with `"[REDACTED]"`.
    pub fn redacted_for_display(&self) -> Self {
        let mut copy = self.clone();
        let redact_opt = |opt: &mut Option<String>| {
            if opt.as_deref().is_some_and(|v| !v.trim().is_empty()) {
                *opt = Some("[REDACTED]".to_string());
            }
        };
        redact_opt(&mut copy.provider.minimax.api_key);
        redact_opt(&mut copy.provider.openai.api_key);
        redact_opt(&mut copy.provider.anthropic.api_key);
        redact_opt(&mut copy.provider.openrouter.api_key);
        redact_opt(&mut copy.provider.trustedrouter.api_key);
        redact_opt(&mut copy.provider.custom.api_key);
        redact_opt(&mut copy.provider.alibaba.api_key);
        copy
    }

    pub fn set_custom_compatibility(&mut self, compatibility: ProviderCompatibility) {
        self.provider.custom.compatibility = compatibility;
    }

    /// Editor command: `NCA_EDITOR`, then `[ui].editor`, then `EDITOR`, then `vim`.
    pub fn effective_editor_command(&self) -> String {
        if let Ok(v) = env::var("NCA_EDITOR") {
            let t = v.trim();
            if !t.is_empty() {
                return t.to_string();
            }
        }
        if let Some(ref e) = self.ui.editor {
            let t = e.trim();
            if !t.is_empty() {
                return t.to_string();
            }
        }
        env::var("EDITOR")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| "vim".to_string())
    }

    pub fn sync_default_model_from_provider(&mut self) {
        self.model.default_model = self.provider.active_model().to_string();
    }

    /// Returns `true` if the first-run onboarding gate should be shown.
    /// Triggers when: onboarding not completed OR all API keys have been removed.
    /// A hand-configured custom endpoint never triggers it: the picker cannot offer it.
    pub fn needs_onboarding(&self) -> bool {
        let custom = &self.provider.custom;
        if self.provider.default == ProviderKind::Custom
            && !custom.base_url.trim().is_empty()
            && custom.resolve_api_key().is_some()
        {
            return false;
        }
        !self.ui.onboarding_completed || !self.provider.any_api_key_present()
    }
}

/// Screen recordings made by the `screen_record` tool.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct RecordingConfig {
    /// Where recordings are saved. Empty keeps them in the project's nca data folder. A relative
    /// path is taken from the project root, so `.nca/recordings` keeps them inside the project.
    /// An absolute path is used as-is.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub dir: String,
}

impl RecordingConfig {
    fn merge(&mut self, partial: PartialRecordingConfig) {
        if let Some(dir) = partial.dir {
            self.dir = dir;
        }
    }
}

/// User interface preferences persisted in config.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UiConfig {
    /// Shell command to launch the external editor (e.g. `vim` or `code --wait`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub editor: Option<String>,
    /// Theme name (future: "default", "tokyonight", etc.).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub theme: Option<String>,
    /// Hide hint text in the composer area.
    #[serde(default)]
    pub hide_tips: bool,
    /// Lines per scroll event (default 3).
    #[serde(default = "default_scroll_speed")]
    pub scroll_speed: u16,
    /// Whether the user has completed the first-run onboarding flow.
    #[serde(default)]
    pub onboarding_completed: bool,
    /// Capture mouse wheel and clicks in the TUI. Set to `false` to select and copy text with
    /// the terminal's own mouse selection, at the cost of wheel scrolling inside the TUI.
    #[serde(default = "default_mouse_capture")]
    pub mouse_capture: bool,
}

fn default_scroll_speed() -> u16 {
    3
}

fn default_mouse_capture() -> bool {
    true
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            editor: None,
            theme: None,
            hide_tips: false,
            scroll_speed: default_scroll_speed(),
            onboarding_completed: false,
            mouse_capture: default_mouse_capture(),
        }
    }
}

impl UiConfig {
    fn merge(&mut self, partial: PartialUiConfig) {
        if let Some(editor) = partial.editor {
            self.editor = Some(editor);
        }
        if let Some(theme) = partial.theme {
            self.theme = Some(theme);
        }
        if let Some(hide_tips) = partial.hide_tips {
            self.hide_tips = hide_tips;
        }
        if let Some(scroll_speed) = partial.scroll_speed {
            self.scroll_speed = scroll_speed;
        }
        if let Some(onboarding_completed) = partial.onboarding_completed {
            self.onboarding_completed = onboarding_completed;
        }
        if let Some(mouse_capture) = partial.mouse_capture {
            self.mouse_capture = mouse_capture;
        }
    }
}

pub fn global_config_path() -> Option<PathBuf> {
    // Prefer the unified product home; fall back to legacy ~/.nca for reads via
    // `global_config_path_for_load`.
    nca_product_home().map(|home| home.join("config.toml"))
}

/// Path used when *loading* global config: product home first, then legacy `~/.nca`.
pub fn global_config_path_for_load() -> Option<PathBuf> {
    if let Some(path) = nca_product_home().map(|h| h.join("config.toml"))
        && path.exists()
    {
        return Some(path);
    }
    legacy_nca_home_dir().map(|h| h.join("config.toml"))
}

/// Path used when *saving* global config (always the product home).
pub fn global_config_path_for_save() -> Option<PathBuf> {
    nca_product_home().map(|home| home.join("config.toml"))
}

/// Unified product data root.
///
/// Resolution order:
/// 1. `$NCA_HOME` (explicit override)
/// 2. `$XDG_DATA_HOME/ncacli` when `XDG_DATA_HOME` is set
/// 3. The platform user home (`$HOME`, or `%USERPROFILE%` on Windows)
///    under `.local/share/ncacli`
pub fn nca_product_home() -> Option<PathBuf> {
    if let Ok(override_home) = env::var("NCA_HOME") {
        let trimmed = override_home.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed));
        }
    }
    if let Ok(xdg) = env::var("XDG_DATA_HOME") {
        let trimmed = xdg.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed).join("ncacli"));
        }
    }
    user_home_dir().map(|home| home.join(".local").join("share").join("ncacli"))
}

/// Resolve the current user's home directory on Unix and Windows.
pub fn user_home_dir() -> Option<PathBuf> {
    if let Some(home) = env::var_os("HOME")
        && !home.is_empty()
    {
        return Some(PathBuf::from(home));
    }
    #[cfg(windows)]
    if let Some(home) = env::var_os("USERPROFILE")
        && !home.is_empty()
    {
        return Some(PathBuf::from(home));
    }
    #[cfg(windows)]
    if let (Some(drive), Some(path)) = (env::var_os("HOMEDRIVE"), env::var_os("HOMEPATH")) {
        let mut home = PathBuf::from(drive);
        home.push(path);
        return Some(home);
    }
    None
}

/// Legacy `$HOME/.nca` directory (pre-unification).
pub fn legacy_nca_home_dir() -> Option<PathBuf> {
    user_home_dir().map(|home| home.join(".nca"))
}

/// Accidental personal path from an early unification prototype (`~/.aris/ncacli`).
fn legacy_aris_product_home() -> Option<PathBuf> {
    user_home_dir().map(|home| home.join(".aris").join("ncacli"))
}

/// Prefer product home; fall back to legacy `~/.nca` when the product root does not exist yet.
///
/// New writes should use [`nca_product_home`]. This helper is for discovering
/// existing data during migration / compat reads.
pub fn nca_home_dir() -> Option<PathBuf> {
    if let Some(product) = nca_product_home()
        && (product.exists() || legacy_nca_home_dir().is_none_or(|legacy| !legacy.exists()))
    {
        return Some(product);
    }
    legacy_nca_home_dir().or_else(nca_product_home)
}

/// Stable per-workspace id: `{slug}-{hex}` derived from the canonical workspace path.
pub fn workspace_cache_id(workspace_root: &Path) -> Result<(String, PathBuf), WorkspaceCacheError> {
    let canonical =
        workspace_root
            .canonicalize()
            .map_err(|source| WorkspaceCacheError::Canonicalize {
                path: workspace_root.to_path_buf(),
                source,
            })?;
    let path_str = canonical.to_string_lossy();
    let suffix = workspace_path_hash_suffix(path_str.as_ref());
    let slug = workspace_dir_slug(&canonical);
    Ok((format!("{slug}-{suffix}"), canonical))
}

/// `$NCA_HOME/workspaces/<workspace-id>/` (or the XDG-resolved product home).
pub fn workspace_cache_dir(workspace_root: &Path) -> Result<PathBuf, WorkspaceCacheError> {
    let (id, _) = workspace_cache_id(workspace_root)?;
    let home = nca_product_home().ok_or(WorkspaceCacheError::NoHomeDir)?;
    Ok(home.join("workspaces").join(id))
}

/// Cached CLI index JSON for this workspace.
pub fn workspace_cli_index_path(workspace_root: &Path) -> Result<PathBuf, WorkspaceCacheError> {
    Ok(workspace_cache_dir(workspace_root)?.join("cli-index.json"))
}

/// Session JSON/JSONL directory under the product home workspace cache.
pub fn workspace_sessions_dir(workspace_root: &Path) -> Result<PathBuf, WorkspaceCacheError> {
    Ok(workspace_cache_dir(workspace_root)?.join("sessions"))
}

/// Per-workspace memory notes path under the product home.
pub fn workspace_memory_path(workspace_root: &Path) -> Result<PathBuf, WorkspaceCacheError> {
    Ok(workspace_cache_dir(workspace_root)?.join("memory.json"))
}

/// Per-workspace last-session pointer under the product home.
pub fn workspace_last_session_path(workspace_root: &Path) -> Result<PathBuf, WorkspaceCacheError> {
    Ok(workspace_cache_dir(workspace_root)?.join("last_session"))
}

/// Resolve where session files live for this config + workspace.
///
/// - Absolute `history_dir` is used as-is.
/// - Default `.nca/sessions` resolves to the product home sessions dir.
/// - Any other relative path is joined onto the workspace (explicit escape hatch).
pub fn resolve_sessions_dir(config: &NcaConfig, workspace_root: &Path) -> PathBuf {
    let configured = &config.session.history_dir;
    if configured.is_absolute() {
        return configured.clone();
    }
    if configured == Path::new(".nca/sessions") {
        return workspace_sessions_dir(workspace_root)
            .unwrap_or_else(|_| workspace_root.join(".nca").join("sessions"));
    }
    workspace_root.join(configured)
}

/// Resolve the sessions directory for a read-only command.
///
/// Prefer the product-home store. When that directory is missing or empty and
/// the legacy `<workspace>/.nca/sessions` store still has files, read the
/// legacy location without migrating.
pub fn resolve_sessions_dir_for_read(config: &NcaConfig, workspace_root: &Path) -> PathBuf {
    let primary = resolve_sessions_dir(config, workspace_root);
    if sessions_dir_has_json(&primary) {
        return primary;
    }
    // Legacy fallback applies only to the default store. A custom history_dir
    // must keep using the configured location even when it is empty.
    if config.session.history_dir == Path::new(".nca/sessions") {
        let legacy = workspace_root.join(".nca").join("sessions");
        if legacy != primary && sessions_dir_has_json(&legacy) {
            return legacy;
        }
    }
    primary
}

fn sessions_dir_has_json(dir: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    entries.flatten().any(|entry| {
        entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.ends_with(".json"))
    })
}

/// Per-workspace REPL command history under the product home.
pub fn workspace_history_path(workspace_root: &Path) -> Result<PathBuf, WorkspaceCacheError> {
    Ok(workspace_cache_dir(workspace_root)?.join("history"))
}

/// Where screen recordings are saved for a project. An empty `configured` value is the
/// project's folder under the nca data root, `<data>/workspaces/<id>/recordings`. A relative
/// path is taken from the project root, and an absolute path is used as-is.
pub fn resolve_recordings_dir(
    configured: &str,
    workspace_root: &Path,
) -> Result<PathBuf, WorkspaceCacheError> {
    let configured = configured.trim();
    if configured.is_empty() {
        return Ok(workspace_cache_dir(workspace_root)?.join("recordings"));
    }
    let path = Path::new(configured);
    if path.is_absolute() {
        return Ok(path.to_path_buf());
    }
    Ok(workspace_root.join(path))
}

/// Resolve the last-session pointer path.
pub fn resolve_last_session_path(config: &NcaConfig, workspace_root: &Path) -> PathBuf {
    let configured = &config.session.last_session_file;
    if configured.is_absolute() {
        return configured.clone();
    }
    if configured == Path::new(".nca/.last_session") {
        return workspace_last_session_path(workspace_root)
            .unwrap_or_else(|_| workspace_root.join(".nca").join(".last_session"));
    }
    workspace_root.join(configured)
}

/// Resolve the memory notes path.
pub fn resolve_memory_path(config: &NcaConfig, workspace_root: &Path) -> PathBuf {
    let configured = &config.memory.file_path;
    if configured.is_absolute() {
        return configured.clone();
    }
    if configured == Path::new(".nca/memory.json") {
        return workspace_memory_path(workspace_root)
            .unwrap_or_else(|_| workspace_root.join(".nca").join("memory.json"));
    }
    workspace_root.join(configured)
}

/// Ensure the product workspace cache exists and write `workspace.json` for reverse lookup.
pub fn ensure_workspace_cache(workspace_root: &Path) -> Result<PathBuf, WorkspaceCacheError> {
    let (id, canonical) = workspace_cache_id(workspace_root)?;
    let home = nca_product_home().ok_or(WorkspaceCacheError::NoHomeDir)?;
    let dir = home.join("workspaces").join(&id);
    std::fs::create_dir_all(&dir).map_err(|source| WorkspaceCacheError::Io {
        action: "create workspace cache",
        path: dir.clone(),
        source,
    })?;
    let meta_path = dir.join("workspace.json");
    let meta = serde_json::json!({
        "id": id,
        "path": canonical,
    });
    if let Ok(raw) = serde_json::to_string_pretty(&meta) {
        let _ = std::fs::write(&meta_path, raw);
    }
    Ok(dir)
}

/// One-shot non-destructive migration from legacy project `.nca/` and `~/.nca` into the product home.
///
/// Returns `true` when any data was copied.
pub fn migrate_workspace_data_if_needed(
    workspace_root: &Path,
) -> Result<bool, WorkspaceCacheError> {
    let cache = ensure_workspace_cache(workspace_root)?;
    let mut migrated = false;

    // Global config: legacy homes → product home
    let legacy_homes: Vec<PathBuf> = [legacy_nca_home_dir(), legacy_aris_product_home()]
        .into_iter()
        .flatten()
        .collect();
    if let Some(product_cfg) = nca_product_home().map(|h| h.join("config.toml")) {
        for legacy_home in &legacy_homes {
            let legacy_cfg = legacy_home.join("config.toml");
            if !product_cfg.exists() && legacy_cfg.exists() {
                if let Some(parent) = product_cfg.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                if std::fs::copy(&legacy_cfg, &product_cfg).is_ok() {
                    migrated = true;
                    tracing::info!(
                        from = %legacy_cfg.display(),
                        to = %product_cfg.display(),
                        "migrated global config to product home"
                    );
                    break;
                }
            }
        }
        // Global skills catalog
        if let Some(dest) = nca_product_home().map(|h| h.join("skills")) {
            for legacy_home in &legacy_homes {
                let legacy_skills = legacy_home.join("skills");
                if legacy_skills.is_dir()
                    && !dest.exists()
                    && copy_dir_recursive(&legacy_skills, &dest).is_ok()
                {
                    migrated = true;
                    break;
                }
            }
        }
        // Legacy CLI index workspaces → product workspaces (best-effort per id)
        if let Ok((id, _)) = workspace_cache_id(workspace_root) {
            let dest_index = cache.join("cli-index.json");
            for legacy_home in &legacy_homes {
                let src_index = legacy_home
                    .join("workspaces")
                    .join(&id)
                    .join("cli-index.json");
                if !dest_index.exists()
                    && src_index.exists()
                    && std::fs::copy(&src_index, &dest_index).is_ok()
                {
                    migrated = true;
                    break;
                }
            }
        }
    }

    let sessions_dest = cache.join("sessions");
    let sessions_src = workspace_root.join(".nca").join("sessions");
    let sessions_empty = !sessions_dest.exists()
        || std::fs::read_dir(&sessions_dest)
            .map(|mut d| d.next().is_none())
            .unwrap_or(true);
    if sessions_empty
        && sessions_src.is_dir()
        && copy_dir_recursive(&sessions_src, &sessions_dest).is_ok()
    {
        migrated = true;
        tracing::info!(
            from = %sessions_src.display(),
            to = %sessions_dest.display(),
            "migrated session store to product home"
        );
    }

    // Command history used to live in the project's `.nca/.history`. Copy it once; the
    // original stays, as with the other legacy copies.
    if let Ok(history_dest) = workspace_history_path(workspace_root) {
        let history_src = workspace_root.join(".nca").join(".history");
        if !history_dest.exists()
            && history_src.is_file()
            && std::fs::copy(&history_src, &history_dest).is_ok()
        {
            migrated = true;
            tracing::info!(
                from = %history_src.display(),
                to = %history_dest.display(),
                "migrated command history to product home"
            );
        }
    }

    // Also pull sessions from the early ~/.aris/ncacli prototype if present.
    if let Some(aris) = legacy_aris_product_home()
        && let Ok((id, _)) = workspace_cache_id(workspace_root)
    {
        let aris_sessions = aris.join("workspaces").join(&id).join("sessions");
        let still_empty = !sessions_dest.exists()
            || std::fs::read_dir(&sessions_dest)
                .map(|mut d| d.next().is_none())
                .unwrap_or(true);
        if still_empty
            && aris_sessions.is_dir()
            && copy_dir_recursive(&aris_sessions, &sessions_dest).is_ok()
        {
            migrated = true;
            tracing::info!(
                from = %aris_sessions.display(),
                to = %sessions_dest.display(),
                "migrated session store from legacy aris product home"
            );
        }
        let memory_dest = cache.join("memory.json");
        let aris_memory = aris.join("workspaces").join(&id).join("memory.json");
        if !memory_dest.exists()
            && aris_memory.is_file()
            && std::fs::copy(&aris_memory, &memory_dest).is_ok()
        {
            migrated = true;
        }
        let last_dest = cache.join("last_session");
        let aris_last = aris.join("workspaces").join(&id).join("last_session");
        if !last_dest.exists()
            && aris_last.is_file()
            && std::fs::copy(&aris_last, &last_dest).is_ok()
        {
            migrated = true;
        }
    }

    let memory_dest = cache.join("memory.json");
    let memory_src = workspace_root.join(".nca").join("memory.json");
    if !memory_dest.exists()
        && memory_src.is_file()
        && std::fs::copy(&memory_src, &memory_dest).is_ok()
    {
        migrated = true;
    }

    let last_dest = cache.join("last_session");
    let last_src = workspace_root.join(".nca").join(".last_session");
    if !last_dest.exists() && last_src.is_file() && std::fs::copy(&last_src, &last_dest).is_ok() {
        migrated = true;
    }

    Ok(migrated)
}

fn copy_dir_recursive(src: &Path, dest: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dest)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let from = entry.path();
        let to = dest.join(entry.file_name());
        if ty.is_dir() {
            copy_dir_recursive(&from, &to)?;
        } else if ty.is_file() {
            std::fs::copy(&from, &to)?;
        }
    }
    Ok(())
}

fn workspace_dir_slug(path: &Path) -> String {
    let raw = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("workspace")
        .to_ascii_lowercase();
    let mut out = String::new();
    let mut prev_sep = false;
    for c in raw.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c);
            prev_sep = false;
        } else if !out.is_empty() && !prev_sep {
            out.push('-');
            prev_sep = true;
        }
    }
    let trimmed = out.trim_matches('-').to_string();
    if trimmed.is_empty() {
        "workspace".to_string()
    } else {
        trimmed
    }
}

fn workspace_path_hash_suffix(canonical_path: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(canonical_path.as_bytes());
    let digest = hasher.finalize();
    // 16 hex chars — stable across Rust versions (unlike std::collections::hash_map::DefaultHasher).
    format!("{digest:x}")[..16].to_string()
}

#[derive(Debug, thiserror::Error)]
pub enum WorkspaceCacheError {
    #[error("HOME is not set")]
    NoHomeDir,
    #[error("failed to canonicalize workspace path {path}: {source}")]
    Canonicalize {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("failed to {action} {path}: {source}")]
    Io {
        action: &'static str,
        path: PathBuf,
        source: std::io::Error,
    },
}

pub fn workspace_config_path(workspace_root: &Path) -> PathBuf {
    workspace_root.join(".nca").join("config.local.toml")
}

fn load_partial(path: &Path) -> Result<PartialNcaConfig, ConfigError> {
    let raw = std::fs::read_to_string(path).map_err(|source| ConfigError::ReadFile {
        path: path.to_path_buf(),
        source,
    })?;

    toml::from_str(&raw).map_err(|source| ConfigError::ParseToml {
        path: path.to_path_buf(),
        source,
    })
}

fn save_config_to_path(config: &NcaConfig, path: &Path) -> Result<(), ConfigError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|source| ConfigError::Io {
            action: "create config directory",
            path: parent.to_path_buf(),
            source,
        })?;
    }

    let raw = toml::to_string_pretty(config).map_err(|source| ConfigError::SerializeToml {
        path: path.to_path_buf(),
        source,
    })?;

    std::fs::write(path, raw).map_err(|source| ConfigError::Io {
        action: "write config file",
        path: path.to_path_buf(),
        source,
    })
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("unable to determine the home directory for global config")]
    NoHomeDir,
    #[error("failed to read config file {path}: {source}")]
    ReadFile {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("failed to parse config file {path}: {source}")]
    ParseToml {
        path: PathBuf,
        source: toml::de::Error,
    },
    #[error("failed to serialize config file {path}: {source}")]
    SerializeToml {
        path: PathBuf,
        source: toml::ser::Error,
    },
    #[error("failed to {action} at {path}: {source}")]
    Io {
        action: &'static str,
        path: PathBuf,
        source: std::io::Error,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderConfig {
    pub default: ProviderKind,
    pub minimax: MiniMaxConfig,
    pub openai: OpenAiConfig,
    pub anthropic: AnthropicConfig,
    pub openrouter: OpenRouterConfig,
    pub custom: CustomProviderConfig,
    #[serde(default)]
    pub alibaba: AlibabaConfig,
    #[serde(default)]
    pub commandcode: CommandCodeConfig,
    #[serde(default)]
    pub trustedrouter: TrustedRouterConfig,
}

impl Default for ProviderConfig {
    fn default() -> Self {
        Self {
            default: ProviderKind::MiniMax,
            minimax: MiniMaxConfig::default(),
            openai: OpenAiConfig::default(),
            anthropic: AnthropicConfig::default(),
            openrouter: OpenRouterConfig::default(),
            custom: CustomProviderConfig::default(),
            alibaba: AlibabaConfig::default(),
            commandcode: CommandCodeConfig::default(),
            trustedrouter: TrustedRouterConfig::default(),
        }
    }
}

impl ProviderConfig {
    fn merge(&mut self, partial: PartialProviderConfig) {
        if let Some(default) = partial.default {
            self.default = default;
        }

        if let Some(minimax) = partial.minimax {
            self.minimax.merge(minimax);
        }
        if let Some(openai) = partial.openai {
            self.openai.merge(openai);
        }
        if let Some(anthropic) = partial.anthropic {
            self.anthropic.merge(anthropic);
        }
        if let Some(openrouter) = partial.openrouter {
            self.openrouter.merge(openrouter);
        }
        if let Some(custom) = partial.custom {
            self.custom.merge(custom);
        }
        if let Some(alibaba) = partial.alibaba {
            self.alibaba.merge(alibaba);
        }
        if let Some(commandcode) = partial.commandcode {
            self.commandcode.merge(commandcode);
        }
        if let Some(trustedrouter) = partial.trustedrouter {
            self.trustedrouter.merge(trustedrouter);
        }
        if let Some(model) = partial.model {
            self.set_model_for_default(model);
        }
    }

    pub fn active_model(&self) -> &str {
        match self.default {
            ProviderKind::MiniMax => &self.minimax.model,
            ProviderKind::OpenRouter => &self.openrouter.model,
            ProviderKind::TrustedRouter => &self.trustedrouter.model,
            ProviderKind::Anthropic => &self.anthropic.model,
            ProviderKind::OpenAi => &self.openai.model,
            ProviderKind::Custom => &self.custom.model,
            ProviderKind::Alibaba => &self.alibaba.model,
            ProviderKind::CommandCode => &self.commandcode.model,
        }
    }

    pub fn set_model_for_default(&mut self, model: impl Into<String>) {
        self.set_model_for(self.default, model);
    }

    pub fn set_model_for(&mut self, provider: ProviderKind, model: impl Into<String>) {
        let model = model.into();
        match provider {
            ProviderKind::MiniMax => self.minimax.model = model,
            ProviderKind::OpenRouter => self.openrouter.model = model,
            ProviderKind::TrustedRouter => self.trustedrouter.model = model,
            ProviderKind::Anthropic => self.anthropic.model = model,
            ProviderKind::OpenAi => self.openai.model = model,
            ProviderKind::Custom => self.custom.model = model,
            ProviderKind::Alibaba => self.alibaba.model = model,
            ProviderKind::CommandCode => self.commandcode.model = model,
        }
    }

    pub fn model_for(&self, provider: ProviderKind) -> &str {
        match provider {
            ProviderKind::MiniMax => &self.minimax.model,
            ProviderKind::OpenRouter => &self.openrouter.model,
            ProviderKind::TrustedRouter => &self.trustedrouter.model,
            ProviderKind::Anthropic => &self.anthropic.model,
            ProviderKind::OpenAi => &self.openai.model,
            ProviderKind::Custom => &self.custom.model,
            ProviderKind::Alibaba => &self.alibaba.model,
            ProviderKind::CommandCode => &self.commandcode.model,
        }
    }

    pub fn base_url_for(&self, provider: ProviderKind) -> &str {
        match provider {
            ProviderKind::MiniMax => &self.minimax.base_url,
            ProviderKind::OpenRouter => &self.openrouter.base_url,
            ProviderKind::TrustedRouter => &self.trustedrouter.base_url,
            ProviderKind::Anthropic => &self.anthropic.base_url,
            ProviderKind::OpenAi => &self.openai.base_url,
            ProviderKind::Custom => &self.custom.base_url,
            ProviderKind::Alibaba => &self.alibaba.base_url,
            ProviderKind::CommandCode => &self.commandcode.base_url,
        }
    }

    pub fn api_key_env_for(&self, provider: ProviderKind) -> &str {
        match provider {
            ProviderKind::MiniMax => &self.minimax.api_key_env,
            ProviderKind::OpenRouter => &self.openrouter.api_key_env,
            ProviderKind::TrustedRouter => &self.trustedrouter.api_key_env,
            ProviderKind::Anthropic => &self.anthropic.api_key_env,
            ProviderKind::OpenAi => &self.openai.api_key_env,
            ProviderKind::Custom => &self.custom.api_key_env,
            ProviderKind::Alibaba => &self.alibaba.api_key_env,
            ProviderKind::CommandCode => &self.commandcode.api_key_env,
        }
    }

    pub fn api_key_present_for(&self, provider: ProviderKind) -> bool {
        match provider {
            ProviderKind::MiniMax => self.minimax.resolve_api_key().is_some(),
            ProviderKind::OpenRouter => self.openrouter.resolve_api_key().is_some(),
            ProviderKind::TrustedRouter => self.trustedrouter.resolve_api_key().is_some(),
            ProviderKind::Anthropic => self.anthropic.resolve_api_key().is_some(),
            ProviderKind::OpenAi => self.openai.resolve_api_key().is_some(),
            ProviderKind::Custom => self.custom.resolve_api_key().is_some(),
            ProviderKind::Alibaba => self.alibaba.resolve_api_key().is_some(),
            ProviderKind::CommandCode => self.commandcode.resolve_api_key().is_some(),
        }
    }

    /// Returns `true` if at least one provider has an API key configured
    /// (either in config or via environment variable).
    pub fn any_api_key_present(&self) -> bool {
        ProviderKind::ALL
            .iter()
            .any(|p| self.api_key_present_for(*p))
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ProviderKind {
    MiniMax,
    OpenRouter,
    Anthropic,
    OpenAi,
    Alibaba,
    CommandCode,
    TrustedRouter,
    Custom,
}

impl ProviderKind {
    pub const ALL: [ProviderKind; 8] = [
        ProviderKind::MiniMax,
        ProviderKind::OpenAi,
        ProviderKind::Anthropic,
        ProviderKind::OpenRouter,
        ProviderKind::Alibaba,
        ProviderKind::CommandCode,
        ProviderKind::TrustedRouter,
        ProviderKind::Custom,
    ];

    /// Parse user/CLI input (slash commands, TUI pickers).
    pub fn from_cli_name(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "minimax" | "mini-max" | "minimaxi" => Some(Self::MiniMax),
            "openai" | "open-ai" | "gpt" => Some(Self::OpenAi),
            "anthropic" | "claude" => Some(Self::Anthropic),
            "openrouter" | "open-router" => Some(Self::OpenRouter),
            "trustedrouter" | "trusted-router" => Some(Self::TrustedRouter),
            "alibaba" | "dashscope" | "qwen" => Some(Self::Alibaba),
            "commandcode" | "command-code" | "command_code" | "command code" | "cmd" => {
                Some(Self::CommandCode)
            }
            "custom" => Some(Self::Custom),
            _ => None,
        }
    }

    fn from_env(value: &str) -> Self {
        match value.to_ascii_lowercase().as_str() {
            "openrouter" => Self::OpenRouter,
            "trustedrouter" => Self::TrustedRouter,
            "anthropic" => Self::Anthropic,
            "openai" => Self::OpenAi,
            "alibaba" | "dashscope" | "qwen" => Self::Alibaba,
            "commandcode" | "command-code" | "command_code" | "cmd" => Self::CommandCode,
            "custom" => Self::Custom,
            _ => Self::MiniMax,
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            ProviderKind::MiniMax => "MiniMax",
            ProviderKind::OpenRouter => "OpenRouter",
            ProviderKind::TrustedRouter => "TrustedRouter",
            ProviderKind::Anthropic => "Anthropic",
            ProviderKind::OpenAi => "OpenAI",
            ProviderKind::Alibaba => "Alibaba",
            ProviderKind::CommandCode => "CommandCode",
            ProviderKind::Custom => "Custom",
        }
    }

    /// Canonical lowercase CLI identifier for this provider.
    pub fn cli_name(self) -> &'static str {
        match self {
            ProviderKind::MiniMax => "minimax",
            ProviderKind::OpenRouter => "openrouter",
            ProviderKind::TrustedRouter => "trustedrouter",
            ProviderKind::Anthropic => "anthropic",
            ProviderKind::OpenAi => "openai",
            ProviderKind::Alibaba => "alibaba",
            ProviderKind::CommandCode => "commandcode",
            ProviderKind::Custom => "custom",
        }
    }

    /// Match [`display_name`](Self::display_name) output (case-insensitive).
    pub fn parse_display_name(s: &str) -> Option<Self> {
        let t = s.trim();
        Self::ALL
            .into_iter()
            .find(|k| k.display_name().eq_ignore_ascii_case(t))
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ProviderCompatibility {
    OpenAi,
    Anthropic,
}

impl ProviderCompatibility {
    pub fn from_cli_name(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "openai" | "open-ai" => Some(Self::OpenAi),
            "anthropic" | "claude" => Some(Self::Anthropic),
            _ => None,
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::OpenAi => "OpenAI-compatible",
            Self::Anthropic => "Anthropic-compatible",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MiniMaxConfig {
    pub api_key_env: String,
    pub api_key: Option<String>,
    pub base_url: String,
    pub model: String,
    pub temperature: f32,
}

impl Default for MiniMaxConfig {
    fn default() -> Self {
        Self {
            api_key_env: "MINIMAX_API_KEY".into(),
            api_key: None,
            // Anthropic-compatible endpoint (recommended for agentic/coding use).
            // International: https://api.minimax.io/anthropic
            // China:         https://api.minimaxi.com/anthropic
            base_url: "https://api.minimax.io/anthropic".into(),
            model: "MiniMax-M3.1-Flash".into(),
            temperature: 0.7,
        }
    }
}

impl MiniMaxConfig {
    pub fn resolve_api_key(&self) -> Option<String> {
        resolve_api_key_value(&self.api_key, &self.api_key_env)
    }

    fn merge(&mut self, partial: PartialMiniMaxConfig) {
        if let Some(api_key_env) = partial.api_key_env {
            self.api_key_env = api_key_env;
        }
        if let Some(api_key) = partial.api_key {
            self.api_key = Some(api_key);
        }
        if let Some(base_url) = partial.base_url {
            self.base_url = base_url;
        }
        if let Some(model) = partial.model {
            self.model = model;
        }
        if let Some(temperature) = partial.temperature {
            self.temperature = temperature;
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpenAiConfig {
    pub api_key_env: String,
    pub api_key: Option<String>,
    pub base_url: String,
    pub model: String,
    pub temperature: f32,
}

impl Default for OpenAiConfig {
    fn default() -> Self {
        Self {
            api_key_env: "OPENAI_API_KEY".into(),
            api_key: None,
            base_url: "https://api.openai.com".into(),
            model: "gpt-6-luna".into(),
            temperature: 0.7,
        }
    }
}

impl OpenAiConfig {
    pub fn resolve_api_key(&self) -> Option<String> {
        resolve_api_key_value(&self.api_key, &self.api_key_env)
    }

    fn merge(&mut self, partial: PartialOpenAiConfig) {
        if let Some(api_key_env) = partial.api_key_env {
            self.api_key_env = api_key_env;
        }
        if let Some(api_key) = partial.api_key {
            self.api_key = Some(api_key);
        }
        if let Some(base_url) = partial.base_url {
            self.base_url = base_url;
        }
        if let Some(model) = partial.model {
            self.model = model;
        }
        if let Some(temperature) = partial.temperature {
            self.temperature = temperature;
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AlibabaConfig {
    pub api_key_env: String,
    pub api_key: Option<String>,
    pub base_url: String,
    pub model: String,
    pub temperature: f32,
}

impl Default for AlibabaConfig {
    fn default() -> Self {
        Self {
            api_key_env: "DASHSCOPE_API_KEY".into(),
            api_key: None,
            base_url: "https://dashscope.aliyuncs.com/compatible-mode/v1".into(),
            model: "qwen2.5-coder-32b-instruct".into(),
            temperature: 0.7,
        }
    }
}

impl AlibabaConfig {
    pub fn resolve_api_key(&self) -> Option<String> {
        resolve_api_key_value(&self.api_key, &self.api_key_env)
            .or_else(|| env::var("ALIBABA_API_KEY").ok())
            .filter(|v| !v.trim().is_empty())
    }

    fn merge(&mut self, partial: PartialAlibabaConfig) {
        if let Some(api_key_env) = partial.api_key_env {
            self.api_key_env = api_key_env;
        }
        if let Some(api_key) = partial.api_key {
            self.api_key = Some(api_key);
        }
        if let Some(base_url) = partial.base_url {
            self.base_url = base_url;
        }
        if let Some(model) = partial.model {
            self.model = model;
        }
        if let Some(temperature) = partial.temperature {
            self.temperature = temperature;
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnthropicConfig {
    pub api_key_env: String,
    pub api_key: Option<String>,
    pub base_url: String,
    pub model: String,
    pub temperature: f32,
}

impl Default for AnthropicConfig {
    fn default() -> Self {
        Self {
            api_key_env: "ANTHROPIC_API_KEY".into(),
            api_key: None,
            base_url: "https://api.anthropic.com".into(),
            model: "claude-sonnet-5-5".into(),
            temperature: 1.0,
        }
    }
}

impl AnthropicConfig {
    pub fn resolve_api_key(&self) -> Option<String> {
        resolve_api_key_value(&self.api_key, &self.api_key_env)
    }

    fn merge(&mut self, partial: PartialAnthropicConfig) {
        if let Some(api_key_env) = partial.api_key_env {
            self.api_key_env = api_key_env;
        }
        if let Some(api_key) = partial.api_key {
            self.api_key = Some(api_key);
        }
        if let Some(base_url) = partial.base_url {
            self.base_url = base_url;
        }
        if let Some(model) = partial.model {
            self.model = model;
        }
        if let Some(temperature) = partial.temperature {
            self.temperature = temperature;
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpenRouterConfig {
    pub api_key_env: String,
    pub api_key: Option<String>,
    pub base_url: String,
    pub model: String,
    pub temperature: f32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub site_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_name: Option<String>,
}

impl Default for OpenRouterConfig {
    fn default() -> Self {
        Self {
            api_key_env: "OPENROUTER_API_KEY".into(),
            api_key: None,
            base_url: "https://openrouter.ai/api".into(),
            model: "openai/gpt-6-luna".into(),
            temperature: 0.7,
            site_url: None,
            app_name: None,
        }
    }
}

impl OpenRouterConfig {
    pub fn resolve_api_key(&self) -> Option<String> {
        resolve_api_key_value(&self.api_key, &self.api_key_env)
    }

    fn merge(&mut self, partial: PartialOpenRouterConfig) {
        if let Some(api_key_env) = partial.api_key_env {
            self.api_key_env = api_key_env;
        }
        if let Some(api_key) = partial.api_key {
            self.api_key = Some(api_key);
        }
        if let Some(base_url) = partial.base_url {
            self.base_url = base_url;
        }
        if let Some(model) = partial.model {
            self.model = model;
        }
        if let Some(temperature) = partial.temperature {
            self.temperature = temperature;
        }
        if let Some(site_url) = partial.site_url {
            self.site_url = Some(site_url);
        }
        if let Some(app_name) = partial.app_name {
            self.app_name = Some(app_name);
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrustedRouterConfig {
    pub api_key_env: String,
    pub api_key: Option<String>,
    pub base_url: String,
    pub model: String,
    pub temperature: f32,
}

impl Default for TrustedRouterConfig {
    fn default() -> Self {
        Self {
            api_key_env: "TRUSTEDROUTER_API_KEY".into(),
            api_key: None,
            base_url: "https://api.trustedrouter.com".into(),
            model: "openai/gpt-6-luna".into(),
            temperature: 0.7,
        }
    }
}

impl TrustedRouterConfig {
    pub fn resolve_api_key(&self) -> Option<String> {
        resolve_api_key_value(&self.api_key, &self.api_key_env)
    }

    fn merge(&mut self, partial: PartialTrustedRouterConfig) {
        if let Some(api_key_env) = partial.api_key_env {
            self.api_key_env = api_key_env;
        }
        if let Some(api_key) = partial.api_key {
            self.api_key = Some(api_key);
        }
        if let Some(base_url) = partial.base_url {
            self.base_url = base_url;
        }
        if let Some(model) = partial.model {
            self.model = model;
        }
        if let Some(temperature) = partial.temperature {
            self.temperature = temperature;
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommandCodeConfig {
    /// Environment variable holding the Command Code API key (env-only, never stored in config).
    pub api_key_env: String,
    pub base_url: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra_headers: BTreeMap<String, String>,
}

impl Default for CommandCodeConfig {
    fn default() -> Self {
        Self {
            api_key_env: "COMMAND_CODE_API_KEY".into(),
            base_url: "https://api.commandcode.ai/provider/v1".into(),
            model: "google/gemini-3.8-flash".into(),
            temperature: None,
            top_p: None,
            reasoning_effort: None,
            extra_headers: BTreeMap::new(),
        }
    }
}

impl CommandCodeConfig {
    /// Resolve the Command Code API key strictly from the environment variable.
    pub fn resolve_api_key(&self) -> Option<String> {
        env::var(&self.api_key_env)
            .ok()
            .filter(|v| !v.trim().is_empty())
    }

    fn merge(&mut self, partial: PartialCommandCodeConfig) {
        if let Some(api_key_env) = partial.api_key_env {
            self.api_key_env = api_key_env;
        }
        if let Some(base_url) = partial.base_url {
            self.base_url = base_url;
        }
        if let Some(model) = partial.model {
            self.model = model;
        }
        if let Some(temperature) = partial.temperature {
            self.temperature = Some(temperature);
        }
        if let Some(top_p) = partial.top_p {
            self.top_p = Some(top_p);
        }
        if let Some(reasoning_effort) = partial.reasoning_effort {
            self.reasoning_effort = Some(reasoning_effort);
        }
        if let Some(extra_headers) = partial.extra_headers {
            self.extra_headers.extend(extra_headers);
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CustomProviderConfig {
    pub api_key_env: String,
    pub api_key: Option<String>,
    pub base_url: String,
    pub model: String,
    pub temperature: f32,
    pub compatibility: ProviderCompatibility,
}

impl Default for CustomProviderConfig {
    fn default() -> Self {
        Self {
            api_key_env: "CUSTOM_PROVIDER_API_KEY".into(),
            api_key: None,
            base_url: String::new(),
            model: "custom-model".into(),
            temperature: 0.7,
            compatibility: ProviderCompatibility::OpenAi,
        }
    }
}

impl CustomProviderConfig {
    pub fn resolve_api_key(&self) -> Option<String> {
        resolve_api_key_value(&self.api_key, &self.api_key_env)
    }

    fn merge(&mut self, partial: PartialCustomProviderConfig) {
        if let Some(api_key_env) = partial.api_key_env {
            self.api_key_env = api_key_env;
        }
        if let Some(api_key) = partial.api_key {
            self.api_key = Some(api_key);
        }
        if let Some(base_url) = partial.base_url {
            self.base_url = base_url;
        }
        if let Some(model) = partial.model {
            self.model = model;
        }
        if let Some(temperature) = partial.temperature {
            self.temperature = temperature;
        }
        if let Some(compatibility) = partial.compatibility {
            self.compatibility = compatibility;
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelConfig {
    pub default_model: String,
    pub max_tokens: u32,
    pub enable_thinking: bool,
    pub thinking_budget: u32,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub aliases: BTreeMap<String, String>,
    /// Last N used model names for F2 cycling.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recent_models: Vec<String>,
}

impl Default for ModelConfig {
    fn default() -> Self {
        Self {
            default_model: "MiniMax-M3.1-Flash".into(),
            max_tokens: 32768,
            enable_thinking: false,
            thinking_budget: 5120,
            aliases: default_model_aliases(),
            recent_models: Vec::new(),
        }
    }
}

impl ModelConfig {
    fn merge(&mut self, partial: PartialModelConfig) {
        if let Some(default_model) = partial.default_model {
            self.default_model = default_model;
        }
        if let Some(max_tokens) = partial.max_tokens {
            self.max_tokens = max_tokens;
        }
        if let Some(enable_thinking) = partial.enable_thinking {
            self.enable_thinking = enable_thinking;
        }
        if let Some(thinking_budget) = partial.thinking_budget {
            self.thinking_budget = thinking_budget;
        }
        if let Some(aliases) = partial.aliases {
            self.aliases = aliases;
        }
        if let Some(recent_models) = partial.recent_models {
            self.recent_models = recent_models;
        }
    }

    pub fn resolve_alias(&self, raw: &str) -> String {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return self.default_model.clone();
        }

        let lowered = trimmed.to_ascii_lowercase();
        self.aliases
            .get(&lowered)
            .cloned()
            .unwrap_or_else(|| trimmed.to_string())
    }

    /// Push a model name to the front of the recent list, deduplicating and capping at 8.
    pub fn track_recent_model(&mut self, model: &str) {
        self.recent_models.retain(|m| m != model);
        self.recent_models.insert(0, model.to_string());
        self.recent_models.truncate(8);
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct PermissionConfig {
    pub mode: PermissionMode,
    pub allow: Vec<String>,
    pub deny: Vec<String>,
    pub ask: Vec<String>,
}

impl PermissionConfig {
    fn merge(&mut self, partial: PartialPermissionConfig) {
        if let Some(mode) = partial.mode {
            self.mode = mode;
        }
        if let Some(allow) = partial.allow {
            self.allow = allow;
        }
        if let Some(deny) = partial.deny {
            self.deny = deny;
        }
        if let Some(ask) = partial.ask {
            self.ask = ask;
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "kebab-case")]
pub enum PermissionMode {
    #[default]
    Default,
    Plan,
    AcceptEdits,
    DontAsk,
    BypassPermissions,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionConfig {
    pub history_dir: PathBuf,
    #[serde(alias = "max_turn_per_run")]
    pub max_turns_per_run: u32,
    pub max_tool_calls_per_turn: u32,
    pub checkpoint_interval: u32,
    /// File that stores the last active session ID for auto-resume.
    pub last_session_file: PathBuf,
    /// Auto-compact when switching away from a session.
    #[serde(default)]
    pub auto_compact_on_finish: bool,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            history_dir: PathBuf::from(".nca/sessions"),
            max_turns_per_run: 128,
            max_tool_calls_per_turn: 200,
            checkpoint_interval: 5,
            last_session_file: PathBuf::from(".nca/.last_session"),
            auto_compact_on_finish: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HarnessConfig {
    pub built_in_enabled: bool,
    pub project_instructions_path: PathBuf,
    pub local_instructions_path: PathBuf,
    pub skill_directories: Vec<PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct McpConfig {
    #[serde(default)]
    pub expose_in_safe_mode: bool,
    #[serde(default)]
    pub servers: Vec<McpServerConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpServerConfig {
    pub name: String,
    /// Command that starts a local (stdio) server. Unused when `url` is set.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
    /// Endpoint of a remote server that speaks streamable HTTP. Set this instead of `command`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Extra request headers for a remote server. Put only non-secret values here.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    /// Name of an environment variable that holds the bearer token. The token itself is never stored in config.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bearer_token_env: Option<String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryConfig {
    pub file_path: PathBuf,
    #[serde(default = "default_max_memory_notes")]
    pub max_notes: usize,
    #[serde(default)]
    pub auto_compact_on_finish: bool,
    /// Context management configuration.
    #[serde(default)]
    pub context: ContextConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextConfig {
    /// Target context window size (approximate tokens).
    /// Set to 0 for auto-detection based on model, or specify a custom value.
    /// Auto-detection uses known model context windows.
    #[serde(default)]
    pub context_window_target: usize,
    /// Use model-specific context window detection.
    /// When true, ignores context_window_target and auto-detects from model name.
    #[serde(default = "default_true")]
    pub auto_detect_context_window: bool,
    /// When true with `auto_detect_context_window`, query the active provider's models API
    /// before falling back to built-in tables. OpenRouter's catalog is public; OpenAI and
    /// Anthropic require configured API keys. Set `NCA_SKIP_CONTEXT_API=1` to disable at runtime.
    /// Catalog responses are cached in-process; override TTL with `NCA_CONTEXT_API_CACHE_TTL_SECS`.
    #[serde(default = "default_true")]
    pub query_provider_models_api: bool,
    /// Maximum messages to retain after compaction.
    #[serde(default = "default_max_retained_messages")]
    pub max_retained_messages: usize,
    /// Percentage of context window that triggers auto-summarize (0-100).
    #[serde(default = "default_summarize_threshold")]
    pub auto_summarize_threshold: u8,
    /// Enable automatic context summarization.
    #[serde(default = "default_true")]
    pub enable_auto_summarize: bool,
    /// Opt-in deterministic provider-request compaction.
    /// `off` (default) sends canonical history unchanged.
    /// `dry_run` computes savings diagnostics but still sends the full history.
    /// `on` sends a compact cloned view while persisting canonical history.
    #[serde(default)]
    pub smart_compaction_mode: SmartCompactionMode,
}

/// Provider-request smart compaction mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SmartCompactionMode {
    #[default]
    Off,
    DryRun,
    On,
}

impl SmartCompactionMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::DryRun => "dry_run",
            Self::On => "on",
        }
    }

    pub fn is_enabled(self) -> bool {
        !matches!(self, Self::Off)
    }
}

impl Default for ContextConfig {
    fn default() -> Self {
        Self {
            context_window_target: 0, // 0 means auto-detect
            auto_detect_context_window: true,
            query_provider_models_api: true,
            max_retained_messages: default_max_retained_messages(),
            auto_summarize_threshold: default_summarize_threshold(),
            enable_auto_summarize: default_true(),
            smart_compaction_mode: SmartCompactionMode::On,
        }
    }
}

fn default_summarize_threshold() -> u8 {
    75
}

fn default_max_retained_messages() -> usize {
    50
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct HookConfig {
    #[serde(default)]
    pub session_start: Vec<HookCommand>,
    #[serde(default)]
    pub session_end: Vec<HookCommand>,
    #[serde(default)]
    pub pre_tool_use: Vec<HookCommand>,
    #[serde(default)]
    pub post_tool_use: Vec<HookCommand>,
    #[serde(default)]
    pub post_tool_failure: Vec<HookCommand>,
    #[serde(default)]
    pub approval_requested: Vec<HookCommand>,
    #[serde(default)]
    pub subagent_start: Vec<HookCommand>,
    #[serde(default)]
    pub subagent_stop: Vec<HookCommand>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HookCommand {
    pub command: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matcher: Option<String>,
    #[serde(default)]
    pub blocking: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebConfig {
    pub timeout_secs: u64,
    pub max_fetch_chars: usize,
    pub default_search_limit: usize,
    pub user_agent: String,
    /// Search backends, tried in order until one returns usable results. Keyed and
    /// keyless entries share this list; `default_search_backends` documents the order.
    #[serde(default = "default_search_backends")]
    pub search_backends: Vec<String>,
    /// User agent for search requests. Search engines block clients that announce
    /// themselves as such, so this defaults to a browser agent rather than `user_agent`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub search_user_agent: Option<String>,
    /// API keys for search backends, by backend name ("keenable", "exa", "tavily",
    /// "serper", "brave-api"). Keenable accepts an optional key; the other API
    /// backends are skipped when no key is set here or in their environment variable.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub search_keys: BTreeMap<String, String>,
}

impl Default for WebConfig {
    fn default() -> Self {
        Self {
            timeout_secs: 15,
            max_fetch_chars: 25_000,
            default_search_limit: 5,
            user_agent: "nca/0.5 (+https://github.com/user/native-cli-ai)".into(),
            search_backends: default_search_backends(),
            search_user_agent: None,
            search_keys: BTreeMap::new(),
        }
    }
}

/// Search backends in the order they are tried.
///
/// Keenable's public API is the keyless primary. Other API providers are tried next when
/// configured with keys, followed by HTML scrapers as best-effort fallbacks. Availability
/// varies by network: DuckDuckGo is unreachable on some networks, Bing serves decoy
/// results to some clients, and Mojeek serves a bot challenge, so the tool walks the list.
fn default_search_backends() -> Vec<String> {
    [
        "keenable",
        "exa",
        "tavily",
        "serper",
        "brave-api",
        "brave",
        "duckduckgo",
        "bing",
        "mojeek",
    ]
    .into_iter()
    .map(String::from)
    .collect()
}

impl WebConfig {
    fn merge(&mut self, partial: PartialWebConfig) {
        if let Some(timeout_secs) = partial.timeout_secs {
            self.timeout_secs = timeout_secs;
        }
        if let Some(max_fetch_chars) = partial.max_fetch_chars {
            self.max_fetch_chars = max_fetch_chars;
        }
        if let Some(default_search_limit) = partial.default_search_limit {
            self.default_search_limit = default_search_limit;
        }
        if let Some(user_agent) = partial.user_agent {
            self.user_agent = user_agent;
        }
        if let Some(search_backends) = partial.search_backends {
            self.search_backends = search_backends;
        }
        if let Some(search_user_agent) = partial.search_user_agent {
            self.search_user_agent = Some(search_user_agent);
        }
        if let Some(search_keys) = partial.search_keys {
            self.search_keys = search_keys;
        }
    }
}

impl Default for HarnessConfig {
    fn default() -> Self {
        Self {
            built_in_enabled: true,
            project_instructions_path: PathBuf::from(".ncarc"),
            local_instructions_path: PathBuf::from(".nca/instructions.md"),
            skill_directories: default_skill_directories(),
        }
    }
}

impl HarnessConfig {
    fn merge(&mut self, partial: PartialHarnessConfig) {
        if let Some(enabled) = partial.built_in_enabled {
            self.built_in_enabled = enabled;
        }
        if let Some(path) = partial.project_instructions_path {
            self.project_instructions_path = path;
        }
        if let Some(path) = partial.local_instructions_path {
            self.local_instructions_path = path;
        }
        if let Some(skill_directories) = partial.skill_directories {
            self.skill_directories = skill_directories;
        }
    }
}

impl McpConfig {
    fn merge(&mut self, partial: PartialMcpConfig) {
        if let Some(expose_in_safe_mode) = partial.expose_in_safe_mode {
            self.expose_in_safe_mode = expose_in_safe_mode;
        }
        if let Some(servers) = partial.servers {
            self.servers = servers;
        }
    }
}

impl Default for MemoryConfig {
    fn default() -> Self {
        Self {
            file_path: PathBuf::from(".nca/memory.json"),
            max_notes: default_max_memory_notes(),
            auto_compact_on_finish: false,
            context: ContextConfig::default(),
        }
    }
}

impl MemoryConfig {
    fn merge(&mut self, partial: PartialMemoryConfig) {
        if let Some(file_path) = partial.file_path {
            self.file_path = file_path;
        }
        if let Some(max_notes) = partial.max_notes {
            self.max_notes = max_notes;
        }
        if let Some(auto_compact_on_finish) = partial.auto_compact_on_finish {
            self.auto_compact_on_finish = auto_compact_on_finish;
        }
        if let Some(context) = partial.context {
            self.context.merge(context);
        }
    }
}

impl ContextConfig {
    fn merge(&mut self, partial: PartialContextConfig) {
        if let Some(auto_detect) = partial.auto_detect_context_window {
            self.auto_detect_context_window = auto_detect;
        }
        if let Some(context_window_target) = partial.context_window_target {
            self.context_window_target = context_window_target;
        }
        if let Some(max_retained_messages) = partial.max_retained_messages {
            self.max_retained_messages = max_retained_messages;
        }
        if let Some(auto_summarize_threshold) = partial.auto_summarize_threshold {
            self.auto_summarize_threshold = auto_summarize_threshold;
        }
        if let Some(enable_auto_summarize) = partial.enable_auto_summarize {
            self.enable_auto_summarize = enable_auto_summarize;
        }
        if let Some(query_provider_models_api) = partial.query_provider_models_api {
            self.query_provider_models_api = query_provider_models_api;
        }
        if let Some(smart_compaction_mode) = partial.smart_compaction_mode {
            self.smart_compaction_mode = smart_compaction_mode;
        }
    }
}

impl HookConfig {
    fn merge(&mut self, partial: PartialHookConfig) {
        if let Some(session_start) = partial.session_start {
            self.session_start = session_start;
        }
        if let Some(session_end) = partial.session_end {
            self.session_end = session_end;
        }
        if let Some(pre_tool_use) = partial.pre_tool_use {
            self.pre_tool_use = pre_tool_use;
        }
        if let Some(post_tool_use) = partial.post_tool_use {
            self.post_tool_use = post_tool_use;
        }
        if let Some(post_tool_failure) = partial.post_tool_failure {
            self.post_tool_failure = post_tool_failure;
        }
        if let Some(approval_requested) = partial.approval_requested {
            self.approval_requested = approval_requested;
        }
        if let Some(subagent_start) = partial.subagent_start {
            self.subagent_start = subagent_start;
        }
        if let Some(subagent_stop) = partial.subagent_stop {
            self.subagent_stop = subagent_stop;
        }
    }
}

impl SessionConfig {
    fn merge(&mut self, partial: PartialSessionConfig) {
        if let Some(history_dir) = partial.history_dir {
            self.history_dir = history_dir;
        }
        if let Some(max_turns_per_run) = partial.max_turns_per_run {
            self.max_turns_per_run = max_turns_per_run;
        }
        if let Some(max_tool_calls_per_turn) = partial.max_tool_calls_per_turn {
            self.max_tool_calls_per_turn = max_tool_calls_per_turn;
        }
        if let Some(checkpoint_interval) = partial.checkpoint_interval {
            self.checkpoint_interval = checkpoint_interval;
        }
        if let Some(last_session_file) = partial.last_session_file {
            self.last_session_file = last_session_file;
        }
        if let Some(auto_compact_on_finish) = partial.auto_compact_on_finish {
            self.auto_compact_on_finish = auto_compact_on_finish;
        }
    }
}

#[derive(Debug, Clone, Deserialize, Default)]
struct PartialNcaConfig {
    provider: Option<PartialProviderConfig>,
    model: Option<PartialModelConfig>,
    permissions: Option<PartialPermissionConfig>,
    session: Option<PartialSessionConfig>,
    harness: Option<PartialHarnessConfig>,
    mcp: Option<PartialMcpConfig>,
    memory: Option<PartialMemoryConfig>,
    hooks: Option<PartialHookConfig>,
    web: Option<PartialWebConfig>,
    recording: Option<PartialRecordingConfig>,
    ui: Option<PartialUiConfig>,
    pricing: Option<BTreeMap<String, ModelPricing>>,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct PartialRecordingConfig {
    dir: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct PartialUiConfig {
    editor: Option<String>,
    theme: Option<String>,
    hide_tips: Option<bool>,
    scroll_speed: Option<u16>,
    onboarding_completed: Option<bool>,
    mouse_capture: Option<bool>,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct PartialProviderConfig {
    #[serde(alias = "name")]
    default: Option<ProviderKind>,
    model: Option<String>,
    minimax: Option<PartialMiniMaxConfig>,
    openai: Option<PartialOpenAiConfig>,
    anthropic: Option<PartialAnthropicConfig>,
    openrouter: Option<PartialOpenRouterConfig>,
    custom: Option<PartialCustomProviderConfig>,
    alibaba: Option<PartialAlibabaConfig>,
    commandcode: Option<PartialCommandCodeConfig>,
    trustedrouter: Option<PartialTrustedRouterConfig>,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct PartialCommandCodeConfig {
    api_key_env: Option<String>,
    base_url: Option<String>,
    model: Option<String>,
    temperature: Option<f32>,
    top_p: Option<f32>,
    reasoning_effort: Option<String>,
    extra_headers: Option<BTreeMap<String, String>>,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct PartialMiniMaxConfig {
    api_key_env: Option<String>,
    api_key: Option<String>,
    base_url: Option<String>,
    model: Option<String>,
    temperature: Option<f32>,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct PartialOpenAiConfig {
    api_key_env: Option<String>,
    api_key: Option<String>,
    base_url: Option<String>,
    model: Option<String>,
    temperature: Option<f32>,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct PartialAlibabaConfig {
    api_key_env: Option<String>,
    api_key: Option<String>,
    base_url: Option<String>,
    model: Option<String>,
    temperature: Option<f32>,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct PartialAnthropicConfig {
    api_key_env: Option<String>,
    api_key: Option<String>,
    base_url: Option<String>,
    model: Option<String>,
    temperature: Option<f32>,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct PartialOpenRouterConfig {
    api_key_env: Option<String>,
    api_key: Option<String>,
    base_url: Option<String>,
    model: Option<String>,
    temperature: Option<f32>,
    site_url: Option<String>,
    app_name: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct PartialTrustedRouterConfig {
    api_key_env: Option<String>,
    api_key: Option<String>,
    base_url: Option<String>,
    model: Option<String>,
    temperature: Option<f32>,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct PartialCustomProviderConfig {
    api_key_env: Option<String>,
    api_key: Option<String>,
    base_url: Option<String>,
    model: Option<String>,
    temperature: Option<f32>,
    compatibility: Option<ProviderCompatibility>,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct PartialModelConfig {
    default_model: Option<String>,
    max_tokens: Option<u32>,
    enable_thinking: Option<bool>,
    thinking_budget: Option<u32>,
    aliases: Option<BTreeMap<String, String>>,
    recent_models: Option<Vec<String>>,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct PartialPermissionConfig {
    mode: Option<PermissionMode>,
    allow: Option<Vec<String>>,
    deny: Option<Vec<String>>,
    ask: Option<Vec<String>>,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct PartialSessionConfig {
    history_dir: Option<PathBuf>,
    #[serde(alias = "max_turn_per_run")]
    max_turns_per_run: Option<u32>,
    max_tool_calls_per_turn: Option<u32>,
    checkpoint_interval: Option<u32>,
    last_session_file: Option<PathBuf>,
    auto_compact_on_finish: Option<bool>,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct PartialHarnessConfig {
    built_in_enabled: Option<bool>,
    project_instructions_path: Option<PathBuf>,
    local_instructions_path: Option<PathBuf>,
    skill_directories: Option<Vec<PathBuf>>,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct PartialMcpConfig {
    expose_in_safe_mode: Option<bool>,
    servers: Option<Vec<McpServerConfig>>,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct PartialMemoryConfig {
    file_path: Option<PathBuf>,
    max_notes: Option<usize>,
    auto_compact_on_finish: Option<bool>,
    context: Option<PartialContextConfig>,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct PartialContextConfig {
    context_window_target: Option<usize>,
    auto_detect_context_window: Option<bool>,
    query_provider_models_api: Option<bool>,
    max_retained_messages: Option<usize>,
    auto_summarize_threshold: Option<u8>,
    enable_auto_summarize: Option<bool>,
    smart_compaction_mode: Option<SmartCompactionMode>,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct PartialHookConfig {
    session_start: Option<Vec<HookCommand>>,
    session_end: Option<Vec<HookCommand>>,
    pre_tool_use: Option<Vec<HookCommand>>,
    post_tool_use: Option<Vec<HookCommand>>,
    post_tool_failure: Option<Vec<HookCommand>>,
    approval_requested: Option<Vec<HookCommand>>,
    subagent_start: Option<Vec<HookCommand>>,
    subagent_stop: Option<Vec<HookCommand>>,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct PartialWebConfig {
    timeout_secs: Option<u64>,
    max_fetch_chars: Option<usize>,
    default_search_limit: Option<usize>,
    user_agent: Option<String>,
    search_backends: Option<Vec<String>>,
    search_user_agent: Option<String>,
    search_keys: Option<BTreeMap<String, String>>,
}

fn default_true() -> bool {
    true
}

fn default_max_memory_notes() -> usize {
    128
}

fn default_model_aliases() -> BTreeMap<String, String> {
    BTreeMap::from([
        ("default".into(), "MiniMax-M3.1-Flash".into()),
        ("minimax".into(), "MiniMax-M3.1-Flash".into()),
        ("m3.1-flash".into(), "MiniMax-M3.1-Flash".into()),
        ("m2.5".into(), "MiniMax-M2.5".into()),
        ("coding".into(), "MiniMax-M3.1-Flash".into()),
        ("reasoning".into(), "MiniMax-M3.1-Flash".into()),
        ("openai".into(), "gpt-6-luna".into()),
        ("gpt4o".into(), "gpt-4o".into()),
        ("gpt4omini".into(), "gpt-4o-mini".into()),
        ("claude".into(), "claude-sonnet-5-5".into()),
        ("claude-sonnet".into(), "claude-sonnet-5-5".into()),
        ("openrouter".into(), "openai/gpt-6-luna".into()),
        ("trustedrouter".into(), "openai/gpt-6-luna".into()),
        ("alibaba".into(), "qwen2.5-coder-32b-instruct".into()),
        ("qwen".into(), "qwen2.5-coder-32b-instruct".into()),
        ("dashscope".into(), "qwen2.5-coder-32b-instruct".into()),
    ])
}

fn resolve_api_key_value(inline: &Option<String>, env_name: &str) -> Option<String> {
    inline
        .as_deref()
        .filter(|v| !v.trim().is_empty())
        .map(String::from)
        .or_else(|| env::var(env_name).ok())
        .filter(|v| !v.trim().is_empty())
}

fn default_skill_directories() -> Vec<PathBuf> {
    let mut dirs = vec![
        PathBuf::from(".nca/skills"),
        PathBuf::from(".claude/skills"),
    ];
    if let Some(product) = nca_product_home() {
        dirs.push(product.join("skills"));
    }
    if let Some(legacy) = legacy_nca_home_dir() {
        dirs.push(legacy.join("skills"));
    }
    dirs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_accepts_max_turn_per_run_typo_alias() {
        let raw = r#"
            [session]
            max_turn_per_run = 99
        "#;
        let partial: PartialNcaConfig = toml::from_str(raw).expect("parse");
        let session = partial.session.expect("session table");
        assert_eq!(session.max_turns_per_run, Some(99));
    }

    #[test]
    fn pricing_entries_merge_by_model_id() {
        let raw = r#"
            [pricing."MiniMax-M3.1-Flash"]
            input_per_mtok = 0.2
            output_per_mtok = 0.8
            cached_input_per_mtok = 0.02

            [pricing."deepseek-v4-1-flash"]
            input_per_mtok = 0.27
            output_per_mtok = 1.1
        "#;
        let partial: PartialNcaConfig = toml::from_str(raw).expect("parse");
        let mut config = NcaConfig::default();
        config.merge(partial);

        let minimax = config
            .pricing
            .get("MiniMax-M3.1-Flash")
            .expect("minimax price");
        assert_eq!(minimax.input_per_mtok, 0.2);
        assert_eq!(minimax.cached_input_per_mtok, Some(0.02));
        assert_eq!(minimax.cache_write_per_mtok, None);
        assert_eq!(config.pricing.len(), 2);
    }

    #[test]
    fn apply_model_override_updates_selected_provider_model() {
        let mut config = NcaConfig::default();
        config.provider.default = ProviderKind::OpenAi;
        config.sync_default_model_from_provider();

        config.apply_model_override("gpt4o");

        assert_eq!(config.provider.openai.model, "gpt-4o");
        assert_eq!(config.model.default_model, "gpt-4o");
        assert_eq!(config.provider.minimax.model, "MiniMax-M3.1-Flash");
    }

    #[test]
    fn apply_env_supports_openai_anthropic_openrouter_and_custom() {
        let _guard = EnvGuard::set(&[
            ("NCA_DEFAULT_PROVIDER", Some("openrouter")),
            ("OPENAI_API_KEY", Some("openai-key")),
            ("OPENAI_MODEL", Some("gpt-4o")),
            ("ANTHROPIC_API_KEY", Some("anthropic-key")),
            ("ANTHROPIC_MODEL", Some("claude-3-7-sonnet-20250219")),
            ("OPENROUTER_API_KEY", Some("openrouter-key")),
            ("OPENROUTER_MODEL", Some("anthropic/claude-3.7-sonnet")),
            ("OPENROUTER_SITE_URL", Some("https://nca.test")),
            ("OPENROUTER_APP_NAME", Some("Native CLI AI")),
            ("CUSTOM_PROVIDER_API_KEY", Some("custom-key")),
            ("CUSTOM_PROVIDER_BASE_URL", Some("https://custom.example")),
            ("CUSTOM_PROVIDER_MODEL", Some("custom-model-x")),
            ("CUSTOM_PROVIDER_COMPATIBILITY", Some("anthropic")),
        ]);

        let mut config = NcaConfig::default();
        config.apply_env();

        assert_eq!(config.provider.default, ProviderKind::OpenRouter);
        assert_eq!(
            config.provider.openai.resolve_api_key().as_deref(),
            Some("openai-key")
        );
        assert_eq!(
            config.provider.anthropic.resolve_api_key().as_deref(),
            Some("anthropic-key")
        );
        assert_eq!(
            config.provider.openrouter.resolve_api_key().as_deref(),
            Some("openrouter-key")
        );
        assert_eq!(config.provider.openai.model, "gpt-4o");
        assert_eq!(
            config.provider.anthropic.model,
            "claude-3-7-sonnet-20250219"
        );
        assert_eq!(
            config.provider.openrouter.model,
            "anthropic/claude-3.7-sonnet"
        );
        assert_eq!(
            config.provider.openrouter.site_url.as_deref(),
            Some("https://nca.test")
        );
        assert_eq!(
            config.provider.openrouter.app_name.as_deref(),
            Some("Native CLI AI")
        );
        assert_eq!(
            config.provider.custom.resolve_api_key().as_deref(),
            Some("custom-key")
        );
        assert_eq!(config.provider.custom.base_url, "https://custom.example");
        assert_eq!(config.provider.custom.model, "custom-model-x");
        assert_eq!(
            config.provider.custom.compatibility,
            ProviderCompatibility::Anthropic
        );
        assert_eq!(config.model.default_model, "anthropic/claude-3.7-sonnet");
    }

    #[test]
    fn trustedrouter_reads_its_env_vars_and_config_section() {
        let _guard = EnvGuard::set(&[
            ("NCA_DEFAULT_PROVIDER", Some("trustedrouter")),
            ("TRUSTEDROUTER_API_KEY", Some("trustedrouter-key")),
            ("TRUSTEDROUTER_MODEL", Some("anthropic/claude-sonnet-5.5")),
        ]);
        let partial: PartialNcaConfig =
            toml::from_str("[provider.trustedrouter]\nmodel = \"from-file\"\ntemperature = 0.2\n")
                .expect("parse");
        let mut config = NcaConfig::default();
        config.merge(partial);
        assert_eq!(config.provider.trustedrouter.model, "from-file");
        config.apply_env();

        assert_eq!(config.provider.default, ProviderKind::TrustedRouter);
        assert_eq!(config.model.default_model, "anthropic/claude-sonnet-5.5");
        assert_eq!(config.provider.trustedrouter.temperature, 0.2);
        assert_eq!(
            config.provider.api_key_env_for(ProviderKind::TrustedRouter),
            "TRUSTEDROUTER_API_KEY"
        );
        assert_eq!(
            config.provider.trustedrouter.resolve_api_key().as_deref(),
            Some("trustedrouter-key")
        );
        assert_eq!(
            config
                .redacted_for_display()
                .provider
                .trustedrouter
                .api_key
                .as_deref(),
            Some("[REDACTED]")
        );
    }

    struct EnvGuard {
        previous: Vec<(String, Option<String>)>,
        _lock: std::sync::MutexGuard<'static, ()>,
    }

    impl EnvGuard {
        fn set(vars: &[(&str, Option<&str>)]) -> Self {
            static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
            let lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let mut previous = Vec::new();
            for (key, value) in vars {
                previous.push((key.to_string(), env::var(key).ok()));
                match value {
                    Some(value) => unsafe { env::set_var(key, value) },
                    None => unsafe { env::remove_var(key) },
                }
            }
            Self {
                previous,
                _lock: lock,
            }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            for (key, value) in self.previous.drain(..) {
                match value {
                    Some(value) => unsafe { env::set_var(&key, value) },
                    None => unsafe { env::remove_var(&key) },
                }
            }
        }
    }

    #[test]
    fn workspace_cache_id_stable_for_same_path() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (id1, p1) = workspace_cache_id(dir.path()).expect("id");
        let (id2, p2) = workspace_cache_id(dir.path()).expect("id");
        assert_eq!(id1, id2);
        assert_eq!(p1, p2);
        assert!(id1.contains('-'));
        assert!(id1.len() > 16);
    }

    #[test]
    fn product_home_respects_xdg_data_home() {
        let xdg = tempfile::tempdir().expect("xdg");
        let _guard = EnvGuard::set(&[
            ("NCA_HOME", None),
            ("XDG_DATA_HOME", Some(xdg.path().to_str().unwrap())),
        ]);
        let product = nca_product_home().expect("product home");
        assert_eq!(product, xdg.path().join("ncacli"));
    }

    #[test]
    fn product_home_defaults_to_xdg_local_share() {
        let home = tempfile::tempdir().expect("home");
        let _guard = EnvGuard::set(&[
            ("HOME", Some(home.path().to_str().unwrap())),
            ("NCA_HOME", None),
            ("XDG_DATA_HOME", None),
        ]);
        let product = nca_product_home().expect("product home");
        assert_eq!(product, home.path().join(".local/share/ncacli"));
    }

    #[test]
    fn product_home_and_session_paths_use_nca_home() {
        let home = tempfile::tempdir().expect("home");
        let ws = tempfile::tempdir().expect("ws");
        let _guard = EnvGuard::set(&[("NCA_HOME", Some(home.path().to_str().unwrap()))]);
        let product = nca_product_home().expect("product home");
        assert_eq!(product, home.path());

        let config = NcaConfig::default();
        let sessions = resolve_sessions_dir(&config, ws.path());
        assert!(sessions.starts_with(home.path().join("workspaces")));
        assert!(sessions.ends_with("sessions"));

        let memory = resolve_memory_path(&config, ws.path());
        assert!(memory.ends_with("memory.json"));

        let last = resolve_last_session_path(&config, ws.path());
        assert!(last.ends_with("last_session"));
    }

    #[test]
    fn explicit_relative_history_dir_stays_workspace_local() {
        let home = tempfile::tempdir().expect("home");
        let ws = tempfile::tempdir().expect("ws");
        let _guard = EnvGuard::set(&[("NCA_HOME", Some(home.path().to_str().unwrap()))]);
        let mut config = NcaConfig::default();
        config.session.history_dir = PathBuf::from("custom-sessions");
        let sessions = resolve_sessions_dir(&config, ws.path());
        assert_eq!(sessions, ws.path().join("custom-sessions"));
    }

    #[test]
    fn readonly_custom_history_dir_ignores_legacy_sessions() {
        let home = tempfile::tempdir().expect("home");
        let ws = tempfile::tempdir().expect("ws");
        let _guard = EnvGuard::set(&[("NCA_HOME", Some(home.path().to_str().unwrap()))]);
        let legacy = ws.path().join(".nca/sessions");
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::write(legacy.join("legacy.json"), "{}").unwrap();

        let mut config = NcaConfig::default();
        config.session.history_dir = PathBuf::from("custom-sessions");
        let resolved = resolve_sessions_dir_for_read(&config, ws.path());
        assert_eq!(resolved, ws.path().join("custom-sessions"));
    }

    #[test]
    fn readonly_default_history_dir_falls_back_to_legacy_sessions() {
        let home = tempfile::tempdir().expect("home");
        let ws = tempfile::tempdir().expect("ws");
        let _guard = EnvGuard::set(&[("NCA_HOME", Some(home.path().to_str().unwrap()))]);
        let legacy = ws.path().join(".nca/sessions");
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::write(legacy.join("legacy.json"), "{}").unwrap();

        let config = NcaConfig::default();
        let resolved = resolve_sessions_dir_for_read(&config, ws.path());
        assert_eq!(resolved, legacy);
    }

    #[test]
    fn recordings_default_to_the_project_data_folder() {
        let home = tempfile::tempdir().expect("home");
        let ws = tempfile::tempdir().expect("ws");
        let _guard = EnvGuard::set(&[("NCA_HOME", Some(home.path().to_str().unwrap()))]);
        let dir = resolve_recordings_dir("", ws.path()).expect("recordings dir");
        let (id, _) = workspace_cache_id(ws.path()).expect("workspace id");
        assert_eq!(
            dir,
            home.path().join("workspaces").join(id).join("recordings")
        );
        assert!(!dir.starts_with(ws.path()));
    }

    #[test]
    fn recordings_dir_can_be_inside_the_project_or_elsewhere() {
        let home = tempfile::tempdir().expect("home");
        let ws = tempfile::tempdir().expect("ws");
        let elsewhere = tempfile::tempdir().expect("elsewhere");
        let _guard = EnvGuard::set(&[("NCA_HOME", Some(home.path().to_str().unwrap()))]);
        let inside = resolve_recordings_dir(".nca/recordings", ws.path()).expect("relative");
        assert_eq!(inside, ws.path().join(".nca/recordings"));
        let absolute = elsewhere.path().to_str().unwrap();
        let outside = resolve_recordings_dir(absolute, ws.path()).expect("absolute");
        assert_eq!(outside, elsewhere.path());
    }

    #[test]
    fn recording_dir_loads_from_the_project_config_file() {
        let ws = tempfile::tempdir().expect("ws");
        let path = workspace_config_path(ws.path());
        std::fs::create_dir_all(path.parent().unwrap()).expect("local dir");
        std::fs::write(&path, "[recording]\ndir = \".nca/recordings\"\n").expect("write config");
        let config = NcaConfig::load_workspace_file(ws.path()).expect("load");
        assert_eq!(config.recording.dir, ".nca/recordings");
    }

    #[test]
    fn migrate_copies_legacy_project_sessions() {
        let home = tempfile::tempdir().expect("home");
        let ws = tempfile::tempdir().expect("ws");
        let _guard = EnvGuard::set(&[("NCA_HOME", Some(home.path().to_str().unwrap()))]);

        let legacy = ws.path().join(".nca/sessions");
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::write(legacy.join("s1.json"), "{}").unwrap();
        std::fs::write(ws.path().join(".nca/.last_session"), "s1").unwrap();
        std::fs::write(ws.path().join(".nca/memory.json"), "{\"notes\":[]}").unwrap();

        let migrated = migrate_workspace_data_if_needed(ws.path()).expect("migrate");
        assert!(migrated);
        let dest = resolve_sessions_dir(&NcaConfig::default(), ws.path());
        assert!(dest.join("s1.json").exists());
        assert!(resolve_last_session_path(&NcaConfig::default(), ws.path()).exists());
        assert!(resolve_memory_path(&NcaConfig::default(), ws.path()).exists());
        // Legacy left in place
        assert!(legacy.join("s1.json").exists());
    }

    #[test]
    fn migrate_runs_for_a_workspace_that_is_not_the_process_cwd() {
        let home = tempfile::tempdir().expect("home");
        let ws = tempfile::tempdir().expect("ws");
        let _guard = EnvGuard::set(&[("NCA_HOME", Some(home.path().to_str().unwrap()))]);

        let legacy = ws.path().join(".nca/sessions");
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::write(legacy.join("away.json"), "{}").unwrap();
        let migrated = migrate_workspace_data_if_needed(ws.path());

        assert!(migrated.expect("migrate"));
        let dest = resolve_sessions_dir(&NcaConfig::default(), ws.path());
        assert!(dest.join("away.json").exists());
    }

    #[test]
    fn migrate_copies_legacy_project_history() {
        let home = tempfile::tempdir().expect("home");
        let ws = tempfile::tempdir().expect("ws");
        let _guard = EnvGuard::set(&[("NCA_HOME", Some(home.path().to_str().unwrap()))]);
        std::fs::create_dir_all(ws.path().join(".nca")).unwrap();
        std::fs::write(ws.path().join(".nca/.history"), "first\nsecond\n").unwrap();

        migrate_workspace_data_if_needed(ws.path()).expect("migrate");
        let copied = workspace_history_path(ws.path()).expect("history path");
        assert!(copied.starts_with(home.path()));
        assert_eq!(std::fs::read_to_string(&copied).unwrap(), "first\nsecond\n");
        // The project copy stays; removing it is a separate step.
        assert!(ws.path().join(".nca/.history").exists());
    }

    #[test]
    fn ui_editor_roundtrips_through_workspace_file() {
        let _guard = EnvGuard::set(&[("NCA_EDITOR", None), ("EDITOR", None)]);
        let dir = tempfile::tempdir().expect("tempdir");
        let mut config = NcaConfig::default();
        config.ui.editor = Some("vim".into());
        config.set_default_provider(ProviderKind::MiniMax);
        config.save_workspace_file(dir.path()).expect("save");

        let loaded = NcaConfig::load_for_workspace(dir.path()).expect("load");
        assert_eq!(loaded.ui.editor.as_deref(), Some("vim"));
        assert_eq!(loaded.effective_editor_command(), "vim");
    }

    #[test]
    fn provider_kind_from_cli_name() {
        assert_eq!(
            ProviderKind::from_cli_name("MINIMAX"),
            Some(ProviderKind::MiniMax)
        );
        assert_eq!(
            ProviderKind::from_cli_name("openai"),
            Some(ProviderKind::OpenAi)
        );
        assert_eq!(
            ProviderKind::from_cli_name("custom"),
            Some(ProviderKind::Custom)
        );
        assert_eq!(
            ProviderKind::from_cli_name("alibaba"),
            Some(ProviderKind::Alibaba)
        );
        assert_eq!(
            ProviderKind::from_cli_name("dashscope"),
            Some(ProviderKind::Alibaba)
        );
        assert_eq!(
            ProviderKind::from_cli_name("qwen"),
            Some(ProviderKind::Alibaba)
        );
        assert_eq!(ProviderKind::from_cli_name("nope"), None);
    }

    #[test]
    fn onboarding_completed_defaults_to_false() {
        let config = NcaConfig::default();
        assert!(!config.ui.onboarding_completed);
    }

    #[test]
    fn provider_config_deserializes_without_alibaba() {
        let toml_str = r#"
default = "openai"

[minimax]
api_key_env = "MINIMAX_API_KEY"
base_url = "https://api.minimax.io/anthropic"
model = "MiniMax-M2.7"
temperature = 0.7

[openai]
api_key_env = "OPENAI_API_KEY"
base_url = "https://api.openai.com"
model = "gpt-4o-mini"
temperature = 0.7

[anthropic]
api_key_env = "ANTHROPIC_API_KEY"
base_url = "https://api.anthropic.com"
model = "claude-3-7-sonnet-latest"
temperature = 1.0

[openrouter]
api_key_env = "OPENROUTER_API_KEY"
base_url = "https://openrouter.ai/api"
model = "openai/gpt-4o-mini"
temperature = 0.7

[custom]
compatibility = "openai"
api_key_env = "CUSTOM_PROVIDER_API_KEY"
base_url = ""
model = "custom-model"
temperature = 0.7
"#;
        let cfg: ProviderConfig = toml::from_str(toml_str).expect("deserialize legacy config");
        assert_eq!(cfg.default, ProviderKind::OpenAi);
        assert_eq!(cfg.alibaba.model, "qwen2.5-coder-32b-instruct");
    }

    #[test]
    fn onboarding_completed_merges_from_partial() {
        let mut config = NcaConfig::default();
        let toml_str = r#"
[ui]
onboarding_completed = true
"#;
        let partial: PartialNcaConfig = toml::from_str(toml_str).unwrap();
        config.merge(partial);
        assert!(config.ui.onboarding_completed);
    }

    #[test]
    fn any_api_key_present_returns_false_when_no_keys() {
        let config = config_without_env_keys();
        assert!(!config.provider.any_api_key_present());
    }

    #[test]
    fn any_api_key_present_returns_true_when_one_key_set() {
        let mut config = NcaConfig::default();
        config.provider.openai.api_key = Some("sk-test".into());
        assert!(config.provider.any_api_key_present());
    }

    /// Returns an NcaConfig with env var fallbacks disabled so tests don't
    /// pick up real API keys from the shell environment.
    fn config_without_env_keys() -> NcaConfig {
        let mut config = NcaConfig::default();
        config.provider.minimax.api_key_env = "__NCA_TEST_NONE__".into();
        config.provider.openai.api_key_env = "__NCA_TEST_NONE__".into();
        config.provider.anthropic.api_key_env = "__NCA_TEST_NONE__".into();
        config.provider.openrouter.api_key_env = "__NCA_TEST_NONE__".into();
        config.provider.custom.api_key_env = "__NCA_TEST_NONE__".into();
        config.provider.alibaba.api_key_env = "__NCA_TEST_NONE__".into();
        config.provider.commandcode.api_key_env = "__NCA_TEST_NONE__".into();
        config.provider.trustedrouter.api_key_env = "__NCA_TEST_NONE__".into();
        config
    }

    #[test]
    fn commandcode_shorthand_config_and_env_only_key_safety() {
        let raw = r#"
[provider]
name = "commandcode"
model = "google/gemini-3.8-flash"
"#;
        let _guard = EnvGuard::set(&[("COMMAND_CODE_API_KEY", Some("cmd-secret-never-write"))]);
        let partial: PartialNcaConfig = toml::from_str(raw).expect("parse");
        let mut config = NcaConfig::default();
        config.merge(partial);
        config.apply_env();

        assert_eq!(config.provider.default, ProviderKind::CommandCode);
        assert_eq!(config.provider.active_model(), "google/gemini-3.8-flash");
        assert_eq!(
            config.provider.commandcode.base_url,
            "https://api.commandcode.ai/provider/v1"
        );
        assert_eq!(
            config.provider.commandcode.resolve_api_key().as_deref(),
            Some("cmd-secret-never-write")
        );

        // Attempting to set an inline key for commandcode must not persist it.
        config.set_provider_api_key(ProviderKind::CommandCode, "cmd-secret-never-write");

        let toml_out = toml::to_string_pretty(&config).expect("serialize toml");
        let json_out =
            serde_json::to_string(&config.redacted_for_display()).expect("serialize json");
        assert!(!toml_out.contains("cmd-secret-never-write"));
        assert!(!json_out.contains("cmd-secret-never-write"));
    }

    #[test]
    fn needs_onboarding_false_for_a_configured_custom_endpoint() {
        let mut config = config_without_env_keys();
        config.provider.default = ProviderKind::Custom;
        config.provider.custom.api_key = Some("gateway-key".into());
        assert!(config.needs_onboarding(), "no base URL yet");

        config.provider.custom.base_url = "http://localhost:8080".into();
        assert!(!config.needs_onboarding());

        config.provider.custom.api_key = None;
        assert!(
            config.needs_onboarding(),
            "the provider cannot start without a key"
        );
    }

    #[test]
    fn needs_onboarding_true_when_no_flag_and_no_keys() {
        let config = config_without_env_keys();
        assert!(config.needs_onboarding());
    }

    #[test]
    fn needs_onboarding_false_when_flag_set_and_key_present() {
        let mut config = NcaConfig::default();
        config.ui.onboarding_completed = true;
        config.provider.minimax.api_key = Some("test-key".into());
        assert!(!config.needs_onboarding());
    }

    #[test]
    fn needs_onboarding_true_when_flag_set_but_all_keys_removed() {
        let mut config = config_without_env_keys();
        config.ui.onboarding_completed = true;
        // no keys set — safety net triggers
        assert!(config.needs_onboarding());
    }

    #[test]
    fn needs_onboarding_true_when_key_present_but_flag_not_set() {
        let mut config = NcaConfig::default();
        config.provider.openai.api_key = Some("sk-test".into());
        // onboarding_completed is false
        assert!(config.needs_onboarding());
    }

    #[test]
    fn onboarding_roundtrip_through_toml() {
        let toml_str = r#"
[ui]
onboarding_completed = true

[provider.minimax]
api_key = "test-key"
"#;
        let partial: PartialNcaConfig = toml::from_str(toml_str).unwrap();
        let mut config = NcaConfig::default();
        config.merge(partial);
        assert!(!config.needs_onboarding());
    }

    #[test]
    fn onboarding_triggers_when_key_removed_after_completion() {
        let toml_str = r#"
[ui]
onboarding_completed = true
"#;
        let partial: PartialNcaConfig = toml::from_str(toml_str).unwrap();
        let mut config = config_without_env_keys();
        config.merge(partial);
        assert!(config.needs_onboarding());
    }
}
