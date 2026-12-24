//! Writing files so that an interruption can't leave half of one.
//!
//! `std::fs::write` empties the file before filling it. A crash, a full disk
//! or a Ctrl-C in between destroys whatever was there, and many files skx
//! writes (`.mcp.json`, `copilot-instructions.md`, Goose's `config.yaml`)
//! hold content that isn't skx's to lose.

use std::fs::{File, Metadata, OpenOptions};
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};

use crate::error::{Result, SkillError};

/// Replaces the contents of `path`, or leaves it exactly as it was.
///
/// Like `std::fs::write`, this follows symlinks (people link configs out of
/// a dotfiles repo), keeps an existing file's permissions, and refuses to
/// write to a read-only file.
pub fn write_file(path: &Path, contents: impl AsRef<[u8]>) -> Result<()> {
    replace(path, contents.as_ref()).map_err(|source| SkillError::Io {
        path: path.to_path_buf(),
        source,
    })
}

/// Copies `from` to `to`, which only comes to exist once it is complete.
pub(crate) fn copy_file(from: &Path, to: &Path) -> Result<()> {
    let read = || io::Result::Ok((std::fs::read(from)?, std::fs::metadata(from)?));
    let (contents, metadata) = read().map_err(|source| SkillError::Io {
        path: from.to_path_buf(),
        source,
    })?;
    let write = || -> io::Result<()> {
        let staged = Staged::create(to, true)?;
        staged.fill(&contents)?;
        std::fs::set_permissions(&staged.path, metadata.permissions())?;
        staged.move_to(to)
    };
    write().map_err(|source| SkillError::Io {
        path: to.to_path_buf(),
        source,
    })
}

fn replace(path: &Path, contents: &[u8]) -> io::Result<()> {
    let path = &follow_links(path);
    let existing = match std::fs::metadata(path) {
        Ok(metadata) => Some(metadata),
        Err(e) if e.kind() == ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    if let Some(metadata) = &existing {
        if !metadata.is_file() || is_hard_linked(metadata) {
            // Swapping in a new file would detach the other names.
            return std::fs::write(path, contents);
        }
        // Renaming over a file needs no permission on the file itself, so
        // ask for it, or a read-only file would be replaced.
        OpenOptions::new().write(true).open(path)?;
    }

    match swap_in(path, contents, existing.as_ref()) {
        // The file can be written but not replaced: its directory is
        // read-only, it belongs to someone else, or (on Windows) another
        // program has it open. Writing in place is all that's left.
        Err(e) if e.kind() == ErrorKind::PermissionDenied && existing.is_some() => {
            std::fs::write(path, contents)
        }
        result => result,
    }
}

fn swap_in(path: &Path, contents: &[u8], existing: Option<&Metadata>) -> io::Result<()> {
    let staged = Staged::create(path, existing.is_some())?;
    staged.fill(contents)?;
    if let Some(metadata) = existing {
        keep_owner(&staged.file, metadata)?;
        std::fs::set_permissions(&staged.path, metadata.permissions())?;
    }
    staged.move_to(path)
}

/// Where a write to `path` would land. Unlike `canonicalize`, this works
/// when the last link points at a file that doesn't exist yet.
fn follow_links(path: &Path) -> PathBuf {
    let mut path = path.to_path_buf();
    // A cycle gives up here, and then fails as a write would.
    for _ in 0..40 {
        let Ok(target) = std::fs::read_link(&path) else {
            break;
        };
        path = match path.parent() {
            Some(parent) => parent.join(target),
            None => target,
        };
    }
    path
}

/// A file being written beside its destination, so that moving it there is
/// a rename within one filesystem. Deleted if it never gets that far.
struct Staged {
    path: PathBuf,
    file: File,
    moved: bool,
}

impl Staged {
    /// `private` keeps others from reading it until its real permissions are
    /// set. Otherwise it gets the defaults of any new file.
    fn create(destination: &Path, private: bool) -> io::Result<Self> {
        let name = destination
            .file_name()
            .ok_or_else(|| io::Error::from(ErrorKind::InvalidInput))?
            .to_string_lossy();
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        if private {
            std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        }
        #[cfg(not(unix))]
        let _ = private;

        let mut attempt = 0;
        loop {
            let path =
                destination.with_file_name(format!(".{name}.skx-{}-{attempt}", std::process::id()));
            match options.open(&path) {
                Ok(file) => {
                    return Ok(Self {
                        path,
                        file,
                        moved: false,
                    });
                }
                // Left by a crashed process that had the same id.
                Err(e) if e.kind() == ErrorKind::AlreadyExists && attempt < 100 => attempt += 1,
                Err(e) => return Err(e),
            }
        }
    }

    fn fill(&self, contents: &[u8]) -> io::Result<()> {
        (&self.file).write_all(contents)?;
        // Without this, a power cut can keep the rename but not the data.
        self.file.sync_all()
    }

    fn move_to(mut self, destination: &Path) -> io::Result<()> {
        std::fs::rename(&self.path, destination)?;
        self.moved = true;
        Ok(())
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        if !self.moved {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

#[cfg(unix)]
fn is_hard_linked(metadata: &Metadata) -> bool {
    std::os::unix::fs::MetadataExt::nlink(metadata) > 1
}

#[cfg(not(unix))]
fn is_hard_linked(_: &Metadata) -> bool {
    false
}

/// Gives `file` the owner and group of the file it replaces, so that running
/// under `sudo` doesn't hand someone's config to root.
#[cfg(unix)]
fn keep_owner(file: &File, replaced: &Metadata) -> io::Result<()> {
    use std::os::unix::fs::{MetadataExt, fchown};
    let new = file.metadata()?;
    let uid = (new.uid() != replaced.uid()).then(|| replaced.uid());
    let gid = (new.gid() != replaced.gid()).then(|| replaced.gid());
    if uid.is_some() || gid.is_some() {
        fchown(file, uid, gid)?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn keep_owner(_: &File, _: &Metadata) -> io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn creates_and_replaces_without_leaving_anything_behind() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.json");
        write_file(&path, "one").unwrap();
        write_file(&path, "two").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "two");
        assert_eq!(names(dir.path()), ["a.json"]);
    }

    #[test]
    fn a_failed_write_leaves_nothing_behind() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("taken");
        std::fs::create_dir(&path).unwrap();
        assert!(write_file(&path, "x").is_err());
        let source = dir.path().join("source");
        std::fs::write(&source, "x").unwrap();
        assert!(copy_file(&source, &path).is_err());
        assert_eq!(names(dir.path()), ["source", "taken"]);
    }

    #[test]
    fn a_read_only_file_is_not_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a");
        std::fs::write(&path, "mine").unwrap();
        let mut permissions = std::fs::metadata(&path).unwrap().permissions();
        permissions.set_readonly(true);
        std::fs::set_permissions(&path, permissions.clone()).unwrap();
        // Root may write to anything, in which case there's nothing to test.
        if OpenOptions::new().write(true).open(&path).is_err() {
            assert!(write_file(&path, "skx").is_err());
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "mine");
        }
        #[allow(clippy::permissions_set_readonly_false)] // so Windows can delete it
        permissions.set_readonly(false);
        std::fs::set_permissions(&path, permissions).unwrap();
    }

    #[cfg(unix)]
    mod unix {
        use super::*;
        use std::os::unix::fs::{PermissionsExt, symlink};

        fn mode(path: &Path) -> u32 {
            std::fs::metadata(path).unwrap().permissions().mode() & 0o777
        }

        fn chmod(path: &Path, mode: u32) {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        }

        #[test]
        fn permissions_are_kept_and_new_files_get_the_usual_ones() {
            let dir = tempfile::tempdir().unwrap();
            let (secret, new, usual) = (
                dir.path().join("secret"),
                dir.path().join("new"),
                dir.path().join("usual"),
            );
            std::fs::write(&secret, "token").unwrap();
            chmod(&secret, 0o600);
            write_file(&secret, "token2").unwrap();
            assert_eq!(mode(&secret), 0o600);

            std::fs::write(&usual, "").unwrap();
            write_file(&new, "").unwrap();
            assert_eq!(mode(&new), mode(&usual));
        }

        #[test]
        fn links_are_written_through_not_replaced() {
            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir(dir.path().join("dotfiles")).unwrap();
            let real = dir.path().join("dotfiles/config");
            let link = dir.path().join("config");
            symlink("dotfiles/config", &link).unwrap();
            // First while it dangles, then with a file there.
            for text in ["one", "two"] {
                write_file(&link, text).unwrap();
                assert!(link.symlink_metadata().unwrap().is_symlink());
                assert_eq!(std::fs::read_to_string(&real).unwrap(), text);
            }

            let other_name = dir.path().join("hard");
            std::fs::hard_link(&real, &other_name).unwrap();
            write_file(&real, "three").unwrap();
            assert_eq!(std::fs::read_to_string(&other_name).unwrap(), "three");
        }

        #[test]
        fn a_file_in_a_read_only_directory_can_still_be_written() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("a");
            std::fs::write(&path, "one").unwrap();
            chmod(dir.path(), 0o500);
            let result = write_file(&path, "two");
            chmod(dir.path(), 0o700);
            result.unwrap();
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "two");
        }
    }
}
