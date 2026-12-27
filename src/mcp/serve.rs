//! Runs the server on stdin and stdout until the client goes away or a signal arrives, and
//! then closes every desktop. Nothing may be left behind: no process, no runtime directory,
//! no temporary directory.

use std::sync::Arc;
use std::time::Duration;

use rmcp::ServiceExt;
use rmcp::service::ServerInitializeError;
use rmcp::transport::stdio_pipes;
use tokio::signal::unix::{Signal, SignalKind, signal};
use tokio_util::sync::CancellationToken;
use tracing_subscriber::EnvFilter;

use super::Server;
use crate::desktop::{LivePolicy, Registry};

/// Logs go to stderr: stdout carries only MCP messages. `RUST_LOG` sets the filter, for
/// example `RUST_LOG=gnome_desktop_mcp=debug`. The default is quiet.
pub fn init_logging() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .try_init();
}

/// SIGTERM and SIGINT.
struct Signals {
    term: Signal,
    int: Signal,
}

impl Signals {
    fn new() -> std::io::Result<Self> {
        Ok(Self {
            term: signal(SignalKind::terminate())?,
            int: signal(SignalKind::interrupt())?,
        })
    }

    async fn recv(&mut self) {
        tokio::select! {
            _ = self.term.recv() => tracing::info!("SIGTERM"),
            _ = self.int.recv() => tracing::info!("SIGINT"),
        }
    }
}

/// Serves MCP on stdio. Returns when stdin is closed or after SIGTERM or SIGINT, with all
/// desktops closed. `allow_live` lets the agent act on the real desktop of the user: the
/// flag `--allow-live`, which only the user can add.
pub fn run(allow_live: bool) -> std::io::Result<()> {
    init_logging();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let outcome = runtime.block_on(serve(allow_live));
    // Everything is cleaned up. A read of stdin that is still pending cannot be cancelled
    // when stdin is not a pipe, and must not keep the process alive.
    runtime.shutdown_timeout(Duration::from_secs(2));
    outcome
}

async fn serve(allow_live: bool) -> std::io::Result<()> {
    // Before anything starts: a signal during a slow desktop_open must still clean up.
    let mut signals = Signals::new()?;
    let policy = if allow_live {
        LivePolicy::FromEnvironment
    } else {
        LivePolicy::Forbidden
    };
    let registry = Arc::new(Registry::new().with_live(policy));
    let server = Server::new(registry.clone());
    let runs = server.runs().clone();
    let outcome = connect(server, &mut signals).await;
    // Recipes first: they release input and finish their files before the desktops go.
    runs.cancel_all().await;
    let closed = registry.close_all().await;
    tracing::info!(desktops = closed.len(), "desktops closed");
    outcome
}

async fn connect(server: Server, signals: &mut Signals) -> std::io::Result<()> {
    let ct = CancellationToken::new();
    let serving = server.serve_with_ct(stdio_pipes(), ct.clone());
    tokio::pin!(serving);
    let service = tokio::select! {
        started = &mut serving => match started {
            Ok(service) => service,
            // The client left before it said anything.
            Err(ServerInitializeError::ConnectionClosed(_)) => return Ok(()),
            Err(ServerInitializeError::ExpectedInitializeRequest(None)) => return Ok(()),
            Err(e) => return Err(std::io::Error::other(e.to_string())),
        },
        () = signals.recv() => return Ok(()),
    };
    let stop = service.cancellation_token();
    tokio::select! {
        quit = service.waiting() => tracing::info!(?quit, "the connection ended"),
        () = signals.recv() => stop.cancel(),
    }
    Ok(())
}
