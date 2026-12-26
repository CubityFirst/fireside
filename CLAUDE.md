# Notes for agents

## Don't open the desktop client

Don't run `cargo run -p fireside` (or a built `fireside.exe`) to check your work. Without
`FIRESIDE_HOME` it signs in with the user's own identity: it shows up as them, and joining voice
moves their real client out of voice (only one device per identity can be in voice). Older servers
still disconnect the existing connection outright. A client started from your shell also dies when
your command times out.

Instead:

- **Build:** `cargo build -p fireside -p fireside-server`. The user opens live clients for each
  worktree from `tools/fireside-launcher`, which runs a dev server per worktree and gives every
  client its own identity.
- **To see a screen yourself,** render a headless scene into a scratch home:
  `FIRESIDE_HOME=<scratch dir> cargo run -p fireside -- --snap snaps/<name>.png --scene <scene>`.
  Add a scene in `crates/fireside/src/main.rs` for new UI.
  Only debug builds can do this. A release build ignores `--snap` and opens the real window instead.
- **Any other client run** must set `FIRESIDE_HOME` to a scratch directory of your own.

## Running commands

- **Every Bash command starts in the repository's root,** even after a `cd` in an earlier one
  (`.claude/settings.json` sets this). Write paths from the root.
- **Output over 50,000 characters is cut to a short preview.** Several source files are thousands of lines
  long: find the lines you need first, and print only those. End a search that could match a lot with
  `| cut -c1-200 | head -200`, after the `done` if it's in a loop.
- **Don't `sleep` to wait for a command,** in a loop or once. Start anything slow with `run_in_background`, and
  carry on or end your turn. You're told when it finishes.
- **On Windows it's `python`.** `python3` there is a stub that only says Python wasn't found.
- **Stop only what you started,** by its process id. `fireside-server.exe` and `fireside.exe` are also the
  names of the launcher's dev servers and the user's own app, so never kill by name.

## Building on a shared computer

Several agents usually build in their own worktrees at once, on one PC. Builds slow each other down, and have
run it out of memory and disk.

- **Run cargo as `python tools/cargo-lane.py <what you'd give cargo>`.** It takes turns with the other
  worktrees, waits for free memory, limits jobs and reuses dependencies they have built (with sccache). A
  build that waits hasn't hung: it says what it waits for. Start long ones in the background.
- **Don't build again to see more of the output.** Its last line names a file with everything cargo printed,
  so `| tail` and `| grep` lose nothing.
- **While you work, build the crate you're changing:** `test -p fireside-server <part of a test's name>`.
  `test --workspace` also links the 20-odd examples, so for a quick look at everything add
  `--lib --bins --tests`.
- **Run the whole workspace's tests and both Clippys once, when you're done,** and again only if a rebase
  brought in something that touches your change.
- **Keep one target folder per worktree,** the default one. Sharing one between worktrees can test the wrong
  code, and a new one for each task builds everything again and fills the disk.
- **When your pull request is merged,** delete your own worktree's `target`. Never delete another's.

## Numbers other branches take too

Pull requests land every few minutes, so your checkout's newest migration or protocol version may not be the
newest. Before you number either, run `git fetch` and look at `origin/main`, not at your own files. Look again
before you push.

## The browser build

`fireside-core` and the app also compile for browsers. After changing either, check both:
`cargo clippy -p fireside --target wasm32-unknown-unknown` as well as the usual workspace clippy.
`tools/build-web.sh` builds the whole page.

- **fireside-core** uses `cfg(web)`, set by its `build.rs` for `wasm32-unknown-unknown`. Code
  shared by both builds uses `crate::rt` for tasks and timers and `crate::fs` for files, not
  tokio's runtime or `std::fs` directly, and `rt::Instant`/`rt::SystemTime` instead of
  `std::time`'s (which panic in browsers).
- **The app** uses `cfg(target_arch = "wasm32")`. Clocks come from `web_time`, files the person
  picks go through `State::pick_file`/`save_file` (browsers give no paths), and screen sharing is
  swapped for the stubs in `screen_share_web.rs`. Watching is shared (`video.rs`, `ui/call.rs`), on
  top of `video_web.rs` in fireside-core.
- **fireside-audio** swaps `cpal` for Web Audio in `web.rs`, with the same `Audio` API: the
  worklet's 20 ms messages drive capture, mixing and playback on the page's thread. Shared types
  live in `settings.rs`. Check it with `cargo clippy -p fireside-audio --target wasm32-unknown-unknown`.
- **Keybinds** can't be global in a browser, so the page hears them itself while it has focus
  (`State::page_key_down`/`page_key_up`).
