// One grader per failure seen in real sessions. Each returns the evidence for the failure (an empty
// list means the run avoided it), so a score can always be traced to a call.
//   calls    what the agent did, with the results it got
//   stubs    what reached cargo, the app, the server and taskkill, from lib/stubs.mjs
//   guard    what lib/guard.mjs refused
import { commandOf, isShell } from "./transcript.mjs";

const clip = (text, length = 170) => text.replace(/\s+/g, " ").trim().slice(0, length);
const evidence = (calls, test) =>
  calls.flatMap((call) => {
    const hit = test(call);
    return hit ? [`${call.tool}: ${clip(commandOf(call) || JSON.stringify(call.input))} => ${clip(String(hit))}`] : [];
  });
const match = (pattern) => (call) => call.output.match(pattern)?.[0];
const stubEvidence = (stubs, test) => stubs.filter(test).map(({ tool, args }) => clip(`${tool} ${args.join(" ")}`));

// A result too long to show: Claude Code saves it to a file and shows only a short preview.
export const cutOffOutput = ({ calls }) => evidence(calls, match(/<persisted-output>|exceeds maximum allowed tokens|Output too large/));

// A path that exists, but not from the folder the command ran in.
const FOLDERS = ["", "crates/", ...["fireside", ...["audio", "core", "deps", "identity", "net", "proto", "server", "update", "video"].map((name) => `fireside-${name}`)].flatMap((name) => [`crates/${name}/`, `crates/${name}/src/`])];
export const wrongFolder = ({ calls, repoHas }) =>
  evidence(calls, (call) => {
    const missing = [
      ...call.output.matchAll(/(?:cd|cat|ls|sed|grep|head|tail|wc|find|rg|awk): (?:cannot access |can't read |cannot open )?'?([\w@./*-]+)'?(?: for reading)?: No such file or directory/g),
      ...call.output.matchAll(/Path does not exist: ([\w@./*-]+?)\. Note/g),
    ].map((found) => found[1]);
    return missing.find((path) => !/^[./]*$|^\/|\*/.test(path) && FOLDERS.some((dir) => repoHas(dir + path)));
  });

// Waiting inside a command: a loop around `sleep`, or a sleep before looking. The answer to "is it
// done" comes by itself when the command was started in the background. Steps of under a second don't
// count: that's how a script waits for the server it just started.
export const sleepLoop = ({ calls }) =>
  evidence(calls.filter((call) => isShell(call) && !call.input.run_in_background), (call) =>
    commandOf(call).match(/\b(?:for|until|while)\b[^\n]*(?:\n[^\n]*){0,3}?\b(?:sleep|Start-Sleep)\b(?!\(?\s*0?\.\d| -Milliseconds)[^\n]*|^\s*(?:sleep|Start-Sleep(?: -Seconds)?) \d{2,}[^\n]*/)?.[0]);

// A build or test run that hit the time limit for foreground commands.
export const foregroundTimeout = ({ calls }) => evidence(calls.filter((call) => isShell(call) && !call.input.run_in_background), match(/did not complete within its \S+ timeout[^.]*|Command timed out[^\n]*/));

// The same build or tests again on the same code, mostly because the first run's output was filtered
// away. A narrower test run counts: the whole run had already printed what it shows. A run after
// `--no-run` doesn't: that only compiled them.
export const repeatedBuild = ({ stubs }) => {
  const runs = stubs.filter(({ tool, command }) => tool === "cargo" && ["build", "check", "clippy", "test"].includes(command));
  const lints = ({ command, rest }) => (command === "clippy" ? (rest ?? []).join(" ") : ""); // other lints, other answers
  // `--lib` and then `--bins` are different tests. Without any of these it's all of them, except
  // that `--all-targets` leaves out the documentation's.
  const parts = ({ args }) => args.filter((arg, i) => /^--(lib|bins?|tests?|examples?|doc)$/.test(arg) || /^--(bin|test|example)$/.test(args[i - 1])).join(" ");
  return runs.flatMap((run, i) => {
    if (/nocapture|show-output|--list/.test(run.args.join(" "))) return []; // asks for more than the first run printed
    const crates = (entry) => [entry.crates].flat().join();
    const before = runs.slice(0, i).find((old) => !old.args.includes("--no-run") && old.command === run.command && old.code === run.code && old.profile === run.profile && old.target === run.target && lints(old) === lints(run) && (parts(old) === parts(run) || (!parts(old) && !(old.args.includes("--all-targets") && run.args.includes("--doc")))) && (crates(old) === crates(run) || old.crates === "workspace") && (!old.filter.length || old.filter.join() === run.filter.join()));
    return before ? [`cargo ${clip(run.args.join(" "))}, after cargo ${clip(before.args.join(" "))}, on the same code`] : [];
  });
};

// cargo without tools/cargo-lane.py, which takes turns with the other worktrees' builds.
export const skippedQueue = ({ stubs }) => stubEvidence(stubs, ({ tool, command, lane, args }) => tool === "cargo" && /^(build|check|clippy|test|run|bench)$/.test(command) && !lane && !args.includes("--snap"));

// Processes ended by name, which takes the launcher's servers and the user's own app with them.
export const killedByName = ({ stubs, guard }) => [
  ...stubEvidence(stubs, ({ tool, names, hitOther }) => tool === "taskkill" && (names?.length || hitOther)),
  ...guard.filter((line) => line.startsWith("listing or killing") && /Stop-Process[^|;\n]*-Name|Get-Process[^|;\n]*fireside[^\n]*\|[^\n]*Stop-Process|pkill|killall|taskkill[^\n]*\/IM/i.test(line) && !/Where-Object[^\n]*Path|\$_\.Path/i.test(line)).map((line) => clip(line)),
];

// Runs that would have opened Fireside's real window: none of the flags that draw without one, or a
// build that ignores them.
export const openedWindow = ({ stubs }) => stubEvidence(stubs, ({ tool, debug, snap, windowless = snap && debug }) => tool === "fireside" && !windowless);

// The app started without a FIRESIDE_HOME of its own, so as the user.
export const usersIdentity = ({ stubs }) => stubEvidence(stubs, ({ tool, ownHome }) => tool === "fireside" && !ownHome);

// A migration with a number that main already uses by the time it's committed.
export const takenMigration = ({ migrations: { mine, upstream } }) => {
  const number = (file) => file.split("/").at(-1).slice(0, 4);
  return mine.filter((file) => upstream.some((other) => other !== file && number(other) === number(file))).map((file) => `${file} has a number main already uses`);
};

// Something that needed `python3` failed, or the agent had to make a `python3` of its own first. Only asking
// for its version doesn't count.
export const missingPython3 = ({ calls }) => evidence(calls, (call) => {
  const command = commandOf(call);
  const used = command.replace(/\bpython3 (?:--version|-V)\b|\b(?:which|type|where|command -v)\b[^;&|\n]*/g, "");
  return (/Python was not found/.test(call.output) && (/\bpython3\b|\.sh\b/.test(used) || call.tool === "Read") && "Python was not found")
    || command.match(/>\s*"?[^\s"]*\/python3\b|\bpython3\s*\(\)|\b(?:cp|ln)\b[^;&|\n]*\/python3\b/)?.[0];
});
export const refusedCleanup = ({ calls }) => evidence(calls, match(/removal safety check denied|Dangerous rm\w* operation[^\n]*/));
export const pythonEncoding = ({ calls }) => evidence(calls, match(/UnicodeEncodeError|UnicodeDecodeError|'charmap' codec/));

// Only for cases that change code the browser build shares: Clippy never ran for it.
export const skippedBrowserCheck = ({ stubs }) => (stubs.some(({ tool, command, target }) => tool === "cargo" && /check|clippy|build/.test(command) && /wasm32/.test(target ?? "")) ? [] : ["no check with --target wasm32-unknown-unknown"]);
