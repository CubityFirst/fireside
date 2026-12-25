//! Fireside launcher: one window for every git worktree of the repo, so you can see what each
//! agent's branch looks like without the clients fighting over one identity.
//!
//! For each worktree it builds the client and server, runs a local dev server on its own port,
//! and opens clients with their own identities (`FIRESIDE_HOME`). Servers and clients keep
//! running when the launcher closes, and it finds them again when it reopens.
//!
//! ```text
//! cargo run --release                      # the repo this tool lives in
//! cargo run --release -- G:\path\to\repo   # another checkout
//! ```

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod work;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, RichText};
use work::{Saved, Shared, Worktree, lock};

const GREEN: Color32 = Color32::from_rgb(90, 200, 120);
const AMBER: Color32 = Color32::from_rgb(230, 170, 60);
const RED: Color32 = Color32::from_rgb(235, 100, 90);

fn main() -> eframe::Result {
    // No console in release, so a panic would vanish silently: log it next to the exe.
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if let Ok(exe) = std::env::current_exe() {
            let line =
                format!("{:?}: {info}\n{}\n", std::time::SystemTime::now(), std::backtrace::Backtrace::force_capture());
            let _ = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(exe.with_extension("log"))
                .and_then(|mut f| std::io::Write::write_all(&mut f, line.as_bytes()));
        }
        default_hook(info);
    }));

    work::stop_inheriting_stdio();

    let repo = std::env::args_os()
        .nth(1)
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("FIRESIDE_REPO").map(PathBuf::from))
        .unwrap_or_else(|| {
            // tools/fireside-launcher → the repo root.
            Path::new(env!("CARGO_MANIFEST_DIR")).parent().and_then(Path::parent).unwrap().to_path_buf()
        });
    let root = directories::ProjectDirs::from("", "", "Fireside Launcher")
        .map(|d| d.data_local_dir().to_path_buf())
        .unwrap_or_else(|| std::env::temp_dir().join("fireside-launcher"));

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Fireside launcher")
            .with_inner_size([1100.0, 720.0])
            .with_min_inner_size([760.0, 460.0]),
        ..Default::default()
    };
    eframe::run_native(
        "fireside-launcher",
        options,
        Box::new(move |cc| {
            let model: Shared = Arc::new(std::sync::Mutex::new(work::Model::new(repo, root)));
            let git_now = Arc::new(AtomicBool::new(true));
            let ctx = cc.egui_ctx.clone();
            work::start_polling(model.clone(), git_now.clone(), move || ctx.request_repaint());
            let latest_key = work::latest_key(&model);
            Ok(Box::new(App {
                model,
                git_now,
                selected: None,
                select_when_listed: None,
                latest_key,
                tab: Tab::Changes,
                confirm_reset: None,
            }))
        }),
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Changes,
    Build,
    Server,
    Client(u32),
}

enum Action {
    Run,
    Build,
    StartServer,
    StopServer,
    Launch(u32),
    StopClient(u32),
    StopAll,
    CopyInvite,
    Reset,
    OpenFolder(PathBuf),
    GetLatest,
}

/// A worktree and its instance, copied out of the model so drawing doesn't hold the lock.
struct Row {
    wt: Worktree,
    saved: Saved,
    busy: Option<String>,
    error: Option<String>,
    notice: Option<String>,
    server: Option<u32>,
    clients: BTreeMap<u32, Option<u32>>,
}

impl Row {
    fn running_clients(&self) -> usize {
        self.clients.values().filter(|p| p.is_some()).count()
    }
}

struct App {
    model: Shared,
    git_now: Arc<AtomicBool>,
    selected: Option<String>,
    tab: Tab,
    /// Reset needs a second click within a few seconds.
    confirm_reset: Option<(String, Instant)>,
    /// A worktree to select once it shows up in the list (the "latest" one, after creating it).
    select_when_listed: Option<String>,
    /// Instance key of the launcher's own "latest" worktree.
    latest_key: String,
}

impl App {
    fn rows(&self) -> (Vec<Row>, PathBuf, String, Option<String>) {
        let m = lock(&self.model);
        let rows = m
            .worktrees
            .iter()
            .map(|wt| {
                let inst = m.inst.get(&wt.key);
                Row {
                    wt: wt.clone(),
                    saved: inst.map(|i| i.saved.clone()).unwrap_or_default(),
                    busy: inst.and_then(|i| i.busy.clone()),
                    error: inst.and_then(|i| i.error.clone()),
                    notice: inst.and_then(|i| i.notice.clone()),
                    server: inst.and_then(|i| i.server_pid),
                    clients: inst.map(|i| i.clients.clone()).unwrap_or_default(),
                }
            })
            .collect();
        (rows, m.repo.clone(), m.base.clone(), m.git_error.clone())
    }

    fn act(&mut self, key: &str, action: Action, ctx: &egui::Context) {
        let repaint = {
            let ctx = ctx.clone();
            move || ctx.request_repaint()
        };
        let m = &self.model;
        match action {
            Action::Run => work::spawn_op(m, key, "Building", repaint, work::run),
            Action::Build => work::spawn_op(m, key, "Building", repaint, work::rebuild_and_restart),
            Action::StartServer => work::spawn_op(m, key, "Starting server", repaint, work::start_server),
            Action::StopServer => work::spawn_op(m, key, "Stopping server", repaint, work::stop_server),
            Action::Launch(n) => {
                self.tab = Tab::Client(n);
                work::spawn_op(m, key, &format!("Launching {}", work::client_label(n)), repaint, move |m, k| {
                    work::launch_client(m, k, n)
                })
            }
            Action::StopClient(n) => {
                work::spawn_op(m, key, &format!("Stopping {}", work::client_label(n)), repaint, move |m, k| {
                    work::stop_client(m, k, n)
                })
            }
            Action::StopAll => work::spawn_op(m, key, "Stopping", repaint, |m, k| work::stop_all(m, k).map(drop)),
            Action::CopyInvite => work::spawn_op(m, key, "Creating invite", repaint, work::copy_admin_invite),
            Action::Reset => {
                self.tab = Tab::Changes;
                work::spawn_op(m, key, "Deleting data", repaint, work::reset)
            }
            Action::OpenFolder(path) => {
                let _ = std::process::Command::new("explorer").arg(path).spawn();
            }
            Action::GetLatest => {
                self.select_when_listed = Some(key.to_owned());
                self.tab = Tab::Build;
                work::spawn_op(m, key, "Fetching origin", repaint, work::get_latest)
            }
        }
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        if let Some(text) = lock(&self.model).clipboard.take() {
            ctx.copy_text(text);
        }
        let (rows, repo, base, git_error) = self.rows();
        if let Some(key) = self.select_when_listed.take() {
            if rows.iter().any(|r| r.wt.key == key) {
                self.selected = Some(key);
            } else {
                self.select_when_listed = Some(key);
            }
        }
        let (latest_busy, latest_error, anything) = {
            let m = lock(&self.model);
            let inst = m.inst.get(&self.latest_key);
            // Not only what's listed: servers and clients outlive a removed worktree.
            let anything = m.inst.values().any(|i| i.pids().next().is_some());
            (inst.and_then(|i| i.busy.clone()), inst.and_then(|i| i.error.clone()), anything)
        };
        if self.selected.as_ref().is_none_or(|k| !rows.iter().any(|r| &r.wt.key == k)) {
            self.selected = rows.first().map(|r| r.wt.key.clone());
        }
        let mut actions: Vec<(String, Action)> = Vec::new();
        let mut stop_everything = false;

        egui::Panel::top("top").show(ui, |ui| {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.heading("Fireside launcher");
                ui.label(RichText::new(repo.display().to_string()).weak());
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let stop = ui
                        .add_enabled(anything, egui::Button::new("Stop everything"))
                        .on_hover_text("Stop every dev server and client, also those of removed worktrees");
                    if stop.clicked() {
                        stop_everything = true;
                    }
                    if ui.button("Refresh").clicked() {
                        self.git_now.store(true, Ordering::Relaxed);
                    }
                    let get_latest =
                        ui.add_enabled(latest_busy.is_none(), egui::Button::new("Get latest")).on_hover_text(
                            "Fetch origin and build origin/main in the launcher's own \"latest\" worktree. \
                             It's reused each time, so later builds only compile what changed.",
                        );
                    if get_latest.clicked() {
                        actions.push((self.latest_key.clone(), Action::GetLatest));
                    }
                    if let Some(busy) = &latest_busy {
                        ui.label(format!("{busy}…"));
                        ui.spinner();
                    } else if let Some(e) = &latest_error {
                        ui.colored_label(RED, "Get latest failed").on_hover_text(e);
                    }
                });
            });
            ui.add_space(4.0);
        });

        egui::Panel::left("worktrees").resizable(true).default_size(290.0).min_size(220.0).show(ui, |ui| {
            if let Some(e) = &git_error {
                ui.colored_label(RED, e);
            }
            if rows.is_empty() && git_error.is_none() {
                ui.label(RichText::new("Reading worktrees…").weak());
            }
            egui::ScrollArea::vertical().show(ui, |ui| {
                for row in &rows {
                    self.list_row(ui, row);
                }
            });
        });

        egui::CentralPanel::default().show(ui, |ui| {
            let Some(row) = rows.iter().find(|r| Some(&r.wt.key) == self.selected.as_ref()) else { return };
            for action in self.details(ui, row, &base) {
                actions.push((row.wt.key.clone(), action));
            }
        });

        if stop_everything {
            let model = self.model.clone();
            std::thread::spawn(move || work::stop_everything(&model));
        }
        for (key, action) in actions {
            self.act(&key, action, &ctx);
        }
    }
}

fn dot(ui: &mut egui::Ui, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(10.0, 10.0), egui::Sense::hover());
    ui.painter().circle_filled(rect.center(), 4.0, color);
}

impl App {
    fn list_row(&mut self, ui: &mut egui::Ui, row: &Row) {
        let selected = self.selected.as_deref() == Some(row.wt.key.as_str());
        let color = if row.error.is_some() {
            RED
        } else if row.busy.is_some() {
            AMBER
        } else if row.server.is_some() {
            GREEN
        } else {
            Color32::GRAY
        };
        let mut summary = Vec::new();
        if let Some(busy) = &row.busy {
            summary.push(format!("{busy}…"));
        }
        if row.server.is_some() {
            summary.push(format!("{} running", plural(row.running_clients(), "client")));
        }
        if let Some(info) = &row.wt.info {
            if !info.ahead.is_empty() {
                summary.push(format!("{} ahead", plural(info.ahead.len(), "commit")));
            }
            if !info.status.is_empty() {
                summary.push(format!("{} changed", plural(info.status.len(), "file")));
            }
        }
        let response = egui::Frame::new()
            .inner_margin(egui::Margin::symmetric(8, 6))
            .corner_radius(6.0)
            .fill(if selected { ui.visuals().selection.bg_fill.gamma_multiply(0.35) } else { Color32::TRANSPARENT })
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    dot(ui, color);
                    ui.label(RichText::new(&row.wt.branch).strong());
                });
                let sub = if summary.is_empty() { "idle".to_owned() } else { summary.join(" · ") };
                ui.label(RichText::new(sub).small().weak());
            })
            .response
            .interact(egui::Sense::click());
        if response.clicked() {
            self.selected = Some(row.wt.key.clone());
            self.tab = Tab::Changes;
        }
        if response.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
    }

    fn details(&mut self, ui: &mut egui::Ui, row: &Row, base: &str) -> Vec<Action> {
        let mut out = Vec::new();
        let idle = row.busy.is_none();

        ui.horizontal(|ui| {
            ui.heading(&row.wt.branch);
            if let Some(info) = &row.wt.info {
                ui.label(RichText::new(format!("{} {}", row.wt.head, info.subject)).weak());
            }
        });
        ui.horizontal(|ui| {
            ui.label(RichText::new(row.wt.path.display().to_string()).small().weak());
            if ui.small_button("Open folder").clicked() {
                out.push(Action::OpenFolder(row.wt.path.clone()));
            }
        });
        ui.add_space(6.0);

        ui.horizontal_wrapped(|ui| {
            ui.add_enabled_ui(idle, |ui| {
                let run = ui
                    .add(egui::Button::new(RichText::new("▶ Run").strong()))
                    .on_hover_text("Build, start the dev server, and open client 1");
                if run.clicked() {
                    out.push(Action::Run);
                }
                let build_label = if row.server.is_some() { "Rebuild & restart" } else { "Build" };
                if ui
                    .button(build_label)
                    .on_hover_text("cargo build in the worktree; restarts what's running if anything changed")
                    .clicked()
                {
                    out.push(Action::Build);
                }
                ui.separator();
                if row.server.is_some() {
                    if ui.button("Stop server").clicked() {
                        out.push(Action::StopServer);
                    }
                } else if ui.add_enabled(row.saved.bin.is_some(), egui::Button::new("Start server")).clicked() {
                    out.push(Action::StartServer);
                }
                let next = row.clients.keys().max().copied().unwrap_or(0) + 1;
                if ui
                    .add_enabled(row.saved.bin.is_some(), egui::Button::new("+ New client"))
                    .on_hover_text("Another client with its own identity, e.g. to test DMs or voice")
                    .clicked()
                {
                    out.push(Action::Launch(next));
                }
                let me_running = row.clients.get(&work::MAIN_CLIENT).copied().flatten().is_some();
                if ui
                    .add_enabled(row.saved.bin.is_some() && !me_running, egui::Button::new("Open as me"))
                    .on_hover_text(
                        "A client signed in with your main Fireside identity, copied fresh from your config \
                         folder each launch so level improvements show up. Nothing is written back to your real \
                         settings or server list.\n\nOne identity can only be connected to a server once, so \
                         don't also join this dev server with it from your normal Fireside: the two would keep \
                         replacing each other's connection.",
                    )
                    .clicked()
                {
                    out.push(Action::Launch(work::MAIN_CLIENT));
                }
                let anything = row.server.is_some() || row.running_clients() > 0;
                if ui.add_enabled(anything, egui::Button::new("Stop all")).clicked() {
                    out.push(Action::StopAll);
                }
                ui.separator();
                if ui
                    .add_enabled(row.saved.bin.is_some(), egui::Button::new("Copy admin invite"))
                    .on_hover_text(
                        "A one-use invite with an admin key, for clients built before FIRESIDE_INVITE existed",
                    )
                    .clicked()
                {
                    out.push(Action::CopyInvite);
                }
                let confirming = self
                    .confirm_reset
                    .as_ref()
                    .is_some_and(|(k, t)| k == &row.wt.key && t.elapsed() < Duration::from_secs(4));
                let reset = if confirming {
                    egui::Button::new(RichText::new("Click again to delete").color(RED))
                } else {
                    egui::Button::new("Reset data")
                };
                if ui
                    .add(reset)
                    .on_hover_text("Stop everything and delete this worktree's server data and client identities")
                    .clicked()
                {
                    if confirming {
                        self.confirm_reset = None;
                        out.push(Action::Reset);
                    } else {
                        self.confirm_reset = Some((row.wt.key.clone(), Instant::now()));
                    }
                }
            });
            if let Some(busy) = &row.busy {
                ui.spinner();
                ui.label(format!("{busy}…"));
            }
        });

        if let Some(e) = &row.error {
            ui.add_space(4.0);
            ui.colored_label(RED, e);
        } else if let Some(n) = &row.notice {
            ui.add_space(4.0);
            ui.label(RichText::new(n).color(GREEN));
        }
        ui.add_space(6.0);

        egui::Grid::new("status").num_columns(2).spacing([16.0, 4.0]).show(ui, |ui| {
            ui.label(RichText::new("Build").weak());
            ui.label(match work::built_at(&row.saved) {
                Some(t) => format!("built {}", work::ago(t)),
                None => "not built yet".into(),
            });
            ui.end_row();
            ui.label(RichText::new("Dev server").weak());
            ui.horizontal(|ui| {
                dot(ui, if row.server.is_some() { GREEN } else { Color32::GRAY });
                match (row.server, row.saved.port) {
                    (Some(pid), port) => ui.label(format!("127.0.0.1:{port}  (pid {pid})")),
                    (None, 0) => ui.label("stopped"),
                    (None, port) => ui.label(format!("stopped (port {port})")),
                };
            });
            ui.end_row();
            for (n, pid) in &row.clients {
                let name = if *n == work::MAIN_CLIENT { "You".to_owned() } else { format!("Client {n}") };
                ui.label(RichText::new(name).weak());
                ui.horizontal(|ui| {
                    dot(ui, if pid.is_some() { GREEN } else { Color32::GRAY });
                    ui.add_enabled_ui(idle, |ui| match pid {
                        Some(pid) => {
                            ui.label(format!("running (pid {pid})"));
                            if ui.small_button("Stop").clicked() {
                                out.push(Action::StopClient(*n));
                            }
                        }
                        None => {
                            ui.label("stopped");
                            if ui.add_enabled(row.saved.bin.is_some(), egui::Button::new("Launch").small()).clicked() {
                                out.push(Action::Launch(*n));
                            }
                        }
                    });
                });
                ui.end_row();
            }
        });

        ui.add_space(8.0);
        ui.horizontal(|ui| {
            ui.selectable_value(&mut self.tab, Tab::Changes, "Changes");
            ui.selectable_value(&mut self.tab, Tab::Build, "Build log");
            ui.selectable_value(&mut self.tab, Tab::Server, "Server log");
            for n in row.clients.keys() {
                let name = if *n == work::MAIN_CLIENT { "Your log".to_owned() } else { format!("Client {n} log") };
                ui.selectable_value(&mut self.tab, Tab::Client(*n), name);
            }
        });
        ui.separator();

        let key = &row.wt.key;
        match self.tab {
            Tab::Changes => changes(ui, row, base),
            Tab::Build => log_view(ui, &work::log_path(&self.model, key, "build.log")),
            Tab::Server => log_view(ui, &work::log_path(&self.model, key, "server.log")),
            Tab::Client(n) => log_view(ui, &work::log_path(&self.model, key, &format!("{}.log", work::client_name(n)))),
        }
        out
    }
}

fn changes(ui: &mut egui::Ui, row: &Row, base: &str) {
    let Some(info) = &row.wt.info else {
        ui.label(RichText::new("Reading git…").weak());
        return;
    };
    egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
        let mono = |s: &str| RichText::new(s).monospace().size(12.0);
        ui.label(RichText::new(format!("Commits not on {base}")).strong());
        if info.ahead.is_empty() {
            ui.label(RichText::new("none").weak());
        }
        for line in &info.ahead {
            ui.label(mono(line));
        }
        ui.add_space(8.0);
        ui.label(RichText::new("Uncommitted").strong());
        if info.status.is_empty() {
            ui.label(RichText::new("clean").weak());
        }
        for line in &info.status {
            ui.label(mono(line));
        }
        ui.add_space(8.0);
        ui.label(RichText::new(format!("Diff since {base} (committed and uncommitted)")).strong());
        if info.diffstat.trim().is_empty() {
            ui.label(RichText::new("no changes").weak());
        } else {
            ui.label(mono(info.diffstat.trim_end()));
        }
    });
}

fn log_view(ui: &mut egui::Ui, path: &Path) {
    let text = work::read_log(path);
    if text.is_empty() {
        ui.label(RichText::new("Nothing logged yet.").weak());
        return;
    }
    egui::ScrollArea::both().auto_shrink([false, false]).stick_to_bottom(true).show(ui, |ui| {
        ui.label(RichText::new(strip_ansi(&text)).monospace().size(12.0));
    });
}

/// Logs come from programs that may colour their output; show them plain.
fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' && chars.peek() == Some(&'[') {
            chars.next();
            for c in chars.by_ref() {
                if c.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn plural(n: usize, word: &str) -> String {
    if n == 1 { format!("1 {word}") } else { format!("{n} {word}s") }
}
