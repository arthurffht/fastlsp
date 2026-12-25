// Shared by bench-v070.mjs and verify-gopls.mjs. Node.js standard library only.
import { spawn, spawnSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

export const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const WINDOWS = process.platform === "win32";
const EXIT_INCOMPLETE = 3;

/** Searches PATH, without a shell. On Windows only `.exe` counts, because `.cmd` needs a shell. */
export function which(name) {
  for (const dir of (process.env.PATH ?? process.env.Path ?? "").split(path.delimiter)) {
    const file = path.join(dir, WINDOWS ? `${name}.exe` : name);
    if (dir && fs.existsSync(file)) return file;
  }
  return null;
}

export function defaultBinary() {
  return path.join(ROOT, "target", "release", WINDOWS ? "fastlsp.exe" : "fastlsp");
}

/** Runs a program to completion and returns its wall time, process start included. */
export function run(program, args, { cwd, env, ok = [0] } = {}) {
  const start = process.hrtime.bigint();
  const done = spawnSync(program, args, {
    cwd,
    env: env ?? process.env,
    encoding: "utf8",
    maxBuffer: 1 << 28,
    windowsHide: true,
  });
  const ms = Number(process.hrtime.bigint() - start) / 1e6;
  if (done.error) throw done.error;
  if (ok && !ok.includes(done.status)) {
    throw new Error(`${path.basename(program)} ${args.join(" ")} exited with ${done.status}\n${done.stdout}${done.stderr}`);
  }
  return { ms, code: done.status, stdout: done.stdout.replaceAll("\r\n", "\n"), stderr: done.stderr };
}

export function median(samples) {
  const s = [...samples].sort((a, b) => a - b);
  const mid = s.length >> 1;
  return s.length % 2 ? s[mid] : (s[mid - 1] + s[mid]) / 2;
}

/** Nearest-rank percentile, so every reported value is a sample that was measured. */
export function p95(samples) {
  const s = [...samples].sort((a, b) => a - b);
  return s[Math.ceil(0.95 * s.length) - 1];
}

export function summarize(samples) {
  return { runs: samples.length, median_ms: median(samples), p95_ms: p95(samples), max_ms: Math.max(...samples), samples_ms: samples };
}

export function sample(count, fn) {
  return Array.from({ length: count }, () => fn().ms);
}

export function fmt(ms) {
  return ms >= 1000 ? `${(ms / 1000).toFixed(2)} s` : `${ms.toFixed(1)} ms`;
}

export function hardware() {
  const cpus = os.cpus();
  return {
    os: `${os.version()} ${os.release()} (${os.arch()})`,
    cpu: cpus[0].model.trim(),
    logical_cpus: cpus.length,
    ram_gib: Number((os.totalmem() / 2 ** 30).toFixed(2)),
    node: process.version,
  };
}

export function git(cwd, ...args) {
  return run("git", args, { cwd }).stdout.trim();
}

/** A fastlsp binary that records into a ledger of its own, so runs stay out of the user's statistics. */
export class Fastlsp {
  constructor(binary, ledger, client = "bench") {
    if (!fs.existsSync(binary)) throw new Error(`${binary} not found, run: cargo build --release --locked`);
    this.binary = binary;
    this.env = { ...process.env, FASTLSP_STATS_PATH: ledger, FASTLSP_CLIENT: client, FASTLSP_NO_UPDATE_CHECK: "1" };
  }

  call(cwd, ...args) {
    return run(this.binary, args, { cwd, env: this.env });
  }

  version() {
    return this.call(ROOT, "--version").stdout.trim();
  }

  stop() {
    run(this.binary, ["stop"], { cwd: ROOT, env: this.env, ok: null });
  }

  status() {
    return JSON.parse(this.call(ROOT, "daemon", "--status", "--json").stdout).status;
  }

  /** Repeats a call until the server has loaded the project, and returns the total wall time. */
  untilReady(cwd, args, limitMs = 180_000) {
    const start = process.hrtime.bigint();
    for (;;) {
      const done = run(this.binary, args, { cwd, env: this.env, ok: [0, EXIT_INCOMPLETE] });
      const ms = Number(process.hrtime.bigint() - start) / 1e6;
      if (done.code === 0) return { ...done, ms };
      if (ms > limitMs) throw new Error(`language server not ready after ${fmt(ms)}`);
    }
  }

  /** Starts `fastlsp mcp` and returns a function that times one tool call in that process. */
  async mcp(cwd) {
    const child = spawn(this.binary, ["mcp"], { cwd, env: this.env, stdio: ["pipe", "pipe", "ignore"], windowsHide: true });
    const waiting = new Map();
    let buffer = "";
    let id = 0;
    child.stdout.setEncoding("utf8").on("data", (chunk) => {
      buffer += chunk;
      for (let end; (end = buffer.indexOf("\n")) >= 0; buffer = buffer.slice(end + 1)) {
        const line = buffer.slice(0, end).trim();
        if (!line) continue;
        const message = JSON.parse(line);
        waiting.get(message.id)?.(message);
        waiting.delete(message.id);
      }
    });
    const send = (method, params) =>
      new Promise((resolve, reject) => {
        const start = process.hrtime.bigint();
        const timer = setTimeout(() => reject(new Error(`no answer to ${method}`)), 60_000);
        waiting.set(++id, (message) => {
          clearTimeout(timer);
          const ms = Number(process.hrtime.bigint() - start) / 1e6;
          if (message.error || message.result?.isError) reject(new Error(JSON.stringify(message)));
          else resolve({ ms, result: message.result });
        });
        child.stdin.write(`${JSON.stringify({ jsonrpc: "2.0", id, method, params })}\n`);
      });
    await send("initialize", { protocolVersion: "2025-06-18", capabilities: {}, clientInfo: { name: "bench", version: "1" } });
    child.stdin.write(`${JSON.stringify({ jsonrpc: "2.0", method: "notifications/initialized" })}\n`);
    return {
      tool: (name, args) => send("tools/call", { name, arguments: args }),
      close: () => child.stdin.end(),
    };
  }
}
