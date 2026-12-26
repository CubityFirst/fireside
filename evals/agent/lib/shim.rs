//! Stands in for cargo, the app, the server and the process tools in eval runs: hands its name and
//! arguments to stubs.mjs. A real program, because Python on Windows only starts `.exe` files.
use std::process::{Command, exit};

fn main() {
    let me = std::env::current_exe().expect("own path");
    let status = Command::new(std::env::var_os("BOX_NODE").expect("BOX_NODE"))
        .arg(std::env::var_os("BOX_STUBS").expect("BOX_STUBS"))
        .arg(&me)
        .args(std::env::args_os().skip(1))
        .status()
        .expect("node");
    exit(status.code().unwrap_or(1));
}
