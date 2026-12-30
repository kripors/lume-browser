//! MCP client for lume-agent: starts the session's stdio servers, offers only
//! their tools, and passes text results through.

use std::process::Stdio;
use std::time::Duration;

use agent_client_protocol::v1::schema::{McpServer, McpServerStdio};
use rmcp::ServiceExt;
use rmcp::model::{CallToolRequestParams, CallToolResult, ContentBlock};
use rmcp::service::{Peer, RoleClient, RunningService};
use rmcp::transport::{ConfigureCommandExt, TokioChildProcess};

const MAX_TOOL_TEXT_CHARS: usize = 200_000;
const MAX_TOOL_COUNT: usize = 512;
const START_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, Clone)]
pub struct McpTool {
    pub name: String,
    pub description: Option<String>,
    pub input_schema: serde_json::Map<String, serde_json::Value>,
    server: usize,
}

struct McpPeer {
    peer: Peer<RoleClient>,
}

pub struct McpSet {
    peers: Vec<McpPeer>,
    pub tools: Vec<McpTool>,
    pub instructions: String,
    services: tokio::sync::Mutex<Vec<RunningService<RoleClient, ()>>>,
}

impl McpSet {
    pub async fn start(servers: &[McpServer], cwd: &std::path::Path) -> Result<Self, String> {
        let mut peers = Vec::new();
        let mut tools = Vec::new();
        let mut services = Vec::new();
        let mut instructions = String::new();
        for server in servers {
            let McpServer::Stdio(McpServerStdio {
                name,
                command,
                args,
                env,
                ..
            }) = server
            else {
                return Err("Only stdio MCP servers are supported.".into());
            };
            let mut cmd = tokio::process::Command::new(command);
            cmd.args(args);
            for item in env {
                cmd.env(&item.name, &item.value);
            }
            cmd.current_dir(cwd);
            cmd.stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null());
            #[cfg(windows)]
            cmd.creation_flags(windows::Win32::System::Threading::CREATE_NO_WINDOW.0);
            let transport = TokioChildProcess::builder(cmd.configure(|_| {}))
                .stderr(Stdio::null())
                .max_line_length(1_048_576)
                .spawn()
                .map_err(|_| "The browser tools could not be started.".to_string())?
                .0;
            let service = tokio::time::timeout(START_TIMEOUT, ().serve(transport))
                .await
                .map_err(|_| "The browser tools took too long to start.".to_string())?
                .map_err(|_| "The browser tools could not be started.".to_string())?;
            if let Some(info) = service.peer().peer_info()
                && let Some(text) = info.instructions.as_deref()
                && !text.trim().is_empty()
            {
                if !instructions.is_empty() {
                    instructions.push_str("\n\n");
                }
                instructions.push_str(text.trim());
            }
            let listed = service
                .list_all_tools()
                .await
                .map_err(|_| "The browser tools list could not be read.".to_string())?;
            if tools.len() + listed.len() > MAX_TOOL_COUNT {
                return Err("Too many browser tools were offered.".into());
            }
            let index = peers.len();
            peers.push(McpPeer {
                peer: service.peer().clone(),
            });
            for tool in listed {
                let mut input_schema = (*tool.input_schema).clone();
                if input_schema.is_empty() {
                    input_schema.insert("type".into(), serde_json::json!("object"));
                }
                tools.push(McpTool {
                    name: tool.name.to_string(),
                    description: tool.description.map(|d| d.to_string()),
                    input_schema,
                    server: index,
                });
            }
            let _ = name;
            services.push(service);
        }
        Ok(Self {
            peers,
            tools,
            instructions,
            services: tokio::sync::Mutex::new(services),
        })
    }

    pub async fn call(&self, name: &str, arguments: &str) -> Result<String, String> {
        let Some(tool) = self.tools.iter().find(|t| t.name == name) else {
            return Err(format!("Unknown tool: {name}"));
        };
        let trimmed = arguments.trim();
        let map: serde_json::Map<String, serde_json::Value> = if trimmed.is_empty() {
            serde_json::Map::new()
        } else {
            match serde_json::from_str::<serde_json::Value>(trimmed) {
                Ok(serde_json::Value::Object(map)) => map,
                Ok(_) => {
                    return Err("The tool arguments were not a JSON object.".into());
                }
                Err(_) => {
                    return Err("The tool arguments were not valid JSON.".into());
                }
            }
        };
        let Some(peer) = self.peers.get(tool.server) else {
            return Err("The tool server is not connected.".into());
        };
        let result = peer
            .peer
            .call_tool(CallToolRequestParams::new(tool.name.clone()).with_arguments(map))
            .await
            .map_err(|e| format!("The tool call failed: {e}"))?;
        Ok(format_result(result))
    }

    pub async fn shutdown(&self) {
        let services = {
            let mut guard = self.services.lock().await;
            std::mem::take(&mut *guard)
        };
        for service in services {
            let _ = tokio::time::timeout(Duration::from_secs(2), service.cancel()).await;
        }
    }
}

fn bound_text(text: String) -> String {
    let mut chars = text.chars();
    let mut out: String = chars.by_ref().take(MAX_TOOL_TEXT_CHARS).collect();
    if chars.next().is_some() {
        out.push_str("\n[truncated]");
    }
    out
}

fn format_result(result: CallToolResult) -> String {
    let mut parts = Vec::new();
    for block in result.content {
        match block {
            ContentBlock::Text(text) => parts.push(text.text),
            ContentBlock::Image(image) => parts.push(format!("[image: {}]", image.mime_type)),
            ContentBlock::Audio(audio) => parts.push(format!("[audio: {}]", audio.mime_type)),
            ContentBlock::Resource(resource) => {
                let text = resource.get_text();
                if text.is_empty() {
                    parts.push("[resource]".into());
                } else {
                    parts.push(text);
                }
            }
            ContentBlock::ResourceLink(link) => {
                parts.push(format!("[link: {}]", link.uri));
            }
            _ => parts.push("[content]".into()),
        }
    }
    if parts.is_empty()
        && let Some(value) = result.structured_content
    {
        parts.push(value.to_string());
    }
    let joined = if parts.is_empty() {
        "(no result)".to_string()
    } else {
        parts.join("\n")
    };
    bound_text(joined)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rmcp::model::{CallToolResult, ImageContent, TextContent};

    #[test]
    fn text_passes_through_and_images_become_a_note() {
        let mut result = CallToolResult::default();
        result.content = vec![
            ContentBlock::Text(TextContent::new("hello")),
            ContentBlock::Image(ImageContent::new("AAAA", "image/png")),
        ];
        let out = format_result(result);
        assert!(out.contains("hello"));
        assert!(out.contains("[image: image/png]"));
        assert!(!out.contains("AAAA"));
    }

    #[test]
    fn huge_mcp_text_is_bounded() {
        let mut result = CallToolResult::default();
        result.content = vec![ContentBlock::Text(TextContent::new("x".repeat(300_000)))];
        let out = format_result(result);
        assert!(out.chars().count() <= MAX_TOOL_TEXT_CHARS + 32);
        assert!(out.ends_with("[truncated]"));
    }
}
