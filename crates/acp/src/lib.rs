//! Agent Client Protocol (ACP) server for nca.
//!
//! Runs the existing nca runtime in-process and exposes it over ACP v1 on
//! stdio. No TUI, no Unix socket, no second binary.

mod approval;
mod history;
mod mcp;
mod options;
mod server;
mod session;
mod translate;

pub use server::{AcpOptions, AcpServer};

#[cfg(unix)]
use agent_client_protocol::ByteStreams;
use agent_client_protocol::schema::v1::{
    CancelNotification, DeleteSessionRequest, InitializeRequest, ListSessionsRequest,
    LoadSessionRequest, NewSessionRequest, PromptRequest, SetSessionConfigOptionRequest,
    SetSessionModeRequest,
};
use agent_client_protocol::{Agent, Stdio};
use nca_common::config::NcaConfig;
#[cfg(unix)]
use std::os::fd::{AsFd, BorrowedFd};
#[cfg(unix)]
use std::os::unix::fs::FileTypeExt;
use std::sync::Arc;
#[cfg(unix)]
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

/// Serve ACP on stdin/stdout until the client disconnects.
pub async fn run(config: NcaConfig, options: AcpOptions) -> anyhow::Result<()> {
    let server = Arc::new(AcpServer::new(config, options));

    let s1 = server.clone();
    let s2 = server.clone();
    let s3 = server.clone();
    let s4 = server.clone();
    let s5 = server.clone();
    let s6 = server.clone();
    let s7 = server.clone();
    let s8 = server.clone();
    let s9 = server.clone();

    let builder = Agent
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
        .on_receive_notification(
            async move |notification: CancelNotification, _cx| s8.cancel(notification).await,
            agent_client_protocol::on_receive_notification!(),
        );

    // Pipes get the non-blocking transport (below); files and terminals keep
    // the `Stdio` blocking-pool transport exactly as before.
    #[cfg(unix)]
    let connected = match pipe_transport() {
        Some(transport) => builder.connect_to(transport).await,
        None => builder.connect_to(Stdio::new()).await,
    };
    #[cfg(not(unix))]
    let connected = builder.connect_to(Stdio::new()).await;

    match connected {
        // Clean EOF: the client finished and hung up. Stop any turn it left
        // running, then persist each session's terminal status so sessions
        // do not stay `running` on disk after a clean exit.
        Ok(()) => server.finish_all_sessions_at_eof().await,
        Err(error) => {
            server.abort_all_turn_tasks().await;
            return Err(anyhow::anyhow!("ACP connection failed: {error}"));
        }
    }

    Ok(())
}

/// Whether `fd` is a pipe (FIFO), checked on a dup so the original
/// descriptor is never consumed. Only then is it safe to put the descriptor
/// into non-blocking mode: the flag belongs to the shared open file
/// description, and a regular file or terminal must keep `Stdio`.
#[cfg(unix)]
fn fd_is_fifo(fd: BorrowedFd<'_>) -> bool {
    let Ok(owned) = fd.try_clone_to_owned() else {
        return false;
    };
    std::fs::File::from(owned)
        .metadata()
        .is_ok_and(|metadata| metadata.file_type().is_fifo())
}

#[cfg(unix)]
fn stdio_is_pipe() -> bool {
    fd_is_fifo(std::io::stdin().as_fd()) && fd_is_fifo(std::io::stdout().as_fd())
}

#[cfg(unix)]
type PipeTransport = ByteStreams<
    tokio_util::compat::Compat<tokio::net::unix::pipe::Sender>,
    tokio_util::compat::Compat<tokio::net::unix::pipe::Receiver>,
>;

/// stdin/stdout as non-blocking pipes (P0.3), when both handles actually are
/// pipes. `Stdio` hands every read and write to a blocking-pool thread; a
/// pipe instead registers with the runtime's poller, which is where a
/// long reply spends its wake-ups. `from_owned_fd` re-checks the pipe and
/// sets `O_NONBLOCK`; it must be called with a runtime entered, which is
/// guaranteed here because `run` itself is driven by one.
#[cfg(unix)]
fn pipe_transport() -> Option<PipeTransport> {
    if !stdio_is_pipe() {
        return None;
    }
    let stdin = std::io::stdin().as_fd().try_clone_to_owned().ok()?;
    let stdout = std::io::stdout().as_fd().try_clone_to_owned().ok()?;
    let receiver = tokio::net::unix::pipe::Receiver::from_owned_fd(stdin).ok()?;
    let sender = tokio::net::unix::pipe::Sender::from_owned_fd(stdout).ok()?;
    Some(ByteStreams::new(
        <tokio::net::unix::pipe::Sender as TokioAsyncWriteCompatExt>::compat_write(sender),
        <tokio::net::unix::pipe::Receiver as TokioAsyncReadCompatExt>::compat(receiver),
    ))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn pipes_are_fifos_and_files_and_devices_are_not() {
        let (reader, writer) = std::io::pipe().expect("pipe");
        assert!(fd_is_fifo(reader.as_fd()), "pipe read end");
        assert!(fd_is_fifo(writer.as_fd()), "pipe write end");

        let dir = tempfile::tempdir().expect("tempdir");
        let file = std::fs::File::create(dir.path().join("regular")).expect("file");
        assert!(!fd_is_fifo(file.as_fd()), "regular file");

        let dev_null = std::fs::File::open("/dev/null").expect("/dev/null");
        assert!(!fd_is_fifo(dev_null.as_fd()), "character device");
    }
}
