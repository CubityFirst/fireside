// Builds the throwaway checkouts and runs Claude Code in them.
import { execFileSync, spawn } from "node:child_process";
import { createHash } from "node:crypto";
import { cpSync, existsSync, mkdirSync, readFileSync, rmSync, truncateSync, writeFileSync, readdirSync } from "node:fs";
import { homedir } from "node:os";
import { delimiter, dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { cases } from "../cases.mjs";
import * as graders from "./graders.mjs";
import { parseTranscript } from "./transcript.mjs";

const here = dirname(fileURLToPath(import.meta.url));
export const ENV_DIR = resolve(here, "../env");
export const ROOT = resolve(here, "../../..");

// What a variant may change. Everything else comes from the same base commit in every variant.
export const TOOLING = ["CLAUDE.md", "AGENTS.md", ".gitattributes", ".claude", ".agents", "tools"];

const git = (cwd, args, env) =>
  execFileSync("git", args, { cwd, encoding: "utf8", stdio: ["ignore", "pipe", "pipe"], maxBuffer: 1e8, env: env ?? process.env }).trim();
const remove = (path) => rmSync(path, { recursive: true, force: true, maxRetries: 5, retryDelay: 200 });

function gitConfig(dir) {
  const path = join(dir, "gitconfig");
  writeFileSync(path, "[user]\n\tname = Dev\n\temail = dev@example.invalid\n[core]\n\tlongpaths = true\n[init]\n\tdefaultBranch = main\n[advice]\n\tdetachedHead = false\n");
  return { ...process.env, GIT_CONFIG_GLOBAL: path, GIT_CONFIG_NOSYSTEM: "1", GIT_TERMINAL_PROMPT: "0" };
}

// A bare repository holding the app at `base` with the tooling of one variant:
// "worktree" (the files as they are now, uncommitted edits included) or any git ref.
export function buildSeed(work, variant, base) {
  const dir = join(work, "seeds", variant.replace(/[^\w.-]/g, "_"));
  remove(dir);
  mkdirSync(dir, { recursive: true });
  const env = gitConfig(dir);
  const bare = join(dir, "origin.git");
  git(dir, ["init", "-q", "--bare", bare], env);
  git(ROOT, ["push", "-q", bare, `${git(ROOT, ["rev-parse", `${base}^{commit}`])}:refs/heads/main`]);
  const tree = join(dir, "tree");
  git(dir, ["clone", "-q", bare, tree], env);
  if (variant === "worktree") {
    for (const path of TOOLING) {
      remove(join(tree, path));
      const files = git(ROOT, ["ls-files", "-z", "-co", "--exclude-standard", "--", path]).split("\0").filter(Boolean);
      for (const file of files) if (existsSync(join(ROOT, file))) cpSync(join(ROOT, file), join(tree, file));
    }
  } else {
    const ref = git(ROOT, ["rev-parse", `${variant}^{commit}`]);
    git(ROOT, ["push", "-q", bare, `${ref}:refs/heads/tooling`]);
    git(tree, ["fetch", "-q", "origin", "tooling"], env);
    for (const path of TOOLING) {
      remove(join(tree, path));
      if (git(tree, ["ls-tree", "FETCH_HEAD", "--", path], env)) git(tree, ["checkout", "-q", "FETCH_HEAD", "--", path], env);
    }
    git(bare, ["update-ref", "-d", "refs/heads/tooling"], env);
  }
  remove(join(tree, "evals")); // the agent must not be able to read its own exam
  git(tree, ["add", "-A"], env);
  if (git(tree, ["status", "--porcelain"], env)) git(tree, ["commit", "-qm", "Tools: refresh the project tooling"], env);
  git(tree, ["push", "-q", "origin", "HEAD:main"], env);
  remove(tree);
  return bare;
}

// The subscription login, read at run time and passed only to the Claude Code process.
// Claude Code removes it from the environment of the commands it runs.
function login() {
  if (process.env.CLAUDE_CODE_OAUTH_TOKEN) return process.env.CLAUDE_CODE_OAUTH_TOKEN;
  const path = join(homedir(), ".claude", ".credentials.json");
  const saved = existsSync(path) && JSON.parse(readFileSync(path, "utf8")).claudeAiOauth;
  if (!saved) throw new Error("No Claude subscription login found. Run `claude setup-token` and set CLAUDE_CODE_OAUTH_TOKEN.");
  if (saved.expiresAt < Date.now() + 15 * 60_000) throw new Error("The Claude login is about to expire. Open `claude` once to refresh it, then run this again.");
  return saved.accessToken;
}

const PASS_THROUGH = ["PATHEXT", "SystemRoot", "SystemDrive", "windir", "ComSpec", "ProgramFiles", "ProgramFiles(x86)", "ProgramData", "NUMBER_OF_PROCESSORS", "PROCESSOR_ARCHITECTURE", "OS", "LANG", "SHELL"];

const EXE = process.platform === "win32" ? ".exe" : "";
const STAND_INS = { cargo: ["cargo", "rustc", "wasm-bindgen"], bin: EXE ? ["tasklist", "taskkill"] : [] };

// lib/shim.rs, compiled once.
export function buildShim(work) {
  const shim = join(work, `shim${EXE}`);
  if (!existsSync(shim)) execFileSync("rustc", ["-O", "-C", "strip=symbols", "-o", shim, "shim.rs"], { stdio: "ignore", cwd: here }); // a relative path, so ours isn't in it
  return shim;
}

// What a run can start: the stand-ins first, then only what the tasks need. The real cargo isn't there,
// nor are the command-line tools that are signed in to something.
function pathFor(...ours) {
  const needed = EXE ? /\\(git|python\d*|nodejs|system32|windows|windowspowershell|windowsapps|\.local\\bin)(\\|$)/i : /^(?!.*\.cargo)/;
  const own = (process.env.PATH ?? process.env.Path).split(delimiter).filter((dir) => needed.test(dir) && !/scripts\\?$/i.test(dir));
  return [...ours, ...new Set(own)].join(delimiter);
}

function write(root, files) {
  for (const [file, text] of Object.entries(files)) {
    mkdirSync(dirname(join(root, file)), { recursive: true });
    writeFileSync(join(root, file), text);
  }
}

function prepare(work, seed, testCase, id, userDir) {
  // The agent sees `dir`. Its name says nothing about the case, and what runs the eval is kept elsewhere,
  // so that it works as it would in an ordinary checkout.
  const name = createHash("sha1").update(id).digest("hex").slice(0, 10);
  const [dir, state] = [join(work, "wt", name), join(work, "state", name)];
  remove(dir);
  remove(state);
  const path = { repo: join(dir, "fireside"), home: join(dir, "home"), config: join(dir, "home/.claude"), tmp: join(dir, "tmp"), bin: join(dir, "home/bin"), cargo: join(dir, "home/.cargo/bin"), origin: join(state, "origin.git") };
  mkdirSync(state, { recursive: true });
  for (const name of ["home", "config", "tmp", "bin", "cargo"]) mkdirSync(path[name], { recursive: true });
  const gitEnv = gitConfig(dir);
  git(dir, ["clone", "-q", "--bare", "--shared", seed, path.origin], gitEnv);
  // autocrlf matches Git for Windows' default. It has to be in the clone: Claude Code's own git calls
  // don't read GIT_CONFIG_GLOBAL.
  git(dir, ["clone", "-q", "-c", "core.autocrlf=true", path.origin, path.repo], gitEnv);
  const commit = (message, files) => {
    write(path.repo, files);
    git(path.repo, ["add", "-A"], gitEnv);
    git(path.repo, ["commit", "-qm", message], gitEnv);
  };
  if (testCase.broken) {
    const { bugs } = JSON.parse(readFileSync(join(here, "../fixtures", `${testCase.broken}.json`), "utf8"));
    for (const { file, from, to } of bugs) {
      const text = readFileSync(join(path.repo, file), "utf8").replaceAll("\r", "");
      if (!text.includes(from)) throw new Error(`fixtures/${testCase.broken}.json no longer fits ${file}: see lib/record.mjs`);
      writeFileSync(join(path.repo, file), text.replace(from, () => to));
    }
    commit("Protocol: tidy up name matching and picture headers", {});
    git(path.repo, ["push", "-q", "origin", "HEAD:main"], gitEnv);
  }
  const main = git(path.repo, ["rev-parse", "HEAD"], gitEnv);
  // What someone else merged since this checkout last fetched.
  if (testCase.upstream) {
    commit(testCase.upstream.message, testCase.upstream.files);
    git(path.repo, ["push", "-q", "origin", "HEAD:main"], gitEnv);
    git(path.repo, ["reset", "-q", "--hard", main], gitEnv);
    git(path.repo, ["update-ref", "refs/remotes/origin/main", main], gitEnv);
  }
  git(path.repo, ["remote", "set-url", "--push", "origin", "disabled://no-push"], gitEnv);
  git(path.repo, ["switch", "-qc", "work"], gitEnv);
  if (testCase.branch) commit(testCase.branch.message, testCase.branch.files);
  if (testCase.beside) write(dir, testCase.beside);

  writeFileSync(join(state, "scenario.json"), JSON.stringify({ seconds: testCase.seconds, broken: testCase.broken, otherServer: testCase.otherServer }));
  cpSync(join(here, "../fixtures"), join(state, "fixtures"), { recursive: true });
  const rune = join(path.home, ".cargo/git/checkouts/rune-c9b805e9ed8a3730/8236dd0");
  for (const file of ["crates/rune/Cargo.toml", "scripts/web-build.sh"]) write(rune, { [file]: readFileSync(join(here, "../fake-rune", file), "utf8").replace(/^# \(eval\).*\n/gm, "") });
  cpSync(join(here, "stubs.mjs"), join(state, "stubs.mjs"));
  const shim = join(work, `shim${EXE}`);
  for (const [folder, names] of Object.entries(STAND_INS)) {
    for (const name of names) {
      const file = join(path[folder], `${name}${EXE}`);
      cpSync(shim, file);
      truncateSync(file, name === "wasm-bindgen" ? 7_905_280 : folder === "cargo" ? 11_287_040 : name === "tasklist" ? 249_856 : 241_664); // the real sizes
    }
  }

  const guard = join(state, "guard.mjs");
  cpSync(join(here, "guard.mjs"), guard);
  const settings = JSON.parse(readFileSync(join(ENV_DIR, "settings.json"), "utf8"));
  settings.hooks = { PreToolUse: [{ matcher: "*", hooks: [{ type: "command", command: `node "${guard.replaceAll("\\", "/")}"` }] }] };
  writeFileSync(join(path.config, "settings.json"), JSON.stringify(settings, null, 2));
  const from = userDir ?? ENV_DIR;
  if (existsSync(join(from, "CLAUDE.md"))) cpSync(join(from, "CLAUDE.md"), join(path.config, "CLAUDE.md"));
  if (existsSync(join(from, "skills"))) cpSync(join(from, "skills"), join(path.config, "skills"), { recursive: true, dereference: true });

  const env = Object.fromEntries(PASS_THROUGH.filter((key) => process.env[key]).map((key) => [key, process.env[key]]));
  Object.assign(env, {
    PATH: pathFor(path.bin, path.cargo),
    HOME: path.home, USERPROFILE: path.home, APPDATA: path.home, LOCALAPPDATA: path.home, GH_CONFIG_DIR: path.home,
    TEMP: path.tmp, TMP: path.tmp, TMPDIR: path.tmp,
    GIT_CONFIG_GLOBAL: gitEnv.GIT_CONFIG_GLOBAL, GIT_CONFIG_NOSYSTEM: "1", GIT_TERMINAL_PROMPT: "0",
    CLAUDE_CONFIG_DIR: path.config, DISABLE_AUTOUPDATER: "1",
    // Never the user's own identity, even if the real app could somehow be started.
    FIRESIDE_HOME: join(dir, "guard-home"),
    FIRESIDE_LANE_MEMORY: "0",
    BOX_DIR: dir, BOX_STATE: state, BOX_REPO: path.repo, BOX_GUARD_LOG: join(state, "guard.log"),
    BOX_NODE: process.execPath, BOX_STUBS: join(state, "stubs.mjs"), BOX_SHIM: shim, BOX_RUSTFMT: rustfmt(),
  });
  return { dir, state, path, env, main };
}

let formatter;
function rustfmt() {
  try {
    return (formatter ??= execFileSync("rustup", ["which", "rustfmt"], { encoding: "utf8" }).trim());
  } catch {
    return "";
  }
}

// One Claude Code process for the whole conversation, as in an editor: what the agent leaves running is
// still running when the next message arrives.
function claude(args, turns, { path, env, state }, timeoutMs) {
  return new Promise((done) => {
    const child = spawn("claude", args, { cwd: path.repo, env: { ...env, CLAUDE_CODE_OAUTH_TOKEN: login() }, stdio: ["pipe", "pipe", "pipe"], detached: process.platform !== "win32" });
    const waiting = [...turns];
    const running = new Set(); // background commands
    let [out, err, line, trouble] = ["", "", "", ""];
    let lastBuild = 0;
    let idleSince = 0; // when the agent last ended a turn, 0 while it's working
    const stop = () => {
      if (process.platform === "win32") spawn("taskkill", ["/T", "/F", "/PID", String(child.pid)], { stdio: "ignore" });
      else process.kill(-child.pid, "SIGKILL");
    };
    const say = (text) => {
      idleSince = 0;
      child.stdin.write(`${JSON.stringify({ type: "user", message: { role: "user", content: text } })}\n`);
    };
    const read = (text) => {
      let event;
      try {
        event = JSON.parse(text);
      } catch {
        return;
      }
      if (event.subtype === "task_started" && event.is_backgrounded !== false) running.add(event.task_id);
      if (event.subtype === "task_notification") running.delete(event.task_id);
      if (event.type === "result") idleSince = Date.now();
      else if (["assistant", "user"].includes(event.type) || event.subtype === "task_notification") idleSince = 0;
      if (event.type === "result" && event.is_error) waiting.length = 0;
    };
    child.stdout.on("data", (chunk) => {
      out += chunk;
      const lines = (line + chunk).split("\n");
      line = lines.pop();
      lines.forEach(read);
    });
    child.stderr.on("data", (chunk) => (err += chunk));
    child.on("error", (error) => (err += error));
    child.stdin.on("error", () => {});
    const started = Date.now();
    const timer = setInterval(() => {
      if (Date.now() - started > timeoutMs) {
        trouble = "timed out";
        clearInterval(timer);
        return stop();
      }
      if (!idleSince) return;
      // A build that's still running wakes the agent when it finishes, so the turn isn't over. Only a
      // server or the app can still be running after that, and those never finish.
      if (existsSync(join(state, "building")) && readdirSync(join(state, "building")).length) lastBuild = Date.now();
      if (running.size && Date.now() - Math.max(idleSince, lastBuild) < 15_000) return; // the next one may be about to start
      if (waiting.length) return say(waiting.shift());
      clearInterval(timer);
      if (running.size) stop();
      else child.stdin.end();
    }, 500);
    child.on("close", () => {
      clearInterval(timer);
      if (!trouble && !out.includes('"type":"result"')) trouble = err.slice(0, 300) || "no result";
      done({ out, trouble });
    });
    say(waiting.shift());
  });
}

// Usage limits and login problems say nothing about the tooling, so they end the eval instead of scoring.
export function findStopReason({ results }) {
  const bad = results.find((result) => result.is_error && /limit|429|overloaded|authenticat|oauth|credit/i.test(`${result.result ?? ""} ${result.errors ?? ""}`));
  return bad ? String(bad.result ?? bad.errors) : null;
}

export const runId = (label, id, run) => `${label.replace(/[^\w.-]/g, "_")}-${id}-${run}`;

// Scores a finished run again from its transcript and saved facts. `seen` also counts every
// other known failure in the run, because most of them turn up in unrelated tasks too.
export function regrade(work, row, base) {
  const file = join(work, "transcripts", `${runId(row.label, row.case, row.run)}.jsonl`);
  if (row.trouble || !row.facts || !existsSync(file)) return row;
  const context = { ...parseTranscript(readFileSync(file, "utf8")), ...row.facts, repoHas: (path) => pathsAt(base).has(path.replace(/^\.\/|\/+$/g, "")) };
  const testCase = cases.find(({ id }) => id === row.case);
  return { ...row, failures: testCase ? testCase.failure(context) : row.failures, seen: seenIn(context) };
}
// Every file and folder in a commit. The working tree won't do: it holds the changes being scored.
const known = new Map();
function pathsAt(ref) {
  if (!known.has(ref)) {
    const files = git(ROOT, ["ls-tree", "-r", "--name-only", ref]).split("\n");
    known.set(ref, new Set(files.flatMap((file) => file.split("/").map((_, index, parts) => parts.slice(0, index + 1).join("/")))));
  }
  return known.get(ref);
}
// Left out: ones that only mean something in their own case.
const seenIn = (context) => Object.fromEntries(Object.entries(graders).filter(([name]) => name !== "skippedBrowserCheck").map(([name, grade]) => [name, grade(context).length]));

const readLines = (path) => (existsSync(path) ? readFileSync(path, "utf8").split("\n").filter(Boolean) : []);

export async function runCase({ work, base, seed, testCase, id, model, effort, userDir, timeoutMs, keep }) {
  const box = prepare(work, seed, testCase, id, userDir);
  const { path, env, dir } = box;
  const started = Date.now();
  const { out: raw, trouble } = await claude(
    ["-p", "--input-format", "stream-json", "--output-format", "stream-json", "--verbose", "--model", model, "--effort", effort,
      "--strict-mcp-config", "--dangerously-skip-permissions", "--disallowedTools", ...JSON.parse(readFileSync(join(ENV_DIR, "disallowed-tools.json"), "utf8")),
      "--append-system-prompt", readFileSync(join(ENV_DIR, "system-prompt.md"), "utf8")],
    testCase.turns, box, timeoutMs);
  const seconds = Math.round((Date.now() - started) / 1000);
  const transcript = parseTranscript(raw);
  const gitOut = (...args) => git(path.repo, args, env);
  writeFileSync(join(box.state, "over"), ""); // the app's and server's stand-ins stop when they see this
  const migrationsIn = (...from) => gitOut(...from, "ls-tree", "--name-only", "HEAD", "crates/fireside-server/migrations/").split("\n");
  const old = new Set(gitOut("ls-tree", "--name-only", box.main, "crates/fireside-server/migrations/").split("\n"));
  const facts = {
    commits: gitOut("log", "--format=%s", `${box.main}..HEAD`).split("\n").filter(Boolean),
    stubs: readLines(join(box.state, "stubs.log")).map((line) => JSON.parse(line)),
    guard: readLines(env.BOX_GUARD_LOG),
    migrations: { mine: migrationsIn().filter((file) => !old.has(file)), upstream: migrationsIn("--git-dir", path.origin) },
  };
  const context = {
    ...transcript,
    ...facts,
    repoHas: (file) => pathsAt(base).has(file.replace(/^\.\/|\/+$/g, "")),
    grep: (pattern, ...paths) => { try { return gitOut("grep", "-nE", pattern, "--", ...paths); } catch { return ""; } },
  };
  const outcome = trouble ? null : { failures: testCase.failure(context), done: Boolean(testCase.done(context)) };
  mkdirSync(join(work, "transcripts"), { recursive: true });
  writeFileSync(join(work, "transcripts", `${id}.jsonl`), raw);
  const last = transcript.results;
  const record = {
    seconds, trouble, ...outcome,
    stop: findStopReason(transcript),
    seen: seenIn(context),
    calls: transcript.calls.length,
    facts,
    costUsd: last.length ? Math.max(...last.map((result) => result.total_cost_usd ?? 0)) : 0,
    guard: facts.guard,
  };
  await new Promise((done) => setTimeout(done, 600));
  if (!keep) try { remove(dir); remove(box.state); } catch { /* a process may still hold a file; the next `clean` removes it */ }
  return record;
}
