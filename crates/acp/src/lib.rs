//! Agent Client Protocol (ACP) server for nca.
//!
//! Runs the existing nca runtime in-process and exposes it over ACP on
//! stdio. A client that asks for protocol v2 is served v2; v1 clients stay
//! on v1. No TUI, no Unix socket, no second binary.

mod approval;
mod history;
mod mcp;
mod options;
mod server;
mod session;
mod steer;
mod translate;
mod v2;

pub use server::{AcpOptions, AcpServer};

use agent_client_protocol::schema::v1::{
    CancelNotification, CloseSessionRequest, DeleteSessionRequest, ForkSessionRequest,
    InitializeRequest, ListSessionsRequest, LoadSessionRequest, NewSessionRequest, PromptRequest,
    ResumeSessionRequest, SetSessionConfigOptionRequest, SetSessionModeRequest,
};
use agent_client_protocol::{Agent, ConnectTo, Stdio};
use nca_common::config::NcaConfig;
use std::sync::Arc;

/// Serve ACP on stdin/stdout until the client disconnects.
pub async fn run(config: NcaConfig, options: AcpOptions) -> anyhow::Result<()> {
    let server = Arc::new(AcpServer::new(config, options));
    let v1 = v1_agent(server.clone());
    let v2 = v2_agent(server);
    Agent
        .protocol_router()
        .with_v1(v1)
        .with_v2(v2)
        .connect_to(Stdio::new())
        .await
        .map_err(|error| anyhow::anyhow!("ACP connection failed: {error}"))?;
    Ok(())
}

fn v1_agent(server: Arc<AcpServer>) -> impl ConnectTo<agent_client_protocol::Client> {
    let s1 = server.clone();
    let s2 = server.clone();
    let s3 = server.clone();
    let s4 = server.clone();
    let s5 = server.clone();
    let s6 = server.clone();
    let s7 = server.clone();
    let s8 = server.clone();
    let s9 = server.clone();
    let s10 = server.clone();
    let s11 = server.clone();
    let s12 = server.clone();
    let s13 = server;

    Agent
        .builder()
        .name("nca")
        .on_receive_request(
            async move |request: InitializeRequest, responder, _cx| {
                s1.initialize(request, responder).await
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: NewSessionRequest, responder, cx| {
                s2.new_session(request, responder, cx).await
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: PromptRequest, responder, cx| {
                s3.prompt(request, responder, cx).await
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: LoadSessionRequest, responder, cx| {
                s4.load_session(request, responder, cx).await
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: ListSessionsRequest, responder, _cx| {
                s5.list_sessions(request, responder).await
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: SetSessionModeRequest, responder, cx| {
                s6.set_mode(request, responder, cx).await
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: SetSessionConfigOptionRequest, responder, cx| {
                s7.set_config_option(request, responder, cx).await
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: DeleteSessionRequest, responder, _cx| {
                s9.delete_session(request, responder).await
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: ResumeSessionRequest, responder, cx| {
                s10.resume_session(request, responder, cx).await
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: CloseSessionRequest, responder, _cx| {
                s11.close_session(request, responder).await
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: ForkSessionRequest, responder, cx| {
                s12.fork_session(request, responder, cx).await
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: steer::SteerRequest, responder, cx| {
                s13.steer_session(request, responder, cx).await
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_notification(
            async move |notification: CancelNotification, _cx| s8.cancel(notification).await,
            agent_client_protocol::on_receive_notification!(),
        )
}

fn v2_agent(server: Arc<AcpServer>) -> impl ConnectTo<agent_client_protocol::Client> {
    // The v2 builder is connected by the protocol router, not by this helper.
    // `serve_v2` owns the stdio loop today, so the router path rebuilds the
    // same handlers through `v2::agent`.
    v2::agent(server)
}
