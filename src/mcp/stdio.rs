use std::path::PathBuf;
use std::time::Instant;

use serde_json::{json, Map, Value};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};

use crate::daemon::logger::{default_log_dir, FileLogger};
use crate::error::Result;
use crate::stats::{detect_client, record_for_client};
use crate::tools::check::{execute_check, format_check_text, resolve_check_target};
use crate::tools::context::{execute_context, format_context_text};
use crate::tools::impact::{execute_impact, format_impact_text, ImpactOptions};
use crate::tools::outline::{execute_outline, format_outline_text};
use crate::tools::path_filter::split_patterns;
use crate::tools::ToolBackend;

/// Default MCP protocol version echoed when the client does not specify one.
pub const DEFAULT_MCP_PROTOCOL_VERSION: &str = "2024-11-05";

/// Hard character cap on the serialized 4-tool MCP `tools/list` schema payload.
pub const MAX_MCP_SCHEMA_CHARS: usize = 1_600;

/// Hard estimated token cap on the serialized 4-tool MCP `tools/list` schema payload.
pub const MAX_MCP_SCHEMA_TOKENS: usize = 400;

/// Exact metrics of the serialized 4-tool MCP `tools/list` schema.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct McpSchemaStats {
    pub tool_count: usize,
    pub chars: usize,
    pub estimated_tokens: usize,
}

/// Returns the canonical 4-tool MCP `tools/list` payload.
///
/// Every agent pays for this text on each request, so it is kept ultra-lean (`<1,600` chars /
/// `<400` tokens) and spends its words on when a tool beats text search or a shell build.
pub fn mcp_tools_list_result() -> Value {
    let string = json!({ "type": "string" });
    let integer = json!({ "type": "integer" });
    json!({
        "tools": [
            {
                "name": "check",
                "description": "Type-accurate diagnostics in milliseconds from a warm language server. Run after every edit instead of cargo check, tsc, pyright or go vet.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "File or dir (default: cwd)" }
                    }
                }
            },
            {
                "name": "impact",
                "description": "Full cross-file blast radius of a symbol: reference counts per file, production code first, then call sites. Use before a rename, refactor or signature change; unlike grep it skips same-named symbols, comments and strings.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "file": string,
                        "symbol": string,
                        "line_hint": integer,
                        "summary_only": { "type": "boolean" },
                        "path_filter": { "type": "string", "description": "Comma-separated globs or prefixes" },
                        "exclude": string,
                        "limit": integer,
                        "offset": integer
                    },
                    "required": ["file", "symbol"]
                }
            },
            {
                "name": "context",
                "description": "Resolved type signature and definition of a symbol. Use for overloaded, shadowed, inherited or imported names, where grep is ambiguous.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "file": string,
                        "symbol": string,
                        "line_hint": integer
                    },
                    "required": ["file", "symbol"]
                }
            },
            {
                "name": "outline",
                "description": "Symbols of a file with line ranges. Use before reading a large file, then read only the lines you need.",
                "inputSchema": {
                    "type": "object",
                    "properties": { "file": string },
                    "required": ["file"]
                }
            }
        ]
    })
}

/// Computes exact character length and conservative token estimate (`ceil(chars / 4)`)
/// of the serialized `tools/list` schema payload.
pub fn mcp_tools_schema_stats() -> McpSchemaStats {
    let payload = mcp_tools_list_result();
    let serialized = serde_json::to_string(&payload).unwrap_or_default();
    let chars = serialized.chars().count();
    let tool_count = payload
        .get("tools")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    McpSchemaStats {
        tool_count,
        chars,
        estimated_tokens: chars.div_ceil(4),
    }
}

/// Runs the MCP JSON-RPC 2.0 stdio server (`fastlsp mcp`).
///
/// Strictly avoids writing to `stderr` so Windows anonymous pipes never fill or deadlock.
/// All diagnostics and warnings are routed exclusively to the rotating file logger.
pub async fn run_mcp_stdio() -> Result<()> {
    let logger = FileLogger::new(default_log_dir());
    logger.info(
        "mcp:stdio",
        &format!("starting fastlsp mcp v{}", crate::BINARY_VERSION),
    );

    let stdin = BufReader::new(tokio::io::stdin());
    let stdout = tokio::io::stdout();
    let backend = ToolBackend::persistent(logger.clone());

    let run_res = serve_mcp_loop(stdin, stdout, &backend, &logger).await;
    backend.shutdown().await;

    if let Err(err) = run_res {
        logger.error(
            "mcp:stdio",
            &format!("stdio loop terminated with error: {err}"),
        );
    } else {
        logger.info("mcp:stdio", "fastlsp mcp exited cleanly");
    }

    // Never bubble an error to main() where it would print to stderr.
    Ok(())
}

/// Core newline-delimited JSON-RPC 2.0 loop, parameterized over async I/O streams
/// so unit tests can exercise protocol behavior directly in memory.
pub async fn serve_mcp_loop<R, W>(
    mut reader: R,
    mut writer: W,
    backend: &ToolBackend,
    logger: &FileLogger,
) -> Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut client = String::new();
    let mut line = String::new();
    loop {
        line.clear();
        let bytes_read = reader.read_line(&mut line).await?;
        if bytes_read == 0 {
            break;
        }

        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let response = match serde_json::from_str::<Value>(trimmed) {
            Ok(msg) => handle_jsonrpc_message(msg, &mut client, backend, logger).await,
            Err(err) => {
                logger.warn("mcp:parse", &format!("invalid JSON-RPC line: {err}"));
                Some(jsonrpc_error(Value::Null, -32700, "Parse error"))
            }
        };

        if let Some(resp) = response {
            let mut serialized = serde_json::to_string(&resp)?;
            serialized.push('\n');
            writer.write_all(serialized.as_bytes()).await?;
            writer.flush().await?;
        }
    }

    Ok(())
}

async fn handle_jsonrpc_message(
    msg: Value,
    client: &mut String,
    backend: &ToolBackend,
    logger: &FileLogger,
) -> Option<Value> {
    let Some(obj) = msg.as_object() else {
        return Some(jsonrpc_error(Value::Null, -32600, "Invalid Request"));
    };

    let id = obj.get("id").cloned();
    let Some(method) = obj.get("method").and_then(Value::as_str) else {
        // Ignore responses or malformed notifications without an id.
        return id.map(|req_id| jsonrpc_error(req_id, -32600, "Invalid Request"));
    };

    // Notifications carry no `id` and MUST NOT receive a response.
    let Some(req_id) = id else {
        if method != "notifications/initialized" && method != "notifications/cancelled" {
            logger.info("mcp:notify", &format!("ignored notification: {method}"));
        }
        return None;
    };

    let params = obj.get("params").cloned().unwrap_or(Value::Null);

    let reply = match method {
        // Ultra-fast initialize: never block on daemon or LSP warmup.
        "initialize" => {
            *client = params
                .pointer("/clientInfo/name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let proto = params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(DEFAULT_MCP_PROTOCOL_VERSION);
            jsonrpc_ok(
                req_id,
                json!({
                    "protocolVersion": proto,
                    "capabilities": {
                        "tools": {}
                    },
                    "serverInfo": {
                        "name": "fastlsp",
                        "version": crate::BINARY_VERSION
                    }
                }),
            )
        }
        "ping" => jsonrpc_ok(req_id, json!({})),
        "resources/list" => jsonrpc_ok(req_id, json!({ "resources": [] })),
        "resources/templates/list" => jsonrpc_ok(req_id, json!({ "resourceTemplates": [] })),
        "prompts/list" => jsonrpc_ok(req_id, json!({ "prompts": [] })),
        "tools/list" => jsonrpc_ok(req_id, mcp_tools_list_result()),
        "tools/call" => handle_tool_call(req_id, &params, backend, logger, client).await,
        other => {
            logger.warn("mcp:rpc", &format!("unknown method requested: {other}"));
            jsonrpc_error(req_id, -32601, &format!("Method not found: {other}"))
        }
    };

    Some(reply)
}

async fn handle_tool_call(
    req_id: Value,
    params: &Value,
    backend: &ToolBackend,
    logger: &FileLogger,
    client: &str,
) -> Value {
    let Some(name) = params.get("name").and_then(Value::as_str) else {
        return jsonrpc_error(req_id, -32602, "Missing tool name");
    };
    let args = params
        .get("arguments")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    let cwd = std::env::current_dir().ok();
    let started = Instant::now();
    let target_file: Option<PathBuf>;

    let result: Result<String> = match name {
        "check" => {
            let path = args
                .get("path")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(PathBuf::from);
            target_file = resolve_check_target(path.as_deref()).ok().map(|t| t.file);
            execute_check(backend, path.as_deref())
                .await
                .map(|summary| format_check_text(&summary, cwd.as_deref()))
        }
        "impact" => {
            let Some(file) = args.get("file").and_then(Value::as_str) else {
                return jsonrpc_error(req_id, -32602, "Missing required argument 'file'");
            };
            let Some(symbol) = args.get("symbol").and_then(Value::as_str) else {
                return jsonrpc_error(req_id, -32602, "Missing required argument 'symbol'");
            };
            let line_hint = args
                .get("line_hint")
                .and_then(Value::as_u64)
                .map(|v| v as u32);
            let file_path = PathBuf::from(file);
            target_file = Some(file_path.clone());
            execute_impact(
                backend,
                &file_path,
                symbol,
                line_hint,
                &impact_options(&args),
            )
            .await
            .map(|summary| format_impact_text(&summary))
        }
        "context" => {
            let Some(file) = args.get("file").and_then(Value::as_str) else {
                return jsonrpc_error(req_id, -32602, "Missing required argument 'file'");
            };
            let Some(symbol) = args.get("symbol").and_then(Value::as_str) else {
                return jsonrpc_error(req_id, -32602, "Missing required argument 'symbol'");
            };
            let line_hint = args
                .get("line_hint")
                .and_then(Value::as_u64)
                .map(|v| v as u32);
            let file_path = PathBuf::from(file);
            target_file = Some(file_path.clone());
            execute_context(backend, &file_path, symbol, line_hint)
                .await
                .map(|summary| format_context_text(&summary))
        }
        "outline" => {
            let Some(file) = args.get("file").and_then(Value::as_str) else {
                return jsonrpc_error(req_id, -32602, "Missing required argument 'file'");
            };
            let file_path = PathBuf::from(file);
            target_file = Some(file_path.clone());
            execute_outline(backend, &file_path)
                .await
                .map(|summary| format_outline_text(&summary))
        }
        unknown => {
            return jsonrpc_error(req_id, -32602, &format!("Unknown tool: {unknown}"));
        }
    };

    match result {
        Ok(text) => {
            let elapsed = started.elapsed();
            record_for_client(
                name,
                target_file.as_deref(),
                elapsed,
                text.len() as u64,
                &detect_client(Some(client), "Unknown"),
            );
            jsonrpc_ok(
                req_id,
                json!({
                    "content": [{
                        "type": "text",
                        "text": text
                    }],
                    "isError": false
                }),
            )
        }
        Err(err) => {
            logger.warn("mcp:tool", &format!("tool '{name}' failed: {err}"));
            jsonrpc_ok(
                req_id,
                json!({
                    "content": [{
                        "type": "text",
                        "text": format!("error: {err}")
                    }],
                    "isError": true
                }),
            )
        }
    }
}

/// Reads the optional arguments of `impact`. Patterns may be given as one comma-separated
/// string or as an array.
fn impact_options(args: &Map<String, Value>) -> ImpactOptions {
    let defaults = ImpactOptions::default();
    let number = |name: &str| {
        let value = args.get(name)?.as_u64()?;
        Some(usize::try_from(value).unwrap_or(usize::MAX))
    };
    let patterns = |name: &str| match args.get(name) {
        Some(Value::String(patterns)) => split_patterns([patterns]),
        Some(Value::Array(patterns)) => split_patterns(patterns.iter().filter_map(Value::as_str)),
        _ => Vec::new(),
    };
    ImpactOptions {
        limit: number("limit").unwrap_or(defaults.limit),
        offset: number("offset").unwrap_or(defaults.offset),
        summary_only: args
            .get("summary_only")
            .and_then(Value::as_bool)
            .unwrap_or(defaults.summary_only),
        path_filter: patterns("path_filter"),
        exclude: patterns("exclude"),
    }
}

fn jsonrpc_ok(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result
    })
}

fn jsonrpc_error(id: Value, code: i32, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mcp_schema_exposes_exact_4_tools_within_token_budget() {
        let stats = mcp_tools_schema_stats();
        assert_eq!(stats.tool_count, 4);
        assert!(
            stats.chars < MAX_MCP_SCHEMA_CHARS,
            "MCP schema too large: {} chars (limit {})",
            stats.chars,
            MAX_MCP_SCHEMA_CHARS
        );
        assert!(
            stats.estimated_tokens < MAX_MCP_SCHEMA_TOKENS,
            "MCP schema exceeds token budget: {} tokens (limit {})",
            stats.estimated_tokens,
            MAX_MCP_SCHEMA_TOKENS
        );

        let payload = mcp_tools_list_result();
        let names: Vec<&str> = payload["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, vec!["check", "impact", "context", "outline"]);
    }

    #[test]
    fn schema_covers_every_impact_option() {
        let payload = mcp_tools_list_result();
        let properties = payload["tools"][1]["inputSchema"]["properties"]
            .as_object()
            .unwrap();
        let mut names: Vec<&str> = properties.keys().map(String::as_str).collect();
        names.sort_unstable();
        assert_eq!(
            names,
            [
                "exclude",
                "file",
                "limit",
                "line_hint",
                "offset",
                "path_filter",
                "summary_only",
                "symbol"
            ]
        );
    }

    #[test]
    fn impact_options_accept_strings_and_arrays() {
        let parse = |args: Value| impact_options(args.as_object().unwrap());
        assert_eq!(parse(json!({})), ImpactOptions::default());
        assert_eq!(
            parse(json!({
                "limit": 5,
                "offset": 10,
                "summary_only": true,
                "path_filter": "src/, lib/",
                "exclude": ["tests", "*.md,docs"]
            })),
            ImpactOptions {
                limit: 5,
                offset: 10,
                summary_only: true,
                path_filter: vec!["src/".to_string(), "lib/".to_string()],
                exclude: vec!["tests".to_string(), "*.md".to_string(), "docs".to_string()],
            }
        );
    }

    #[tokio::test]
    async fn mcp_loop_handles_handshake_and_empty_discovery_lists() {
        let input = concat!(
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2024-11-05\"}}\n",
            "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"ping\"}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"resources/list\"}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"resources/templates/list\"}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":5,\"method\":\"prompts/list\"}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":6,\"method\":\"tools/list\"}\n"
        );
        let reader = BufReader::new(input.as_bytes());
        let mut output: Vec<u8> = Vec::new();
        let logger = FileLogger::noop();
        let backend = ToolBackend::persistent(logger.clone());

        serve_mcp_loop(reader, &mut output, &backend, &logger)
            .await
            .unwrap();

        let text = String::from_utf8(output).unwrap();
        let lines: Vec<Value> = text
            .lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap())
            .collect();
        // 6 requests -> 6 responses (notification produces 0 responses)
        assert_eq!(lines.len(), 6);
        assert_eq!(lines[0]["id"], 1);
        assert_eq!(lines[0]["result"]["serverInfo"]["name"], "fastlsp");
        assert_eq!(lines[1]["result"], json!({}));
        assert_eq!(lines[2]["result"], json!({ "resources": [] }));
        assert_eq!(lines[3]["result"], json!({ "resourceTemplates": [] }));
        assert_eq!(lines[4]["result"], json!({ "prompts": [] }));
        assert_eq!(lines[5]["result"]["tools"].as_array().unwrap().len(), 4);
    }
}
