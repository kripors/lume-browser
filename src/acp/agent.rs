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
    /// A user's Codex `config.toml` exists but its `[mcp_servers.*]`
    /// names cannot be read safely; spawning Codex would silently
    /// leave user servers enabled, so the launch fails closed.
    ConfigUnparseable,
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
            AcpError::ConfigUnparseable => "config_unparseable",
        }
    }
}

/// How an agent marks Lume's own MCP tool calls in `session/request_permission`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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
    /// Codex only: the names (never values) of the user's own
    /// `[mcp_servers.*]` entries in `~/.codex/config.toml`. `None`
    /// means the file exists but could not be read safely; the
    /// spawner then fails the launch closed instead of leaving
    /// user servers enabled.
    pub codex_user_servers: Option<Vec<String>>,
    /// Lume-owned config dir handed to opencode as XDG_CONFIG_HOME
    /// (no user MCP servers, instructions or skills load from it).
    pub opencode_config_dir: PathBuf,
}

#[derive(Clone)]
pub struct AgentDef {
    pub id: &'static str,
    pub display_name: &'static str,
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
        supports_model_fallback: false,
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
/// `approval_policy: on-request` (NEVER `never`), read-only sandbox,
/// web search off, project docs off, every built-in feature off, and
/// `enabled: false` for exactly the user server names in
/// `codex_user_server_names` (names only; plugin-provided servers are
/// never listed, because disabling one fails with `invalid transport`).
pub fn codex_config_json(user_server_names: &[String]) -> String {
    let features: serde_json::Map<String, serde_json::Value> = CODEX_FEATURES_OFF
        .iter()
        .map(|name| ((*name).to_string(), serde_json::Value::Bool(false)))
        .collect();
    let servers: serde_json::Map<String, serde_json::Value> = user_server_names
        .iter()
        .map(|name| (name.clone(), serde_json::json!({ "enabled": false })))
        .collect();
    serde_json::json!({
        "approval_policy": "on-request",
        "sandbox_mode": "read-only",
        "web_search": "disabled",
        "project_doc_max_bytes": 0,
        "tools": { "view_image": false },
        "features": features,
        "mcp_servers": servers,
    })
    .to_string()
}

fn codex_env(params: &SessionParams) -> Vec<(String, String)> {
    // The spawner fails closed on `None` before spawn; reaching this
    // with `None` must still never produce a permissive config.
    match &params.codex_user_servers {
        Some(names) => vec![("CODEX_CONFIG".to_string(), codex_config_json(names))],
        None => Vec::new(),
    }
}

/// Codex (adapter pinned exactly; bump only after the isolation probe
/// passes, 04-06 Task 4). Permission rule: `_meta.is_mcp_tool_approval`
/// with server `lume`. The user's model is kept as advertised; the
/// one-shot model fallback lives in the client.
pub fn codex() -> AgentDef {
    AgentDef {
        id: "codex",
        display_name: "Codex",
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
        id: "opencode",
        display_name: "opencode",
        command: vec!["opencode".to_string(), "acp".to_string()],
        needed_binaries: vec!["opencode"],
        env: opencode_env,
        session_options: plain_session_options,
        permission_rule: PermissionRule::OpencodeNamePrefix,
        supports_model_fallback: false,
    }
}

/// The picker registry, in picker order (Claude Code default, Codex,
/// opencode). The panel renders its options from this list, so
/// options and definitions cannot drift.
pub fn agent_registry() -> Vec<AgentDef> {
    vec![claude_code(), codex(), opencode()]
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

/// Cap on the Codex user config read for server *names*: a larger file
/// cannot be scanned safely within the spawn budget.
const CODEX_CONFIG_MAX_BYTES: u64 = 1 << 20;

/// Read ONLY the `[mcp_servers.*]` names (first segment after
/// `mcp_servers`) from the user's Codex `config.toml` — values are
/// never extracted, returned or logged. Handles table and
/// array-of-table headers (`[mcp_servers.x]`, `[mcp_servers.x.env]`),
/// quoted keys (`[mcp_servers."my.server"]`), root dotted assignments
/// (`mcp_servers.x = ...`), root inline tables
/// (`mcp_servers = { x = {...} }`), trailing comments and CRLF.
///
/// Keys under a plain `[mcp_servers]` header count too.
///
/// Return value: `Some(names)` on success (missing file = empty list,
/// never an error), or `None` when the file exists but cannot be read
/// safely (unreadable, over the size cap, invalid UTF-8, or a malformed
/// `mcp_servers` header). `None` is fail-closed: the spawner refuses
/// to launch Codex rather than silently leave a user server enabled
/// (that server could execute with the user's authority).
pub fn codex_user_server_names(path: &Path) -> Option<Vec<String>> {
    use std::io::Read;
    let mut file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Some(Vec::new()),
        Err(_) => return None,
    };
    let mut bytes = Vec::new();
    // One byte past the cap proves oversize without reading it all.
    let mut limited = (&mut file).take(CODEX_CONFIG_MAX_BYTES + 1);
    if limited.read_to_end(&mut bytes).is_err() || bytes.len() as u64 > CODEX_CONFIG_MAX_BYTES {
        return None;
    }
    let text = String::from_utf8(bytes).ok()?;
    let mut names: Vec<String> = Vec::new();
    let push_name = |names: &mut Vec<String>, name: String| {
        if !name.is_empty() && !names.contains(&name) {
            names.push(name);
        }
    };
    let mut in_root = true;
    // Keys written straight under a plain `[mcp_servers]` header.
    let mut in_servers = false;
    for raw_line in text.lines() {
        let line = raw_line.trim_end_matches('\r').trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(header) = line.strip_prefix('[') {
            in_root = false;
            in_servers = false;
            let array = header.starts_with('[');
            let body = header.strip_prefix('[').unwrap_or(header);
            let close = if array { "]]" } else { "]" };
            let Some(end) = body.find(close) else {
                // Unterminated header: fail closed only for ours.
                if body.trim_start().starts_with("mcp_servers") {
                    return None;
                }
                continue;
            };
            let inner = &body[..end];
            match parse_dotted_key(inner) {
                Some(segments) => {
                    if segments.first().map(String::as_str) == Some("mcp_servers") {
                        match segments.get(1) {
                            Some(name) => push_name(&mut names, name.clone()),
                            None => in_servers = true,
                        }
                    }
                }
                None => {
                    if inner.trim_start().starts_with("mcp_servers") {
                        return None;
                    }
                }
            }
            continue;
        }
        if in_root {
            collect_root_assignment(line, &mut names);
        } else if in_servers && let Some(eq) = find_unquoted(line, b'=') {
            let name = parse_dotted_key(&line[..eq])?.swap_remove(0);
            push_name(&mut names, name);
        }
    }
    Some(names)
}

/// Root-level (before any table header) `mcp_servers` definitions:
/// dotted assignments and the inline-table form. Anything else is
/// ignored — its values are never read.
fn collect_root_assignment(line: &str, names: &mut Vec<String>) {
    let Some(eq) = find_unquoted(line, b'=') else {
        return;
    };
    let key = line[..eq].trim();
    let value = line[eq + 1..].trim_start();
    let Some(segments) = parse_dotted_key(key) else {
        return;
    };
    if segments.first().map(String::as_str) != Some("mcp_servers") {
        return;
    }
    if segments.len() >= 2 {
        let name = segments[1].clone();
        if !name.is_empty() && !names.contains(&name) {
            names.push(name);
        }
    } else if value.starts_with('{') {
        for name in inline_table_keys(value) {
            if !names.contains(&name) {
                names.push(name);
            }
        }
    }
}

/// Top-level keys of an inline table (`{ a = ..., "b.c" = ... }`):
/// key text only, nested tables/strings skipped quote-aware.
fn inline_table_keys(value: &str) -> Vec<String> {
    let mut keys = Vec::new();
    let bytes = value.as_bytes();
    let mut depth = 0i32;
    let mut key_start: Option<usize> = None;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'"' | b'\'' => {
                let quote = bytes[i];
                if depth == 1 && key_start.is_none() {
                    key_start = Some(i);
                }
                i += 1;
                while i < bytes.len() {
                    if quote == b'"' && bytes[i] == b'\\' {
                        i += 2;
                        continue;
                    }
                    if bytes[i] == quote {
                        break;
                    }
                    i += 1;
                }
            }
            b'{' | b'[' => {
                depth += 1;
                if depth == 1 {
                    key_start = None;
                }
            }
            b'}' => {
                depth -= 1;
                if depth <= 0 {
                    break;
                }
            }
            b']' => depth -= 1,
            b',' if depth == 1 => key_start = None,
            b'=' if depth == 1 => {
                if let Some(start) = key_start.take()
                    && let Some(segments) = parse_dotted_key(value[start..i].trim())
                    && let Some(name) = segments.first()
                    && !name.is_empty()
                {
                    keys.push(name.clone());
                }
            }
            _ => {
                if depth == 1 && key_start.is_none() && !bytes[i].is_ascii_whitespace() {
                    key_start = Some(i);
                }
            }
        }
        i += 1;
    }
    keys
}

fn find_unquoted(haystack: &str, needle: u8) -> Option<usize> {
    let bytes = haystack.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'"' | b'\'' => {
                let quote = bytes[i];
                i += 1;
                while i < bytes.len() {
                    if quote == b'"' && bytes[i] == b'\\' {
                        i += 2;
                        continue;
                    }
                    if bytes[i] == quote {
                        break;
                    }
                    i += 1;
                }
            }
            b => {
                if b == needle {
                    return Some(i);
                }
            }
        }
        i += 1;
    }
    None
}

/// Split a TOML dotted key into segments, unquoting `"..."` (basic)
/// and `'...'` (literal) segments. `None` on an empty segment or an
/// unterminated quote.
fn parse_dotted_key(key: &str) -> Option<Vec<String>> {
    let mut segments = Vec::new();
    let mut rest = key.trim();
    loop {
        if rest.is_empty() {
            return None;
        }
        let (segment, tail) = if let Some(basic) = rest.strip_prefix('"') {
            let mut end = 1;
            let bytes = basic.as_bytes();
            while end < bytes.len() {
                match bytes[end] {
                    b'\\' => end += 2,
                    b'"' => break,
                    _ => end += 1,
                }
            }
            if end >= bytes.len() {
                return None;
            }
            let raw = &basic[..end];
            let decoded = serde_json::from_str::<String>(&format!("\"{raw}\""))
                .unwrap_or_else(|_| raw.to_string());
            (decoded, basic[end + 1..].trim_start())
        } else if let Some(literal) = rest.strip_prefix('\'') {
            let end = literal.find('\'')?;
            (literal[..end].to_string(), literal[end + 1..].trim_start())
        } else {
            match rest.find('.') {
                Some(dot) => {
                    let seg = rest[..dot].trim();
                    if seg.is_empty() {
                        return None;
                    }
                    (seg.to_string(), rest[dot..].trim_start())
                }
                None => {
                    let seg = rest.trim();
                    if seg.is_empty() {
                        return None;
                    }
                    (seg.to_string(), "")
                }
            }
        };
        segments.push(segment);
        match tail.strip_prefix('.') {
            Some(next) => rest = next.trim_start(),
            None => {
                return if tail.is_empty() {
                    Some(segments)
                } else {
                    None
                };
            }
        }
    }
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
