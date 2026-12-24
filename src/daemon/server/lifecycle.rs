//! Daemon startup, listener, watchdog and shutdown.

use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::watch;
use tokio::time::{interval, sleep};

use super::connection::handle_connection;
use super::pool::retire_sessions;
use super::session::WorkspaceSession;
use super::{lock, DaemonConfig, DaemonState};
use crate::daemon::logger::FileLogger;
use crate::daemon::root::WorkspaceKey;
use crate::error::Result;
use crate::ipc::{ipc_endpoint_display, process_rss_bytes};

/// Time granted to open connections to deliver their last responses on shutdown.
const CONNECTION_DRAIN_LIMIT: Duration = Duration::from_secs(1);

impl DaemonState {
    fn run_watchdog_tick(&self) {
        let now = Instant::now();
        let mut evicted: Vec<(WorkspaceKey, Arc<WorkspaceSession>, String)> = Vec::new();

        let sessions = {
            let mut pool = lock(&self.pool);
            pool.drop_abandoned();

            // 1. Evict workspaces exceeding idle TTL (default 15 minutes).
            for key in pool.lru.evict_idle(now, self.config.idle_ttl) {
                if let Some(session) = pool.remove(&key) {
                    evicted.push((key, session, "idle TTL expired".to_string()));
                }
            }

            // 2. Drop sessions whose language server exited on its own.
            for (key, session) in pool.take_dead() {
                evicted.push((key, session, "language server exited".to_string()));
            }
            pool.ready()
        };

        // 3. Per-child RSS watchdog check.
        for (key, session) in sessions {
            let Some(pid) = session.client.child_pid() else {
                continue;
            };
            let Some(rss) = process_rss_bytes(pid) else {
                continue;
            };
            if rss > self.config.max_child_rss_bytes && self.remove_session(&key, &session) {
                let reason = format!(
                    "child PID {pid} RSS ({} MB) exceeded limit ({} MB)",
                    rss / (1024 * 1024),
                    self.config.max_child_rss_bytes / (1024 * 1024)
                );
                evicted.push((key, session, reason));
            }
        }

        // 4. Shutdown daemon itself if completely idle for TTL with zero active sessions.
        let idle_for = now.saturating_duration_since(*lock(&self.last_activity));
        if idle_for >= self.config.idle_ttl && lock(&self.pool).slots.is_empty() {
            self.logger
                .info("daemon:watchdog", "daemon idle TTL reached; shutting down");
            self.request_shutdown();
        }

        for (key, session, reason) in evicted {
            self.logger.warn(
                "daemon:watchdog",
                &format!(
                    "evicting workspace {} ({:?}): {reason}",
                    key.manifest_root.display(),
                    key.language
                ),
            );
            retire_sessions([session]);
        }
    }
}

/// Runs the persistent daemon in the foreground until shutdown signal or idle TTL.
///
/// Strictly writes zero output to `stdout`; all telemetry goes to rotating log files.
pub async fn run_foreground_daemon(config: DaemonConfig) -> Result<()> {
    let logger = FileLogger::new(config.log_dir.clone());
    logger.info(
        "daemon:start",
        &format!(
            "starting fastlsp daemon v{} (proto={}) on {}",
            crate::BINARY_VERSION,
            crate::PROTOCOL_VERSION,
            ipc_endpoint_display()
        ),
    );

    let (state, mut shutdown_rx) = DaemonState::new(config, logger.clone());

    // Periodic idle-TTL & per-child RSS watchdog.
    let watchdog_state = Arc::clone(&state);
    let mut watchdog_shutdown = shutdown_rx.clone();
    let watchdog_handle = tokio::spawn(async move {
        let mut ticker = interval(Duration::from_secs(15));
        loop {
            tokio::select! {
                _ = ticker.tick() => {
                    watchdog_state.run_watchdog_tick();
                }
                _ = watchdog_shutdown.changed() => {
                    if *watchdog_shutdown.borrow() {
                        break;
                    }
                }
            }
        }
    });

    // Ctrl-C handler, plus SIGTERM and SIGHUP on Unix.
    #[cfg(unix)]
    let mut signals = crate::ipc::unix::ShutdownSignals::register()?;
    let sig_state = Arc::clone(&state);
    tokio::spawn(async move {
        #[cfg(unix)]
        let name = signals.recv().await;
        #[cfg(not(unix))]
        let name = match tokio::signal::ctrl_c().await {
            Ok(()) => "Ctrl-C",
            Err(_) => return,
        };
        sig_state
            .logger
            .info("daemon:signal", &format!("received {name}; shutting down"));
        sig_state.request_shutdown();
    });

    let serve_result = run_platform_accept_loop(Arc::clone(&state), &mut shutdown_rx).await;

    watchdog_handle.abort();
    state.shutdown_all_sessions().await;
    state.drain_connections(CONNECTION_DRAIN_LIMIT).await;
    logger.info("daemon:stop", "fastlsp daemon exited cleanly");
    serve_result
}

#[cfg(windows)]
async fn run_platform_accept_loop(
    state: Arc<DaemonState>,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> Result<()> {
    let mut server = crate::ipc::windows::create_pipe_server(true)?;
    loop {
        tokio::select! {
            res = server.connect() => {
                match res {
                    Ok(()) => {
                        let connected = server;
                        server = crate::ipc::windows::create_pipe_server(false)?;
                        let conn_state = Arc::clone(&state);
                        tokio::spawn(async move {
                            handle_connection(connected, conn_state).await;
                        });
                    }
                    Err(err) => {
                        state.logger.warn("daemon:pipe", &format!("pipe connect error: {err}"));
                        sleep(Duration::from_millis(50)).await;
                    }
                }
            }
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    break;
                }
            }
        }
    }
    Ok(())
}

#[cfg(unix)]
async fn run_platform_accept_loop(
    state: Arc<DaemonState>,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> Result<()> {
    let server = crate::ipc::unix::UnixServer::bind()?;
    loop {
        tokio::select! {
            res = server.accept() => {
                match res {
                    Ok((stream, _addr)) => {
                        let conn_state = Arc::clone(&state);
                        tokio::spawn(async move {
                            handle_connection(stream, conn_state).await;
                        });
                    }
                    Err(err) => {
                        state.logger.warn("daemon:unix", &format!("accept error: {err}"));
                        sleep(Duration::from_millis(50)).await;
                    }
                }
            }
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    break;
                }
            }
        }
    }
    Ok(())
}
