// Writes fixtures/<name>.json: bugs to plant in the code, and what cargo really says about them.
// stubs.mjs replays that, leaving out what a run has already fixed. Needed again only when
// BASE (in run.mjs) moves to a commit where a bug's `from` text has changed.
//   node evals/agent/lib/record.mjs tests|lint <a scratch checkout of BASE>     # one real, small build
import { spawnSync } from "node:child_process";
import { readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

const [name, checkout] = process.argv.slice(2);
const path = fileURLToPath(new URL(`../fixtures/${name}.json`, import.meta.url));
const { command, bugs } = JSON.parse(readFileSync(path, "utf8"));
const outputWith = (planted) => {
  spawnSync("git", ["checkout", "-q", "."], { cwd: checkout });
  for (const { file, from, to } of planted) {
    const text = readFileSync(join(checkout, file), "utf8");
    if (text.split(from).length !== 2) throw new Error(`"${from.slice(0, 60)}" isn't in ${file} exactly once`);
    writeFileSync(join(checkout, file), text.replace(from, () => to));
  }
  const { stdout, stderr } = spawnSync("python", ["tools/cargo-lane.py", ...command], { cwd: checkout, encoding: "utf8", maxBuffer: 1e8 });
  return { stdout: stdout.replaceAll("\r", ""), stderr: stderr.replaceAll("\r", "") };
};
const items = ({ stdout, stderr }) =>
  name === "tests"
    ? [...stdout.matchAll(/^---- (\S+) stdout ----\n[\s\S]*?(?=\n---- |\n\nfailures:\n)/gm)].map(([text, test]) => ({ key: test, text }))
    : [...stderr.matchAll(/^(?:error|warning): [^\n]*\n +--> [\s\S]*?(?=\n\n)/gm)].map(([text]) => ({ key: `${text.match(/--> (\S+?):\d/)[1]} ${text.split("\n")[0]}`, text }));

const all = items(outputWith(bugs));
bugs.forEach((bug) => (bug.causes = items(outputWith([bug])).map(({ key }) => key)));
const found = [...new Map(all.map((item) => [item.key, item])).values()].map((item) => ({ ...item, bugs: bugs.flatMap((bug, index) => (bug.causes.includes(item.key) ? [index] : [])) }));
for (const bug of bugs) delete bug.causes;
writeFileSync(path, `${JSON.stringify({ command, bugs, found }, null, 1)}\n`);
console.log(found.map(({ key, bugs: from }) => `${key}: ${from}`).join("\n"));
