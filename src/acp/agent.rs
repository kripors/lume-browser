//! Agent definitions, PATH resolution and Lume's session recipe.

use std::path::{Path, PathBuf};

use agent_client_protocol::v1::schema::{
    EnvVariable, McpServer, McpServerStdio, Meta, NewSessionRequest,
};

use crate::browser::settings::ApiConnection;

/// Typed start/session errors. Their text is never logged or shown via
/// Display/Debug; callers use [`AcpError::code`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AcpError {
    MissingMcpServer,
    MissingBinary(String),
    KeychainFailed,
    Workdir,
    SpawnFailed,
    InitializeFailed,
    SessionNewFailed,
    ConnectionLost,
    TurnActive,
}

impl AcpError {
    pub fn code(&self) -> &'static str {
        match self {
            AcpError::MissingMcpServer => "missing_mcp_server",
            AcpError::MissingBinary(_) => "missing_binary",
            AcpError::KeychainFailed => "keychain_failed",
            AcpError::Workdir => "workdir_failed",
            AcpError::SpawnFailed => "spawn_failed",
            AcpError::InitializeFailed => "initialize_failed",
            AcpError::SessionNewFailed => "session_new_failed",
            AcpError::ConnectionLost => "connection_lost",
            AcpError::TurnActive => "turn_active",
        }
    }
}

/// How an agent marks Lume's own MCP tool calls in `session/request_permission`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionRule {
    ClaudeNamePrefix,
    CodexMetaServer,
    OpencodeNamePrefix,
    /// API agents never request permission over ACP; refuse everything.
    DenyAll,
}

/// Per-session inputs handed to an agent's session-options builder.
pub struct SessionParams {
    pub cwd: PathBuf,
    pub lume_mcp_path: PathBuf,
    pub bridge_socket: PathBuf,
    pub bridge_token: String,
    /// Lume-owned config dir handed to opencode as XDG_CONFIG_HOME
    /// (no user MCP servers, instructions or skills load from it).
    pub opencode_config_dir: PathBuf,
    /// Lume-owned folder handed to Codex as CODEX_HOME; see
    /// `prepare_codex_home`.
    pub codex_home: PathBuf,
}

#[derive(Clone)]
pub struct AgentDef {
    pub id: String,
    pub display_name: String,
    /// argv template; argv[0] and needed binaries are resolved on PATH.
    pub command: Vec<String>,
    pub needed_binaries: Vec<&'static str>,
    /// Extra environment variables for the agent process (PATH/HOME are
    /// handled by the spawner; HOME stays the real one).
    pub env: fn(&SessionParams) -> Vec<(String, String)>,
    pub session_options: fn(&SessionParams) -> Result<NewSessionRequest, AcpError>,
    pub permission_rule: PermissionRule,
    /// One-shot `session/set_config_option` model retry on a
    /// `modelNotFound` prompt error (Codex only, RESEARCH Point 1).
    pub supports_model_fallback: bool,
    /// Present for user-configured API connections (no key; read from Keychain
    /// in the client task right before starting a session).
    pub api: Option<ApiConnection>,
}

impl AgentDef {
    pub fn is_api(&self) -> bool {
        self.api.is_some()
    }
}

#[derive(Debug)]
pub struct ResolvedCommand {
    pub argv: Vec<String>,
    pub path_env: String,
}

fn no_extra_env(_: &SessionParams) -> Vec<(String, String)> {
    Vec::new()
}

/// Claude Code (D-01) with the Corrections After Review recipe: the agent's
/// own tools and user settings are off via `_meta.claudeCode.options`.
pub fn claude_code() -> AgentDef {
    AgentDef {
        id: "claude".to_string(),
        display_name: "Claude Code".to_string(),
        command: vec![
            "npx".to_string(),
            "-y".to_string(),
            "@agentclientprotocol/claude-agent-acp@0.120.1".to_string(),
        ],
        needed_binaries: vec!["npx", "node"],
        env: no_extra_env,
        session_options: claude_session_options,
        permission_rule: PermissionRule::ClaudeNamePrefix,
        supports_model_fallback: false,
        api: None,
    }
}

/// Debug-only: the fake fixture agent named by LUME_ACP_FAKE (set in
/// window.rs `agent_def_for_window`). It keeps the picked agent's id,
/// display name, env recipe, session options and permission rule, so
/// each agent's path can be driven live without quota; only the
/// command is replaced.
#[cfg(debug_assertions)]
pub fn env_fake_agent_def(path: &str, base: &AgentDef) -> AgentDef {
    let mut def = base.clone();
    def.command = vec![path.to_string()];
    def.needed_binaries = Vec::new();
    def
}

/// Codex features turned off by the Corrections recipe, verbatim.
pub const CODEX_FEATURES_OFF: &[&str] = &[
    "apps",
    "browser_use",
    "browser_use_external",
    "browser_use_full_cdp_access",
    "code_mode",
    "code_mode_host",
    "computer_use",
    "enable_fanout",
    "goals",
    "guardian_approval",
    "hooks",
    "image_generation",
    "in_app_browser",
    "in_app_chat",
    "in_app_local_automation",
    "multi_agent",
    "multi_agent_v2",
    "plugins",
    "remote_plugin",
    "shell_snapshot",
    "shell_tool",
    "skill_mcp_dependency_install",
    "skill_search",
    "sleep_tool",
    "tool_suggest",
    "unified_exec",
    "view_image",
    "workspace_dependencies",
];

/// The `CODEX_CONFIG` JSON for the verified isolation recipe:
/// `approval_policy: on-request` (NEVER `never`: the patch tool then
/// writes despite the read-only sandbox), web search and project docs
/// off, every built-in feature off.
pub fn codex_config_json() -> String {
    let features: serde_json::Map<String, serde_json::Value> = CODEX_FEATURES_OFF
        .iter()
        .map(|name| ((*name).to_string(), serde_json::Value::Bool(false)))
        .collect();
    serde_json::json!({
        "approval_policy": "on-request",
        "sandbox_mode": "read-only",
        "web_search": "disabled",
        "project_doc_max_bytes": 0,
        "tools": { "view_image": false },
        "features": features,
    })
    .to_string()
}

/// Codex loads plugins, tool servers, hooks and instructions from its
/// home folder, partly before any session option applies, so it gets an
/// empty one. Only the sign-in is shared, as a link: Codex rewrites
/// `auth.json` in place, so a refreshed sign-in lands in the user's file.
/// The link may dangle until the user signs in.
pub fn prepare_codex_home(home: &Path, user_auth: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(home)?;
    let link = home.join("auth.json");
    if link == user_auth {
        return Ok(());
    }
    if std::fs::read_link(&link).is_ok_and(|target| target == user_auth) {
        return Ok(());
    }
    match std::fs::remove_file(&link) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(user_auth, &link)
    }
    #[cfg(windows)]
    {
        if std::os::windows::fs::symlink_file(user_auth, &link).is_ok() {
            return Ok(());
        }
        // Standard Windows accounts without Developer Mode cannot create
        // symlinks. When the user is already signed in, a hard link shares the
        // same NTFS file; cross-volume falls back to a copy.
        if user_auth.is_file() {
            std::fs::hard_link(user_auth, &link)
                .or_else(|_| std::fs::copy(user_auth, &link).map(|_| ()))
        } else {
            Ok(())
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "cannot link codex auth.json on this platform",
        ))
    }
}

fn codex_env(params: &SessionParams) -> Vec<(String, String)> {
    vec![
        ("CODEX_CONFIG".to_string(), codex_config_json()),
        (
            "CODEX_HOME".to_string(),
            params.codex_home.to_string_lossy().into_owned(),
        ),
    ]
}

/// Codex (adapter pinned exactly; bump only after the isolation probe
/// passes, 04-06 Task 4). Permission rule: `_meta.is_mcp_tool_approval`
/// with server `lume`. The user's model is kept as advertised; the
/// one-shot model fallback lives in the client.
pub fn codex() -> AgentDef {
    AgentDef {
        id: "codex".to_string(),
        display_name: "Codex".to_string(),
        command: vec![
            "npx".to_string(),
            "-y".to_string(),
            "@agentclientprotocol/codex-acp@2.18.0".to_string(),
        ],
        needed_binaries: vec!["npx", "node"],
        env: codex_env,
        session_options: plain_session_options,
        permission_rule: PermissionRule::CodexMetaServer,
        supports_model_fallback: true,
        api: None,
    }
}

fn opencode_env(params: &SessionParams) -> Vec<(String, String)> {
    // Deny-all first, then the single `lume_*` allow (Corrections
    // opencode row, verified live). HOME stays real so opencode's own
    // auth/data dir keeps working; XDG_CONFIG_HOME points at a
    // Lume-owned folder so no user MCP servers, instructions or
    // skills load. Accepted side effect: the user's own opencode
    // provider/model settings are not read.
    let content = serde_json::json!({
        "permissions": [
            { "action": "*", "resource": "*", "effect": "deny" },
            { "action": "lume_*", "resource": "*", "effect": "allow" },
        ]
    })
    .to_string();
    vec![
        ("OPENCODE_CONFIG_CONTENT".to_string(), content),
        (
            "XDG_CONFIG_HOME".to_string(),
            params.opencode_config_dir.to_string_lossy().into_owned(),
        ),
    ]
}

/// opencode (`opencode acp`, no Node needed). Permission prompts were
/// never observed (RESEARCH Point 4); the `lume_` name-prefix rule is
/// defensive — the deny-all config above is the load-bearing layer.
pub fn opencode() -> AgentDef {
    AgentDef {
        id: "opencode".to_string(),
        display_name: "opencode".to_string(),
        command: vec!["opencode".to_string(), "acp".to_string()],
        needed_binaries: vec!["opencode"],
        env: opencode_env,
        session_options: plain_session_options,
        permission_rule: PermissionRule::OpencodeNamePrefix,
        supports_model_fallback: false,
        api: None,
    }
}

/// Path to `lume-agent` beside the running `lume` binary.
pub fn lume_agent_path() -> Result<PathBuf, AcpError> {
    let exe =
        std::env::current_exe().map_err(|_| AcpError::MissingBinary("lume-agent".to_string()))?;
    let dir = exe
        .parent()
        .ok_or_else(|| AcpError::MissingBinary("lume-agent".to_string()))?;
    Ok(dir.join(format!("lume-agent{}", std::env::consts::EXE_SUFFIX)))
}

/// Agent definition for a saved OpenAI-compatible API connection.
pub fn api_agent_def(conn: &ApiConnection) -> AgentDef {
    let cmd = lume_agent_path()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| format!("lume-agent{}", std::env::consts::EXE_SUFFIX));
    AgentDef {
        id: conn.id.clone(),
        display_name: conn.name.clone(),
        command: vec![cmd],
        needed_binaries: Vec::new(),
        env: no_extra_env,
        session_options: plain_session_options,
        permission_rule: PermissionRule::DenyAll,
        supports_model_fallback: false,
        api: Some(conn.clone()),
    }
}

/// The three built-in CLI agents, in picker order.
pub fn builtin_agent_registry() -> Vec<AgentDef> {
    vec![claude_code(), codex(), opencode()]
}

/// The three built-in agents followed by the given API connections.
pub fn agent_registry_with(connections: &[ApiConnection]) -> Vec<AgentDef> {
    let mut list = builtin_agent_registry();
    list.extend(connections.iter().map(api_agent_def));
    list
}

/// The picker registry: the three built-in agents plus saved API connections.
pub fn agent_registry() -> Vec<AgentDef> {
    let settings = crate::browser::window::settings_snapshot();
    agent_registry_with(&settings.api_connections)
}

#[allow(dead_code)] // used by tests
pub fn agent_def_by_id_with(id: &str, connections: &[ApiConnection]) -> Option<AgentDef> {
    agent_registry_with(connections)
        .into_iter()
        .find(|def| def.id == id)
}

pub fn agent_def_by_id(id: &str) -> Option<AgentDef> {
    agent_registry().into_iter().find(|def| def.id == id)
}

pub fn claude_session_options(params: &SessionParams) -> Result<NewSessionRequest, AcpError> {
    let meta_value = serde_json::json!({
        "claudeCode": {
            "options": {
                "settingSources": [],
                "tools": [],
                "strictMcpConfig": true
            }
        }
    });
    let meta: Meta = meta_value
        .as_object()
        .cloned()
        .ok_or(AcpError::MissingMcpServer)?;
    session_options_with_meta(params, Some(meta))
}

/// Codex/opencode session setup: the same stdio `lume` MCP server,
/// no recipe `_meta` (their isolation rides on spawn env instead).
pub fn plain_session_options(params: &SessionParams) -> Result<NewSessionRequest, AcpError> {
    session_options_with_meta(params, None)
}

fn session_options_with_meta(
    params: &SessionParams,
    meta: Option<Meta>,
) -> Result<NewSessionRequest, AcpError> {
    if !params.lume_mcp_path.is_file() {
        return Err(AcpError::MissingMcpServer);
    }
    let env = vec![
        EnvVariable::new(
            "LUME_BRIDGE_SOCK",
            params.bridge_socket.to_string_lossy().into_owned(),
        ),
        EnvVariable::new("LUME_BRIDGE_TOKEN", params.bridge_token.clone()),
    ];
    let server = McpServerStdio::new("lume", &params.lume_mcp_path)
        .args(vec!["--stdio".to_string()])
        .env(env);
    let request = NewSessionRequest::new(&params.cwd).mcp_servers(vec![McpServer::Stdio(server)]);
    Ok(match meta {
        Some(meta) => request.meta(meta),
        None => request,
    })
}

pub fn lume_mcp_path() -> Result<PathBuf, AcpError> {
    let exe = std::env::current_exe().map_err(|_| AcpError::MissingMcpServer)?;
    let dir = exe.parent().ok_or(AcpError::MissingMcpServer)?;
    Ok(dir.join(format!("lume-mcp{}", std::env::consts::EXE_SUFFIX)))
}

/// Lume-owned workdir under the app data dir; never the user's home.
pub fn lume_workdir() -> Result<PathBuf, AcpError> {
    let dir = dirs::data_dir()
        .ok_or(AcpError::Workdir)?
        .join("lume")
        .join("agent-work");
    std::fs::create_dir_all(&dir).map_err(|_| AcpError::Workdir)?;
    Ok(dir)
}

#[cfg(not(windows))]
fn is_executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        path.is_file()
            && std::fs::metadata(path)
                .map(|m| m.permissions().mode() & 0o111 != 0)
                .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

#[cfg(any(windows, test))]
pub(crate) const DEFAULT_PATHEXT: &str = ".COM;.EXE;.BAT;.CMD";

#[cfg(any(windows, test))]
fn parse_pathext(raw: Option<&str>) -> Vec<String> {
    let src = raw
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(DEFAULT_PATHEXT);
    let mut exts = Vec::new();
    for part in src.split(';') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let ext = if part.starts_with('.') {
            part.to_ascii_lowercase()
        } else {
            format!(".{}", part.to_ascii_lowercase())
        };
        if !exts.contains(&ext) {
            exts.push(ext);
        }
    }
    if exts.is_empty() {
        DEFAULT_PATHEXT
            .split(';')
            .map(|s| s.to_ascii_lowercase())
            .collect()
    } else {
        exts
    }
}

#[cfg(any(windows, test))]
fn has_pathext(name: &str, exts: &[String]) -> bool {
    let lower = name.to_ascii_lowercase();
    exts.iter().any(|ext| lower.ends_with(ext))
}

#[cfg(any(windows, test))]
fn match_file_case_tolerant(dir: &Path, file_name: &str) -> Option<PathBuf> {
    let exact = dir.join(file_name);
    if exact.is_file() {
        return Some(exact);
    }
    #[cfg(not(windows))]
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let fname = entry.file_name();
            if fname.to_string_lossy().eq_ignore_ascii_case(file_name) && entry.path().is_file() {
                return Some(entry.path());
            }
        }
    }
    None
}

/// Windows command lookup honouring `PATHEXT` (e.g. `npx.cmd`, `claude.exe`,
/// `opencode.cmd`). Bare names never match extensionless files (such as npm's
/// POSIX shell shims placed next to `.cmd` wrappers).
#[cfg(any(windows, test))]
pub(crate) fn find_in_dirs_windows(
    name: &str,
    dirs: &[PathBuf],
    pathext_raw: Option<&str>,
) -> Option<PathBuf> {
    let exts = parse_pathext(pathext_raw);
    let path = Path::new(name);
    if path.is_absolute() || name.contains('/') || name.contains('\\') {
        if has_pathext(name, &exts) {
            return path.is_file().then(|| path.to_path_buf());
        }
        if let (Some(parent), Some(stem)) = (path.parent(), path.file_name()) {
            let stem = stem.to_string_lossy();
            for ext in &exts {
                if let Some(found) = match_file_case_tolerant(parent, &format!("{stem}{ext}")) {
                    return Some(found);
                }
            }
        }
        return path.is_file().then(|| path.to_path_buf());
    }
    let already_has_ext = has_pathext(name, &exts);
    for dir in dirs {
        if already_has_ext {
            if let Some(found) = match_file_case_tolerant(dir, name) {
                return Some(found);
            }
        } else {
            for ext in &exts {
                if let Some(found) = match_file_case_tolerant(dir, &format!("{name}{ext}")) {
                    return Some(found);
                }
            }
        }
    }
    None
}

#[cfg(any(windows, test))]
pub(crate) fn windows_install_dirs(
    appdata: Option<&Path>,
    local_appdata: Option<&Path>,
    user_profile: Option<&Path>,
    program_files: Option<&Path>,
    program_files_x86: Option<&Path>,
    nvm_symlink: Option<&Path>,
) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut push = |p: PathBuf| {
        let lower = p.to_string_lossy().to_ascii_lowercase();
        if !out
            .iter()
            .any(|existing: &PathBuf| existing.to_string_lossy().to_ascii_lowercase() == lower)
        {
            out.push(p);
        }
    };
    if let Some(appdata) = appdata {
        push(appdata.join("npm"));
    }
    if let Some(local) = local_appdata {
        push(local.join("Programs"));
    }
    if let Some(home) = user_profile {
        for rel in [
            ".local/bin",
            ".opencode/bin",
            ".bun/bin",
            ".volta/bin",
            ".cargo/bin",
        ] {
            let mut p = home.to_path_buf();
            for part in rel.split('/') {
                p.push(part);
            }
            push(p);
        }
    }
    if let Some(pf) = program_files {
        push(pf.join("nodejs"));
    } else {
        push(PathBuf::from(r"C:\Program Files\nodejs"));
    }
    if let Some(pf86) = program_files_x86 {
        push(pf86.join("nodejs"));
    }
    if let Some(nvm) = nvm_symlink {
        push(nvm.to_path_buf());
    }
    out
}

fn search_dirs() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut push = |p: PathBuf| {
        #[cfg(windows)]
        let dup = {
            let lower = p.to_string_lossy().to_ascii_lowercase();
            dirs.iter()
                .any(|e| e.to_string_lossy().to_ascii_lowercase() == lower)
        };
        #[cfg(not(windows))]
        let dup = dirs.contains(&p);
        if !dup {
            dirs.push(p);
        }
    };
    if let Some(path) = std::env::var_os("PATH") {
        for part in std::env::split_paths(&path) {
            if !part.as_os_str().is_empty() {
                push(part);
            }
        }
    }
    #[cfg(not(windows))]
    {
        for fixed in ["/opt/homebrew/bin", "/usr/local/bin", "/opt/homebrew/sbin"] {
            push(PathBuf::from(fixed));
        }
        if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
            for rel in [
                ".local/bin",
                ".opencode/bin",
                ".bun/bin",
                ".volta/bin",
                ".asdf/shims",
                ".local/share/mise/shims",
                ".local/share/fnm/aliases/default/bin",
                ".cargo/bin",
            ] {
                push(home.join(rel));
            }
            for dir in nvm_bin_dirs(&home) {
                push(dir);
            }
        }
    }
    #[cfg(windows)]
    {
        let env_path = |key: &str| {
            std::env::var_os(key)
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        };
        let appdata = env_path("APPDATA");
        let local_appdata = env_path("LOCALAPPDATA");
        let user_profile = env_path("USERPROFILE").or_else(dirs::home_dir);
        let program_files = env_path("ProgramFiles");
        let program_files_x86 = env_path("ProgramFiles(x86)");
        let nvm_symlink = env_path("NVM_SYMLINK");
        for dir in windows_install_dirs(
            appdata.as_deref(),
            local_appdata.as_deref(),
            user_profile.as_deref(),
            program_files.as_deref(),
            program_files_x86.as_deref(),
            nvm_symlink.as_deref(),
        ) {
            push(dir);
        }
    }
    dirs
}

/// Numeric version key for an nvm directory name (`v24.22.1` -> [24,22,1]);
/// a trailing `-suffix` is ignored. None for non-version names.
#[cfg(any(not(windows), test))]
fn version_key(dirname: &str) -> Option<Vec<u64>> {
    let body = dirname.strip_prefix('v').unwrap_or(dirname);
    let body = body.split('-').next()?;
    if body.is_empty() || !body.chars().all(|c| c.is_ascii_digit() || c == '.') {
        return None;
    }
    body.split('.').map(|p| p.parse::<u64>().ok()).collect()
}

/// nvm bin dirs under `$HOME/.nvm`: the `alias/default` resolution first
/// (exact dir, then newest dir matching a partial version, else the
/// newest installed), then the newest installed as fallback. Versions
/// compare numerically, so v24 beats v9.
#[cfg(any(not(windows), test))]
pub(crate) fn nvm_bin_dirs(home: &Path) -> Vec<PathBuf> {
    let root = home.join(".nvm/versions/node");
    let mut versions: Vec<(Vec<u64>, String)> = std::fs::read_dir(&root)
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
                .filter_map(|e| {
                    let name = e.file_name().to_string_lossy().into_owned();
                    version_key(&name).map(|k| (k, name))
                })
                .collect()
        })
        .unwrap_or_default();
    versions.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
    let newest = versions.last().map(|(_, n)| n.clone());
    let alias = std::fs::read_to_string(home.join(".nvm/alias/default"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let resolved = alias.and_then(|a| {
        // Exact directory (with or without the `v` prefix).
        let exact = versions.iter().find(|(_, n)| {
            *n == a || n.strip_prefix('v') == Some(a.strip_prefix('v').unwrap_or(&a))
        });
        let picked = match exact {
            Some((_, n)) => Some(n.clone()),
            None => version_key(&a).and_then(|want| {
                versions
                    .iter()
                    .rev()
                    .find(|(k, _)| k.len() >= want.len() && k[..want.len()] == want[..])
                    .map(|(_, n)| n.clone())
            }),
        };
        picked.or_else(|| newest.clone())
    });
    let mut dirs = Vec::new();
    for name in resolved.into_iter().chain(newest) {
        let dir = root.join(&name).join("bin");
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    dirs
}

fn find_in_dirs(name: &str, dirs: &[PathBuf]) -> Option<PathBuf> {
    #[cfg(windows)]
    {
        let pathext = std::env::var("PATHEXT").ok();
        find_in_dirs_windows(name, dirs, pathext.as_deref())
    }
    #[cfg(not(windows))]
    {
        let path = Path::new(name);
        if path.is_absolute() || name.contains('/') {
            return is_executable(path).then(|| path.to_path_buf());
        }
        dirs.iter()
            .map(|d| d.join(name))
            .find(|candidate| is_executable(candidate))
    }
}

/// Resolve argv[0] and required binaries, and build the child PATH with the
/// resolved directories prepended to the inherited PATH.
pub fn resolve_command(def: &AgentDef) -> Result<ResolvedCommand, AcpError> {
    resolve_command_in(def, &search_dirs())
}

/// [`resolve_command`] over injected search dirs (PATH-fixture tests
/// stay deterministic: no process-env mutation, no real PATH reads).
pub fn resolve_command_in(def: &AgentDef, dirs: &[PathBuf]) -> Result<ResolvedCommand, AcpError> {
    let dirs = dirs.to_vec();
    let head = def.command.first().ok_or(AcpError::SpawnFailed)?;
    let resolved_head =
        find_in_dirs(head, &dirs).ok_or_else(|| AcpError::MissingBinary(head.clone()))?;
    for bin in &def.needed_binaries {
        if find_in_dirs(bin, &dirs).is_none() {
            return Err(AcpError::MissingBinary((*bin).to_string()));
        }
    }
    let mut argv = def.command.clone();
    argv[0] = resolved_head.to_string_lossy().into_owned();
    let mut path_parts: Vec<PathBuf> = dirs;
    if let Some(inherited) = std::env::var_os("PATH") {
        for part in std::env::split_paths(&inherited) {
            if !part.as_os_str().is_empty() && !path_parts.contains(&part) {
                path_parts.push(part);
            }
        }
    }
    let path_env = std::env::join_paths(path_parts)
        .ok()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    Ok(ResolvedCommand { argv, path_env })
}
