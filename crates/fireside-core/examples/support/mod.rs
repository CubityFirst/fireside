//! What the end-to-end examples share: a server of their own, a client without sound, and somebody
//! on IRC.
#![allow(dead_code)] // No example needs all of it.

use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command as Process, Stdio};
use std::sync::{Mutex, mpsc};
use std::time::{Duration, Instant};

use anyhow::{Context, ensure};
use fireside_core::{AudioConfig, AudioDevice, CoreConfig, CoreHandle, Event, store};

mod whole;

pub use whole::Whole;

pub const TIMEOUT: Duration = Duration::from_secs(15);

/// A server on this machine, stopped when dropped.
pub struct Server {
    exe: PathBuf,
    data: PathBuf,
    irc: u16,
    child: Option<Child>,
}

impl Server {
    /// One called `name` on `port`, with IRC on the TCP port after it and IRC over TLS on the next.
    pub fn new(exe: &Path, dir: &Path, name: &str, port: u16) -> anyhow::Result<Self> {
        Self::with_config(exe, dir, port + 1, &config_for(name, port, port + 1, port + 2))
    }

    /// One with this `config.toml`, which has IRC without TLS on `irc`.
    pub fn with_config(exe: &Path, dir: &Path, irc: u16, config: &str) -> anyhow::Result<Self> {
        let data = dir.join("server");
        std::fs::create_dir_all(&data)?;
        std::fs::write(data.join("config.toml"), config)?;
        Ok(Self { exe: exe.to_path_buf(), data, irc, child: None })
    }

    pub fn start(&mut self) -> anyhow::Result<()> {
        let log = std::fs::File::options().create(true).append(true).open(self.data.join("server.log"))?;
        let child = Process::new(&self.exe)
            .arg("--data")
            .arg(&self.data)
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log)
            .spawn()
            .context("starting the server")?;
        println!("[server] pid {}, IRC on port {}", child.id(), self.irc);
        self.child = Some(child);
        // It listens for IRC last.
        let deadline = Instant::now() + TIMEOUT;
        while TcpStream::connect(("127.0.0.1", self.irc)).is_err() {
            ensure!(Instant::now() < deadline, "the server didn't start");
            std::thread::sleep(Duration::from_millis(50));
        }
        Ok(())
    }

    pub fn stop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    /// Runs one of the server's commands and returns what it printed.
    pub fn command(&self, args: &[&str]) -> anyhow::Result<String> {
        let out = Process::new(&self.exe).arg("--data").arg(&self.data).args(args).stderr(Stdio::inherit()).output()?;
        let said = String::from_utf8(out.stdout)?;
        ensure!(out.status.success(), "{args:?} failed: {said}");
        Ok(said)
    }

    /// A one-time key for the Admin role.
    pub fn admin_key(&self) -> anyhow::Result<String> {
        let said = self.command(&["token"])?;
        said.lines().next().and_then(|l| l.split_whitespace().last()).map(str::to_owned).context("no key printed")
    }

    /// Signs in to IRC as `uid`, with these capabilities.
    pub fn irc(&self, uid: &str, caps: &str) -> anyhow::Result<Irc> {
        let said = self.command(&["irc", "password", uid])?;
        let password = said.lines().find_map(|l| l.strip_prefix("    ")).context("no password printed")?;
        let stream = TcpStream::connect(("127.0.0.1", self.irc))?;
        stream.set_read_timeout(Some(TIMEOUT))?;
        let mut irc = Irc { writer: stream.try_clone()?, reader: BufReader::new(stream) };
        irc.line(&format!("PASS {password}"))?;
        if !caps.is_empty() {
            irc.line(&format!("CAP REQ :{caps}"))?;
            irc.line("CAP END")?;
        }
        irc.line("NICK me")?;
        irc.line("USER me 0 * :me")?;
        Ok(irc)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop();
    }
}

pub fn config_for(name: &str, port: u16, irc: u16, irc_tls: u16) -> String {
    format!(
        "name = \"{name}\"\nbind = \"127.0.0.1:{port}\"\npublic_address = \"127.0.0.1:{port}\"\n\n[irc]\nenabled = true\n\
         tls_bind = \"127.0.0.1:{irc_tls}\"\nplain_bind = \"127.0.0.1:{irc}\"\n"
    )
}

pub struct Irc {
    writer: TcpStream,
    reader: BufReader<TcpStream>,
}

impl Irc {
    pub fn line(&mut self, line: &str) -> anyhow::Result<()> {
        Ok(self.writer.write_all(format!("{line}\r\n").as_bytes())?)
    }

    /// Reads until a line with `wanted` in it.
    pub fn until(&mut self, wanted: &str) -> anyhow::Result<String> {
        loop {
            let mut line = String::new();
            let read = self.reader.read_line(&mut line).with_context(|| format!("[irc] waiting for {wanted}"))?;
            ensure!(read > 0, "[irc] closed waiting for {wanted}");
            let line = line.trim_end();
            if let Some(token) = line.strip_prefix("PING") {
                self.line(&format!("PONG{token}"))?;
            }
            if line.contains(wanted) {
                println!("[irc] << {line}");
                return Ok(line.to_owned());
            }
        }
    }
}

/// How to start a client as whoever `dir` holds, called `nickname`, and their UID. They're deafened,
/// and no microphone or speakers are opened.
pub fn config(nickname: &str, dir: &Path) -> anyhow::Result<(CoreConfig, String)> {
    let paths = store::Paths { dir: dir.to_path_buf() };
    let mut identity = store::load_or_create_identity(&paths.identity())?;
    identity.nickname = nickname.to_owned();
    identity.save(&paths.identity())?;
    let uid = identity.uid().to_string();
    let nothing: Option<AudioDevice> = Some("no such device".into());
    let audio =
        AudioConfig { input_device: nothing.clone(), output_device: nothing, output_volume: 0.0, ..Default::default() };
    Ok((CoreConfig { identity, paths, auto_update_check: false, self_mute: true, self_deaf: true, audio }, uid))
}

/// Starts a client with [`config`]. It's told of whole conversations, however little changed.
pub fn client(nickname: &str, dir: &Path) -> anyhow::Result<(CoreHandle, mpsc::Receiver<Event>, String)> {
    let (config, uid) = config(nickname, dir)?;
    let (tx, rx) = mpsc::channel();
    let whole = Mutex::new(Whole::default());
    Ok((fireside_core::start(config, move |e| drop(tx.send(whole.lock().unwrap().of(e)))), rx, uid))
}

pub fn ok(what: &str) {
    println!("ok: {what}");
}
