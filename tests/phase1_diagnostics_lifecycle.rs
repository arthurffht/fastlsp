//! End-to-end diagnostics and session lifecycle tests against a scripted language server.
//!
//! See `support` for how the scripted server works.

mod support;

use std::fs;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use fastlsp::daemon::server::DaemonConfig;
use fastlsp::lsp::settle::WaitLimits;
use fastlsp::tools::check::format_check_text;
use fastlsp::tools::INDEXING_WARNING;
use serde_json::json;
use support::{fake_server, kill_process, messages, wait_until, Cli, Daemon, Workspace};

const TESTS: &[(&str, fn())] = &[
    (
        "indexing_server_is_never_reported_as_clean",
        indexing_server_is_never_reported_as_clean,
    ),
    (
        "empty_pull_keeps_pushed_diagnostics_and_scopes_apply",
        empty_pull_keeps_pushed_diagnostics_and_scopes_apply,
    ),
    (
        "check_awaits_delayed_push_for_the_edited_version",
        check_awaits_delayed_push_for_the_edited_version,
    ),
    (
        "dead_server_is_replaced_without_serving_its_cache",
        dead_server_is_replaced_without_serving_its_cache,
    ),
    (
        "server_dying_mid_request_is_retried_promptly",
        server_dying_mid_request_is_retried_promptly,
    ),
    (
        "rejected_pull_is_not_repeated",
        rejected_pull_is_not_repeated,
    ),
    (
        "deleted_document_is_closed_and_cleared",
        deleted_document_is_closed_and_cleared,
    ),
    (
        "evicted_servers_are_shut_down",
        evicted_servers_are_shut_down,
    ),
    (
        "cli_reports_indexing_and_prunes_dead_server",
        cli_reports_indexing_and_prunes_dead_server,
    ),
    #[cfg(unix)]
    (
        "unix_daemon_is_detached_exclusive_and_stops_on_sigterm",
        unix_daemon_is_detached_exclusive_and_stops_on_sigterm,
    ),
    #[cfg(target_os = "linux")]
    (
        "linux_servers_do_not_outlive_a_killed_daemon",
        linux_servers_do_not_outlive_a_killed_daemon,
    ),
];

fn main() -> ExitCode {
    support::run(TESTS)
}

// --- Tests -------------------------------------------------------------------

fn indexing_server_is_never_reported_as_clean() {
    let workspace = Workspace::new("indexing");
    let daemon = Daemon::with_cold_start(Duration::from_millis(600));

    let file = workspace.write("main.ts", "export const a = 1;\n");
    let started = Instant::now();
    let summary = daemon.check(&file);
    assert!(summary.diagnostics.is_empty());
    assert!(summary.indexing);
    assert_eq!(format_check_text(&summary, None), INDEXING_WARNING);
    assert!(started.elapsed() >= Duration::from_millis(600));

    assert!(daemon.check_workspace(&file).indexing);

    // The same empty answer means "clean" once the server has finished indexing.
    workspace.signal("finish-indexing");
    wait_until("end of indexing", || {
        let status = daemon.expect_ok("daemon/status", json!({}));
        status["active_workspaces"][0]["readiness"] == "ready"
    });
    let summary = daemon.check(&file);
    assert!(!summary.indexing);
    assert_eq!(format_check_text(&summary, None), "No diagnostics.");
}

fn empty_pull_keeps_pushed_diagnostics_and_scopes_apply() {
    let workspace = Workspace::new("hybrid");
    let daemon = Daemon::new();
    let file = workspace.write("main.ts", "export const a = 1;\n");

    let summary = daemon.check(&file);
    assert_eq!(messages(&summary), ["borrow of moved value"]);
    assert_eq!(summary.diagnostics[0].code.as_deref(), Some("E0382"));
    assert_eq!(workspace.count("textDocument/diagnostic"), 1);

    // Further empty pulls do not erase it either.
    assert_eq!(messages(&daemon.check(&file)), ["borrow of moved value"]);
    assert_eq!(workspace.count("textDocument/diagnostic"), 2);

    // Workspace scope adds the sibling file but not the one outside the root.
    assert_eq!(
        messages(&daemon.check_workspace(&file)),
        ["borrow of moved value", "sibling error"]
    );
}

fn check_awaits_delayed_push_for_the_edited_version() {
    let workspace = Workspace::new("delayed");
    let daemon = Daemon::new();
    let file = workspace.write("main.ts", "export const a = 1;\n");
    assert_eq!(messages(&daemon.check(&file)), ["version 1"]);

    workspace.write("main.ts", "export const edited = 2;\n");
    let started = Instant::now();
    assert_eq!(messages(&daemon.check(&file)), ["version 2"]);
    let waited = started.elapsed();
    assert!(
        waited >= fake_server::PUSH_DELAY && waited < WaitLimits::default().push,
        "must return as soon as the push arrives, waited {waited:?}"
    );

    // The edit was read from disk, so the server is also told that it was saved.
    workspace.expect_notified("textDocument/didSave", 1);
    // Without another edit there is nothing to send again.
    assert_eq!(messages(&daemon.check(&file)), ["version 2"]);
    assert_eq!(workspace.count("textDocument/didChange"), 1);
}

fn dead_server_is_replaced_without_serving_its_cache() {
    let workspace = Workspace::new("echo");
    let daemon = Daemon::new();
    let file = workspace.write("main.ts", "export const a = 1;\n");
    assert_eq!(messages(&daemon.check(&file)), ["main.ts from server 1"]);

    let first = daemon.server_pids();
    assert_eq!(first.len(), 1);
    kill_process(first[0]);
    assert_eq!(messages(&daemon.check(&file)), ["main.ts from server 2"]);

    let second = daemon.server_pids();
    assert_eq!(second.len(), 1);
    assert_ne!(first, second);

    // Status does not list a dead server as an active workspace.
    kill_process(second[0]);
    assert!(daemon.server_pids().is_empty());
    assert_eq!(messages(&daemon.check(&file)), ["main.ts from server 3"]);
}

fn server_dying_mid_request_is_retried_promptly() {
    let workspace = Workspace::new("crash-once");
    let daemon = Daemon::new();
    let file = workspace.write("main.ts", "export const a = 1;\n");

    daemon.check(&file);

    let started = Instant::now();
    let response = daemon.request("lsp/outline", json!({ "file": file }));
    assert!(response.error.is_none(), "{response:?}");
    assert_eq!(workspace.count("initialize"), 2);
    // An unanswered request would otherwise block for its 20 second timeout.
    assert!(started.elapsed() < Duration::from_secs(10));
}

fn rejected_pull_is_not_repeated() {
    let workspace = Workspace::new("rejects-pull");
    let daemon = Daemon::new();
    let file = workspace.write("main.ts", "export const a = 1;\n");
    for _ in 0..3 {
        assert_eq!(messages(&daemon.check(&file)), ["main.ts from server 1"]);
    }
    assert_eq!(workspace.count("textDocument/diagnostic"), 1);
}

fn deleted_document_is_closed_and_cleared() {
    let workspace = Workspace::new("echo");
    let daemon = Daemon::new();
    let main = workspace.write("main.ts", "export const a = 1;\n");
    let extra = workspace.write("extra.ts", "export const b = 1;\n");
    daemon.check(&main);
    daemon.check(&extra);
    assert_eq!(
        messages(&daemon.check_workspace(&main)),
        ["extra.ts from server 1", "main.ts from server 1"]
    );

    fs::remove_file(&extra).expect("delete tracked file");
    // Asking for the deleted file itself is an error, never a cached result.
    let response = daemon.request("lsp/check", json!({ "file": extra }));
    assert!(response.error.is_some(), "{response:?}");
    assert_eq!(
        messages(&daemon.check_workspace(&main)),
        ["main.ts from server 1"]
    );
    workspace.expect_notified("textDocument/didClose", 1);

    // A recreated file is opened from scratch.
    workspace.write("extra.ts", "export const b = 2;\n");
    assert_eq!(messages(&daemon.check(&extra)), ["extra.ts from server 1"]);
    assert_eq!(workspace.count("textDocument/didOpen"), 3);
}

fn evicted_servers_are_shut_down() {
    let first = Workspace::new("echo");
    let second = Workspace::new("echo");
    let head = first.root().join(".git").join("HEAD");
    fs::create_dir_all(head.parent().expect("git dir")).expect("create git dir");
    fs::write(&head, "ref: refs/heads/main\n").expect("write HEAD");
    let first_file = first.write("main.ts", "export const a = 1;\n");
    let second_file = second.write("main.ts", "export const a = 1;\n");

    let daemon = Daemon::with_config(DaemonConfig {
        max_workspaces: 1,
        ..DaemonConfig::default()
    });
    daemon.check(&first_file);

    // Once for the branch switch, then once more for exceeding the capacity.
    fs::write(&head, "ref: refs/heads/feature\n").expect("switch branch");
    daemon.check(&first_file);
    wait_until("server of the old branch to exit", || {
        first.count("exit") == 1
    });
    daemon.check(&second_file);
    wait_until("least recently used server to exit", || {
        first.count("exit") == 2
    });
    assert_eq!(second.count("exit"), 0);
}

fn cli_reports_indexing_and_prunes_dead_server() {
    let workspace = Workspace::new("indexing");
    workspace.write("main.ts", "export const a = 1;\n");
    let cli = Cli::with_indexing_timeout(&workspace, 1);

    let check = cli.spawn(&["check", "main.ts"]);
    let hook = cli.spawn(&["hook", "--file", "main.ts"]);
    let check = check.wait_with_output().expect("wait for check");
    assert_eq!(check.status.code(), Some(3), "{check:?}");
    assert_eq!(
        String::from_utf8_lossy(&check.stdout).trim(),
        INDEXING_WARNING
    );
    // The hook reports errors only; it must not turn a pending result into output.
    let hook = hook.wait_with_output().expect("wait for hook");
    assert!(hook.status.success(), "{hook:?}");
    assert!(hook.stdout.is_empty() && hook.stderr.is_empty(), "{hook:?}");

    let active = cli.active_workspaces();
    assert_eq!(active.len(), 1);
    assert_eq!(active[0]["readiness"], "indexing");
    let pid = active[0]["pid"].as_u64().expect("server pid");
    kill_process(u32::try_from(pid).expect("valid pid"));
    assert!(cli.active_workspaces().is_empty());
}

#[cfg(unix)]
fn unix_daemon_is_detached_exclusive_and_stops_on_sigterm() {
    let workspace = Workspace::new("echo");
    workspace.write("main.ts", "export const a = 1;\n");
    let cli = Cli::new(&workspace);
    let check = cli.run(&["check", "main.ts"]);
    assert!(check.status.success(), "{check:?}");
    let pid = cli.daemon_pid().expect("daemon running");
    let socket = cli.home.path().join("fastlsp").join("fastlsp.sock");
    assert!(socket.exists());

    // SAFETY: `getsid` only reads the session of an existing process.
    #[cfg(target_os = "linux")]
    assert_eq!(unsafe { libc::getsid(pid) }, pid, "must lead its session");

    let second = cli.run(&["daemon", "--foreground"]);
    assert!(!second.status.success());
    let stderr = String::from_utf8_lossy(&second.stderr).into_owned();
    assert!(stderr.contains("already serving"), "{stderr}");
    assert_eq!(
        cli.daemon_pid(),
        Some(pid),
        "first daemon must keep serving"
    );

    // SAFETY: signals the daemon started by this test.
    assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0);
    wait_until("socket cleanup and server shutdown", || {
        !socket.exists() && workspace.count("exit") == 1
    });
}

#[cfg(target_os = "linux")]
fn linux_servers_do_not_outlive_a_killed_daemon() {
    // This server ignores the end of its input, so only a signal can stop it.
    let workspace = Workspace::new("ignores-eof");
    workspace.write("main.ts", "export const a = 1;\n");
    let cli = Cli::new(&workspace);
    let check = cli.run(&["check", "main.ts"]);
    assert!(check.status.success(), "{check:?}");
    let server = cli.active_workspaces()[0]["pid"].as_u64().expect("pid");

    // SAFETY: signals the daemon started by this test.
    let daemon = cli.daemon_pid().expect("daemon running");
    assert_eq!(unsafe { libc::kill(daemon, libc::SIGKILL) }, 0);
    wait_until("language server to be terminated", || {
        // The state follows the parenthesized command name. A zombie has terminated and
        // only waits for whatever process adopted it.
        fs::read_to_string(format!("/proc/{server}/stat"))
            .ok()
            .and_then(|stat| stat.rsplit(") ").next().map(|s| s.starts_with('Z')))
            .unwrap_or(true)
    });
}
