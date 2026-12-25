//! Everything the launcher does besides drawing: finding worktrees, building them, and running
//! each one's dev server and clients.
//!
//! Each worktree gets an instance directory under the launcher's data directory:
//!
//! ```text
//! worktrees/<folder>-<hash>/
//!   launcher.toml   port, current build, whether the admin key was handed out
//!   bin/<stamp>/    copies of fireside.exe and fireside-server.exe (see `build`)
//!   server/         the dev server's --data directory
//!   client-<n>/     FIRESIDE_HOME for client n: its own identity, servers.toml, settings
//!   logs/           build.log, server.log, client-<n>.log
//! ```
//!
//! The launcher doesn't keep process handles. It finds running servers and clients by scanning
//! for executables inside instance directories, so they survive the launcher closing, a client
//! reloading itself (Ctrl+R), or an agent's shell ending.

use std::collections::{BTreeMap, HashMap};
use std::ffi::OsStr;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::UdpSocket;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};
use sha2::Digest;
use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};

/// Dev servers get ports from here up, away from the default 7710.
const BASE_PORT: u16 = 7800;
const LOOPBACK: &str = "127.0.0.1";
const CLIENT_EXE: &str = "fireside";
const SERVER_EXE: &str = "fireside-server";

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
#[cfg(windows)]
const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;

/// Children get their stdio explicitly, but Windows also hands them every inheritable handle the
/// launcher holds. Started from a terminal or script, that includes the caller's output pipe, and
/// a dev server holding it would keep the caller waiting for output that never ends.
#[cfg(windows)]
pub fn stop_inheriting_stdio() {
    use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, SetHandleInformation};
    use windows_sys::Win32::System::Console::{GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE};
    for which in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        // SAFETY: only clears a flag on this process's own standard handles; a missing handle
        // is null or invalid and is skipped.
        unsafe {
            let handle = GetStdHandle(which);
            if !handle.is_null() && handle != INVALID_HANDLE_VALUE {
                SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0);
            }
        }
    }
}

#[cfg(not(windows))]
pub fn stop_inheriting_stdio() {}

/// A command that never opens a console window and reads no input.
fn quiet(program: impl AsRef<OsStr>) -> Command {
    let mut cmd = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd.stdin(Stdio::null());
    cmd
}

/// Starts a server or client that should outlive the launcher. If the launcher runs inside a
/// job object (some terminals and agent shells use one), try to leave it so closing that
/// doesn't take the child down too.
fn spawn_detached(cmd: &mut Command) -> std::io::Result<Child> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW | CREATE_BREAKAWAY_FROM_JOB);
        if let Ok(child) = cmd.spawn() {
            return Ok(child);
        }
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd.spawn()
}

fn exe_name(name: &str) -> String {
    format!("{name}{}", std::env::consts::EXE_SUFFIX)
}

/// Lowercase with backslashes, for comparing Windows paths.
fn norm(path: &Path) -> String {
    let s = path.to_string_lossy().replace('/', "\\").to_lowercase();
    s.strip_prefix("\\\\?\\").map(str::to_owned).unwrap_or(s)
}

fn fnv(s: &str) -> u32 {
    s.bytes().fold(0x811c_9dc5, |h, b| (h ^ b as u32).wrapping_mul(0x0100_0193))
}

// ---------------------------------------------------------------------------------------------
// Model

/// What the launcher remembers about a worktree's instance, in `launcher.toml`.
#[derive(Serialize, Deserialize, Default, Clone, Debug)]
#[serde(default)]
pub struct Saved {
    pub worktree: String,
    pub branch: String,
    pub port: u16,
    /// Name of the current directory in `bin/`.
    pub bin: Option<String>,
    /// Client 1 has been sent an admin privilege key for the current server data.
    pub admin_given: bool,
}

#[derive(Default, Clone)]
pub struct GitInfo {
    pub subject: String,
    /// `git log --oneline <base>..HEAD`
    pub ahead: Vec<String>,
    /// `git status --porcelain`
    pub status: Vec<String>,
    /// `git diff --stat <merge-base>`: committed and uncommitted changes since the base.
    pub diffstat: String,
}

#[derive(Clone)]
pub struct Worktree {
    pub path: PathBuf,
    pub key: String,
    pub branch: String,
    pub head: String,
    pub info: Option<GitInfo>,
}

#[derive(Default)]
pub struct Inst {
    pub saved: Saved,
    /// Label of the operation running now, if any.
    pub busy: Option<String>,
    pub error: Option<String>,
    pub notice: Option<String>,
    pub server_pid: Option<u32>,
    /// Every client home on disk, with its pid while it runs.
    pub clients: BTreeMap<u32, Option<u32>>,
}

impl Inst {
    /// The clients that are running, then the server.
    pub fn pids(&self) -> impl Iterator<Item = u32> {
        self.clients.values().flatten().copied().chain(self.server_pid)
    }
}

pub struct Model {
    pub repo: PathBuf,
    /// Branch the "changes" view compares against.
    pub base: String,
    pub root: PathBuf,
    pub worktrees: Vec<Worktree>,
    pub git_error: Option<String>,
    pub inst: HashMap<String, Inst>,
    /// Text for the UI to put on the clipboard.
    pub clipboard: Option<String>,
}

pub type Shared = Arc<Mutex<Model>>;

pub fn lock(model: &Shared) -> MutexGuard<'_, Model> {
    model.lock().unwrap_or_else(|e| e.into_inner())
}

impl Model {
    pub fn new(repo: PathBuf, root: PathBuf) -> Self {
        Self {
            repo,
            base: "main".into(),
            root,
            worktrees: Vec::new(),
            git_error: None,
            inst: HashMap::new(),
            clipboard: None,
        }
    }

    pub fn dir(&self, key: &str) -> PathBuf {
        self.root.join("worktrees").join(key)
    }

    fn inst_mut(&mut self, key: &str) -> &mut Inst {
        if !self.inst.contains_key(key) {
            let saved = load_saved(&self.dir(key));
            self.inst.insert(key.to_owned(), Inst { saved, ..Default::default() });
        }
        self.inst.get_mut(key).unwrap()
    }

    pub fn worktree(&self, key: &str) -> Option<&Worktree> {
        self.worktrees.iter().find(|w| w.key == key)
    }
}

fn load_saved(dir: &Path) -> Saved {
    std::fs::read_to_string(dir.join("launcher.toml")).ok().and_then(|t| toml::from_str(&t).ok()).unwrap_or_default()
}

fn store_saved(dir: &Path, saved: &Saved) -> anyhow::Result<()> {
    std::fs::create_dir_all(dir)?;
    std::fs::write(dir.join("launcher.toml"), toml::to_string_pretty(saved)?)?;
    Ok(())
}

/// Changes an instance's saved state and writes it to disk.
fn update_saved(model: &Shared, key: &str, change: impl FnOnce(&mut Saved)) -> anyhow::Result<Saved> {
    let mut m = lock(model);
    let dir = m.dir(key);
    let inst = m.inst_mut(key);
    change(&mut inst.saved);
    let saved = inst.saved.clone();
    drop(m);
    store_saved(&dir, &saved)?;
    Ok(saved)
}

// ---------------------------------------------------------------------------------------------
// Git

fn git(dir: &Path, args: &[&str]) -> anyhow::Result<String> {
    let out = quiet("git").arg("-C").arg(dir).args(args).output().context("running git")?;
    if !out.status.success() {
        bail!("git {}: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Named after the worktree's folder, not its branch: agents switch branches and detach HEAD,
/// and that shouldn't lose the worktree's build, identities and server data.
fn instance_key(path: &Path) -> String {
    let folder = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let name: String = folder
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '-' })
        .take(40)
        .collect();
    format!("{name}-{:08x}", fnv(&norm(path)))
}

fn list_worktrees(repo: &Path) -> anyhow::Result<Vec<Worktree>> {
    let text = git(repo, &["worktree", "list", "--porcelain"])?;
    let mut out = Vec::new();
    for block in text.split("\n\n") {
        let (mut path, mut head, mut branch) = (None, String::new(), None);
        for line in block.lines() {
            if let Some(p) = line.strip_prefix("worktree ") {
                path = Some(PathBuf::from(p));
            } else if let Some(h) = line.strip_prefix("HEAD ") {
                head = h.chars().take(7).collect();
            } else if let Some(b) = line.strip_prefix("branch ") {
                branch = Some(b.trim_start_matches("refs/heads/").to_owned());
            }
        }
        let Some(path) = path.filter(|p| p.exists()) else { continue };
        let branch = branch.unwrap_or_else(|| {
            let dir = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            format!("{dir} (detached)")
        });
        let key = instance_key(&path);
        out.push(Worktree { path, key, branch, head, info: None });
    }
    Ok(out)
}

fn git_info(path: &Path, base: &str) -> GitInfo {
    let lines = |s: String| s.lines().map(str::to_owned).collect::<Vec<_>>();
    let subject = git(path, &["log", "-1", "--format=%s"]).unwrap_or_default().trim().to_owned();
    let range = format!("{base}..HEAD");
    let ahead = git(path, &["log", "--oneline", "-40", &range]).map(lines).unwrap_or_default();
    let status = git(path, &["status", "--porcelain"]).map(lines).unwrap_or_default();
    let diffstat = git(path, &["merge-base", base, "HEAD"])
        .and_then(|mb| git(path, &["diff", "--stat=120", mb.trim()]))
        .unwrap_or_default();
    GitInfo { subject, ahead, status, diffstat }
}

/// Re-reads the worktree list and each one's changes.
pub fn refresh_git(model: &Shared) {
    let repo = lock(model).repo.clone();
    // Agents branch from origin's main, which is usually ahead of the local one.
    let base =
        if git(&repo, &["rev-parse", "--verify", "--quiet", "origin/main"]).is_ok() { "origin/main" } else { "main" }
            .to_owned();
    lock(model).base = base.clone();
    match list_worktrees(&repo) {
        Ok(mut list) => {
            for wt in &mut list {
                wt.info = Some(git_info(&wt.path, &base));
            }
            let mut m = lock(model);
            for wt in &list {
                let inst = m.inst_mut(&wt.key);
                inst.saved.worktree = wt.path.display().to_string();
                inst.saved.branch = wt.branch.clone();
            }
            m.worktrees = list;
            m.git_error = None;
        }
        Err(e) => lock(model).git_error = Some(format!("{e:#}")),
    }
}

// ---------------------------------------------------------------------------------------------
// Process scan

/// What runs from one instance directory.
#[derive(Default)]
struct Running {
    server: Option<u32>,
    clients: BTreeMap<u32, u32>,
}

/// The key, in lower case, of the instance that `exe` runs from, and whether it's the server.
/// `None` for programs that aren't the launcher's. `worktrees` holds the instance directories.
fn owner(worktrees: &Path, exe: &Path) -> Option<(String, bool)> {
    let path = norm(exe);
    let rest = path.strip_prefix(&norm(worktrees))?.strip_prefix('\\')?;
    let (key, _) = rest.split_once('\\')?;
    let file = exe.file_name()?.to_string_lossy().to_lowercase();
    let server = file == exe_name(SERVER_EXE);
    (server || file == exe_name(CLIENT_EXE)).then(|| (key.to_owned(), server))
}

/// Whether the worktree an instance was made for is gone. One that's still there but not listed
/// belongs to another checkout, and to a launcher opened on that.
fn abandoned(saved: &Saved) -> bool {
    !saved.worktree.is_empty() && !Path::new(&saved.worktree).join(".git").exists()
}

/// Updates every instance with what a scan found, by lowercase key.
fn note_running(m: &mut Model, mut running: HashMap<String, Running>) {
    let mut keys: Vec<String> = m.worktrees.iter().map(|w| w.key.clone()).collect();
    let unlisted: Vec<String> = m.inst.keys().filter(|k| !keys.contains(k)).cloned().collect();
    keys.extend(unlisted);
    // Left running by a worktree that has been removed since.
    for key in running.keys() {
        if !keys.iter().any(|k| k.to_lowercase() == *key) && abandoned(&load_saved(&m.dir(key))) {
            keys.push(key.clone());
        }
    }
    for key in keys {
        let homes = client_homes(&m.dir(&key));
        let found = running.remove(&key.to_lowercase()).unwrap_or_default();
        let inst = m.inst_mut(&key);
        inst.server_pid = found.server;
        inst.clients = homes.into_iter().map(|n| (n, None)).collect();
        inst.clients.extend(found.clients.into_iter().map(|(n, pid)| (n, Some(pid))));
    }
}

/// Finds the dev servers and clients that are running, and the client homes on disk.
pub struct Scanner {
    sys: Option<System>,
}

impl Scanner {
    pub fn new() -> Self {
        Self { sys: None }
    }

    pub fn scan(&mut self, model: &Shared) {
        let worktrees = lock(model).root.join("worktrees");
        if self.sys.is_none() {
            match System::new() {
                Ok(sys) => self.sys = Some(sys),
                Err(e) => {
                    lock(model).git_error = Some(format!("can't list processes: {e}"));
                    return;
                }
            }
        }
        let sys = self.sys.as_mut().unwrap();
        sys.refresh_processes_specifics(
            ProcessesToUpdate::All,
            true,
            ProcessRefreshKind::nothing().with_exe(UpdateKind::OnlyIfNotSet).with_environ(UpdateKind::OnlyIfNotSet),
        );
        let mut running: HashMap<String, Running> = HashMap::new();
        for (pid, proc) in sys.processes() {
            let Some((key, server)) = proc.exe().and_then(|exe| owner(&worktrees, exe)) else { continue };
            if server {
                running.entry(key).or_default().server = Some(pid.as_u32());
            } else {
                let home = proc.environ().iter().find_map(|v| {
                    let v = v.to_string_lossy();
                    let (k, val) = v.split_once('=')?;
                    k.eq_ignore_ascii_case("FIRESIDE_HOME").then(|| val.to_owned())
                });
                if let Some(n) = home.as_deref().and_then(client_index) {
                    running.entry(key).or_default().clients.insert(n, pid.as_u32());
                }
            }
        }
        note_running(&mut lock(model), running);
    }
}

/// Client 0 runs as the user's main identity; the rest have throwaway ones.
pub const MAIN_CLIENT: u32 = 0;

/// The folder (and log name) for client `n`.
pub fn client_name(n: u32) -> String {
    if n == MAIN_CLIENT { "client-main".into() } else { format!("client-{n}") }
}

fn client_index(home: &str) -> Option<u32> {
    match Path::new(home).file_name()?.to_str()?.strip_prefix("client-")? {
        "main" => Some(MAIN_CLIENT),
        n => n.parse().ok().filter(|n| *n != MAIN_CLIENT),
    }
}

fn client_homes(dir: &Path) -> Vec<u32> {
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut out: Vec<u32> = entries.flatten().filter_map(|e| client_index(&e.file_name().to_string_lossy())).collect();
    out.sort_unstable();
    out
}

/// Stops `pid` if it still is a server or client of the instance `key`. The process seen there may
/// have ended, and its pid gone to another program. (On Windows that can't happen between the check
/// and the end: `sys` holds the process open, which keeps its pid taken.)
fn kill(model: &Shared, key: &str, pid: u32) {
    let Ok(mut sys) = System::new() else { return };
    let worktrees = lock(model).root.join("worktrees");
    let pid = Pid::from_u32(pid);
    sys.refresh_processes_specifics(
        ProcessesToUpdate::Some(&[pid]),
        true,
        ProcessRefreshKind::nothing().with_exe(UpdateKind::Always),
    );
    let Some(p) = sys.process(pid) else { return };
    if p.exe().and_then(|exe| owner(&worktrees, exe)).is_some_and(|(k, _)| k == key.to_lowercase()) {
        p.kill();
        p.wait();
    }
}

// ---------------------------------------------------------------------------------------------
// Operations

/// Runs `job` on a worker thread, showing `label` on the worktree until it finishes.
pub fn spawn_op(
    model: &Shared,
    key: &str,
    label: &str,
    repaint: impl Fn() + Send + 'static,
    job: impl FnOnce(&Shared, &str) -> anyhow::Result<()> + Send + 'static,
) {
    {
        let mut m = lock(model);
        let inst = m.inst_mut(key);
        if inst.busy.is_some() {
            return;
        }
        inst.busy = Some(label.to_owned());
        inst.error = None;
        inst.notice = None;
    }
    let (model, key) = (model.clone(), key.to_owned());
    std::thread::spawn(move || {
        let result = job(&model, &key);
        let mut m = lock(&model);
        let inst = m.inst_mut(&key);
        inst.busy = None;
        if let Err(e) = result {
            inst.error = Some(format!("{e:#}"));
        }
        drop(m);
        repaint();
    });
}

fn set_busy(model: &Shared, key: &str, label: &str) {
    lock(model).inst_mut(key).busy = Some(label.to_owned());
}

fn notice(model: &Shared, key: &str, text: impl Into<String>) {
    lock(model).inst_mut(key).notice = Some(text.into());
}

struct Ctx {
    dir: PathBuf,
    wt: Worktree,
    saved: Saved,
    server_pid: Option<u32>,
    clients: BTreeMap<u32, Option<u32>>,
}

fn ctx(model: &Shared, key: &str) -> anyhow::Result<Ctx> {
    let mut m = lock(model);
    let wt = m.worktree(key).cloned().context("that worktree is gone")?;
    let dir = m.dir(key);
    let inst = m.inst_mut(key);
    Ok(Ctx { dir, wt, saved: inst.saved.clone(), server_pid: inst.server_pid, clients: inst.clients.clone() })
}

fn cargo_target_dir(worktree: &Path) -> anyhow::Result<PathBuf> {
    let out = quiet("cargo")
        .args(["metadata", "--format-version", "1", "--no-deps"])
        .current_dir(worktree)
        .output()
        .context("running cargo metadata")?;
    if !out.status.success() {
        bail!("cargo metadata: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    let meta: serde_json::Value = serde_json::from_slice(&out.stdout)?;
    let dir = meta["target_directory"].as_str().context("cargo metadata has no target_directory")?;
    Ok(PathBuf::from(dir))
}

fn modified_secs(path: &Path) -> anyhow::Result<u64> {
    let time =
        std::fs::metadata(path).and_then(|m| m.modified()).with_context(|| format!("{} is missing", path.display()))?;
    Ok(time.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs())
}

/// sccache, if it's installed: on PATH, else where winget puts it. (winget adds its folder to
/// PATH, but only for processes started after the install.)
fn sccache() -> Option<PathBuf> {
    let exe = exe_name("sccache");
    let on_path = std::env::var_os("PATH")
        .into_iter()
        .flat_map(|p| std::env::split_paths(&p).collect::<Vec<_>>())
        .map(|dir| dir.join(&exe))
        .find(|p| p.is_file());
    on_path.or_else(|| {
        let packages = directories::BaseDirs::new()?.data_local_dir().join("Microsoft").join("WinGet").join("Packages");
        std::fs::read_dir(packages)
            .ok()?
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("Mozilla.sccache_"))
            .flat_map(|e| std::fs::read_dir(e.path()).into_iter().flatten().flatten())
            .map(|e| e.path().join(&exe))
            .find(|p| p.is_file())
    })
}

/// Builds the worktree's client and server, then copies both executables into the instance.
/// Running the copies keeps the worktree's own `target/` unlocked, so agents can keep building
/// while a client is open. Returns true if the executables changed.
pub fn build(model: &Shared, key: &str) -> anyhow::Result<bool> {
    let c = ctx(model, key)?;
    let logs = c.dir.join("logs");
    std::fs::create_dir_all(&logs)?;
    let mut log = File::create(logs.join("build.log"))?;
    let mut cmd = quiet("cargo");
    cmd.args(["build", "-p", "fireside", "-p", "fireside-server"]).current_dir(&c.wt.path);
    // Dependencies compiled for one worktree are reused by the next one's first build. Turning
    // the wrapper on or off doesn't make cargo rebuild, so agents building without it are fine.
    let wrapper = match std::env::var_os("RUSTC_WRAPPER") {
        Some(w) => Some(PathBuf::from(w)),
        None => sccache().inspect(|s| {
            cmd.env("RUSTC_WRAPPER", s);
        }),
    };
    writeln!(log, "$ cargo build -p fireside -p fireside-server   (in {})", c.wt.path.display())?;
    match &wrapper {
        Some(w) => writeln!(log, "  RUSTC_WRAPPER={}\n", w.display())?,
        None => writeln!(log, "  (no sccache found; install it with `winget install Mozilla.sccache`)\n")?,
    }
    let status = cmd.stdout(log.try_clone()?).stderr(log.try_clone()?).status().context("running cargo")?;
    if !status.success() {
        bail!("the build failed; see the build log");
    }

    let target = cargo_target_dir(&c.wt.path)?.join("debug");
    let (client, server) = (target.join(exe_name(CLIENT_EXE)), target.join(exe_name(SERVER_EXE)));
    let stamp = modified_secs(&client)?.max(modified_secs(&server)?).to_string();
    let bin = c.dir.join("bin");
    let dest = bin.join(&stamp);
    if !dest.exists() {
        let tmp = bin.join(format!("{stamp}.tmp"));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp)?;
        std::fs::copy(&client, tmp.join(exe_name(CLIENT_EXE))).context("copying the client")?;
        std::fs::copy(&server, tmp.join(exe_name(SERVER_EXE))).context("copying the server")?;
        std::fs::rename(&tmp, &dest)?;
    }
    let changed = c.saved.bin.as_deref() != Some(stamp.as_str());
    update_saved(model, key, |s| s.bin = Some(stamp.clone()))?;
    // Old builds go once nothing runs from them; a running one is locked and stays for now.
    for entry in std::fs::read_dir(&bin)?.flatten() {
        if entry.file_name().to_string_lossy() != stamp {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
    let _ = writeln!(log, "\nlauncher: using build {stamp}{}", if changed { " (new)" } else { " (unchanged)" });
    Ok(changed)
}

fn bin_dir(c: &Ctx) -> anyhow::Result<PathBuf> {
    let stamp = c.saved.bin.as_deref().context("not built yet: press Build first")?;
    let dir = c.dir.join("bin").join(stamp);
    if !dir.exists() {
        bail!("the build at {} is missing; build again", dir.display());
    }
    Ok(dir)
}

fn port_free(port: u16) -> bool {
    UdpSocket::bind((LOOPBACK, port)).is_ok()
}

/// The instance's server port, picking an unused one the first time.
fn ensure_port(model: &Shared, key: &str) -> anyhow::Result<u16> {
    let c = ctx(model, key)?;
    if c.saved.port != 0 {
        return Ok(c.saved.port);
    }
    let worktrees = lock(model).root.join("worktrees");
    let taken: Vec<u16> = std::fs::read_dir(&worktrees)
        .map(|it| it.flatten().map(|e| load_saved(&e.path()).port).collect())
        .unwrap_or_default();
    let port = (BASE_PORT..BASE_PORT + 1000)
        .find(|p| !taken.contains(p) && port_free(*p))
        .context("no free UDP port for the dev server")?;
    update_saved(model, key, |s| s.port = port)?;
    Ok(port)
}

/// Writes the dev server's `config.toml`, keeping any edits apart from the address.
fn write_server_config(data: &Path, branch: &str, port: u16) -> anyhow::Result<()> {
    std::fs::create_dir_all(data)?;
    let path = data.join("config.toml");
    let mut table: toml::Table = match std::fs::read_to_string(&path) {
        Ok(text) => toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?,
        Err(_) => {
            let mut t = toml::Table::new();
            t.insert("name".into(), format!("{branch} (dev)").into());
            t.insert("motd".into(), format!("Dev server for {branch}, run by fireside-launcher.").into());
            t
        }
    };
    let address = format!("{LOOPBACK}:{port}");
    table.insert("bind".into(), address.clone().into());
    table.insert("public_address".into(), address.into());
    std::fs::write(&path, toml::to_string_pretty(&table)?)?;
    Ok(())
}

fn tail(path: &Path, max: u64) -> String {
    let Ok(mut f) = File::open(path) else { return String::new() };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let _ = f.seek(SeekFrom::Start(len.saturating_sub(max)));
    let mut buf = Vec::new();
    let _ = f.read_to_end(&mut buf);
    String::from_utf8_lossy(&buf).into_owned()
}

/// The last part of a log file, for display.
pub fn read_log(path: &Path) -> String {
    tail(path, 48 * 1024)
}

pub fn start_server(model: &Shared, key: &str) -> anyhow::Result<()> {
    let c = ctx(model, key)?;
    if c.server_pid.is_some() {
        return Ok(());
    }
    let bin = bin_dir(&c)?;
    let port = ensure_port(model, key)?;
    if !port_free(port) {
        bail!("UDP port {port} is in use by another program; stop it or press Reset data to pick another");
    }
    let data = c.dir.join("server");
    write_server_config(&data, c.wt.branch.trim_end_matches(" (detached)"), port)?;
    let logs = c.dir.join("logs");
    std::fs::create_dir_all(&logs)?;
    let log = File::create(logs.join("server.log"))?;
    let mut cmd = quiet(bin.join(exe_name(SERVER_EXE)));
    cmd.arg("--data").arg(&data).current_dir(&data).env("RUST_LOG", "info").stdout(log.try_clone()?).stderr(log);
    let mut child = spawn_detached(&mut cmd).context("starting the server")?;

    // Ready once it has a certificate and holds the port.
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(status) = child.try_wait()? {
            let log = tail(&logs.join("server.log"), 2000);
            bail!("the server exited ({status}):\n{}", log.trim());
        }
        if data.join("cert.der").exists() && !port_free(port) {
            break;
        }
        if Instant::now() > deadline {
            bail!("the server didn't start listening within 20 s; see the server log");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    lock(model).inst_mut(key).server_pid = Some(child.id());
    Ok(())
}

fn fingerprint(data: &Path) -> anyhow::Result<String> {
    let cert = std::fs::read(data.join("cert.der")).context("the server has no certificate yet")?;
    Ok(sha2::Sha256::digest(&cert).iter().map(|b| format!("{b:02x}")).collect())
}

/// Creates a one-time admin privilege key with the worktree's own server binary.
fn mint_admin_key(c: &Ctx) -> anyhow::Result<String> {
    let bin = bin_dir(c)?;
    let out = quiet(bin.join(exe_name(SERVER_EXE)))
        .arg("--data")
        .arg(c.dir.join("server"))
        .args(["token", "--group", "admin"])
        .env("RUST_LOG", "warn")
        .output()
        .context("running fireside-server token")?;
    let text = String::from_utf8_lossy(&out.stdout);
    let token = text
        .lines()
        .find(|l| l.starts_with("Privilege key for group"))
        .and_then(|l| l.rsplit_once(": "))
        .map(|(_, t)| t.trim().to_owned());
    match token {
        Some(t) if out.status.success() && !t.is_empty() => Ok(t),
        _ => bail!("couldn't create a privilege key: {}{}", text.trim(), String::from_utf8_lossy(&out.stderr).trim()),
    }
}

fn invite(port: u16, fp: &str, key: Option<&str>) -> String {
    let mut link = format!("fireside://{LOOPBACK}:{port}?fp={fp}");
    if let Some(key) = key {
        link.push_str("&key=");
        link.push_str(key);
    }
    link
}

/// Mirrors `fireside_core::store::Bookmark`, so old branches connect without `FIRESIDE_INVITE`.
#[derive(Serialize, Deserialize)]
struct Bookmark {
    id: u64,
    name: String,
    address: String,
    fingerprint: Option<String>,
}

#[derive(Serialize, Deserialize, Default)]
struct BookmarkFile {
    #[serde(default, rename = "server")]
    servers: Vec<Bookmark>,
}

fn ensure_bookmark(home: &Path, name: &str, address: &str, fp: &str) -> anyhow::Result<()> {
    let path = home.join("servers.toml");
    let mut file: BookmarkFile = match std::fs::read_to_string(&path) {
        Ok(text) => toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?,
        Err(_) => BookmarkFile::default(),
    };
    match file.servers.iter_mut().find(|b| b.address.eq_ignore_ascii_case(address)) {
        // Server data may have been reset, which makes a new certificate.
        Some(b) => b.fingerprint = Some(fp.to_owned()),
        None => {
            let id = file.servers.iter().map(|b| b.id).max().unwrap_or(0) + 1;
            file.servers.push(Bookmark {
                id,
                name: name.to_owned(),
                address: address.to_owned(),
                fingerprint: Some(fp.to_owned()),
            });
        }
    }
    std::fs::write(&path, toml::to_string_pretty(&file)?)?;
    Ok(())
}

/// The server's nickname limit (`fireside_proto::MAX_NICKNAME_CHARS`).
const MAX_NICK: usize = 32;

fn nickname(branch: &str, n: u32) -> String {
    let suffix = format!(" #{n}");
    let room = MAX_NICK - suffix.chars().count();
    let base: String = branch.trim_end_matches(" (detached)").chars().take(room).collect();
    format!("{base}{suffix}")
}

/// The user's own Fireside config directory, where the client looks without `FIRESIDE_HOME`.
/// Its `identity.toml` is the active main identity (an identity switcher swaps that file).
fn main_config_dir() -> anyhow::Result<PathBuf> {
    let dirs = directories::ProjectDirs::from("", "", "Fireside").context("no home directory")?;
    Ok(dirs.config_dir().to_path_buf())
}

/// Copies the main identity, and its avatar, into a dev client's home. Done on every launch so
/// level improvements (e.g. from tools/gpu-identity) show up. Nothing is written back, so
/// nickname or avatar changes made in the dev client don't reach the real config.
fn copy_main_identity(home: &Path) -> anyhow::Result<()> {
    let main = main_config_dir()?;
    let identity = main.join("identity.toml");
    if !identity.exists() {
        bail!("no main identity at {}; open Fireside normally once to create one", identity.display());
    }
    std::fs::copy(&identity, home.join("identity.toml")).context("copying the main identity")?;

    let profile = main.join("profile.toml");
    if let Ok(text) = std::fs::read_to_string(&profile) {
        std::fs::write(home.join("profile.toml"), &text)?;
        let avatar = toml::from_str::<toml::Table>(&text)
            .ok()
            .and_then(|t| t.get("avatar").and_then(|a| a.as_str()).map(str::to_owned));
        if let Some(hash) = avatar.filter(|h| h.chars().all(|c| c.is_ascii_hexdigit())) {
            let images = home.join("images");
            std::fs::create_dir_all(&images)?;
            let _ = std::fs::copy(main.join("images").join(&hash), images.join(&hash));
        }
    } else {
        let _ = std::fs::remove_file(home.join("profile.toml"));
    }
    Ok(())
}

/// Launches client `n`, starting the server first if needed. Client [`MAIN_CLIENT`] runs as the
/// user's main identity. The first of it and client 1 to join a fresh server is handed an admin
/// key.
pub fn launch_client(model: &Shared, key: &str, n: u32) -> anyhow::Result<()> {
    let c = ctx(model, key)?;
    if c.clients.get(&n).copied().flatten().is_some() {
        return Ok(());
    }
    if c.server_pid.is_none() {
        set_busy(model, key, "Starting server");
        start_server(model, key)?;
    }
    set_busy(model, key, &format!("Launching {}", client_label(n)));
    let c = ctx(model, key)?;
    let bin = bin_dir(&c)?;
    let port = c.saved.port;
    let data = c.dir.join("server");
    let fp = fingerprint(&data)?;
    let branch = c.wt.branch.trim_end_matches(" (detached)").to_owned();

    let home = c.dir.join(client_name(n));
    std::fs::create_dir_all(&home)?;
    let identity_path = home.join("identity.toml");
    if n == MAIN_CLIENT {
        copy_main_identity(&home)?;
    } else if !identity_path.exists() {
        let identity = fireside_identity::Identity::generate(nickname(&c.wt.branch, n))
            .map_err(|e| anyhow::anyhow!("creating an identity: {e}"))?;
        identity.save(&identity_path).map_err(|e| anyhow::anyhow!("saving the identity: {e}"))?;
    }
    let settings = home.join("settings.toml");
    if !settings.exists() {
        std::fs::write(&settings, "auto_update_check = false\n")?;
    }
    let address = format!("{LOOPBACK}:{port}");
    ensure_bookmark(&home, &format!("{branch} (dev)"), &address, &fp)?;

    let admin_key = if (n == 1 || n == MAIN_CLIENT) && !c.saved.admin_given {
        let token = mint_admin_key(&c)?;
        update_saved(model, key, |s| s.admin_given = true)?;
        Some(token)
    } else {
        None
    };

    let logs = c.dir.join("logs");
    std::fs::create_dir_all(&logs)?;
    let log = File::create(logs.join(format!("{}.log", client_name(n))))?;
    let label = if n == MAIN_CLIENT { format!("{branch} \u{b7} you") } else { format!("{branch} #{n}") };
    let mut cmd = quiet(bin.join(exe_name(CLIENT_EXE)));
    cmd.current_dir(&home)
        .env("FIRESIDE_HOME", &home)
        .env("FIRESIDE_LABEL", label)
        .env("FIRESIDE_INVITE", invite(port, &fp, admin_key.as_deref()))
        .env("FIRESIDE_NO_UPDATE_CHECK", "1")
        .stdout(log.try_clone()?)
        .stderr(log);
    let child = spawn_detached(&mut cmd).context("starting the client")?;
    lock(model).inst_mut(key).clients.insert(n, Some(child.id()));
    Ok(())
}

/// How the UI names client `n`.
pub fn client_label(n: u32) -> String {
    if n == MAIN_CLIENT { "your client".into() } else { format!("client {n}") }
}

pub fn stop_client(model: &Shared, key: &str, n: u32) -> anyhow::Result<()> {
    if let Some(pid) = ctx(model, key)?.clients.get(&n).copied().flatten() {
        kill(model, key, pid);
    }
    lock(model).inst_mut(key).clients.insert(n, None);
    Ok(())
}

pub fn stop_server(model: &Shared, key: &str) -> anyhow::Result<()> {
    if let Some(pid) = ctx(model, key)?.server_pid {
        kill(model, key, pid);
    }
    lock(model).inst_mut(key).server_pid = None;
    Ok(())
}

/// Stops the clients, then the server. Returns which clients were running.
pub fn stop_all(model: &Shared, key: &str) -> anyhow::Result<Vec<u32>> {
    let c = ctx(model, key)?;
    let running: Vec<u32> = c.clients.iter().filter(|(_, p)| p.is_some()).map(|(n, _)| *n).collect();
    for n in &running {
        stop_client(model, key, *n)?;
    }
    stop_server(model, key)?;
    Ok(running)
}

/// The launcher's own worktree that follows origin's main, kept outside the repo.
pub fn latest_dir(model: &Shared) -> PathBuf {
    lock(model).root.join("checkouts").join("latest")
}

pub fn latest_key(model: &Shared) -> String {
    instance_key(&latest_dir(model))
}

/// Fetches origin and moves the "latest" worktree to origin/main, creating it the first time,
/// then builds it and restarts whatever was running from it. Reusing one worktree keeps its
/// builds incremental.
pub fn get_latest(model: &Shared, key: &str) -> anyhow::Result<()> {
    let repo = lock(model).repo.clone();
    let dir = latest_dir(model);
    let target = "origin/main";
    set_busy(model, key, "Fetching origin");
    git(&repo, &["fetch", "origin", "--prune"])?;
    if dir.join(".git").exists() {
        let dirty = git(&dir, &["status", "--porcelain", "--untracked-files=no"])?;
        if !dirty.trim().is_empty() {
            bail!("{} has local changes; commit or discard them first", dir.display());
        }
        git(&dir, &["checkout", "--detach", "--quiet", target])?;
    } else {
        if dir.exists() && std::fs::read_dir(&dir)?.next().is_some() {
            bail!("{} exists but isn't a git worktree; move it out of the way", dir.display());
        }
        std::fs::create_dir_all(dir.parent().context("no parent directory")?)?;
        git(&repo, &["worktree", "prune"])?;
        let path = dir.to_str().context("the launcher's data path isn't valid UTF-8")?;
        git(&repo, &["worktree", "add", "--detach", path, target])?;
    }
    refresh_git(model);
    set_busy(model, key, "Building");
    rebuild_and_restart(model, key)
}

/// Build, then start the server and client 1 if they aren't running.
pub fn run(model: &Shared, key: &str) -> anyhow::Result<()> {
    rebuild_and_restart(model, key)?;
    let c = ctx(model, key)?;
    if c.clients.get(&1).copied().flatten().is_none() {
        launch_client(model, key, 1)?;
    }
    Ok(())
}

/// Build; if that produced new executables, restart whatever was running on them.
pub fn rebuild_and_restart(model: &Shared, key: &str) -> anyhow::Result<()> {
    let changed = build(model, key)?;
    let c = ctx(model, key)?;
    let was_running = c.server_pid.is_some() || c.clients.values().any(Option::is_some);
    if changed && was_running {
        set_busy(model, key, "Restarting");
        let clients = stop_all(model, key)?;
        start_server(model, key)?;
        for n in clients {
            launch_client(model, key, n)?;
        }
        notice(model, key, "Rebuilt and restarted");
    } else if !changed {
        notice(model, key, "Build is up to date");
    } else {
        notice(model, key, "Built");
    }
    Ok(())
}

/// Puts a fresh admin invite on the clipboard, for clients that predate `FIRESIDE_INVITE`.
pub fn copy_admin_invite(model: &Shared, key: &str) -> anyhow::Result<()> {
    let c = ctx(model, key)?;
    if c.server_pid.is_none() {
        set_busy(model, key, "Starting server");
        start_server(model, key)?;
    }
    let c = ctx(model, key)?;
    let fp = fingerprint(&c.dir.join("server"))?;
    let token = mint_admin_key(&c)?;
    lock(model).clipboard = Some(invite(c.saved.port, &fp, Some(&token)));
    notice(model, key, "Admin invite copied. Paste it into a client's Add server box (one use).");
    Ok(())
}

/// Stops everything and deletes the server data and client identities. Builds are kept.
pub fn reset(model: &Shared, key: &str) -> anyhow::Result<()> {
    stop_all(model, key)?;
    let c = ctx(model, key)?;
    std::fs::remove_dir_all(c.dir.join("server")).or_else(ignore_missing)?;
    for n in client_homes(&c.dir) {
        std::fs::remove_dir_all(c.dir.join(client_name(n))).or_else(ignore_missing)?;
    }
    update_saved(model, key, |s| {
        s.admin_given = false;
        s.port = 0;
    })?;
    lock(model).inst_mut(key).clients.clear();
    notice(model, key, "Server data and client identities deleted");
    Ok(())
}

fn ignore_missing(e: std::io::Error) -> std::io::Result<()> {
    if e.kind() == std::io::ErrorKind::NotFound { Ok(()) } else { Err(e) }
}

/// Stops every dev server and client the launcher started, in every worktree, removed ones too.
pub fn stop_everything(model: &Shared) {
    let running: Vec<(String, u32)> = {
        let m = lock(model);
        m.inst.iter().flat_map(|(key, inst)| inst.pids().map(move |pid| (key.clone(), pid))).collect()
    };
    for (key, pid) in running {
        kill(model, &key, pid);
    }
}

/// Background threads: a process scan every second, and git every ten seconds or when asked.
/// Git is the slow one, so it gets its own thread.
pub fn start_polling(model: Shared, git_now: Arc<AtomicBool>, repaint: impl Fn() + Send + Sync + 'static) {
    let repaint = Arc::new(repaint);
    {
        let (model, repaint) = (model.clone(), repaint.clone());
        std::thread::spawn(move || {
            let mut last: Option<Instant> = None;
            loop {
                if git_now.swap(false, Ordering::Relaxed) || last.is_none_or(|t| t.elapsed() > Duration::from_secs(10))
                {
                    refresh_git(&model);
                    last = Some(Instant::now());
                    repaint();
                }
                std::thread::sleep(Duration::from_millis(200));
            }
        });
    }
    std::thread::spawn(move || {
        let mut scanner = Scanner::new();
        loop {
            scanner.scan(&model);
            repaint();
            std::thread::sleep(Duration::from_secs(1));
        }
    });
}

pub fn log_path(model: &Shared, key: &str, name: &str) -> PathBuf {
    lock(model).dir(key).join("logs").join(name)
}

pub fn ago(time: SystemTime) -> String {
    let secs = SystemTime::now().duration_since(time).unwrap_or_default().as_secs();
    match secs {
        0..60 => "just now".into(),
        60..3600 => format!("{} min ago", secs / 60),
        3600..86400 => format!("{} h ago", secs / 3600),
        _ => format!("{} d ago", secs / 86400),
    }
}

pub fn built_at(saved: &Saved) -> Option<SystemTime> {
    saved.bin.as_deref()?.parse::<u64>().ok().map(|s| UNIX_EPOCH + Duration::from_secs(s))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A launcher with its data in a folder of its own.
    fn model(test: &str) -> Model {
        let root = std::env::temp_dir().join(format!("fireside-launcher-{test}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        Model::new(PathBuf::new(), root)
    }

    fn server(pid: u32) -> Running {
        Running { server: Some(pid), ..Default::default() }
    }

    #[test]
    fn a_folder_name_with_capitals_keeps_its_pids() {
        let mut m = model("capitals");
        let key = instance_key(Path::new("G:\\src\\Fireside"));
        let path = PathBuf::from("G:\\src\\Fireside");
        m.worktrees.push(Worktree { path, key: key.clone(), branch: String::new(), head: String::new(), info: None });
        let exe = m.dir(&key).join("bin").join("1").join(exe_name(CLIENT_EXE));
        let (found, _) = owner(&m.root.join("worktrees"), &exe).unwrap();
        note_running(&mut m, HashMap::from([(found, Running { server: Some(7), clients: BTreeMap::from([(1, 8)]) })]));
        assert_eq!(m.inst.len(), 1);
        assert_eq!(m.inst[&key].pids().collect::<Vec<_>>(), [8, 7]);
    }

    #[test]
    fn what_a_removed_worktree_left_running_can_be_stopped() {
        let mut m = model("removed");
        // Seen while its worktree was listed, and ended since.
        m.inst.insert("ended".into(), Inst { server_pid: Some(5), ..Default::default() });
        // Two that were running before the launcher opened. One's worktree is still there.
        let there = m.root.join("there");
        std::fs::create_dir_all(there.join(".git")).unwrap();
        for (key, worktree) in [("gone", m.root.join("gone")), ("elsewhere", there)] {
            let saved = Saved { worktree: worktree.display().to_string(), ..Default::default() };
            store_saved(&m.dir(key), &saved).unwrap();
        }
        note_running(&mut m, HashMap::from([("gone".into(), server(6)), ("elsewhere".into(), server(7))]));
        assert_eq!(m.inst.values().flat_map(Inst::pids).collect::<Vec<_>>(), [6]);
        let _ = std::fs::remove_dir_all(&m.root);
    }

    #[test]
    fn only_the_launchers_own_programs_are_killed() {
        let mut m = model("kill");
        let worktrees = m.root.join("worktrees");
        let exe = |folder: &str, name| worktrees.join(folder).join(exe_name(name));
        assert_eq!(owner(&worktrees, &exe("a-1", SERVER_EXE)), Some(("a-1".into(), true)));
        assert_eq!(owner(&worktrees, &exe("a-1", CLIENT_EXE)), Some(("a-1".into(), false)));
        assert_eq!(owner(&worktrees, &exe("a-1", "notepad")), None);
        assert_eq!(owner(&m.root.join("work"), &exe("a-1", SERVER_EXE)), None);
        // A pid that now belongs to another program: this one, which would end here.
        m.inst.insert("a-1".into(), Inst { server_pid: Some(std::process::id()), ..Default::default() });
        stop_everything(&Arc::new(Mutex::new(m)));
    }
}
