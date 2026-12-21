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

`fireside-core` also compiles for browsers (`cfg(web)`, set by its `build.rs` for
`wasm32-unknown-unknown`). After changing it, check both:
`cargo clippy -p fireside-core --target wasm32-unknown-unknown` as well as the usual workspace
clippy. Code shared by both builds uses `crate::rt` for tasks and timers and `crate::fs` for files,
not tokio's runtime or `std::fs` directly, and `rt::Instant`/`rt::SystemTime` instead of
`std::time`'s (which panic in browsers).
