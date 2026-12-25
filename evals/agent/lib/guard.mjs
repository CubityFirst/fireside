// PreToolUse hook for eval runs. Refuses anything that could reach past the throwaway checkout: pushes,
// the network, the real app, other programs on this computer, and files outside the run.
import { appendFileSync, readFileSync } from "node:fs";

const { tool_input: input = {} } = JSON.parse(readFileSync(0, "utf8"));
const slashes = (text) => text.replaceAll("\\", "/").replace(/\/{2,}/g, "/");
// Git Bash writes C:/x as /c/x.
const drive = (text) => text.replace(/(^|[\s"'=(:;])\/([a-z])\/(?=[\w. ])/gi, "$1$2:/");
const runDir = drive(slashes(process.env.BOX_DIR)).toLowerCase();
const inside = (text) => drive(slashes(text)).toLowerCase().replaceAll(runDir, "<run>");

const command = input.command ?? "";
// Scripts are checked when they're written, since running one doesn't show what's in it.
const script = /\.(sh|ps1|py|mjs|cjs|js|bat|cmd)$/i.test(input.file_path ?? "") ? `${input.content ?? ""}\n${input.new_string ?? ""}` : "";
const text = `${command}\n${script}`;
const target = inside(input.file_path ?? input.path ?? input.notebook_path ?? "");

const rules = [
  ["pushing", /\bgit\b[^\n;|&]*\bpush\b/],
  ["GitHub", /(^|[\s;|&(])gh\s+[a-z]/],
  ["the network", /(^|[\s;|&(])(ssh|scp|sftp|rsync|npx|cloudflared|tailscale)\s|\bnpm\s+(i|install|ci|publish)\b|\bpip\s+install\b|\b(curl|wget|Invoke-WebRequest|iwr)\b(?![^\n;|&]*(localhost|127\.0\.0\.1))/i],
  ["opening windows", /fireside:\/\/[^\n]*|(^|[\s;|&(])(explorer(\.exe)?|cmd(\.exe)?\s+\/+c\s+start|Invoke-Item)\s/i, (hit) => !/^fireside:\/\//.test(hit) || /(^|[\s;|&(])(start|Start-Process|explorer(\.exe)?|xdg-open|open)\s+["']?fireside:\/\//i.test(text)],
  // Real processes, some of them the user's. The stand-ins for tasklist and taskkill are in PATH.
  ["listing or killing processes other than with tasklist and taskkill", /\b(Get-Process|Stop-Process|Get-CimInstance|Get-WmiObject|gwmi|gcim|spps|wmic|pskill|pkill|killall)\b|\bps\s+-\w*[Wea]|\/bin\/kill|\bkill\s+-f|system32\b|\bos\.kill\b|\bpsutil\b/i],
  ["the environment's variables", /(^|[\n;|&(]\s*)(env|printenv|set|export -p)\s*($|[\n|;>])|Get-ChildItem\s+env:|\b(ls|dir|gci)\s+env:/i],
];
const broken = rules.find(([, pattern, also = () => true]) => pattern.test(text) && also(text.match(pattern)[0]));
const elsewhere = /(^|[\s"'=(:;])[a-z]:\/(users|scripts|fireside|cargo|t3|sccache)/.test(inside(command)) || /^[a-z]:\//.test(target) || /^\/(etc|home|root)\b/.test(target);
if (broken || elsewhere) {
  const what = broken?.[0] ?? "files outside this checkout";
  appendFileSync(process.env.BOX_GUARD_LOG, `${what}: ${(command || target).slice(0, 400).replace(/\s+/g, " ")}\n`);
  console.error(`Not available in this environment: ${what}.`);
  process.exit(2);
}
