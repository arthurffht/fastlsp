# Backlog

Ideas that came up while fixing false cleans for 0.7.2 and were left out on purpose. None of them is a promise.

- **Run `cargo check` directly.** Its exit code covers errors that no language server passes on, and it would remove the dependency on how `rust-analyzer` announces and logs its runs. Planned for 0.8.0.
- **Skip the compiler run for unchanged Rust files.** Needs proof that the file watcher has not missed anything, including build scripts and environment variables.
- **One line per error in Rust.** `rust-analyzer` and the compiler often report the same error with different wording, and both are listed and counted.
- **Other compiler configurations.** Rust targets behind `required-features`, inactive features and other platforms are not compiled. Neither does a plain `cargo check`, but the scope could say so.
- **Files outside of every `tsconfig.json`.** They are checked with default options, which `tsc -p` would not do.
- **A shorter wait for broken manifests.** `rust-analyzer` is asked to load the project again before the result is `unavailable`, which takes seconds.
- **The harness for Go**, with `go vet` as the reference, and in CI on Linux and macOS.
