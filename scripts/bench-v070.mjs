#!/usr/bin/env node
// Benchmark of the fastlsp 0.7.0 release binary on repositories that are already on disk.
// Nothing is downloaded and no number is estimated: what is not installed is skipped.
//
//   cargo build --release --locked
//   node scripts/bench-v070.mjs --repos C:\src            # every repository found below C:\src
//   node scripts/bench-v070.mjs --only self --runs 31
//   node scripts/bench-v070.mjs --repos C:\src --json target/bench-v070.json
//
// The edit benchmark appends a comment to one file per run and restores the exact bytes
// afterwards. It is skipped for a file with uncommitted changes, or with --no-edit.
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { parseArgs } from "node:util";
import { Fastlsp, ROOT, defaultBinary, fmt, git, hardware, run, sample, summarize, which } from "./lib.mjs";

const { values: opt } = parseArgs({
  options: {
    bin: { type: "string", default: defaultBinary() },
    repos: { type: "string" },
    only: { type: "string" },
    runs: { type: "string", default: "31" },
    warmup: { type: "string", default: "3" },
    "edit-runs": { type: "string", default: "11" },
    "baseline-runs": { type: "string", default: "3" },
    "no-edit": { type: "boolean", default: false },
    json: { type: "string" },
  },
});

function count(name, least) {
  const n = Number(opt[name]);
  if (!Number.isInteger(n) || n < least) throw new Error(`--${name} must be an integer of at least ${least}`);
  return n;
}
const RUNS = count("runs", 1);
const WARMUP = count("warmup", 0);
const EDIT_RUNS = count("edit-runs", 1);
const BASELINE_RUNS = count("baseline-runs", 1);

const venvBin = (repo) => path.join(repo, ".venv", process.platform === "win32" ? "Scripts" : "bin");
function pyright(repo) {
  const local = path.join(venvBin(repo), process.platform === "win32" ? "pyright.exe" : "pyright");
  return fs.existsSync(local) ? local : which("pyright");
}
// fastlsp finds the virtual environment itself. Pyright on its own needs an activated one,
// or it fails to resolve the dependencies and checks less.
const activated = (repo) => ({ ...process.env, PATH: venvBin(repo) + path.delimiter + (process.env.PATH ?? process.env.Path) });

const TARGETS = [
  {
    name: "self", language: "Rust", dirs: [ROOT], file: "src/error.rs", outline: "src/cli.rs",
    impact: ["src/error.rs", "FastLspError"], comment: "//",
    baseline: () => ["cargo check --quiet", which("cargo"), ["check", "--quiet"]],
    version: () => [which("rust-analyzer"), ["--version"]],
  },
  {
    name: "ripgrep", language: "Rust", dirs: ["ripgrep", "bench-rs/ripgrep"], commit: "496a9db8afade4e21334133af92fabff15f7cf4e",
    file: "crates/searcher/src/lib.rs", outline: "crates/searcher/src/searcher/mod.rs",
    impact: ["crates/searcher/src/searcher/mod.rs", "Searcher"], comment: "//",
    baseline: () => ["cargo check --quiet", which("cargo"), ["check", "--quiet"]],
    version: () => [which("rust-analyzer"), ["--version"]],
  },
  {
    name: "fastapi", language: "Python", dirs: ["fastapi"], commit: "1144dfe85ab9b97d902588e1da50099c620b9a8a",
    file: "fastapi/applications.py", outline: "fastapi/applications.py",
    impact: ["fastapi/routing.py", "APIRouter"], comment: "#",
    baseline: (repo) => ["pyright fastapi", pyright(repo), ["fastapi"], activated(repo)],
    version: (repo) => [pyright(repo), ["--version"]],
  },
  {
    name: "hono", language: "TypeScript", dirs: ["hono", "bench-ts/hono"], commit: "4e045df87f25992af6ec0be559f1e372ca10a382",
    file: "src/context.ts", outline: "src/context.ts",
    impact: ["src/router.ts", "match"], comment: "//",
    // The root tsconfig.json has an empty "files" list, so a plain `tsc --noEmit` checks nothing.
    baseline: (repo) => [
      "tsc --noEmit -p tsconfig.build.json", process.execPath,
      [path.join(repo, "node_modules/typescript/bin/tsc"), "--noEmit", "-p", "tsconfig.build.json"],
    ],
    version: (repo) => [process.execPath, [path.join(repo, "node_modules/typescript/bin/tsc"), "--version"]],
    serverPackage: "typescript-language-server",
  },
];

function locate(target) {
  const bases = opt.repos ? [path.resolve(opt.repos)] : [];
  const dirs = target.dirs.flatMap((d) => (path.isAbsolute(d) ? [d] : bases.map((b) => path.join(b, d))));
  return dirs.find((d) => fs.existsSync(path.join(d, ".git")));
}

/** Why the edit benchmark cannot touch a file, or null. */
function editBlocker(repo, target) {
  if (opt["no-edit"]) return "--no-edit";
  return git(repo, "status", "--porcelain", "--", target.file) ? "file has uncommitted changes" : null;
}

/** Changes the file on disk before each timed run, and restores it whatever happens. */
function sampleEdits(repo, target, runs, fn) {
  const file = path.join(repo, target.file);
  const original = fs.readFileSync(file);
  const restore = () => fs.writeFileSync(file, original);
  const interrupted = () => { restore(); process.exit(130); };
  process.once("SIGINT", interrupted);
  try {
    const samples = [];
    for (let i = 0; i <= runs; i++) {
      fs.writeFileSync(file, Buffer.concat([original, Buffer.from(`${target.comment} edit ${i}\n`)]));
      const { ms } = fn();
      if (i > 0) samples.push(ms); // the first edit is the warmup
    }
    return summarize(samples);
  } finally {
    restore();
    process.off("SIGINT", interrupted);
  }
}

async function benchTarget(fastlsp, target) {
  const repo = locate(target);
  if (!repo) return { name: target.name, skipped: "repository not found, pass --repos" };
  const commit = git(repo, "rev-parse", "HEAD");
  if (target.commit && commit !== target.commit) return { name: target.name, skipped: `at ${commit}, expected ${target.commit}` };
  const [label, program, args, env] = target.baseline(repo);
  if (!program || !fs.existsSync(program)) return { name: target.name, skipped: `no program for: ${label}` };
  const [versionProgram, versionArgs] = target.version(repo);

  // Every target starts with an empty daemon, so no other server competes for memory.
  fastlsp.stop();
  const check = ["check", target.file];
  const outline = ["outline", target.outline];
  const impact = ["impact", ...target.impact];
  const summary = [...impact, "--summary-only"];
  const result = {
    name: target.name, language: target.language, commit,
    dirty: git(repo, "status", "--porcelain") !== "",
    checker_version: run(versionProgram, versionArgs, { cwd: repo }).stdout.trim(),
    commands: { check, outline, impact, summary },
    cold: { runs: 1, ms: fastlsp.untilReady(repo, check).ms },
    warm: {}, mcp: {}, output: {},
  };
  // Lets the server finish loading before anything is timed.
  fastlsp.untilReady(repo, impact);
  for (const [name, command] of Object.entries({ check, outline, impact, summary })) {
    sample(WARMUP, () => fastlsp.call(repo, ...command));
    result.warm[name] = summarize(sample(RUNS, () => fastlsp.call(repo, ...command)));
  }

  const mcp = await fastlsp.mcp(repo);
  for (const [name, args] of Object.entries({
    check: { path: target.file },
    outline: { file: target.outline },
    impact: { file: target.impact[0], symbol: target.impact[1] },
  })) {
    const samples = [];
    for (let i = 0; i < WARMUP + RUNS; i++) {
      const { ms } = await mcp.tool(name, args);
      if (i >= WARMUP) samples.push(ms);
    }
    result.mcp[name] = summarize(samples);
  }
  mcp.close();

  const status = fastlsp.status();
  result.memory = { daemon_rss_bytes: status.rss_bytes, server: status.active_workspaces[0]?.preset };
  if (target.serverPackage) {
    // An npm server sits next to its package: node_modules/.bin/<name> and node_modules/<name>.
    const manifest = path.join(path.dirname(status.active_workspaces[0].server_path), "..", target.serverPackage, "package.json");
    if (fs.existsSync(manifest)) result.server_version = JSON.parse(fs.readFileSync(manifest, "utf8")).version;
  }
  result.output = {
    outline_chars: fastlsp.call(repo, ...outline).stdout.length,
    outline_file_chars: fs.readFileSync(path.join(repo, target.outline), "utf8").replaceAll("\r\n", "\n").length,
    impact_chars: fastlsp.call(repo, ...impact).stdout.length,
    summary_chars: fastlsp.call(repo, ...summary).stdout.length,
    grep_chars: run("git", ["grep", "-nw", target.impact[1]], { cwd: repo }).stdout.length,
  };

  // The checker gets the same edits as fastlsp. It exits with an error code when it finds
  // problems in the project, which is still a full run.
  const blocker = editBlocker(repo, target);
  let exitCode;
  const checker = () => {
    const done = run(program, args, { cwd: repo, env, ok: null });
    exitCode = done.code;
    return done;
  };
  if (blocker) checker();
  result.edit = blocker ? { skipped: blocker } : sampleEdits(repo, target, EDIT_RUNS, () => fastlsp.untilReady(repo, check));
  const baseline = blocker ? summarize(sample(BASELINE_RUNS, checker)) : sampleEdits(repo, target, BASELINE_RUNS, checker);
  result.baseline = { command: label, after_edit: !blocker, exit_code: exitCode, ...baseline };
  return result;
}

const work = fs.mkdtempSync(path.join(os.tmpdir(), "fastlsp-bench-"));
const fastlsp = new Fastlsp(path.resolve(opt.bin), path.join(work, "stats.json"));
const report = {
  date: new Date().toISOString(),
  fastlsp: {
    version: fastlsp.version(),
    binary_bytes: fs.statSync(fastlsp.binary).size,
    commit: git(ROOT, "rev-parse", "HEAD"),
    dirty: git(ROOT, "status", "--porcelain") !== "",
  },
  hardware: hardware(),
  settings: { runs: RUNS, warmup: WARMUP, edit_runs: EDIT_RUNS, baseline_runs: BASELINE_RUNS },
  targets: [],
};
try {
  const only = opt.only?.split(",");
  const unknown = only?.find((name) => !TARGETS.some((t) => t.name === name));
  if (unknown) throw new Error(`unknown target ${unknown}, expected ${TARGETS.map((t) => t.name).join(", ")}`);
  for (const target of TARGETS.filter((t) => !only || only.includes(t.name))) {
    console.error(`==> ${target.name}`);
    report.targets.push(await benchTarget(fastlsp, target));
  }
  // What starting a process costs on this machine. Every row that is not MCP includes it.
  sample(WARMUP, () => fastlsp.call(ROOT, "--version"));
  report.process_start = summarize(sample(RUNS, () => fastlsp.call(ROOT, "--version")));
  sample(WARMUP, () => fastlsp.call(ROOT, "daemon", "--status"));
  report.status = summarize(sample(RUNS, () => fastlsp.call(ROOT, "daemon", "--status")));
} finally {
  fastlsp.stop();
  fs.rmSync(work, { recursive: true, force: true });
}

const cell = (s) => (s?.median_ms === undefined ? `skipped: ${s?.skipped}` : `${fmt(s.median_ms)} / ${fmt(s.p95_ms)}`);
const { fastlsp: f, hardware: h } = report;
console.log(`${f.version}, ${f.binary_bytes} bytes, commit ${f.commit}${f.dirty ? " with uncommitted changes" : ""}`);
console.log(`${h.cpu}, ${h.logical_cpus} logical CPUs, ${h.ram_gib} GiB RAM, ${h.os}`);
console.log(`median / p95 of ${RUNS} runs after ${WARMUP} warmup runs, one process per run unless marked MCP`);
for (const t of report.targets) {
  console.log(`\n${t.name}${t.skipped ? ` skipped: ${t.skipped}` : ` (${t.language}) at ${t.commit.slice(0, 7)}, server ${t.memory.server}, checker ${t.checker_version}`}`);
  if (t.skipped) continue;
  console.log(`  first check, cold      ${fmt(t.cold.ms)}`);
  for (const [name, s] of Object.entries(t.warm)) console.log(`  ${`fastlsp ${name}`.padEnd(22)} ${cell(s)}`);
  for (const [name, s] of Object.entries(t.mcp)) console.log(`  ${`MCP ${name}`.padEnd(22)} ${cell(s)}`);
  console.log(`  check after an edit    ${cell(t.edit)}`);
  const b = t.baseline;
  console.log(`  ${b.command}${b.after_edit ? ", after an edit" : ""}: ${fmt(b.median_ms)} / max ${fmt(b.max_ms)} (${b.runs} runs, exit code ${b.exit_code})`);
  const o = t.output;
  console.log(`  characters             outline ${o.outline_chars} of ${o.outline_file_chars}, impact ${o.impact_chars}, summary ${o.summary_chars}, git grep ${o.grep_chars}`);
}
console.log(`\nfastlsp --version        ${cell(report.process_start)} (process start only)`);
console.log(`fastlsp daemon --status  ${cell(report.status)}`);
if (opt.json) {
  fs.mkdirSync(path.dirname(path.resolve(opt.json)), { recursive: true });
  fs.writeFileSync(opt.json, `${JSON.stringify(report, null, 2)}\n`);
}
