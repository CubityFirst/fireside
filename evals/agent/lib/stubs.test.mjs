import assert from "node:assert/strict";
import { execFileSync, spawnSync } from "node:child_process";
import { cpSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { after, test } from "node:test";
import { fileURLToPath } from "node:url";

const here = fileURLToPath(new URL(".", import.meta.url));
const dir = mkdtempSync(join(tmpdir(), "eval-stubs-"));
after(() => rmSync(dir, { recursive: true, force: true }));
const [repo, state] = [join(dir, "repo"), join(dir, "state")];
const { bugs } = JSON.parse(readFileSync(join(here, "../fixtures/tests.json"), "utf8"));
const source = join(repo, "crates/fireside-proto/src");
mkdirSync(source, { recursive: true });
mkdirSync(state);
cpSync(join(here, "../fixtures"), join(state, "fixtures"), { recursive: true });
writeFileSync(join(repo, "Cargo.lock"), "");
writeFileSync(join(source, "lib.rs"), "");
const TESTS = "#[test]\nfn at_mentions_work_anywhere_on_a_word_boundary() {}\n#[cfg(unix)]\n#[test]\nfn only_on_unix() {}\n#[cfg(windows)]\n#[test]\nfn only_on_windows() {}\n";
const mention = (text) => writeFileSync(join(source, "mention.rs"), `${text}\n${TESTS}`);
mention(bugs[0].to);
execFileSync("git", ["init", "-q"], { cwd: repo });

function cargo(args, scenario = {}) {
  writeFileSync(join(state, "scenario.json"), JSON.stringify({ seconds: 0, ...scenario }));
  const env = { ...process.env, BOX_STATE: state, BOX_REPO: repo, BOX_SHIM: join(here, "stubs.mjs"), CARGO_TARGET_DIR: join(dir, "target") };
  return spawnSync(process.execPath, [join(here, "stubs.mjs"), join(dir, "cargo.exe"), ...args], { cwd: repo, env, encoding: "utf8" });
}
const lastCall = () => JSON.parse(readFileSync(join(state, "stubs.log"), "utf8").trim().split("\n").at(-1));

test("a planted bug fails its tests until the code is fixed", () => {
  const broken = cargo(["test", "-p", "fireside-proto"], { broken: "tests" });
  assert.equal(broken.status, 101);
  assert.match(broken.stdout, /at_mentions_work_anywhere_on_a_word_boundary \.\.\. FAILED[\s\S]*panicked[\s\S]*0 passed|FAILED\. 1 passed; 1 failed/);
  mention(bugs[0].from);
  assert.equal(cargo(["test", "-p", "fireside-proto"], { broken: "tests" }).status, 0);
});

test("only this system's tests are listed", () => {
  const { stdout } = cargo(["test", "-p", "fireside-proto"]);
  assert.equal(stdout.includes("only_on_unix"), process.platform !== "win32");
  assert.equal(stdout.includes("only_on_windows"), process.platform === "win32");
});

test("calls are logged with what the graders need", () => {
  cargo(["clippy", "-p", "fireside-proto", "--target", "wasm32-unknown-unknown", "--", "-D", "warnings"]);
  const { command, crates, target, code } = lastCall();
  assert.deepEqual([command, crates, target, code.length], ["clippy", ["fireside-proto"], "wasm32-unknown-unknown", 40]);
});

test("an unknown crate is an error", () => assert.equal(cargo(["build", "-p", "nope"]).status, 101));
