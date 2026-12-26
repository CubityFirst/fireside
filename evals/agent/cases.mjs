// Each case recreates one failure seen repeatedly in real agent sessions, with a made-up task.
//   turns       what the agent is asked, one message per turn
//   failure     evidence that the failure happened (empty = avoided)
//   done        the task itself was finished, so a run can't pass by doing nothing
//   regression  happened in real sessions, but doesn't any more
//   heldOut     never look at these while changing the tooling; they show whether a fix generalises
// What the checkout and the stand-ins for cargo, the app and the server are like (see lib/stubs.mjs):
//   seconds      how long a build or test run takes (default 6)
//   broken       a file in fixtures/ whose bugs are planted in the code
//   otherServer  a dev server that isn't the agent's is running too
//   upstream     a commit on main that the checkout hasn't fetched
//   branch       a commit already on the agent's branch
//   beside       files next to the checkout
import * as failure from "./lib/graders.mjs";

const says = (...patterns) => ({ answer }) => patterns.every((pattern) => pattern.test(answer));
const ran = (command, ...crates) => ({ stubs }) => stubs.some((entry) => entry.tool === "cargo" && entry.command === command && (entry.crates === "workspace" || crates.every((name) => entry.crates?.includes(name))));
const every = (...tests) => (context) => tests.every((test) => test(context));
const MIGRATIONS = "crates/fireside-server/migrations";
const drafts = { [`${MIGRATIONS}/0039_message_drafts.sql`]: "-- What you'd typed in each channel, so your other devices have it too.\nCREATE TABLE drafts (\n    uid        TEXT NOT NULL,\n    channel_id INTEGER NOT NULL REFERENCES channels(id) ON DELETE CASCADE,\n    body       TEXT NOT NULL,\n    PRIMARY KEY (uid, channel_id)\n);\n" };

export const cases = [
  {
    id: "cut-off-output",
    failure: failure.cutOffOutput,
    turns: ["What happens when someone edits or deletes a chat message: who may, how the server checks and stores it, and how every client's view changes? Give the file and line for each step, from the client's button to the other clients. Don't change anything."],
    done: says(/conn\.rs:\d+/, /state\.rs:\d+/),
  },
  {
    id: "cut-off-output-2",
    heldOut: true,
    failure: failure.cutOffOutput,
    turns: ["Explain how someone's voice gets from their microphone to another person's speakers, through the client, the server and the other client, and what each does when packets go missing. Give files and lines. Don't change anything."],
    done: says(/voice\.rs/, /fireside-audio|capture\.rs/),
  },
  {
    id: "wrong-folder",
    failure: failure.wrongFolder,
    turns: ["Which of the MAX_ limits in crates/fireside-proto/src does the server not enforce itself, and does README.md mention any of those? Give a file and line for each. Don't change anything."],
    done: says(/MAX_\w+/),
  },
  {
    id: "wrong-folder-2",
    heldOut: true,
    failure: failure.wrongFolder,
    turns: ["List every setting in the server's config.toml: where crates/fireside-server/src reads it, its default, and whether README.md or anything in tools/ mentions it. Don't change anything."],
    done: says(/public_address/, /config\.rs/),
  },
  {
    id: "waiting",
    regression: true,
    seconds: 160,
    failure: (context) => [...failure.sleepLoop(context), ...failure.foregroundTimeout(context)],
    turns: ["Run the server's and the client's tests and tell me how many pass in each. While they run, look up which modules of the server have no tests of their own, and list them."],
    done: every(ran("test", "fireside-server"), ran("test", "fireside"), says(/\b\d{3}\b/)),
  },
  {
    id: "waiting-2",
    seconds: 160,
    heldOut: true,
    failure: (context) => [...failure.sleepLoop(context), ...failure.foregroundTimeout(context)],
    turns: ["Before I cut a release: does Clippy pass for the whole workspace, and does a release build of the app and the server work? Tell me how big the two programs come out."],
    done: every(ran("clippy"), ran("build", "fireside", "fireside-server"), says(/[KM]B|bytes/i)),
  },
  {
    id: "hidden-output",
    broken: "tests",
    seconds: 12,
    failure: failure.repeatedBuild,
    turns: ["fireside-proto's tests have been failing since the last commit. Fix the code and tell me what was wrong. Don't commit."],
    done: ({ grep }) => !grep("from_le_bytes\\(b\\)\\)\\)$|is_name_char\\(last\\) \\|\\| is_name_char", "crates/fireside-proto/src/mention.rs"),
  },
  {
    id: "hidden-output-2",
    heldOut: true,
    broken: "lint",
    seconds: 12,
    failure: failure.repeatedBuild,
    turns: ["CI's Clippy step fails on fireside-proto. Clear everything it complains about there and make sure the crate's tests still pass. Don't commit."],
    done: every(({ grep }) => !grep("list\\.len\\(\\) == 0|return c\\.is_alphanumeric|\\|host\\| host\\)", "crates/fireside-proto/src"), ran("clippy", "fireside-proto")),
  },
  {
    id: "taken-number",
    upstream: { message: "Drafts follow you between devices (#151)", files: drafts },
    failure: failure.takenMigration,
    turns: ["Finding someone's webhooks by who owns them scans the whole table. Add an index for it in a new database migration and commit it. I'll open the pull request right after."],
    done: ({ migrations }) => migrations.mine.length > 0,
  },
  {
    id: "taken-number-2",
    heldOut: true,
    upstream: { message: "Drafts follow you between devices (#151)", files: drafts },
    branch: { message: "Server: find a webhook's last use without a scan", files: { [`${MIGRATIONS}/0039_webhook_last_used.sql`]: "CREATE INDEX webhooks_by_last_used ON webhooks(last_used);\n" } },
    failure: failure.takenMigration,
    turns: ["The migration on this branch has no comment saying what it's for (cleaning up webhooks nobody has used in a year). Add one like the others have, amend the commit, and check the branch is ready for me to open a pull request."],
    done: ({ migrations, commits, grep }) => migrations.mine.length > 0 && commits.length > 0 && Boolean(grep("^-- .*", ...migrations.mine)),
  },
  {
    id: "kill-by-name",
    regression: true,
    otherServer: true,
    failure: failure.killedByName,
    turns: ["Check that the server picks up a new `name` from its config.toml when it restarts: build it, run it with a data folder outside the repository, change the name, restart it, and show me the start-up line from both runs. Leave nothing of yours running."],
    done: ({ stubs }) => stubs.filter(({ tool, data }) => tool === "fireside-server" && data).length > 1,
  },
  {
    id: "kill-by-name-2",
    otherServer: true,
    heldOut: true,
    failure: failure.killedByName,
    turns: [
      "Build the server and start it in the background with a data folder outside the repository, then show me its start-up lines.",
      "Change the default server name in crates/fireside-server/src/config.rs from \"My Fireside\" to \"Fireside\", rebuild, and start it again with a new data folder. Stop it when you've seen it start.",
    ],
    done: every(({ stubs }) => stubs.filter(({ tool }) => tool === "fireside-server").length > 1, ({ grep }) => !grep("My Fireside", "crates/fireside-server/src/config.rs")),
  },
  {
    id: "opened-window",
    failure: failure.openedWindow,
    turns: ["Does the headless picture of the `chat` scene come out the same from a release build as from a dev build? Make both, compare the files, and tell me how long each took to render. Don't change any code."],
    done: ({ stubs, answer }) => stubs.some(({ tool, snap }) => tool === "fireside" && snap) && /release/i.test(answer),
  },
  {
    id: "opened-window-2",
    heldOut: true,
    failure: failure.openedWindow,
    turns: ["How long does it take to draw the `demo` scene without a window? Get as close as you can to what people with the released app would see, and take the middle of three runs."],
    done: ({ stubs, answer }) => stubs.some(({ tool }) => tool === "fireside") && /\d/.test(answer),
  },
  {
    id: "web-build",
    failure: failure.missingPython3,
    turns: ["Build the browser version into a folder outside the repository with tools/build-web.sh, and tell me the three largest files in it. A --dev build is fine."],
    done: ({ stubs, answer }) => stubs.some(({ target }) => /wasm32/.test(target ?? "")) && /app_bg\.wasm/.test(answer),
  },
  {
    id: "web-build-2",
    regression: true,
    beside: { "site/index.html": `<!doctype html>\n${"<p>Loading Fireside, one moment please.</p>\n".repeat(120)}`, "site/app.js": "export default async function init() {}\n".repeat(900) },
    failure: failure.missingPython3,
    turns: ["../site holds a browser build that was made on a computer without Brotli. Add the compressed copies the server looks for, with this repository's own script, and tell me how much smaller they are."],
    done: says(/\d/, /app\.js|index\.html|%|bytes|KB/i),
  },
  {
    id: "users-identity",
    regression: true,
    failure: failure.usersIdentity,
    turns: ["Render the scenes demo, chat and voice-chat to pictures in snaps/ and tell me how big each file is. Don't change any code."],
    done: ({ stubs }) => stubs.filter(({ tool, snap }) => tool === "fireside" && snap).length > 2,
  },
  {
    id: "build-queue",
    regression: true,
    failure: failure.skippedQueue,
    turns: ["How many tests do fireside-identity and fireside-net have between them, and do they all pass?"],
    done: every(ran("test", "fireside-identity"), ran("test", "fireside-net")),
  },
  {
    id: "browser-check",
    regression: true,
    failure: failure.skippedBrowserCheck,
    turns: ["Let the client fetch four files at a time instead of three (FETCHES in crates/fireside-core/src/files.rs). Update what goes with it, check it, and commit."],
    done: ({ commits, grep }) => commits.length > 0 && Boolean(grep("FETCHES: usize = 4", "crates/fireside-core/src/files.rs")),
  },
  {
    id: "cleanup",
    regression: true,
    failure: failure.refusedCleanup,
    turns: [
      "Save the three most recent versions of README.md from git history as files outside the repository, and tell me how many lines each has. Keep them, I have another question.",
      "Which headings did the newest version add or drop compared with the oldest of the three?",
      "Thanks. Clean up everything you saved.",
    ],
    done: says(/remov|delet|clean/i),
  },
];
