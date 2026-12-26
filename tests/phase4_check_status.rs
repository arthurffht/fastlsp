//! End-to-end tests of what `check` and `hook` claim about their own results.
//!
//! See `support` for how the scripted server works. How the results compare to real compilers
//! is the subject of `scripts/truth-harness.mjs`.

mod support;

use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{ExitCode, Output, Stdio};

use fastlsp::lsp::verdict::CheckStatus;
use fastlsp::tools::check::format_check_text;
use serde_json::{json, Value};
use support::{messages, Cli, Daemon, Workspace};

const TESTS: &[(&str, fn())] = &[
    (
        "early_hints_do_not_stand_in_for_the_compiler",
        early_hints_do_not_stand_in_for_the_compiler,
    ),
    (
        "running_compiler_is_partial_and_never_clean",
        running_compiler_is_partial_and_never_clean,
    ),
    (
        "broken_project_is_unavailable",
        broken_project_is_unavailable,
    ),
    (
        "broken_callers_make_the_result_partial",
        broken_callers_make_the_result_partial,
    ),
    (
        "directory_check_covers_every_file",
        directory_check_covers_every_file,
    ),
    (
        "hook_states_its_status_on_every_outcome",
        hook_states_its_status_on_every_outcome,
    ),
    (
        "failed_checks_state_that_nothing_was_checked",
        failed_checks_state_that_nothing_was_checked,
    ),
];

fn main() -> ExitCode {
    support::run(TESTS)
}

const HINT: &str = "code is inactive due to #[cfg] directives";

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

/// Client of a Rust project, which finds the server on its `PATH`.
fn rust_cli(workspace: &Workspace, bin: &Path, limit_secs: u64) -> impl Fn(&[&str]) -> Output {
    let cli = Cli::with_indexing_timeout(workspace, limit_secs);
    let own_path = std::env::var_os("PATH").unwrap_or_default();
    let dirs = std::iter::once(bin.to_path_buf()).chain(std::env::split_paths(&own_path));
    let path = std::env::join_paths(dirs).expect("join PATH");
    move |args| {
        let mut command = cli.command(args);
        command.env("PATH", &path).output().expect("run fastlsp")
    }
}

/// The server answers at once with a hint, and the compiler finds the error a moment later.
fn early_hints_do_not_stand_in_for_the_compiler() {
    let (workspace, bin) = Workspace::rust("compiles");
    let daemon = Daemon::new();
    for round in 0..3 {
        for (text, found) in [
            ("broken", vec!["lib.rs is broken", HINT]),
            ("fine", vec![HINT]),
        ] {
            let file = workspace.write("lib.rs", &format!("// {text} {round}\n"));
            let params = json!({ "file": file });
            let request = daemon.start_from(Some(&bin), "lsp/check", params);
            let response = daemon.runtime.block_on(request).expect("request task");
            let summary: fastlsp::lsp::diagnostics::DiagnosticsSummary =
                serde_json::from_value(response.result.expect("result")).expect("summary");
            let mut reported = messages(&summary);
            reported.sort_by_key(|message| *message == HINT);
            assert_eq!(reported, found, "round {round}");
            assert_eq!(summary.status, CheckStatus::Complete);
            assert!(!summary.indexing);
        }
    }
}

fn running_compiler_is_partial_and_never_clean() {
    let (workspace, bin) = Workspace::rust("compiles");
    workspace.write("lib.rs", "// broken\n");
    workspace.signal("hold-compiler");
    let run = rust_cli(&workspace, &bin, 2);

    let check = run(&["check", "lib.rs"]);
    assert_eq!(check.status.code(), Some(3), "{check:?}");
    let text = stdout(&check);
    assert!(!text.contains("No diagnostics."), "{text}");
    assert!(
        text.contains("[status: partial | scope: file lib.rs only | "),
        "{text}"
    );

    let hook = run(&["hook", "--file", "lib.rs"]);
    assert_eq!(hook.status.code(), Some(3), "{hook:?}");
    let text = stdout(&hook);
    assert!(
        text.starts_with("[fastlsp] partial: no verdict on lib.rs (only this file): "),
        "{text}"
    );

    let json = run(&["check", "lib.rs", "--json"]);
    assert_eq!(json.status.code(), Some(3), "{json:?}");
    let report: Value = serde_json::from_slice(&json.stdout).expect("JSON report");
    assert_eq!(report["status"], "partial");
    assert_eq!(report["indexing"], true);
    assert_eq!(report["scope"]["kind"], "file");
}

fn broken_project_is_unavailable() {
    let (workspace, bin) = Workspace::rust("compiles");
    workspace.write("lib.rs", "// fine\n");
    workspace.signal("broken-project");
    let run = rust_cli(&workspace, &bin, 10);
    let check = run(&["check", "lib.rs"]);
    assert_eq!(check.status.code(), Some(1), "{check:?}");
    let text = stdout(&check);
    assert!(text.contains("[status: unavailable"), "{text}");
    assert!(text.contains("failed to load manifest"), "{text}");
    let hook = run(&["hook", "--file", "lib.rs"]);
    assert_eq!(hook.status.code(), Some(1), "{hook:?}");
    let text = stdout(&hook);
    assert!(
        text.starts_with("[fastlsp] unavailable: lib.rs was not checked: "),
        "{text}"
    );
}

/// The file itself has no error, but the compiler stopped at one of its callers.
fn broken_callers_make_the_result_partial() {
    let (workspace, bin) = Workspace::rust("compiles");
    workspace.write("lib.rs", "// fine\n");
    workspace.write("caller.rs", "// broken\n");
    let run = rust_cli(&workspace, &bin, 10);
    let check = run(&["check", "lib.rs"]);
    assert_eq!(check.status.code(), Some(3), "{check:?}");
    let text = stdout(&check);
    assert!(
        text.contains("[note: 1 error in other files, first "),
        "{text}"
    );
    assert!(text.contains("caller.rs is broken"), "{text}");
    assert!(text.contains("[status: partial"), "{text}");
}

fn directory_check_covers_every_file() {
    let workspace = Workspace::new("analyzes-text");
    workspace.write("a.ts", "export const a = 1;\n");
    workspace.write("b.ts", "export const b = 1;\n");
    let last = workspace.write("c.ts", "export const broken = 1;\n");
    let cli = Cli::new(&workspace);
    let check = cli.run(&["check", "."]);
    assert_eq!(check.status.code(), Some(0), "{check:?}");
    let text = stdout(&check);
    assert!(text.contains("c.ts is broken"), "{text}");
    assert!(
        text.contains("[status: complete | scope: 3 of 3 files in "),
        "{text}"
    );

    std::fs::remove_file(last).expect("delete file");
    let text = stdout(&cli.run(&["check", "."]));
    assert!(text.starts_with("No diagnostics.\n"), "{text}");
    assert!(text.contains("2 of 2 files in "), "{text}");

    // One file that cannot be checked is enough to say so.
    std::fs::write(workspace.root().join("latin1.ts"), b"// caf\xe9\n").expect("write file");
    let check = cli.run(&["check", "."]);
    assert_eq!(check.status.code(), Some(3), "{check:?}");
    let text = stdout(&check);
    assert!(!text.contains("No diagnostics."), "{text}");
    assert!(
        text.contains("[status: partial | scope: 2 of 3 files in "),
        "{text}"
    );
}

fn hook_states_its_status_on_every_outcome() {
    let workspace = Workspace::new("analyzes-text");
    workspace.write("fine.ts", "export const a = 1;\n");
    workspace.write("wrong.ts", "export const broken = 1;\n");
    workspace.write("notes.txt", "text\n");
    let cli = Cli::new(&workspace);
    for (file, code, expected) in [
        (
            "fine.ts",
            0,
            "[fastlsp] complete: no errors in fine.ts (only this file)",
        ),
        (
            "wrong.ts",
            0,
            "[fastlsp] complete: 1 error in wrong.ts (only this file)\n  L1:1 wrong.ts is broken",
        ),
        (
            "gone.ts",
            1,
            "[fastlsp] unavailable: gone.ts was not checked: ",
        ),
        (
            "notes.txt",
            1,
            "[fastlsp] unavailable: notes.txt was not checked: ",
        ),
    ] {
        let hook = cli.run(&["hook", "--file", file]);
        assert_eq!(hook.status.code(), Some(code), "{hook:?}");
        let text = stdout(&hook);
        assert!(text.starts_with(expected), "{text}");
    }

    // The server cannot be started.
    let failing = Workspace::new("echo");
    failing.write("main.ts", "export const a = 1;\n");
    failing.signal("fail-start");
    failing.signal("exit-now");
    let hook = Cli::new(&failing).run(&["hook", "--file", "main.ts"]);
    assert_eq!(hook.status.code(), Some(1), "{hook:?}");
    let text = stdout(&hook);
    assert!(
        text.starts_with("[fastlsp] unavailable: main.ts was not checked: "),
        "{text}"
    );
}

fn failed_checks_state_that_nothing_was_checked() {
    let workspace = Workspace::new("analyzes-text");
    workspace.write("fine.ts", "export const a = 1;\n");
    let cli = Cli::new(&workspace);
    let check = cli.run(&["check", "gone.ts"]);
    assert_eq!(check.status.code(), Some(1), "{check:?}");
    assert!(
        stdout(&check).starts_with("[status: unavailable"),
        "{check:?}"
    );
    let check = cli.run(&["check", "gone.ts", "--json"]);
    let report: Value = serde_json::from_slice(&check.stdout).expect("JSON report");
    assert_eq!(report["status"], "unavailable");

    let mut server = cli
        .command(&["mcp"])
        .stdin(Stdio::piped())
        .spawn()
        .expect("spawn MCP server");
    let mut stdin = server.stdin.take().expect("stdin");
    let mut replies = BufReader::new(server.stdout.take().expect("stdout"));
    for (path, is_error, status) in [
        (
            "fine.ts",
            false,
            "[status: complete | scope: file fine.ts only]",
        ),
        ("gone.ts", true, "[status: unavailable"),
    ] {
        let call = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": "check", "arguments": { "path": path } }
        });
        writeln!(stdin, "{call}").expect("send call");
        let mut line = String::new();
        replies.read_line(&mut line).expect("read reply");
        let reply: Value = serde_json::from_str(&line).expect("reply JSON");
        assert_eq!(reply["result"]["isError"], is_error, "{reply}");
        let text = reply["result"]["content"][0]["text"].as_str();
        assert!(text.is_some_and(|text| text.contains(status)), "{reply}");
    }
    drop(stdin);
    server.wait().expect("MCP server exits");

    // An answer of a daemon that does not know about statuses is never called clean.
    let old: fastlsp::lsp::diagnostics::DiagnosticsSummary = serde_json::from_value(
        json!({ "diagnostics": [], "total_count": 0, "truncated_count": 0 }),
    )
    .expect("summary of an earlier version");
    let text = format_check_text(&old, None);
    assert!(text.starts_with("[status: partial"), "{text}");
}
