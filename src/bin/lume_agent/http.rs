//! HTTP (reqwest 0.13) and OpenAI-compatible streaming for lume-agent.

use std::collections::BTreeMap;
use std::time::Duration;

use reqwest::StatusCode;
use serde_json::{Value, json};

use super::config::{ApiConfig, ApiError, ApiErrorKind, StreamRedactor};

pub const MAX_LINE_BYTES: usize = 1_048_576;
pub const MAX_REPLY_CHARS: usize = 1_000_000;
/// Everything one reply may send, comments and empty events included.
pub const MAX_STREAM_BYTES: usize = 32 * 1_048_576;
pub const MAX_TOOL_CALLS_PER_REPLY: usize = 64;
pub const MAX_TOOL_ARGS_BYTES: usize = 100_000;
pub const MAX_TOOL_ID_BYTES: usize = 200;
pub const MAX_TOOL_NAME_BYTES: usize = 200;
pub const MAX_ERROR_BODY_BYTES: usize = 65_536;
pub const MAX_MODELS_BODY_BYTES: usize = 2_000_000;
pub const MAX_MODEL_ENTRIES: usize = 1000;
pub const PRUNE_TRIGGER_CHARS: usize = 300_000;
pub const PRUNE_TARGET_CHARS: usize = 150_000;
pub const OLDER_PAGE_CONTENT_REMOVED: &str = "[older page content removed]";

pub fn build_client(cfg: &ApiConfig) -> Result<reqwest::Client, ApiError> {
    let builder = reqwest::Client::builder();
    // Plain http is only allowed to this Mac. Through a proxy it would leave
    // the Mac with the key readable; https stays encrypted, so it may.
    let builder = if cfg.base_url.starts_with("http://") {
        builder.no_proxy()
    } else {
        builder
    };
    builder
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(15))
        .read_timeout(Duration::from_secs(120))
        .user_agent(format!("lume/{}", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|_| ApiError::service("The HTTP client could not be started."))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelEntry {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

#[derive(Debug, Clone)]
pub struct AssistantReply {
    pub text: String,
    pub reasoning_content: String,
    pub tool_calls: Vec<ToolCall>,
}

#[derive(Debug, Clone)]
pub enum ChatMessage {
    System(String),
    User(String),
    Assistant {
        text: String,
        reasoning_content: Option<String>,
        tool_calls: Vec<ToolCall>,
    },
    Tool {
        call_id: String,
        content: String,
    },
}

impl ChatMessage {
    fn text_len(&self) -> usize {
        match self {
            Self::System(text) | Self::User(text) => text.chars().count(),
            Self::Assistant {
                text, tool_calls, ..
            } => text.chars().count() + tool_calls.iter().map(|c| c.arguments.len()).sum::<usize>(),
            Self::Tool { content, .. } => content.chars().count(),
        }
    }

    pub fn to_json(&self) -> Value {
        match self {
            Self::System(text) => json!({"role": "system", "content": text}),
            Self::User(text) => json!({"role": "user", "content": text}),
            Self::Assistant {
                text,
                reasoning_content,
                tool_calls,
            } => {
                if tool_calls.is_empty() {
                    json!({"role": "assistant", "content": text})
                } else {
                    let calls: Vec<Value> = tool_calls
                        .iter()
                        .map(|c| {
                            json!({
                                "id": c.id,
                                "type": "function",
                                "function": {"name": c.name, "arguments": c.arguments}
                            })
                        })
                        .collect();
                    let mut msg = json!({
                        "role": "assistant",
                        "content": if text.is_empty() { Value::Null } else { json!(text) },
                        "tool_calls": calls,
                    });
                    if let Some(reasoning) = reasoning_content.as_deref()
                        && !reasoning.is_empty()
                    {
                        msg["reasoning_content"] = json!(reasoning);
                    }
                    msg
                }
            }
            Self::Tool { call_id, content } => {
                json!({"role": "tool", "tool_call_id": call_id, "content": content})
            }
        }
    }
}

/// Replace the oldest tool results while the message texts pass 300,000
/// characters, until under 150,000. User and assistant text stay intact and
/// the call/result pair stays valid. The newest result always stays: the
/// model has not read it yet.
pub fn prune_messages(messages: &mut [ChatMessage]) {
    let mut total: usize = messages.iter().map(ChatMessage::text_len).sum();
    if total <= PRUNE_TRIGGER_CHARS {
        return;
    }
    let placeholder_len = OLDER_PAGE_CONTENT_REMOVED.chars().count();
    let newest = messages
        .iter()
        .rposition(|m| matches!(m, ChatMessage::Tool { .. }))
        .unwrap_or(0);
    for message in &mut messages[..newest] {
        if total < PRUNE_TARGET_CHARS {
            break;
        }
        if let ChatMessage::Tool { content, .. } = message {
            let old_len = content.chars().count();
            if old_len <= placeholder_len {
                continue;
            }
            *content = OLDER_PAGE_CONTENT_REMOVED.to_string();
            total = total.saturating_sub(old_len - placeholder_len);
        }
    }
}

#[derive(Debug, Clone)]
pub struct ToolSpec {
    pub name: String,
    pub description: Option<String>,
    pub input_schema: serde_json::Map<String, serde_json::Value>,
}

fn tools_json(tools: &[ToolSpec]) -> Value {
    tools
        .iter()
        .map(|tool| {
            let mut function = serde_json::Map::new();
            function.insert("name".into(), json!(tool.name));
            if let Some(description) = &tool.description {
                function.insert("description".into(), json!(description));
            }
            function.insert(
                "parameters".into(),
                Value::Object(tool.input_schema.clone()),
            );
            json!({"type": "function", "function": Value::Object(function)})
        })
        .collect()
}

fn base_request(
    client: &reqwest::Client,
    cfg: &ApiConfig,
    session_id: &str,
    path: &str,
) -> reqwest::RequestBuilder {
    let mut req = client
        .get(format!("{}{}", cfg.base_url, path))
        .header("accept", "application/json");
    if !cfg.key.is_empty() {
        req = req.bearer_auth(&cfg.key);
    }
    if cfg.is_opencode {
        req = req.header("x-opencode-session", session_id);
    }
    req
}

fn chat_request(
    client: &reqwest::Client,
    cfg: &ApiConfig,
    session_id: &str,
    body: &Value,
) -> reqwest::RequestBuilder {
    let mut req = client
        .post(format!("{}/chat/completions", cfg.base_url))
        .header("content-type", "application/json")
        .header("accept", "text/event-stream")
        .json(body);
    if !cfg.key.is_empty() {
        req = req.bearer_auth(&cfg.key);
    }
    if cfg.is_opencode {
        req = req.header("x-opencode-session", session_id);
    }
    req
}

fn service_message_from_json(value: &Value) -> Option<String> {
    if let Some(msg) = value
        .get("error")
        .and_then(|e| e.get("message"))
        .and_then(|m| m.as_str())
    {
        return Some(msg.to_string());
    }
    if let Some(msg) = value.get("error").and_then(|e| e.as_str()) {
        return Some(msg.to_string());
    }
    if let Some(msg) = value.get("message").and_then(|m| m.as_str()) {
        return Some(msg.to_string());
    }
    if let Some(msg) = value
        .get("error")
        .and_then(|e| e.get("type"))
        .and_then(|m| m.as_str())
    {
        return Some(msg.to_string());
    }
    None
}

fn service_message(body: &str) -> Option<String> {
    serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| service_message_from_json(&v))
}

fn classify_status(
    status: StatusCode,
    message: Option<&str>,
    body: &str,
    cfg: &ApiConfig,
) -> ApiError {
    let code = status.as_u16();
    let lower = format!(
        "{} {}",
        message.unwrap_or(""),
        body.chars().take(4096).collect::<String>()
    )
    .to_lowercase();
    let kind = if matches!(code, 401 | 403) {
        ApiErrorKind::Auth
    } else if code == 429 {
        ApiErrorKind::RateLimit
    } else if (300..400).contains(&code) {
        ApiErrorKind::Unreachable
    } else if matches!(code, 400 | 404 | 422) && lower.contains("model") {
        ApiErrorKind::Model
    } else {
        ApiErrorKind::Service
    };
    let default = match kind {
        ApiErrorKind::Auth => "The service did not accept the API key.",
        ApiErrorKind::RateLimit => "The service is rate limiting requests. Try again later.",
        ApiErrorKind::Model => "The service does not have that model.",
        ApiErrorKind::Unreachable => "The service redirected the request, which is not allowed.",
        _ => {
            if code >= 500 {
                "The service had a problem. Try again later."
            } else {
                "The service refused the request."
            }
        }
    };
    let message = message.unwrap_or(default);
    cfg.error(ApiError::new(kind, message))
}

fn classify_error_object(value: &Value, cfg: &ApiConfig) -> ApiError {
    let raw = serde_json::to_string(value).unwrap_or_default();
    let lower = raw.to_lowercase();
    let kind = if lower.contains("auth")
        || lower.contains("api key")
        || lower.contains("api_key")
        || lower.contains("unauthorized")
        || lower.contains("forbidden")
        || lower.contains("expired")
    {
        ApiErrorKind::Auth
    } else if lower.contains("rate") || lower.contains("quota") || lower.contains("too many") {
        ApiErrorKind::RateLimit
    } else if lower.contains("model") {
        ApiErrorKind::Model
    } else {
        ApiErrorKind::Service
    };
    let message = service_message_from_json(value)
        .unwrap_or_else(|| "The service reported an error.".to_string());
    cfg.error(ApiError::new(kind, message))
}

fn reqwest_error(cfg: &ApiConfig, error: reqwest::Error) -> ApiError {
    let message = if error.is_timeout() {
        "The service took too long to answer."
    } else if error.is_connect() {
        "The service could not be reached."
    } else {
        "The connection to the service failed."
    };
    cfg.error(ApiError::unreachable(message))
}

async fn read_body_bounded(
    mut response: reqwest::Response,
    cap: usize,
) -> Result<Vec<u8>, reqwest::Error> {
    let mut out = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if out.len() + chunk.len() > cap {
            let take = cap.saturating_sub(out.len());
            out.extend_from_slice(&chunk[..take]);
            break;
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

pub async fn fetch_models(
    client: &reqwest::Client,
    cfg: &ApiConfig,
    session_id: &str,
) -> Result<Vec<ModelEntry>, ApiError> {
    let response = base_request(client, cfg, session_id, "/models")
        .send()
        .await
        .map_err(|e| reqwest_error(cfg, e))?;
    let status = response.status();
    if (300..400).contains(&status.as_u16()) {
        return Err(classify_status(status, None, "", cfg));
    }
    if !status.is_success() {
        let body = read_body_bounded(response, MAX_ERROR_BODY_BYTES)
            .await
            .unwrap_or_default();
        let text = String::from_utf8_lossy(&body);
        let message = service_message(&text);
        return Err(classify_status(status, message.as_deref(), &text, cfg));
    }
    let body = read_body_bounded(response, MAX_MODELS_BODY_BYTES)
        .await
        .map_err(|e| reqwest_error(cfg, e))?;
    if body.len() >= MAX_MODELS_BODY_BYTES {
        return Err(cfg.error(ApiError::bad_response(
            "The service model list was too large.",
        )));
    }
    let value: Value = serde_json::from_slice(&body).map_err(|_| {
        cfg.error(ApiError::bad_response(
            "The service model list was not valid JSON.",
        ))
    })?;
    let list = value
        .get("data")
        .and_then(|v| v.as_array())
        .or_else(|| value.get("models").and_then(|v| v.as_array()))
        .or_else(|| value.as_array())
        .ok_or_else(|| {
            cfg.error(ApiError::bad_response(
                "The service model list was not valid.",
            ))
        })?;
    let mut models = Vec::new();
    for entry in list {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        let Some(id) = obj
            .get("id")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        if let Some(kind) = obj.get("type")
            && kind.as_str() != Some("chat")
        {
            continue;
        }
        if let Some(supported) = obj
            .get("capabilities")
            .and_then(|c| c.get("tools"))
            .and_then(|t| t.get("supported"))
            && supported.as_bool() == Some(false)
        {
            continue;
        }
        let name = obj
            .get("name")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(id);
        // An id must go back to the service as it came: skip odd ones.
        if id.chars().count() > 200 || cfg.clean_label(id) != id {
            continue;
        }
        models.push(ModelEntry {
            id: id.to_string(),
            name: cfg.clean_label(name),
        });
        if models.len() >= MAX_MODEL_ENTRIES {
            break;
        }
    }
    Ok(models)
}

struct ToolAccum {
    id: String,
    name: String,
    arguments: String,
}

impl ToolAccum {
    fn new() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            arguments: String::new(),
        }
    }

    fn push_id(&mut self, fragment: &str) {
        push_bounded(&mut self.id, fragment, MAX_TOOL_ID_BYTES);
    }
    fn push_name(&mut self, fragment: &str) {
        push_bounded(&mut self.name, fragment, MAX_TOOL_NAME_BYTES);
    }
    fn push_args(&mut self, fragment: &str) {
        push_bounded(&mut self.arguments, fragment, MAX_TOOL_ARGS_BYTES);
    }
}

/// Bounded by bytes, so each fragment costs only its own length.
fn push_bounded(dst: &mut String, fragment: &str, max_bytes: usize) {
    let end = fragment.floor_char_boundary(max_bytes.saturating_sub(dst.len()));
    dst.push_str(&fragment[..end]);
}

struct StreamState {
    text: String,
    raw_text_chars: usize,
    reasoning: String,
    reasoning_chars: usize,
    calls: BTreeMap<u64, ToolAccum>,
    redactor: StreamRedactor,
}

impl StreamState {
    fn new(key: &str) -> Self {
        Self {
            text: String::new(),
            raw_text_chars: 0,
            reasoning: String::new(),
            reasoning_chars: 0,
            calls: BTreeMap::new(),
            redactor: StreamRedactor::new(key),
        }
    }

    fn feed<F: FnMut(&str)>(
        &mut self,
        line: &[u8],
        cfg: &ApiConfig,
        on_text: &mut F,
    ) -> Result<bool, ApiError> {
        let mut line = line;
        if line.ends_with(b"\r") {
            line = &line[..line.len() - 1];
        }
        if line.is_empty() {
            return Ok(false);
        }
        let text = std::str::from_utf8(line).map_err(|_| {
            cfg.error(ApiError::bad_response(
                "The service reply was not valid UTF-8.",
            ))
        })?;
        if text.starts_with(':')
            || text.starts_with("event:")
            || text.starts_with("id:")
            || text.starts_with("retry:")
        {
            return Ok(false);
        }
        let payload = if let Some(rest) = text.strip_prefix("data:") {
            rest.trim()
        } else if text.starts_with('{') {
            text.trim()
        } else {
            return Ok(false);
        };
        if payload.is_empty() {
            return Ok(false);
        }
        if payload == "[DONE]" {
            return Ok(true);
        }
        let value: Value = serde_json::from_str(payload).map_err(|_| {
            cfg.error(ApiError::bad_response(
                "The service sent a reply Lume could not read.",
            ))
        })?;
        if let Some(error) = value.get("error")
            && !error.is_null()
        {
            return Err(classify_error_object(&value, cfg));
        }
        let Some(choices) = value.get("choices") else {
            return Ok(false);
        };
        let Some(choices) = choices.as_array() else {
            return Err(cfg.error(ApiError::bad_response(
                "The service sent a reply Lume could not read.",
            )));
        };
        for choice in choices {
            let Some(delta) = choice.get("delta") else {
                continue;
            };
            if let Some(content) = delta.get("content").and_then(|v| v.as_str())
                && !content.is_empty()
            {
                let chars = content.chars().count();
                if self.raw_text_chars.saturating_add(chars) > MAX_REPLY_CHARS {
                    return Err(
                        cfg.error(ApiError::bad_response("The service reply was too long."))
                    );
                }
                self.raw_text_chars += chars;
                let safe = self.redactor.push(content);
                if !safe.is_empty() {
                    self.text.push_str(&safe);
                    on_text(&safe);
                }
            }
            if let Some(reasoning) = delta.get("reasoning_content").and_then(|v| v.as_str())
                && !reasoning.is_empty()
            {
                let chars = reasoning.chars().count();
                if self.reasoning_chars.saturating_add(chars) > MAX_REPLY_CHARS {
                    return Err(
                        cfg.error(ApiError::bad_response("The service reply was too long."))
                    );
                }
                self.reasoning_chars += chars;
                self.reasoning.push_str(reasoning);
            }
            if let Some(calls) = delta.get("tool_calls").and_then(|v| v.as_array()) {
                for (pos, call) in calls.iter().enumerate() {
                    let index = call
                        .get("index")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(pos as u64);
                    if !self.calls.contains_key(&index)
                        && self.calls.len() >= MAX_TOOL_CALLS_PER_REPLY
                    {
                        return Err(cfg.error(ApiError::bad_response(
                            "The service asked for too many tools.",
                        )));
                    }
                    let entry = self.calls.entry(index).or_insert_with(ToolAccum::new);
                    if let Some(id) = call.get("id").and_then(|v| v.as_str()) {
                        entry.push_id(id);
                    }
                    if let Some(function) = call.get("function") {
                        if let Some(name) = function.get("name").and_then(|v| v.as_str()) {
                            entry.push_name(name);
                        }
                        if let Some(arguments) = function.get("arguments") {
                            if let Some(fragment) = arguments.as_str() {
                                entry.push_args(fragment);
                            } else if !arguments.is_null() {
                                entry.push_args(&arguments.to_string());
                            }
                        }
                    }
                }
            }
        }
        Ok(false)
    }

    fn finish<F: FnMut(&str)>(&mut self, on_text: &mut F) -> AssistantReply {
        let rest = self.redactor.finish();
        if !rest.is_empty() {
            self.text.push_str(&rest);
            on_text(&rest);
        }
        let tool_calls = std::mem::take(&mut self.calls)
            .into_values()
            .map(|call| ToolCall {
                id: if call.id.is_empty() {
                    format!("call_{}", uuid::Uuid::new_v4())
                } else {
                    call.id
                },
                name: call.name,
                arguments: call.arguments,
            })
            .collect();
        AssistantReply {
            text: std::mem::take(&mut self.text),
            reasoning_content: std::mem::take(&mut self.reasoning),
            tool_calls,
        }
    }
}

pub async fn stream_chat<F: FnMut(&str) + Send>(
    client: &reqwest::Client,
    cfg: &ApiConfig,
    session_id: &str,
    model: &str,
    messages: Vec<Value>,
    tools: &[ToolSpec],
    mut on_text: F,
) -> Result<AssistantReply, ApiError> {
    let mut body = json!({
        "model": model,
        "messages": messages,
        "stream": true,
    });
    if !tools.is_empty() {
        body["tools"] = tools_json(tools);
    }
    let response = chat_request(client, cfg, session_id, &body)
        .send()
        .await
        .map_err(|e| reqwest_error(cfg, e))?;
    let status = response.status();
    if (300..400).contains(&status.as_u16()) {
        return Err(classify_status(status, None, "", cfg));
    }
    if !status.is_success() {
        let body = read_body_bounded(response, MAX_ERROR_BODY_BYTES)
            .await
            .unwrap_or_default();
        let text = String::from_utf8_lossy(&body);
        let message = service_message(&text);
        return Err(classify_status(status, message.as_deref(), &text, cfg));
    }
    let mut response = response;
    let mut state = StreamState::new(&cfg.key);
    let mut line: Vec<u8> = Vec::new();
    let mut done = false;
    let mut received = 0usize;
    while !done {
        let chunk = response.chunk().await.map_err(|e| reqwest_error(cfg, e))?;
        let Some(chunk) = chunk else {
            break;
        };
        received = received.saturating_add(chunk.len());
        if received > MAX_STREAM_BYTES {
            return Err(cfg.error(ApiError::bad_response("The service reply was too long.")));
        }
        for &byte in chunk.iter() {
            if byte == b'\n' {
                if state.feed(&line, cfg, &mut on_text)? {
                    done = true;
                }
                line.clear();
                if done {
                    break;
                }
            } else {
                if line.len() >= MAX_LINE_BYTES {
                    return Err(cfg.error(ApiError::bad_response(
                        "The service reply line was too long.",
                    )));
                }
                line.push(byte);
            }
        }
    }
    if !done && !line.is_empty() {
        state.feed(&line, cfg, &mut on_text)?;
    }
    let reply = state.finish(&mut on_text);
    if reply.text.is_empty() && reply.tool_calls.is_empty() {
        return Err(cfg.error(ApiError::bad_response(
            "The service returned an empty reply.",
        )));
    }
    Ok(reply)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool_msg(text: &str) -> ChatMessage {
        ChatMessage::Tool {
            call_id: "c1".into(),
            content: text.to_string(),
        }
    }

    #[test]
    fn pruning_replaces_oldest_tool_results_and_keeps_user_text() {
        let user = "u".repeat(10_000);
        let big = "x".repeat(200_000);
        let mut messages = vec![
            ChatMessage::System("sys".into()),
            ChatMessage::User(user.clone()),
            ChatMessage::Assistant {
                text: "a".into(),
                reasoning_content: None,
                tool_calls: vec![ToolCall {
                    id: "c1".into(),
                    name: "snapshot".into(),
                    arguments: "{}".into(),
                }],
            },
            tool_msg(&big),
            ChatMessage::Assistant {
                text: "more".into(),
                reasoning_content: None,
                tool_calls: vec![ToolCall {
                    id: "c2".into(),
                    name: "snapshot".into(),
                    arguments: "{}".into(),
                }],
            },
            tool_msg(&big),
        ];
        prune_messages(&mut messages);
        assert!(matches!(&messages[1], ChatMessage::User(t) if *t == user));
        match &messages[3] {
            ChatMessage::Tool { content, .. } => {
                assert_eq!(content, OLDER_PAGE_CONTENT_REMOVED)
            }
            _ => panic!(),
        }
        match &messages[5] {
            ChatMessage::Tool { content, .. } => assert_eq!(*content, big),
            _ => panic!(),
        }
    }

    #[test]
    fn pruning_leaves_calls_paired_and_under_trigger_alone() {
        let mut messages = vec![tool_msg("small"), ChatMessage::User("hi".into())];
        prune_messages(&mut messages);
        assert!(matches!(&messages[0], ChatMessage::Tool { content, .. } if content == "small"));
    }

    #[test]
    fn assistant_tool_call_carries_reasoning_only_here() {
        let msg = ChatMessage::Assistant {
            text: String::new(),
            reasoning_content: Some("thinking".into()),
            tool_calls: vec![ToolCall {
                id: "c".into(),
                name: "snapshot".into(),
                arguments: "{}".into(),
            }],
        };
        let v = msg.to_json();
        assert_eq!(v["reasoning_content"], "thinking");
        assert_eq!(v["content"], Value::Null);
        let plain = ChatMessage::Assistant {
            text: "done".into(),
            reasoning_content: Some("old thinking".into()),
            tool_calls: vec![],
        };
        assert!(plain.to_json().get("reasoning_content").is_none());
    }

    #[test]
    fn stream_parser_handles_crlf_comments_usage_and_split_utf8() {
        let cfg = ApiConfig {
            base_url: "http://127.0.0.1:1".into(),
            key: String::new(),
            model: String::new(),
            sessions_dir: std::path::PathBuf::from("/tmp/s"),
            is_opencode: false,
        };
        let mut state = StreamState::new("");
        let mut out = String::new();
        let lines = [
            b": keep-alive\r\n".to_vec(),
            b"data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"r\"}}]}\r\n".to_vec(),
            b"data: {\"choices\":[{\"delta\":{\"content\":\"caf\xc3\xa9\"}}]}\r\n".to_vec(),
            b"data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"a\",\"function\":{\"name\":\"snap\"}}]}}]}\r\n".to_vec(),
            b"data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"{\\\"tab\\\":\"}}]}}]}\r\n".to_vec(),
            b"data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"1}\"}}]}}]}\r\n".to_vec(),
            b"data: {\"choices\":[]}\r\n".to_vec(),
        ];
        let mut callback = |s: &str| out.push_str(s);
        for line in lines {
            let done = state.feed(&line, &cfg, &mut callback).unwrap();
            assert!(!done);
        }
        let reply = state.finish(&mut callback);
        assert_eq!(reply.text, "café");
        assert_eq!(out, "café");
        assert_eq!(reply.reasoning_content, "r");
        assert_eq!(reply.tool_calls.len(), 1);
        assert_eq!(reply.tool_calls[0].name, "snap");
        assert_eq!(reply.tool_calls[0].arguments, "{\"tab\":1}");
    }
}
