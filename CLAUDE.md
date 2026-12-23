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
- **Any other client run** must set `FIRESIDE_HOME` to a scratch directory of your own.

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
