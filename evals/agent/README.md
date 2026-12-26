# Agent tooling eval

Replays mistakes that coding agents kept making in this repository, and scores whether they still
happen. Use it before and after changing `CLAUDE.md`, `.claude/` or `tools/`.

Every run starts the real Claude Code (`claude -p`) on a made-up task in a throwaway clone. Nothing is
compiled and no window can open: `cargo`, the app and the server are stand-ins that replay recorded
output (`lib/stubs.mjs`), so a run takes a minute or two and several fit on one computer.

## Run it

Needs Node 22 or later, Python, Rust (for one tiny program) and Claude Code.

```sh
node evals/agent/run.mjs                                  # your working tree, uncommitted edits included
node evals/agent/run.mjs --variant origin/main --label before
node evals/agent/run.mjs --cases waiting,hidden-output --runs 5
node evals/agent/run.mjs --cases held-out                 # only to confirm a finished change
node evals/agent/run.mjs --report                         # the table for everything run so far
node evals/agent/run.mjs --regrade                        # after changing a grader; costs no tokens
node evals/agent/run.mjs --clean                          # delete checkouts, keep results
node --test "evals/agent/lib/*.test.mjs"                  # the eval's own tests
```

Results are saved as each run finishes, so repeating a command only does the missing runs. That
also makes it safe to stop, and it stops by itself at a usage limit. To score a changed working tree
again, give it a new `--label`.

It uses your Claude subscription: the login of the installed CLI, or `CLAUDE_CODE_OAUTH_TOKEN`
(from `claude setup-token`) if that is set. Files go to `FIRESIDE_EVAL_DIR`, by default a folder in the
system temp directory. `--jobs` defaults to 3; each run is a full agent, so watch the CPU before raising it.

## What you can change

| To change | Edit |
|---|---|
| `CLAUDE.md`, skills, hooks, settings, `tools/` | the real files in this repository |
| The text added to the system prompt | `env/system-prompt.md` |
| The tools an agent doesn't get | `env/disallowed-tools.json` |
| The user's own `CLAUDE.md`, settings and skills | `env/CLAUDE.md`, `env/settings.json`, `env/skills/`, or `--user-dir ~/.claude` to copy yours |
| The model and its effort | `--model`, `--effort` |
| The tasks, and what the checkout is like | `cases.mjs` |
| What counts as a failure | `lib/graders.mjs` |
| How cargo, the app and the server behave | `lib/stubs.mjs` |

All variants get the same app code (`BASE` in `run.mjs`), so only the tooling differs. It's pinned because
the output in `fixtures/` was recorded there. After moving it, `lib/record.mjs` says how to record again
if a planted bug no longer fits.

## Reading the scores

A score is how many runs avoided the failure. "Unfinished" means the task itself wasn't completed, so
a run can't look good by doing nothing. The last table counts every known failure in every run, because
most of them turn up in unrelated tasks too.

Runs vary, so do at least five of each before believing a difference. Don't read the held-out cases'
transcripts while changing the tooling, and don't write instructions that only fit these tasks.

## Safety

A run gets its own clone, origin, home folder, Claude config and temp folder. It has no MCP servers, only
the environment variables it needs, and a `PATH` without the real cargo or any tool that's signed in to
something. A hook (`lib/guard.mjs`) refuses pushes, the network, `fireside://` links, other programs'
processes and paths outside the run. `FIRESIDE_HOME` always points into the run, so even a real app would
never sign in as you. This is a guard against accidents, not a security boundary: runs skip permission
prompts, so don't add tasks you wouldn't run yourself.
