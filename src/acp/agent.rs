//! Agent definitions, PATH resolution and Lume's session recipe.

use std::path::{Path, PathBuf};

use agent_client_protocol::v1::schema::{
    EnvVariable, McpServer, McpServerStdio, Meta, NewSessionRequest,
};

/// Typed start/session errors. Their text is never logged or shown via
/// Display/Debug; callers use [`AcpError::code`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AcpError {
    MissingMcpServer,
    MissingBinary(String),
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
#[allow(dead_code)] // Codex/opencode rows land in 04-06
pub enum PermissionRule {
    ClaudeNamePrefix,
    CodexMetaServer,
    OpencodeNamePrefix,
}

/// Per-session inputs handed to an agent's session-options builder.
pub struct SessionParams {
    pub cwd: PathBuf,
    pub lume_mcp_path: PathBuf,
    pub bridge_socket: PathBuf,
    pub bridge_token: String,
}

#[derive(Clone)]
pub struct AgentDef {
    #[allow(dead_code)] // picker labels land in 04-06
    pub id: &'static str,
    #[allow(dead_code)]
    pub display_name: &'static str,
    /// argv template; argv[0] and needed binaries are resolved on PATH.
    pub command: Vec<String>,
    pub needed_binaries: Vec<&'static str>,
    /// Extra environment variables for the agent process (PATH/HOME are
    /// handled by the spawner; HOME stays the real one).
    pub env: fn(&SessionParams) -> Vec<(String, String)>,
    pub session_options: fn(&SessionParams) -> Result<NewSessionRequest, AcpError>,
    pub permission_rule: PermissionRule,
}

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
        id: "claude",
        display_name: "Claude Code",
        command: vec![
            "npx".to_string(),
            "-y".to_string(),
            "@agentclientprotocol/claude-agent-acp@0.120.1".to_string(),
        ],
        needed_binaries: vec!["npx", "node"],
        env: no_extra_env,
        session_options: claude_session_options,
        permission_rule: PermissionRule::ClaudeNamePrefix,
    }
}

/// Debug-only: the fake fixture agent named by LUME_ACP_FAKE (set in
/// window.rs `agent_def_for_window`); identical session recipe otherwise.
#[cfg(debug_assertions)]
pub fn env_fake_agent_def(path: &str) -> AgentDef {
    AgentDef {
        id: "fake",
        display_name: "Fake ACP",
        command: vec![path.to_string()],
        needed_binaries: Vec::new(),
        env: no_extra_env,
        session_options: claude_session_options,
        permission_rule: PermissionRule::ClaudeNamePrefix,
    }
}

pub fn claude_session_options(params: &SessionParams) -> Result<NewSessionRequest, AcpError> {
    if !params.lume_mcp_path.is_file() {
        return Err(AcpError::MissingMcpServer);
    }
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
    Ok(NewSessionRequest::new(&params.cwd)
        .meta(meta)
        .mcp_servers(vec![McpServer::Stdio(server)]))
}

/// `lume-mcp` beside the running executable (app bundle in production,
/// `target/<profile>/` in dev).
pub fn lume_mcp_path() -> Result<PathBuf, AcpError> {
    let exe = std::env::current_exe().map_err(|_| AcpError::MissingMcpServer)?;
    let dir = exe.parent().ok_or(AcpError::MissingMcpServer)?;
    Ok(dir.join("lume-mcp"))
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

fn search_dirs() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut push = |p: PathBuf| {
        if !dirs.contains(&p) {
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
    dirs
}

/// Numeric version key for an nvm directory name (`v24.22.1` -> [24,22,1]);
/// a trailing `-suffix` is ignored. None for non-version names.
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
    let path = Path::new(name);
    if path.is_absolute() || name.contains('/') {
        return is_executable(path).then(|| path.to_path_buf());
    }
    dirs.iter()
        .map(|d| d.join(name))
        .find(|candidate| is_executable(candidate))
}

/// Resolve argv[0] and required binaries, and build the child PATH with the
/// resolved directories prepended to the inherited PATH.
pub fn resolve_command(def: &AgentDef) -> Result<ResolvedCommand, AcpError> {
    let dirs = search_dirs();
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
