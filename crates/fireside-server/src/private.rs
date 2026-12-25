//! Files that only the account the server runs as should be able to read: its keys, `config.toml`,
//! the database and what people attach to messages. On Windows they go by the permissions of the folder they're in.

use std::fs::File;
use std::io::{self, ErrorKind, Write};
use std::path::Path;

/// Makes `dir` and any parents it lacks, private. One that's there is left as it is: it may be
/// shared on purpose.
pub fn create_dir_all(dir: &Path) -> io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir)
}

/// Makes the file `path`, which mustn't be there yet.
pub fn create(path: &Path) -> io::Result<File> {
    let mut options = File::options();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)
}

/// Writes a new file with `bytes` in it, in place of any at `path`: that one's mode would stay.
pub fn write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != ErrorKind::NotFound => Err(e),
        _ => create(path)?.write_all(bytes),
    }
}

/// Moves `new` over `old`, with the owner and mode `old` had. A command run as root would
/// otherwise leave the server a file it can't read.
pub fn replace(new: &Path, old: &Path) -> io::Result<()> {
    #[cfg(unix)]
    if let Ok(was) = std::fs::metadata(old) {
        use std::os::unix::fs::{MetadataExt, chown};
        // The group on its own: only root may give a file to someone else, but anyone may to a
        // group they're in. If they aren't in it, the old mode would let in another group.
        if chown(new, None, Some(was.gid())).is_ok() {
            let _ = std::fs::set_permissions(new, was.permissions());
        }
        let _ = chown(new, Some(was.uid()), None);
    }
    std::fs::rename(new, old)
}

/// Leaves only its owner access to `path`, if it's there and every account has some: servers used to
/// make these readable by all. One only a group can open was set up that way.
#[cfg(unix)]
pub fn tighten(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let tightened = std::fs::metadata(path).and_then(|file| {
        let mode = file.permissions().mode();
        let open = mode & 0o007 != 0;
        if open {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode & 0o700))?;
        }
        Ok(open)
    });
    match tightened {
        Ok(true) => tracing::info!("other accounts on this machine can't open {} any more", path.display()),
        Ok(false) => {}
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => tracing::warn!("other accounts on this machine may be able to open {}: {e}", path.display()),
    }
}

#[cfg(all(test, unix))]
pub(crate) mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;
    use crate::config::Config;
    use crate::db::Db;
    use crate::web::install::TempDir;

    pub(crate) fn mode(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    pub(crate) fn set_mode(path: &Path, mode: u32) {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    #[tokio::test]
    async fn a_new_servers_files_are_private() {
        let temp = TempDir::new();
        let dir = temp.0.join("data");
        let path = |name: &str| dir.join(name);
        create_dir_all(&dir).unwrap();
        assert_eq!(mode(&dir), 0o700);
        let config = Config::load_or_create(&path("config.toml")).unwrap();
        crate::tls::load_or_create(&dir).unwrap();
        let _db = Db::open(&path("fireside.db")).await.unwrap();
        for name in crate::PRIVATE_FILES {
            assert_eq!(mode(&path(name)), 0o600, "{name}");
        }

        // Saving over what a crash left behind.
        std::fs::write(path("config.toml.tmp"), "").unwrap();
        set_mode(&path("config.toml.tmp"), 0o644);
        config.save(&path("config.toml")).unwrap();
        assert_eq!(mode(&path("config.toml")), 0o600);
    }

    #[test]
    fn only_files_open_to_every_account_are_tightened() {
        let dir = TempDir::new();
        set_mode(&dir.0, 0o755);
        create_dir_all(&dir.0).unwrap();
        assert_eq!(mode(&dir.0), 0o755);

        let config = dir.0.join("config.toml");
        std::fs::write(&config, "").unwrap();
        for (was, becomes) in [(0o644, 0o600), (0o664, 0o600), (0o640, 0o640), (0o600, 0o600)] {
            set_mode(&config, was);
            tighten(&config);
            assert_eq!(mode(&config), becomes, "from {was:o}");
        }
        tighten(&dir.0.join("missing"));
        assert!(!dir.0.join("missing").exists());
    }

    #[test]
    fn a_replaced_file_keeps_its_mode() {
        let dir = TempDir::new();
        let (old, new) = (dir.0.join("old"), dir.0.join("new"));
        std::fs::write(&old, "old").unwrap();
        set_mode(&old, 0o640);
        write(&new, b"new").unwrap();
        replace(&new, &old).unwrap();
        assert_eq!((mode(&old), std::fs::read_to_string(&old).unwrap().as_str()), (0o640, "new"));
    }
}
