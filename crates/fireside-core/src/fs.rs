//! The few file operations the core needs: `std::fs` natively, and in the browser a small file
//! tree kept in `localStorage`, so the store and DM code is the same in both builds.
//!
//! In the browser each file is one `localStorage` entry, keyed by its path. Directories aren't
//! stored; one exists while any file has its path as a prefix. Text files are kept as text and
//! anything else as base64. The browser allows about 5 MB per site, so the image cache doesn't
//! live here (see [`crate::store::ImageStore`]).
//!
//! On Linux and macOS no other account can open what's written here: it has your identity and
//! your direct messages. On Windows files go by the permissions of the folder they're in.

use std::io;
use std::path::{Path, PathBuf};

#[cfg(not(web))]
pub use native::*;
#[cfg(web)]
pub use web::*;

/// Writes `bytes` via a temporary file, so a crash never leaves half a file. In the browser one
/// `localStorage` write is already all or nothing.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    replace(path, bytes, write)
}

/// [`write_atomic`] for what can't be had again. The new bytes are on the disk before the old ones
/// go, so a power cut can't leave an empty file either.
pub fn write_durable(path: &Path, bytes: &[u8]) -> io::Result<()> {
    replace(path, bytes, write_synced)
}

fn replace(path: &Path, bytes: &[u8], write: fn(&Path, &[u8]) -> io::Result<()>) -> io::Result<()> {
    if cfg!(web) {
        return write(path, bytes);
    }
    if let Some(dir) = path.parent() {
        create_dir_all(dir)?;
    }
    let tmp = path.with_extension("tmp");
    write(&tmp, bytes)?;
    rename(&tmp, path)
}

/// A file's length in bytes, or 0 if there's no such file.
#[cfg(not(web))]
pub fn len(path: &Path) -> u64 {
    std::fs::metadata(path).map_or(0, |meta| meta.len())
}

/// The paths of a directory's entries, files and directories alike. Empty if there's no such
/// directory.
pub fn entries(dir: &Path) -> Vec<PathBuf> {
    read_dir(dir).unwrap_or_default()
}

/// For tests: a disk that stops working partway, as in a crash or when it's full, or a slow one.
/// Only for the thread that asks.
#[cfg(all(test, not(web)))]
pub(crate) mod faults {
    use std::cell::Cell;
    use std::io;
    use std::time::Duration;

    thread_local! {
        /// How many more changes to files are begun. The last of them is left half done.
        pub static WORKING: Cell<usize> = const { Cell::new(usize::MAX) };
        /// What each change takes, and each megabyte it writes.
        pub static SLOW: Cell<Option<(Duration, Duration)>> = const { Cell::new(None) };
    }

    pub fn step(bytes: usize, half: impl FnOnce()) -> io::Result<()> {
        if let Some((each, megabyte)) = SLOW.get() {
            std::thread::sleep(each + megabyte.mul_f64(bytes as f64 / 1e6));
        }
        match WORKING.get() {
            usize::MAX => return Ok(()),
            0 => {}
            left => {
                WORKING.set(left - 1);
                if left > 1 {
                    return Ok(());
                }
                half();
            }
        }
        Err(io::Error::other("the disk is gone"))
    }
}

#[cfg(not(web))]
mod native {
    use std::fs::{File, OpenOptions};
    use std::io::{self, Write};
    use std::path::{Path, PathBuf};

    /// Opens a file to write to, private if it's new.
    fn open(path: &Path, options: &mut OpenOptions) -> io::Result<File> {
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(options, 0o600);
        options.create(true).open(path)
    }

    fn create(path: &Path) -> io::Result<File> {
        open(path, File::options().write(true).truncate(true))
    }

    /// Leaves only its owner access to the file or directory `path`, if it's there and every
    /// account has some: the app used to make them that way. One only a group can open was set up
    /// like that.
    #[cfg(unix)]
    pub fn tighten(path: &Path) {
        use std::os::unix::fs::PermissionsExt;
        let tightened = std::fs::metadata(path).and_then(|file| {
            let mode = file.permissions().mode();
            if mode & 0o007 != 0 {
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode & 0o700))?;
            }
            Ok(())
        });
        if let Err(e) = tightened
            && e.kind() != io::ErrorKind::NotFound
        {
            tracing::warn!("other accounts on this computer may be able to open {}: {e}", path.display());
        }
    }

    pub fn read(path: &Path) -> io::Result<Vec<u8>> {
        std::fs::read(path)
    }

    pub fn read_to_string(path: &Path) -> io::Result<String> {
        std::fs::read_to_string(path)
    }

    pub fn write(path: &Path, bytes: &[u8]) -> io::Result<()> {
        create(path)?.write_all(bytes)
    }

    /// [`write`], and waits for it to reach the disk.
    pub fn write_synced(path: &Path, bytes: &[u8]) -> io::Result<()> {
        #[cfg(test)]
        super::faults::step(bytes.len(), || drop(std::fs::write(path, &bytes[..bytes.len() / 2])))?;
        let mut file = create(path)?;
        file.write_all(bytes)?;
        file.sync_all()
    }

    /// Adds `bytes` to the end of a file, creating it if need be, and waits for them to reach the
    /// disk. Returns its new length.
    pub fn append(path: &Path, bytes: &[u8]) -> io::Result<u64> {
        #[cfg(test)]
        super::faults::step(bytes.len(), || {
            let file = std::fs::OpenOptions::new().create(true).append(true).open(path);
            drop(file.and_then(|mut file| file.write_all(&bytes[..bytes.len() / 2])));
        })?;
        let mut file = open(path, File::options().append(true))?;
        file.write_all(bytes)?;
        file.sync_data()?;
        Ok(file.metadata()?.len())
    }

    pub fn rename(from: &Path, to: &Path) -> io::Result<()> {
        #[cfg(test)]
        super::faults::step(0, || {})?;
        std::fs::rename(from, to)
    }

    pub fn create_dir_all(path: &Path) -> io::Result<()> {
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.create(path)
    }

    pub fn remove_file(path: &Path) -> io::Result<()> {
        #[cfg(test)]
        super::faults::step(0, || {})?;
        std::fs::remove_file(path)
    }

    pub fn remove_dir_all(path: &Path) -> io::Result<()> {
        std::fs::remove_dir_all(path)
    }

    pub fn read_dir(dir: &Path) -> io::Result<Vec<PathBuf>> {
        std::fs::read_dir(dir)?.map(|e| e.map(|e| e.path())).collect()
    }

    /// A file's size and when it was last written or [`touch`]ed.
    pub fn size_and_age(path: &Path) -> io::Result<(u64, std::time::SystemTime)> {
        let meta = std::fs::metadata(path)?;
        Ok((meta.len(), meta.modified()?))
    }

    /// Marks a file as just used, for caches that drop what's gone unused longest.
    pub fn touch(path: &Path) -> io::Result<()> {
        std::fs::File::options().write(true).open(path)?.set_modified(std::time::SystemTime::now())
    }

    pub fn exists(path: &Path) -> bool {
        path.exists()
    }

    pub fn is_file(path: &Path) -> bool {
        path.is_file()
    }

    pub fn is_dir(path: &Path) -> bool {
        path.is_dir()
    }
}

#[cfg(web)]
mod web {
    use std::collections::BTreeSet;
    use std::io;
    use std::path::{Path, PathBuf};

    use base64::Engine;
    use base64::engine::general_purpose::STANDARD;

    /// Prefix of every key, so the core's files don't mix with anything else on the site.
    const KEY_PREFIX: &str = "fireside-fs:";
    /// Value prefixes: text as is, or bytes as base64.
    const TEXT: &str = "t:";
    const BINARY: &str = "b:";

    fn storage() -> io::Result<web_sys::Storage> {
        web_sys::window()
            .and_then(|w| w.local_storage().ok().flatten())
            .ok_or_else(|| io::Error::other("this browser doesn't allow saving anything for this site"))
    }

    fn js_error(e: wasm_bindgen::JsValue) -> io::Error {
        // Almost always a full quota.
        io::Error::other(format!("couldn't save in the browser: {e:?}"))
    }

    fn key(path: &Path) -> String {
        format!("{KEY_PREFIX}{}", path.to_string_lossy())
    }

    /// Every stored path, as text.
    fn all_paths(storage: &web_sys::Storage) -> Vec<String> {
        let len = storage.length().unwrap_or(0);
        (0..len)
            .filter_map(|i| storage.key(i).ok().flatten())
            .filter_map(|k| k.strip_prefix(KEY_PREFIX).map(str::to_owned))
            .collect()
    }

    /// Stored paths inside `dir`.
    fn inside(storage: &web_sys::Storage, dir: &Path) -> Vec<String> {
        let prefix = format!("{}/", dir.to_string_lossy().trim_end_matches('/'));
        all_paths(storage).into_iter().filter(|p| p.starts_with(&prefix)).collect()
    }

    fn not_found(path: &Path) -> io::Error {
        io::Error::new(io::ErrorKind::NotFound, format!("{} not found", path.display()))
    }

    pub fn read(path: &Path) -> io::Result<Vec<u8>> {
        let value = storage()?.get_item(&key(path)).map_err(js_error)?.ok_or_else(|| not_found(path))?;
        if let Some(text) = value.strip_prefix(TEXT) {
            Ok(text.as_bytes().to_vec())
        } else if let Some(b64) = value.strip_prefix(BINARY) {
            STANDARD.decode(b64).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
        } else {
            Err(io::Error::new(io::ErrorKind::InvalidData, "unrecognised stored file"))
        }
    }

    pub fn read_to_string(path: &Path) -> io::Result<String> {
        String::from_utf8(read(path)?).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }

    pub fn write(path: &Path, bytes: &[u8]) -> io::Result<()> {
        let value = match std::str::from_utf8(bytes) {
            Ok(text) => format!("{TEXT}{text}"),
            Err(_) => format!("{BINARY}{}", STANDARD.encode(bytes)),
        };
        storage()?.set_item(&key(path), &value).map_err(js_error)
    }

    /// The browser sees to it that what's written reaches the disk.
    pub fn write_synced(path: &Path, bytes: &[u8]) -> io::Result<()> {
        write(path, bytes)
    }

    /// Adds `bytes` to the end of a file, creating it if need be. Returns its new length.
    /// `localStorage` can only replace a value whole, so this costs as much as the file is long.
    pub fn append(path: &Path, bytes: &[u8]) -> io::Result<u64> {
        let mut all = match read(path) {
            Ok(all) => all,
            Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e),
        };
        all.extend_from_slice(bytes);
        write(path, &all)?;
        Ok(all.len() as u64)
    }

    /// One `localStorage` write replaces a value whole, so there's no half-written file to avoid;
    /// this exists for [`super::write_atomic`].
    pub fn rename(from: &Path, to: &Path) -> io::Result<()> {
        let storage = storage()?;
        let value = storage.get_item(&key(from)).map_err(js_error)?.ok_or_else(|| not_found(from))?;
        storage.set_item(&key(to), &value).map_err(js_error)?;
        storage.remove_item(&key(from)).map_err(js_error)
    }

    pub fn create_dir_all(_: &Path) -> io::Result<()> {
        Ok(())
    }

    pub fn remove_file(path: &Path) -> io::Result<()> {
        if !is_file(path) {
            return Err(not_found(path));
        }
        storage()?.remove_item(&key(path)).map_err(js_error)
    }

    pub fn remove_dir_all(dir: &Path) -> io::Result<()> {
        let storage = storage()?;
        let paths = inside(&storage, dir);
        if paths.is_empty() {
            return Err(not_found(dir));
        }
        for path in paths {
            storage.remove_item(&format!("{KEY_PREFIX}{path}")).map_err(js_error)?;
        }
        Ok(())
    }

    pub fn read_dir(dir: &Path) -> io::Result<Vec<PathBuf>> {
        let storage = storage()?;
        let base = dir.to_string_lossy().trim_end_matches('/').to_owned();
        let paths = inside(&storage, dir);
        if paths.is_empty() {
            return Err(not_found(dir));
        }
        // Immediate children only: a file inside a subdirectory lists the subdirectory.
        let children: BTreeSet<String> =
            paths.iter().filter_map(|p| p[base.len() + 1..].split('/').next().map(str::to_owned)).collect();
        Ok(children.into_iter().map(|name| dir.join(name)).collect())
    }

    pub fn exists(path: &Path) -> bool {
        is_file(path) || is_dir(path)
    }

    pub fn is_file(path: &Path) -> bool {
        storage().ok().and_then(|s| s.get_item(&key(path)).ok().flatten()).is_some()
    }

    pub fn is_dir(path: &Path) -> bool {
        storage().is_ok_and(|s| !inside(&s, path).is_empty())
    }
}
