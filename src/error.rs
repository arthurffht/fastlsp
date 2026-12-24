use std::sync::Arc;

use thiserror::Error;

/// Unified error type for `fastlsp` core subsystems.
#[derive(Debug, Error)]
pub enum FastLspError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("JSON serialization error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("frame size {size} bytes exceeds maximum limit of {limit} bytes")]
    FrameTooLarge { size: usize, limit: usize },

    #[error("protocol error: {0}")]
    Protocol(String),

    #[error("daemon version skew: daemon(proto={daemon_protocol}, ver={daemon_version}) vs client(proto={client_protocol}, ver={client_version})")]
    VersionSkew {
        daemon_protocol: u32,
        daemon_version: String,
        client_protocol: u32,
        client_version: String,
    },

    #[error("a newer, incompatible fastlsp daemon is running: daemon(proto={daemon_protocol}, ver={daemon_version}) vs client(proto={client_protocol}, ver={client_version}); update this binary or run 'fastlsp stop' with the newer one")]
    ClientOutdated {
        daemon_protocol: u32,
        daemon_version: String,
        client_protocol: u32,
        client_version: String,
    },

    #[error("IPC permission denied (sandbox fallback required): {0}")]
    SandboxFallback(String),

    #[error("security policy violation: {0}")]
    SecurityPolicy(String),

    #[error("configuration error: {0}")]
    Config(String),

    #[error("unsupported language for path: {0}")]
    LanguageUnsupported(String),

    #[error("no language server binary found for {language}; tried: {}", tried.join(", "))]
    ServerNotFound {
        language: String,
        tried: Vec<String>,
    },

    #[error("LSP server error ({code}): {message}")]
    LspRpc { code: i64, message: String },

    /// The language server process is gone; the request may succeed on a fresh session.
    #[error("language server exited: {0}")]
    ServerExited(String),

    #[error("operation timed out: {0}")]
    Timeout(String),

    /// The daemon received the request and reported a failure.
    #[error("daemon error ({code}): {message}")]
    DaemonRpc { code: i32, message: String },

    /// Starting a session failed. Shared by all requests that were waiting for it.
    #[error("{0}")]
    SessionStart(Arc<FastLspError>),

    #[error("daemon unavailable: {0}")]
    DaemonUnavailable(String),

    #[error("{0}")]
    Update(String),
}

pub type Result<T> = std::result::Result<T, FastLspError>;
