//! Temporary test window for the GPU identity search.

#![windows_subsystem = "windows"]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, RichText};
use gpu_identity::{Paths, Report, expected_secs, human, search};

fn main() -> eframe::Result {
    // No console in a windowed app, so a panic would vanish silently: log it next to the exe.
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if let Ok(exe) = std::env::current_exe() {
            let line = format!("{:?}: {info}\n{}\n", std::time::SystemTime::now(), std::backtrace::Backtrace::force_capture());
            let _ = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(exe.with_extension("log"))
                .and_then(|mut f| std::io::Write::write_all(&mut f, line.as_bytes()));
        }
        default_hook(info);
    }));

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Fireside GPU identity (temporary)")
            .with_inner_size([560.0, 560.0])
            .with_min_inner_size([420.0, 420.0]),
        ..Default::default()
    };
    eframe::run_native("fireside-gpu-identity", options, Box::new(|_| Ok(Box::new(App::new()))))
}

/// Written by the search thread, read by the UI.
#[derive(Default)]
struct Run {
    running: bool,
    target: u8,
    gpu: Option<String>,
    self_test: Option<usize>,
    tried: u64,
    rate: f64,
    started: Option<Instant>,
    finished: Option<Instant>,
    error: Option<String>,
}

struct App {
    paths: Result<Paths, String>,
    uid: String,
    level: u8,
    target: u8,
    run: Arc<Mutex<Run>>,
    log: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    last_reload: Instant,
}

impl App {
    fn new() -> Self {
        let mut app = Self {
            paths: Paths::locate().map_err(|e| e.to_string()),
            uid: String::new(),
            level: 0,
            target: 0,
            run: Default::default(),
            log: Default::default(),
            stop: Default::default(),
            worker: None,
            last_reload: Instant::now(),
        };
        app.reload();
        app.target = app.level.saturating_add(2).min(64);
        app
    }

    /// Re-reads the level from disk, so changes from Fireside or the terminal tool show up.
    fn reload(&mut self) {
        self.last_reload = Instant::now();
        let Ok(paths) = &self.paths else { return };
        match paths.load_identity() {
            Ok(id) => {
                self.uid = id.uid().to_string();
                self.level = id.security_level();
            }
            Err(e) => self.paths = Err(format!("{e:#}")),
        }
    }

    fn running(&self) -> bool {
        self.run.lock().unwrap().running
    }

    fn start(&mut self, ctx: &egui::Context) {
        let Ok(paths) = self.paths.clone() else { return };
        self.stop.store(false, Ordering::Relaxed);
        let target = self.target;
        *self.run.lock().unwrap() = Run { running: true, target, started: Some(Instant::now()), ..Default::default() };
        self.push_log(format!("Started: level {} → {target}", self.level));

        let (run, log, stop, ctx) = (self.run.clone(), self.log.clone(), self.stop.clone(), ctx.clone());
        self.worker = Some(std::thread::spawn(move || {
            let result = search(&paths, target, &stop, |report| {
                let mut r = run.lock().unwrap();
                match report {
                    Report::Gpu(name) => r.gpu = Some(name),
                    Report::SelfTest(n) => r.self_test = Some(n),
                    Report::Improved { level, counter } => {
                        let elapsed = r.started.map(|s| human(s.elapsed().as_secs_f64())).unwrap_or_default();
                        log.lock().unwrap().push(format!("Level {level} found after {elapsed} (counter {counter}), saved"));
                    }
                    Report::Progress { tried, rate } => {
                        r.tried = tried;
                        r.rate = rate;
                    }
                }
                ctx.request_repaint();
            });
            let mut r = run.lock().unwrap();
            r.running = false;
            r.finished = Some(Instant::now());
            let line = match result {
                Ok(level) if level >= target => format!("Done: reached level {level}"),
                Ok(level) => format!("Stopped at level {level}"),
                Err(e) => {
                    r.error = Some(format!("{e:#}"));
                    format!("Failed: {e:#}")
                }
            };
            log.lock().unwrap().push(line);
            ctx.request_repaint();
        }));
    }

    fn push_log(&self, line: String) {
        self.log.lock().unwrap().push(line);
    }

    fn stop_and_join(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let running = self.running();
        // Cheap file read: picks up levels the search (or anything else) saved.
        if self.last_reload.elapsed() >= Duration::from_secs(1) {
            self.reload();
        }
        ctx.request_repaint_after(Duration::from_millis(500));

        egui::CentralPanel::default().show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 8.0;
            let paths = match &self.paths {
                Ok(paths) => paths.clone(),
                Err(e) => {
                    ui.colored_label(Color32::LIGHT_RED, format!("Can't load the identity: {e}"));
                    return;
                }
            };

            ui.label(RichText::new("Unique ID").small().weak());
            ui.label(RichText::new(&self.uid).monospace());
            ui.label(RichText::new(paths.identity.display().to_string()).small().weak());
            ui.add_space(6.0);
            ui.label(RichText::new("Security level").small().weak());
            ui.label(RichText::new(self.level.to_string()).size(36.0).strong());
            ui.separator();

            let min_target = self.level.saturating_add(1).min(64);
            self.target = self.target.clamp(min_target, 64);
            ui.horizontal(|ui| {
                ui.label("Improve to");
                ui.add_enabled_ui(!running, |ui| {
                    if ui.button(" − ").clicked() {
                        self.target = self.target.saturating_sub(1).max(min_target);
                    }
                    ui.label(RichText::new(format!("Level {}", self.target)).strong());
                    if ui.button(" + ").clicked() {
                        self.target = (self.target + 1).min(64);
                    }
                });
                ui.add_space(12.0);
                if running {
                    if ui.button("Stop").clicked() {
                        self.stop.store(true, Ordering::Relaxed);
                    }
                } else if ui.add_enabled(self.level < 64, egui::Button::new("Start on GPU")).clicked() {
                    self.start(&ctx);
                }
            });

            let run = self.run.lock().unwrap();
            if run.started.is_some() {
                egui::Grid::new("status").num_columns(2).spacing([16.0, 4.0]).show(ui, |ui| {
                    let row = |ui: &mut egui::Ui, k: &str, v: String| {
                        ui.label(RichText::new(k).weak());
                        ui.label(v);
                        ui.end_row();
                    };
                    row(ui, "State", if run.running { "Running".into() } else { "Idle".into() });
                    row(ui, "GPU", run.gpu.clone().unwrap_or_else(|| "starting…".into()));
                    if let Some(n) = run.self_test {
                        row(ui, "Self-test", format!("passed ({n} hits matched the CPU)"));
                    }
                    row(ui, "Speed", format!("{:.2} GH/s", run.rate / 1e9));
                    row(ui, "Tried", format!("{:.1} billion", run.tried as f64 / 1e9));
                    let end = run.finished.unwrap_or_else(Instant::now);
                    if let Some(started) = run.started {
                        row(ui, "Elapsed", human((end - started).as_secs_f64()));
                    }
                    if run.running && self.level < run.target {
                        let next = self.level + 1;
                        if let Some(secs) = expected_secs(next, run.rate) {
                            row(ui, format!("Avg. to level {next}").as_str(), human(secs));
                        }
                        if let Some(secs) = expected_secs(run.target, run.rate) {
                            row(ui, format!("Avg. to level {}", run.target).as_str(), human(secs));
                        }
                    }
                });
                if let Some(e) = &run.error {
                    ui.colored_label(Color32::LIGHT_RED, e);
                }
            }
            drop(run);

            ui.separator();
            ui.label(RichText::new("Log").small().weak());
            egui::ScrollArea::vertical().max_height(140.0).stick_to_bottom(true).show(ui, |ui| {
                for line in self.log.lock().unwrap().iter() {
                    ui.label(RichText::new(line).monospace().size(12.0));
                }
            });
            ui.separator();
            ui.label(
                RichText::new(
                    "Each level found is saved to identity.toml straight away. Fireside reads it only at startup, \
                     so restart Fireside to see the new level, and don't change your nickname or use \
                     \"Start improving\" in Fireside while this runs (that would overwrite it). Stop or close \
                     this window any time; starting again carries on where it left off.",
                )
                .small()
                .weak(),
            );
        });
    }

    fn on_exit(&mut self) {
        self.stop_and_join();
    }
}
