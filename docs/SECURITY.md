# Security model

fastlsp runs a background process that starts language servers on behalf of agents and shells. It assumes that a repository you open may be hostile. To report a vulnerability, follow the [security policy](../SECURITY.md).

## Scope

fastlsp decides which executable is started and who can talk to the daemon. It does not sandbox the language server. Some servers run project code while they analyze it: `rust-analyzer`, for example, runs build scripts and procedural macros. Open an untrusted repository with the same care you would take in an editor.

## Repository configuration

A `fastlsp.toml` inside a repository can never introduce a command.

- `cmd`, `exec`, `shell` and `args` are always rejected.
- `preset` accepts only the built-in servers: `vtsls`, `typescript-language-server`, `basedpyright`, `pyright`, `rust-analyzer` and `gopls`.
- `command` and `binary` accept only an absolute path that you have listed in `allowlisted_binaries` in your own global configuration.

Servers are started directly and not through a shell. On Windows, only `.exe`, `.com`, `.cmd` and `.bat` files are considered. A `.cmd` launcher written by npm, pnpm or yarn is not executed: fastlsp reads the script path from it and starts Node.js directly. Any other batch file is run with the argument escaping of the Rust standard library. Python and TypeScript servers installed inside the project (`.venv`, `venv`, `.conda`, `node_modules/.bin`), or in a parent directory up to the root of the git repository, take priority over `PATH`, so a repository that ships those directories also chooses that binary.

After the project, fastlsp searches the `PATH` of the requesting client and then that of the daemon. Relative entries are ignored. Only processes of the same user can send requests, and a language server is started with that combined `PATH`.

## Local IPC

The CLI and MCP server talk to the daemon over a channel limited to the current user.

- **Windows:** a named pipe, `\\.\pipe\fastlsp-<user-hash>`, with an access list that contains only your user SID (`D:P(A;;GA;;;<USER_SID>)`).
- **Linux and macOS:** a Unix domain socket with mode `0600` in a `0700` directory (`$XDG_RUNTIME_DIR/fastlsp` or `~/.cache/fastlsp`). One file lock serializes startup, and another ensures that a second daemon never replaces the socket of a running one.

Each connection starts with a version handshake, and a daemon left over from an older version is restarted. An older client never stops a newer daemon: it is served if both use the same protocol version and rejected otherwise. If a sandbox denies access to the channel, fastlsp runs the request inside its own process.

## Network

fastlsp sends no telemetry. It connects only to GitHub, over HTTPS, using the system `curl`:

- `fastlsp update` and `fastlsp update --check` query the latest release. `update` also downloads it, and replaces the binary only if the archive matches its SHA-256 digest in the release's `SHA256SUMS.txt`. The checksum file comes from the same release, so it detects a corrupted or altered download, not a compromised GitHub repository.
- `fastlsp doctor` and `fastlsp ui` query the latest release at most once every 24 hours. Set `FASTLSP_NO_UPDATE_CHECK=1` to disable this.

These requests carry the fastlsp version as the user agent and nothing about you or your code. `check`, `outline`, `context`, `impact`, `hook` and `mcp` never connect to the network.

The language servers it starts are separate programs with their own behavior.

`fastlsp ui` is the only command that opens a TCP port. It binds to `127.0.0.1`, validates the `Host` header against loopback addresses, rejects cross-site `POST /api/reset` requests, runs until you stop it, and has no authentication. While it runs, other programs on the machine can read the recorded stats, including workspace paths, and reset them. The page loads nothing from other hosts.

## Data on disk

The [stats ledger](CONFIGURATION.md#files) records the tool, client name, workspace path, language, duration and byte counts of each call. It does not record source code, symbol names or tool output. Logs are written to rotating local files.

## Resource limits

- IPC and LSP messages are capped at 64 MiB.
- At most 128 documents per language server, 64 files with diagnostics outside the workspace, and 8192 pending file changes are kept.
- A daemon connection handles at most 32 requests at a time.
- The MCP server runs at most 16 tool calls at a time.
- At most six language servers stay warm (`FASTLSP_MAX_SERVERS`, up to 64), and idle ones are shut down after 15 minutes. Servers with requests in progress are kept until these end.
- A language server that passes 2 GiB of memory, including its child processes, is stopped.
- On Windows, each language server and its child processes belong to a job object of their own (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`), so they end together, and at the latest when the daemon does. On Linux, the kernel sends them `SIGTERM` when the daemon dies (`PR_SET_PDEATHSIG`).
