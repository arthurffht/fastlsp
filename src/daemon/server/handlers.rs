//! RPC dispatch and the handlers behind each daemon method.

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::documents::SyncedDocument;
use super::pool::retire_sessions;
use super::{lock, DaemonState};
use crate::error::{DaemonError, FastLspError, Result};
use crate::ipc::{
    ipc_endpoint_display, process_rss_bytes, IpcRequest, IpcResponse, DAEMON_ERROR_CODE,
};
use crate::lsp::diagnostics::MAX_DIAGNOSTICS_CAP;
use crate::lsp::encoding::Position;
use crate::lsp::fuzzy::locate_symbol_1based;
use crate::lsp::settle::DiagnosticsTarget;

/// Active workspace snapshot reported by `daemon/status`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActiveWorkspaceInfo {
    pub manifest_root: String,
    pub language: String,
    pub preset: String,
    pub readiness: String,
    pub pid: Option<u32>,
    pub rss_bytes: Option<u64>,
}

impl DaemonState {
    pub async fn handle_rpc(self: &Arc<Self>, req: IpcRequest) -> IpcResponse {
        self.record_activity();
        let id = req.id;

        let mut outcome = self.dispatch_rpc(&req).await;
        if let Err(FastLspError::ServerExited(reason)) = &outcome {
            // The server died while handling the request. Retry once on a new session;
            // a second death is most likely caused by the request itself.
            self.logger.warn(
                "daemon:rpc",
                &format!("retrying {} on a new session: {reason}", req.method),
            );
            outcome = self.dispatch_rpc(&req).await;
        }

        match outcome {
            Ok(val) => IpcResponse::ok(id, val),
            Err(err) => IpcResponse::err(id, DAEMON_ERROR_CODE, err.to_string()),
        }
    }

    async fn dispatch_rpc(&self, req: &IpcRequest) -> Result<Value> {
        match req.method.as_str() {
            "daemon/status" => Ok(self.rpc_status()),
            "daemon/shutdown" => {
                self.logger
                    .info("daemon:rpc", "shutdown requested by client");
                self.request_shutdown();
                Ok(json!({ "stopping": true }))
            }
            "lsp/check" => self.rpc_check(&req.params).await,
            "lsp/impact" => self.rpc_impact(&req.params).await,
            "lsp/context" => self.rpc_context(&req.params).await,
            "lsp/outline" => self.rpc_outline(&req.params).await,
            other => Err(DaemonError::UnknownMethod(other.to_string()).into()),
        }
    }

    fn rpc_status(&self) -> Value {
        let (dead, sessions) = {
            let mut pool = lock(&self.pool);
            (pool.take_dead(), pool.ready())
        };
        retire_sessions(dead.into_iter().map(|(_, session)| session));
        let active: Vec<ActiveWorkspaceInfo> = sessions
            .into_iter()
            .map(|(key, session)| {
                let pid = session.client.child_pid();
                ActiveWorkspaceInfo {
                    manifest_root: key.manifest_root.display().to_string(),
                    language: key.language.config_key().to_string(),
                    preset: session.preset_id.clone(),
                    readiness: format!("{:?}", session.client.readiness()).to_lowercase(),
                    pid,
                    rss_bytes: pid.and_then(process_rss_bytes),
                }
            })
            .collect();

        json!({
            "pid": std::process::id(),
            "rss_bytes": process_rss_bytes(std::process::id()),
            "binary_version": crate::BINARY_VERSION,
            "protocol_version": crate::PROTOCOL_VERSION,
            "uptime_secs": self.started_at.elapsed().as_secs(),
            "connections_accepted": self.connections_accepted.load(Ordering::Relaxed),
            "ipc_endpoint": ipc_endpoint_display(),
            "log_file": self.logger.log_file_path().map(|p| p.display().to_string()),
            "max_workspaces": self.config.max_workspaces,
            "idle_ttl_secs": self.config.idle_ttl.as_secs(),
            "active_workspaces": active
        })
    }

    async fn rpc_check(&self, params: &Value) -> Result<Value> {
        let workspace_wide = params
            .get("workspace_wide")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let SyncedDocument {
            client,
            uri,
            snapshot,
            ..
        } = self.sync_requested_file(params).await?;

        let target = DiagnosticsTarget {
            uri: &uri,
            version: snapshot.version,
            push_baseline: snapshot.push_baseline,
            sent_at: snapshot.sent_at,
            workspace_wide,
        };
        let indexing = client
            .settle_diagnostics(&target, &self.config.diagnostics_wait)
            .await?;

        let target_uri = (!workspace_wide).then_some(uri.as_str());
        let mut summary = client
            .lock_diagnostics()?
            .query(target_uri, MAX_DIAGNOSTICS_CAP);
        summary.indexing = indexing;

        Ok(serde_json::to_value(summary)?)
    }

    async fn rpc_impact(&self, params: &Value) -> Result<Value> {
        let symbol = required_str_param(params, "symbol")?;
        let mut document = self.sync_requested_file(params).await?;
        let pos = locate_requested_symbol(params, symbol, &document.take_text()?)?;

        let refs = document.client.references(&document.uri, pos, true).await?;
        Ok(json!({
            "uri": document.uri,
            "symbol": symbol,
            "position": pos,
            "references": refs
        }))
    }

    async fn rpc_context(&self, params: &Value) -> Result<Value> {
        let symbol = required_str_param(params, "symbol")?;
        let mut document = self.sync_requested_file(params).await?;
        let pos = locate_requested_symbol(params, symbol, &document.take_text()?)?;

        let SyncedDocument { client, uri, .. } = document;
        let hover = null_unless_exited(client.hover(&uri, pos).await)?;
        let definition = null_unless_exited(client.definition(&uri, pos).await)?;
        Ok(json!({
            "uri": uri,
            "symbol": symbol,
            "position": pos,
            "hover": hover,
            "definition": definition
        }))
    }

    async fn rpc_outline(&self, params: &Value) -> Result<Value> {
        let SyncedDocument { client, uri, .. } = self.sync_requested_file(params).await?;
        let symbols = client.document_symbol(&uri).await?;
        Ok(json!({
            "uri": uri,
            "symbols": symbols
        }))
    }

    /// Syncs the file named by the `file` and `workspace_root` parameters.
    async fn sync_requested_file(&self, params: &Value) -> Result<SyncedDocument> {
        let file = required_str_param(params, "file")?;
        let workspace_root = optional_path_param(params, "workspace_root");
        self.ensure_synced_file(Path::new(file), workspace_root.as_deref())
            .await
    }
}

/// Finds `symbol` in `text`, honoring the optional one-based `line_hint` parameter.
fn locate_requested_symbol(params: &Value, symbol: &str, text: &str) -> Result<Position> {
    let line_hint = params
        .get("line_hint")
        .or_else(|| params.get("line"))
        .and_then(Value::as_u64)
        .map(|v| v as u32);
    let located = locate_symbol_1based(text, symbol, line_hint).ok_or_else(|| {
        FastLspError::SymbolNotFound {
            symbol: symbol.to_string(),
            file: params["file"].as_str().unwrap_or_default().to_string(),
        }
    })?;
    Ok(Position {
        line: located.line,
        character: located.utf16_col,
    })
}

/// Treats a failed optional lookup as absent, but reports the death of the server so the
/// request can be retried on a new session.
fn null_unless_exited(result: Result<Value>) -> Result<Value> {
    match result {
        Err(FastLspError::ServerExited(reason)) => Err(FastLspError::ServerExited(reason)),
        other => Ok(other.unwrap_or(Value::Null)),
    }
}

fn optional_path_param(params: &Value, field: &str) -> Option<PathBuf> {
    params
        .get(field)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
}

fn required_str_param<'a>(params: &'a Value, field: &'static str) -> Result<&'a str> {
    params
        .get(field)
        .and_then(Value::as_str)
        .ok_or_else(|| DaemonError::MissingParameter(field).into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::logger::FileLogger;
    use crate::daemon::server::DaemonConfig;

    /// Older and newer clients print these messages as received.
    #[tokio::test]
    async fn rejected_requests_keep_their_wire_format() {
        let (state, _shutdown) = DaemonState::new(DaemonConfig::default(), FileLogger::noop());
        let respond = |method: &str, params: Value| {
            let request = IpcRequest {
                id: 7,
                method: method.to_string(),
                params,
            };
            let state = Arc::clone(&state);
            async move { serde_json::to_value(state.handle_rpc(request).await).unwrap() }
        };
        let failure = |message: &str| json!({ "id": 7, "result": null, "error": { "code": -32000, "message": message } });

        assert_eq!(
            respond("lsp/unknown", json!({})).await,
            failure("protocol error: unknown RPC method: lsp/unknown")
        );
        assert_eq!(
            respond("lsp/check", json!({})).await,
            failure("protocol error: missing required parameter 'file'")
        );
        assert_eq!(
            respond("lsp/impact", json!({ "file": "a.rs" })).await,
            failure("protocol error: missing required parameter 'symbol'")
        );

        state.shutdown_all_sessions().await;
        let file = std::env::current_dir().unwrap().join("src").join("lib.rs");
        assert_eq!(
            respond("lsp/outline", json!({ "file": file })).await,
            failure("daemon unavailable: the daemon is shutting down")
        );
    }

    #[test]
    fn missing_symbols_keep_their_message() {
        let params = json!({ "file": "a.rs" });
        let err = locate_requested_symbol(&params, "missing", "fn main() {}").unwrap_err();
        assert_eq!(
            err.to_string(),
            "protocol error: symbol 'missing' not found in a.rs"
        );
    }
}
