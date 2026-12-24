//! Serves a single client connection.

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{Mutex as AsyncMutex, Semaphore};
use tokio::time::timeout;

use super::DaemonState;
use crate::ipc::{
    evaluate_handshake, read_frame, write_frame, HandshakeAction, HandshakeRequest, IpcRequest,
};

/// Maximum number of requests handled at the same time for one client connection.
const MAX_CONNECTION_REQUESTS: usize = 32;

/// Counts a client connection as open until its last response has been written.
struct ConnectionGuard(Arc<DaemonState>);

impl ConnectionGuard {
    fn new(state: Arc<DaemonState>) -> Self {
        state.connections_accepted.fetch_add(1, Ordering::Relaxed);
        state.open_connections.send_modify(|open| *open += 1);
        Self(state)
    }
}

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        self.0.open_connections.send_modify(|open| *open -= 1);
    }
}

impl DaemonState {
    /// Waits up to `limit` for open connections to deliver their last responses.
    pub(super) async fn drain_connections(&self, limit: Duration) {
        let mut open = self.open_connections.subscribe();
        let _ = timeout(limit, open.wait_for(|open| *open == 0)).await;
    }
}

/// Serves one client. Requests are handled concurrently, and each response is written as
/// soon as it is ready, so clients have to match responses by request id.
pub(super) async fn handle_connection<S>(mut stream: S, state: Arc<DaemonState>)
where
    S: AsyncRead + AsyncWrite + Send + Unpin + 'static,
{
    let guard = Arc::new(ConnectionGuard::new(Arc::clone(&state)));
    let req: HandshakeRequest = match read_frame(&mut stream).await {
        Ok(Some(r)) => r,
        Ok(None) => return,
        Err(err) => {
            state
                .logger
                .warn("daemon:ipc", &format!("handshake read error: {err}"));
            return;
        }
    };

    let reply = evaluate_handshake(
        &req,
        crate::PROTOCOL_VERSION,
        crate::BINARY_VERSION,
        std::process::id(),
    );
    if let Err(err) = write_frame(&mut stream, &reply).await {
        state
            .logger
            .warn("daemon:ipc", &format!("handshake write error: {err}"));
        return;
    }

    if req.binary_version != crate::BINARY_VERSION || !reply.compatible {
        state.logger.warn(
            "daemon:ipc",
            &format!(
                "version skew: client(proto={}, ver={}) vs daemon(proto={}, ver={}); {}",
                req.protocol_version,
                req.binary_version,
                crate::PROTOCOL_VERSION,
                crate::BINARY_VERSION,
                match reply.action {
                    HandshakeAction::Accepted => "serving older client",
                    HandshakeAction::RestartRequired => "shutting down for newer client",
                    HandshakeAction::ClientOutdated => "rejecting incompatible older client",
                }
            ),
        );
    }
    if reply.action == HandshakeAction::RestartRequired {
        state.request_shutdown();
    }
    if !reply.compatible {
        return;
    }

    let mut shutdown = state.shutdown_tx.subscribe();
    let (mut reader, writer) = tokio::io::split(stream);
    let writer = Arc::new(AsyncMutex::new(writer));
    let permits = Arc::new(Semaphore::new(MAX_CONNECTION_REQUESTS));
    loop {
        // Leaves further requests in the pipe while the client has too many in flight.
        let Ok(permit) = Arc::clone(&permits).acquire_owned().await else {
            break;
        };
        let request = tokio::select! {
            request = read_frame::<_, IpcRequest>(&mut reader) => request,
            // Clients may keep idle connections open; closing them makes the clients
            // reconnect to the next daemon. Responses in flight are still delivered.
            _ = shutdown.wait_for(|stop| *stop) => break,
        };
        let request = match request {
            Ok(Some(request)) => request,
            Ok(None) => break,
            Err(err) => {
                state
                    .logger
                    .warn("daemon:ipc", &format!("request read error: {err}"));
                break;
            }
        };

        let state = Arc::clone(&state);
        let writer = Arc::clone(&writer);
        let guard = Arc::clone(&guard);
        tokio::spawn(async move {
            let response = state.handle_rpc(request).await;
            let written = write_frame(&mut *writer.lock().await, &response).await;
            if let Err(err) = written {
                state
                    .logger
                    .warn("daemon:ipc", &format!("response write error: {err}"));
            }
            drop((permit, writer, guard));
        });
    }
}
