//! Self-updates from GitHub Releases, for the client ([`CLIENT`]) and the server ([`SERVER`]).
//!
//! The release workflow (`.github/workflows/release.yml`) uploads, for every target:
//!
//! - `fireside-<target>[.exe]`: the client
//! - `fireside-server-<target>[.exe]`: the server
//! - `fireside-web.tar.gz`: the browser client, one build for every platform ([`WEB_APP`])
//! - `SHA256SUMS`: checksums for every asset
//!
//! An update downloads the binary for this build's target triple, checks it against `SHA256SUMS`,
//! and swaps it in for the running executable with `self-replace`. The new version runs after a
//! restart. A server that serves the browser client fetches that too ([`download_web_app`]) and
//! puts it in place itself.
//!
//! The checksum guards against corrupt or truncated downloads. It doesn't protect against a
//! compromised GitHub account, since the sums come from the same release; signed releases are on
//! the roadmap.

use std::io::Read;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, anyhow, bail};
use serde::Deserialize;
use sha2::{Digest, Sha256};

/// `owner/name` of the upstream repository.
pub const REPO: &str = "CubityFirst/fireside";
/// Target triple this binary was built for (set by `build.rs`).
pub const TARGET: &str = env!("FIRESIDE_TARGET");
/// Version of this build.
pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");
/// Release asset name prefix of the client.
pub const CLIENT: &str = "fireside";
/// Release asset name prefix of the server.
pub const SERVER: &str = "fireside-server";
/// Release asset holding the browser client: a gzipped tar of the folder `tools/build-web.sh`
/// makes, the same for every platform.
pub const WEB_APP: &str = "fireside-web.tar.gz";
/// Refuse downloads larger than this.
const MAX_DOWNLOAD: u64 = 256 * 1024 * 1024;

/// A newer release that has a binary for this platform.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    pub version: String,
    pub tag: String,
    /// Release page, for showing notes.
    pub page_url: String,
    asset_name: String,
    asset_url: String,
    sums_url: String,
    /// Where [`WEB_APP`] downloads from, if the release has it.
    web_app_url: Option<String>,
}

/// Name of the release asset of `binary` ([`CLIENT`] or [`SERVER`]) for this platform.
pub fn asset_name(binary: &str) -> String {
    if cfg!(windows) { format!("{binary}-{TARGET}.exe") } else { format!("{binary}-{TARGET}") }
}

/// Whether to check for updates automatically. Off in debug builds (you're running from source)
/// unless `FIRESIDE_UPDATE_CHECK=1`; `FIRESIDE_NO_UPDATE_CHECK=1` turns it off everywhere.
pub fn auto_check_enabled() -> bool {
    let flag = |name: &str| std::env::var(name).is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
    if flag("FIRESIDE_NO_UPDATE_CHECK") {
        return false;
    }
    !cfg!(debug_assertions) || flag("FIRESIDE_UPDATE_CHECK")
}

#[derive(Deserialize)]
struct GhRelease {
    tag_name: String,
    html_url: String,
    draft: bool,
    prerelease: bool,
    assets: Vec<GhAsset>,
}

#[derive(Deserialize)]
struct GhAsset {
    name: String,
    browser_download_url: String,
    size: u64,
}

fn agent() -> anyhow::Result<ureq::Agent> {
    // Same rustls + ring stack the QUIC side uses, with Mozilla's root store.
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let tls = ureq::tls::TlsConfig::builder()
        .provider(ureq::tls::TlsProvider::Rustls)
        .unversioned_rustls_crypto_provider(provider)
        .build();
    let config = ureq::Agent::config_builder()
        .tls_config(tls)
        .user_agent(format!("fireside-updater/{CURRENT_VERSION}"))
        .timeout_global(Some(std::time::Duration::from_secs(300)))
        .build();
    Ok(config.into())
}

/// Asks GitHub for the latest release. Returns it if it's newer than this build and has `binary`
/// ([`CLIENT`] or [`SERVER`]) for this platform. Blocking.
pub fn check(binary: &str) -> anyhow::Result<Option<Release>> {
    let url = format!("https://api.github.com/repos/{REPO}/releases/latest");
    let mut response =
        agent()?.get(&url).header("Accept", "application/vnd.github+json").call().map_err(|e| match e {
            ureq::Error::StatusCode(404) => anyhow!("no releases published yet"),
            e => anyhow!(e).context("checking for updates"),
        })?;
    let release: GhRelease = response.body_mut().read_json().context("reading release info")?;
    newer(release, binary, &parse_version(CURRENT_VERSION)?)
}

/// `release` as an update for `binary`, if it's published, newer than `current` and has `binary`
/// for this platform.
fn newer(release: GhRelease, binary: &str, current: &semver::Version) -> anyhow::Result<Option<Release>> {
    if release.draft || release.prerelease {
        return Ok(None);
    }

    let latest = parse_version(&release.tag_name)?;
    if latest <= *current {
        return Ok(None);
    }
    let name = asset_name(binary);
    let Some(asset) = release.assets.iter().find(|a| a.name == name) else {
        tracing::warn!("release {} has no {name}; skipping", release.tag_name);
        return Ok(None);
    };
    let web_app = release.assets.iter().find(|a| a.name == WEB_APP);
    for asset in [Some(asset), web_app].into_iter().flatten() {
        if asset.size > MAX_DOWNLOAD {
            bail!("release asset {} is unexpectedly large ({} bytes)", asset.name, asset.size);
        }
    }
    let sums = release
        .assets
        .iter()
        .find(|a| a.name == "SHA256SUMS")
        .ok_or_else(|| anyhow!("release {} has no SHA256SUMS", release.tag_name))?;
    Ok(Some(Release {
        version: latest.to_string(),
        asset_name: asset.name.clone(),
        asset_url: asset.browser_download_url.clone(),
        sums_url: sums.browser_download_url.clone(),
        web_app_url: web_app.map(|a| a.browser_download_url.clone()),
        tag: release.tag_name,
        page_url: release.html_url,
    }))
}

/// Downloads the release asset `name` from `url` and checks it against the release's
/// `SHA256SUMS`.
fn download(agent: &ureq::Agent, release: &Release, name: &str, url: &str) -> anyhow::Result<Vec<u8>> {
    let sums = agent
        .get(&release.sums_url)
        .call()
        .context("downloading SHA256SUMS")?
        .body_mut()
        .with_config()
        .limit(1024 * 1024)
        .read_to_string()?;
    let expected = expected_sum(&sums, name).ok_or_else(|| anyhow!("SHA256SUMS has no entry for {name}"))?;

    let mut bytes = Vec::new();
    agent
        .get(url)
        .call()
        .with_context(|| format!("downloading {name}"))?
        .body_mut()
        .as_reader()
        .take(MAX_DOWNLOAD + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_DOWNLOAD {
        bail!("download exceeded {MAX_DOWNLOAD} bytes");
    }
    let actual = hex::encode(Sha256::digest(&bytes));
    if !actual.eq_ignore_ascii_case(&expected) {
        bail!("checksum mismatch for {name} (expected {expected}, got {actual})");
    }
    Ok(bytes)
}

/// Downloads and verifies the release's browser client ([`WEB_APP`]), a gzipped tar of the site
/// folder. `None` if the release has none. Blocking. Unpacking it is the caller's job.
pub fn download_web_app(release: &Release) -> anyhow::Result<Option<Vec<u8>>> {
    let Some(url) = &release.web_app_url else {
        return Ok(None);
    };
    download(&agent()?, release, WEB_APP, url).map(Some)
}

/// Downloads, verifies and installs `release` over the running executable. Blocking. The new
/// version takes effect after [`restart`].
pub fn install(release: &Release) -> anyhow::Result<()> {
    let bytes = download(&agent()?, release, &release.asset_name, &release.asset_url)?;

    // Once replaced, Linux reports the running executable as "<path> (deleted)", so remember
    // where it is for `restart`.
    let exe = std::env::current_exe().context("finding the running executable")?;
    let staged = staging_path(&release.version);
    write_new(&staged, &bytes).with_context(|| format!("writing {}", staged.display()))?;
    let result = self_replace::self_replace(&staged).context("replacing the running executable");
    let _ = std::fs::remove_file(&staged);
    result?;
    let _ = INSTALLED_EXE.set(exe);
    tracing::info!("installed {} from Fireside {}", release.asset_name, release.version);
    Ok(())
}

/// Path of the executable [`install`] replaced.
static INSTALLED_EXE: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// Creates `path` afresh (never reusing a file or link someone else left there) with `bytes`,
/// executable on Unix.
fn write_new(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o755);
    let mut file = options.open(path)?;
    let result = file.write_all(bytes);
    drop(file);
    if result.is_err() {
        // Ours, so a retry can create it again.
        let _ = std::fs::remove_file(path);
    }
    result
}

/// The executable to relaunch: the one [`install`] replaced, else the running one.
fn executable() -> std::io::Result<PathBuf> {
    INSTALLED_EXE.get().cloned().map_or_else(std::env::current_exe, Ok)
}

/// Starts the (updated) executable with the same arguments and exits this process.
pub fn restart() -> ! {
    // On Unix, become the new version in place: same process id, so a service manager like
    // systemd sees the server keep running rather than exit.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        match executable() {
            Ok(exe) => {
                let e = std::process::Command::new(exe).args(std::env::args_os().skip(1)).exec();
                tracing::error!("couldn't relaunch: {e}");
            }
            Err(e) => tracing::error!("couldn't find the executable: {e}"),
        }
        std::process::exit(1)
    }
    #[cfg(not(unix))]
    match executable() {
        Ok(exe) => {
            if let Err(e) = std::process::Command::new(exe).args(std::env::args_os().skip(1)).spawn() {
                tracing::error!("couldn't relaunch: {e}");
            }
            std::process::exit(0)
        }
        Err(e) => {
            tracing::error!("couldn't find the executable: {e}");
            std::process::exit(1)
        }
    }
}

fn staging_path(version: &str) -> PathBuf {
    let suffix = if cfg!(windows) { ".exe" } else { "" };
    std::env::temp_dir().join(format!("fireside-update-{version}-{}{suffix}", std::process::id()))
}

fn parse_version(s: &str) -> anyhow::Result<semver::Version> {
    semver::Version::parse(s.trim().trim_start_matches('v')).with_context(|| format!("bad version '{s}'"))
}

/// Finds `name` in `sha256sum`-style output (`<hex>  <name>`, optionally `*<name>`).
fn expected_sum(sums: &str, name: &str) -> Option<String> {
    sums.lines().find_map(|line| {
        let (hash, file) = line.trim().split_once(char::is_whitespace)?;
        (file.trim().trim_start_matches('*') == name).then(|| hash.to_owned())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sums_lookup_matches_exact_names() {
        let sums = "abc123  fireside-x86_64-pc-windows-msvc.exe\ndef456 *fireside-x86_64-unknown-linux-gnu\n";
        assert_eq!(expected_sum(sums, "fireside-x86_64-pc-windows-msvc.exe").as_deref(), Some("abc123"));
        assert_eq!(expected_sum(sums, "fireside-x86_64-unknown-linux-gnu").as_deref(), Some("def456"));
        assert_eq!(expected_sum(sums, "fireside"), None);
    }

    #[test]
    fn versions_accept_a_v_prefix() {
        assert!(parse_version("v0.2.0").unwrap() > parse_version("0.1.9").unwrap());
        assert!(parse_version("nonsense").is_err());
    }

    /// Hits the real GitHub API: `cargo test -p fireside-core -- --ignored live_check`.
    #[test]
    #[ignore = "needs network"]
    fn live_check() {
        match check(CLIENT) {
            Ok(release) => println!("latest newer release: {release:?}"),
            Err(e) if e.to_string().contains("no releases published yet") => println!("{e}"),
            Err(e) => panic!("{e:#}"),
        }
    }

    #[test]
    fn asset_names_carry_the_target() {
        assert!(asset_name(CLIENT).starts_with("fireside-") && asset_name(CLIENT).contains(TARGET));
        assert!(asset_name(SERVER).starts_with("fireside-server-") && asset_name(SERVER).contains(TARGET));
    }

    fn gh(tag: &str, assets: &[&str]) -> GhRelease {
        GhRelease {
            tag_name: tag.to_owned(),
            html_url: format!("https://example.invalid/releases/{tag}"),
            draft: false,
            prerelease: false,
            assets: assets
                .iter()
                .map(|name| GhAsset {
                    name: (*name).to_owned(),
                    browser_download_url: format!("https://example.invalid/{name}"),
                    size: 1,
                })
                .collect(),
        }
    }

    #[test]
    fn a_release_offers_the_web_app_when_it_has_one() {
        let current = parse_version("0.1.0").unwrap();
        let server = asset_name(SERVER);
        let with = newer(gh("v0.2.0", &[&server, WEB_APP, "SHA256SUMS"]), SERVER, &current).unwrap().unwrap();
        assert_eq!(with.web_app_url.as_deref(), Some("https://example.invalid/fireside-web.tar.gz"));
        let without = newer(gh("v0.2.0", &[&server, "SHA256SUMS"]), SERVER, &current).unwrap().unwrap();
        assert_eq!(without.web_app_url, None);
        // The web app alone isn't an update: there's no server to install with it.
        assert_eq!(newer(gh("v0.2.0", &[WEB_APP, "SHA256SUMS"]), SERVER, &current).unwrap(), None);
        assert_eq!(newer(gh("v0.1.0", &[&server, WEB_APP, "SHA256SUMS"]), SERVER, &current).unwrap(), None);
    }

    /// Serves `files` by name over plain HTTP on a loopback port for the rest of the test run.
    /// Returns the base URL.
    fn serve(files: Vec<(&'static str, Vec<u8>)>) -> String {
        use std::io::Write;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let mut request = Vec::new();
                let mut buf = [0u8; 1024];
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => request.extend_from_slice(&buf[..n]),
                    }
                }
                let request = String::from_utf8_lossy(&request);
                let path = request.split_whitespace().nth(1).unwrap_or_default();
                let body = files.iter().find(|(name, _)| path == format!("/{name}")).map(|(_, body)| body);
                let status = if body.is_some() { "200 OK" } else { "404 Not Found" };
                let length = body.map_or(0, Vec::len);
                let head = format!("HTTP/1.1 {status}\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n");
                let _ = stream.write_all(head.as_bytes());
                if let Some(body) = body {
                    let _ = stream.write_all(body);
                }
            }
        });
        base
    }

    fn release_at(base: &str, web_app: bool) -> Release {
        Release {
            version: "0.2.0".into(),
            tag: "v0.2.0".into(),
            page_url: format!("{base}/release"),
            asset_name: asset_name(SERVER),
            asset_url: format!("{base}/{}", asset_name(SERVER)),
            sums_url: format!("{base}/SHA256SUMS"),
            web_app_url: web_app.then(|| format!("{base}/{WEB_APP}")),
        }
    }

    #[test]
    fn the_web_app_downloads_only_when_its_checksum_matches() {
        let app = b"stands in for a tarball".to_vec();
        let sums = format!("{}  {WEB_APP}\n", hex::encode(Sha256::digest(&app)));
        let base = serve(vec![("SHA256SUMS", sums.into_bytes()), (WEB_APP, app.clone())]);
        assert_eq!(download_web_app(&release_at(&base, true)).unwrap(), Some(app));
        // A release without one has nothing to fetch, and nothing is asked for.
        assert_eq!(download_web_app(&release_at("http://127.0.0.1:1", false)).unwrap(), None);

        let sums = format!("{}  {WEB_APP}\n", "0".repeat(64));
        let base = serve(vec![("SHA256SUMS", sums.into_bytes()), (WEB_APP, b"tampered with".to_vec())]);
        let err = download_web_app(&release_at(&base, true)).unwrap_err();
        assert!(err.to_string().contains("checksum mismatch"), "{err:#}");

        // No entry in SHA256SUMS: nothing vouches for the download.
        let base = serve(vec![("SHA256SUMS", b"abc123  something-else\n".to_vec()), (WEB_APP, b"unlisted".to_vec())]);
        let err = download_web_app(&release_at(&base, true)).unwrap_err();
        assert!(err.to_string().contains("no entry"), "{err:#}");
    }
}
