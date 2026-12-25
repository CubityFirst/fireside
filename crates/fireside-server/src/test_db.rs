//! Databases for tests: each has one of its own, in a folder that goes when the test is done.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::time::Duration;

use sqlx::SqlitePool;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use tokio::sync::OnceCell;

use crate::db::Db;

/// A folder of a test's own with a place for a database in it. Everything in it, and whatever else
/// is put beside the database, is removed once the guard has dropped and nothing has it open.
pub(crate) struct TempDb {
    dir: PathBuf,
    path: PathBuf,
}

impl TempDb {
    /// Without a database yet, for tests that make an older one first.
    pub(crate) fn empty() -> Self {
        let mut tag = [0u8; 8];
        getrandom::fill(&mut tag).unwrap();
        let dir = run().dir.join(hex::encode(tag));
        std::fs::create_dir(&dir).unwrap();
        Self { path: dir.join("server.db"), dir }
    }

    /// A new server's database. It's a copy of one that's made once, as going through every
    /// migration takes longer than most tests do.
    pub(crate) async fn open() -> (Db, Self) {
        static NEW: OnceCell<Vec<u8>> = OnceCell::const_new();
        let new = NEW.get_or_init(async || {
            let temp = Self::empty();
            let db = Db::open_unflushed(&temp.path).await.unwrap();
            // The last connection to close puts everything in the one file.
            db.close().await;
            assert!(!temp.path.with_extension("db-wal").exists());
            std::fs::read(&temp.path).unwrap()
        });
        let temp = Self::empty();
        std::fs::write(&temp.path, new.await).unwrap();
        (Db::open_unflushed(&temp.path).await.unwrap(), temp)
    }

    /// A database as it was with only those migrations `keep` says, given their versions. Close it
    /// before opening it as a [`Db`].
    pub(crate) async fn older(keep: impl Fn(i64) -> bool) -> (SqlitePool, Self) {
        let temp = Self::empty();
        let options = SqliteConnectOptions::new().filename(&temp.path).create_if_missing(true);
        let pool = SqlitePoolOptions::new().max_connections(1).connect_with(options).await.unwrap();
        let mut before = crate::migrations::all();
        before.migrations = before.migrations.iter().filter(|m| keep(m.version)).cloned().collect::<Vec<_>>().into();
        before.run(&pool).await.unwrap();
        (pool, temp)
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDb {
    fn drop(&mut self) {
        let _ = run().done.send(self.dir.clone());
    }
}

/// This run of the tests.
struct Run {
    /// Where its databases are.
    dir: PathBuf,
    /// Takes the folders of tests that are done.
    done: Sender<PathBuf>,
    /// Locked for as long as this process runs, however it ends.
    _alive: std::fs::File,
}

fn run() -> &'static Run {
    static RUN: OnceLock<Run> = OnceLock::new();
    RUN.get_or_init(|| {
        let all = std::env::temp_dir().join("fireside-server-tests");
        std::fs::create_dir_all(&all).unwrap();
        // One at a time, so nobody takes a run that's just starting for one that has ended.
        let turn = std::fs::File::create(all.join("lock")).unwrap();
        turn.lock().unwrap();
        remove_ended(&all);
        let mut tag = [0u8; 8];
        getrandom::fill(&mut tag).unwrap();
        let dir = all.join(hex::encode(tag));
        std::fs::create_dir(&dir).unwrap();
        let alive = std::fs::File::create(dir.join("lock")).unwrap();
        alive.lock().unwrap();
        let (done, folders) = channel();
        std::thread::spawn(move || remove(folders));
        Run { dir, done, _alive: alive }
    })
}

/// Removes what earlier runs left: the last few databases, or all of them if it was stopped.
fn remove_ended(all: &Path) {
    for run in std::fs::read_dir(all).unwrap().flatten() {
        let Ok(alive) = std::fs::File::open(run.path().join("lock")) else { continue };
        if alive.try_lock().is_ok() {
            drop(alive);
            let _ = std::fs::remove_dir_all(run.path());
        }
    }
}

/// Removes each folder, trying again while something in it is open. Windows doesn't remove open
/// files, and SQLite closes a database a moment after a test has ended.
fn remove(folders: Receiver<PathBuf>) {
    let mut left = Vec::new();
    loop {
        match folders.recv_timeout(Duration::from_millis(if left.is_empty() { 60_000 } else { 20 })) {
            Ok(dir) => left.push(dir),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        left.extend(folders.try_iter());
        left.retain(|dir: &PathBuf| std::fs::remove_dir_all(dir).is_err() && dir.exists());
    }
}
