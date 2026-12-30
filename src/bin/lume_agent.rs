//! lume-agent: an ACP v1 agent for an OpenAI-compatible chat service.
//! Only this binary links reqwest; lume itself stays unchanged.

#[path = "lume_agent/agent.rs"]
mod agent;
#[path = "lume_agent/config.rs"]
mod config;
#[path = "lume_agent/history.rs"]
mod history;
#[path = "lume_agent/http.rs"]
mod http;
#[path = "lume_agent/mcp.rs"]
mod mcp;

use std::sync::Arc;

use agent_client_protocol::v1::schema::{
    AgentCapabilities, CancelNotification, Implementation, InitializeRequest, InitializeResponse,
    NewSessionRequest, PromptRequest, ResumeSessionRequest, SessionCapabilities,
    SessionResumeCapabilities, SetSessionConfigOptionRequest,
};
use agent_client_protocol::{Agent, ByteStreams};
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

use agent::AppState;
use config::acp_error;

#[tokio::main]
async fn main() -> agent_client_protocol::Result<()> {
    let state = Arc::new(AppState::new());

    let state_new = state.clone();
    let state_resume = state.clone();
    let state_set = state.clone();
    let state_prompt = state.clone();
    let state_cancel = state.clone();
    let state_main = state.clone();

    let result = Agent
        .v1()
        .name("lume-agent")
        .on_receive_request(
            async move |request: InitializeRequest, responder, _connection| {
                responder.respond(
                    InitializeResponse::new(request.protocol_version)
                        .agent_capabilities(AgentCapabilities::new().session_capabilities(
                            SessionCapabilities::new().resume(SessionResumeCapabilities::new()),
                        ))
                        .agent_info(Implementation::new("lume-agent", env!("CARGO_PKG_VERSION"))),
                )
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: NewSessionRequest, responder, _connection| match state_new
                .new_session(request)
                .await
            {
                Ok(response) => responder.respond(response),
                Err(error) => responder.respond_with_error(acp_error(&error)),
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: ResumeSessionRequest, responder, _connection| match state_resume
                .resume_session(request)
                .await
            {
                Ok(response) => responder.respond(response),
                Err(error) => responder.respond_with_error(acp_error(&error)),
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: SetSessionConfigOptionRequest, responder, _connection| {
                match state_set.set_model(
                    request.session_id.0.as_ref(),
                    request.config_id.0.as_ref(),
                    &request.value,
                ) {
                    Ok(response) => responder.respond(response),
                    Err(error) => responder.respond_with_error(error),
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: PromptRequest, responder, connection| {
                agent::start_prompt(state_prompt.clone(), request, responder, connection)
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_notification(
            async move |notification: CancelNotification, _connection| {
                state_cancel.cancel(notification.session_id.0.as_ref());
                Ok(())
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .connect_with(
            ByteStreams::new(
                tokio::io::stdout().compat_write(),
                tokio::io::stdin().compat(),
            ),
            async move |connection: agent_client_protocol::v1::ConnectionTo<
                agent_client_protocol::Client,
            >| {
                connection.incoming_closed().await;
                state_main.shutdown().await;
                Ok(())
            },
        )
        .await;

    state.shutdown().await;
    result
}
