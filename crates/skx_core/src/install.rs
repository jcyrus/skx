//! Copies a skill from wherever it was authored into skx's cache.
//!
//! Shared by `skx add` and the TUI's import, so both bring along the same
//! files. A skill is a directory, and its body refers to its other files by
//! relative path: anything left behind here is a dangling reference later.

use std::path::{Path, PathBuf};

use crate::error::{Result, SkillError};
use crate::parser::load_skill;
use crate::record::{Record, hash_targets};

/// How much of the directory around a `SKILL.md` belongs to the skill.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Contents {
    /// All of it, less version control, dependencies and caches.
    WholeDirectory,
    /// Only the directories the Agent Skills spec names. For a `SKILL.md`
    /// sitting loose somewhere (`~/Downloads/SKILL.md`), where its
    /// neighbours are nothing to do with it.
    SpecDirectories,
}

impl Contents {
    /// Whether an entry called `name` beside `SKILL.md` can be content.
    pub fn covers(self, name: &str) -> bool {
        match self {
            // Hidden entries are tool config, or secrets like `.env`.
            Self::WholeDirectory => name != "SKILL.md" && !name.starts_with('.'),
            Self::SpecDirectories => SPEC_DIRECTORIES.contains(&name),
        }
    }
}

const SPEC_DIRECTORIES: &[&str] = &["scripts", "references", "assets"];

/// Never part of a skill at any depth: VCS data, OS litter, and dependency
/// trees that are rebuilt rather than shipped.
const JUNK: &[&str] = &[
    ".git",
    ".hg",
    ".svn",
    ".DS_Store",
    "node_modules",
    "__pycache__",
    ".venv",
    "venv",
];

/// Whether an entry called `name` is never part of a skill.
pub fn is_junk(name: &str) -> bool {
    JUNK.contains(&name)
}

/// What [`install_skill`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Installed {
    /// Names copied from beside `SKILL.md`, sorted.
    pub bundled: Vec<String>,
    /// Symlinks not followed, relative to the skill: they lead outside it,
    /// loop, or are broken. Worth reporting, since the body may use them.
    pub skipped_links: Vec<PathBuf>,
}

/// Installs the skill at `skill_md` into `dest`.
///
/// `rendered` replaces the text of `SKILL.md` when the caller has changed
/// its frontmatter; otherwise the file is copied byte for byte.
///
/// Everything is copied to a staging directory before the installed copy is
/// touched. The source may reach into `dest` through a link, and replacing
/// files in place then truncated the very file being read. It also means a
/// copy that fails halfway leaves the installed skill as it was.
pub fn install_skill(
    skill_md: &Path,
    rendered: Option<&str>,
    dest: &Path,
    contents: Contents,
) -> Result<Installed> {
    let caches = dest.parent().unwrap_or(Path::new("."));
    io(caches, std::fs::create_dir_all(caches))?;
    let staging = Staging(caches.join(format!(".staging-{}", std::process::id())));
    io(&staging.0, std::fs::create_dir(&staging.0))?;

    let staged_md = staging.0.join("SKILL.md");
    match rendered {
        Some(text) => io(&staged_md, std::fs::write(&staged_md, text))?,
        None => io(skill_md, std::fs::copy(skill_md, &staged_md).map(drop))?,
    }

    let mut installed = Installed::default();
    let parent = match skill_md.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let source = io(parent, parent.canonicalize())?;
    let mut names = Vec::new();
    for entry in io(&source, std::fs::read_dir(&source))? {
        let name = io(&source, entry)?.file_name();
        let text = name.to_string_lossy().into_owned();
        if contents.covers(&text)
            && (contents == Contents::WholeDirectory || source.join(&name).is_dir())
        {
            names.push((text, name));
        }
    }
    names.sort();

    let mut copier = Copier {
        root: &source,
        open: vec![source.clone()],
        skipped_links: Vec::new(),
    };
    for (text, name) in names {
        let to = staging.0.join(&name);
        copier.copy(&source.join(&name), &to, Path::new(&name))?;
        if to.symlink_metadata().is_ok() {
            installed.bundled.push(text);
        }
    }
    installed.skipped_links = copier.skipped_links;

    io(dest, std::fs::create_dir_all(dest))?;
    for name in &installed.bundled {
        // Replace rather than merge, so a file deleted upstream doesn't
        // linger in the cache and keep resolving.
        let to = dest.join(name);
        remove_any(&to)?;
        io(&to, std::fs::rename(staging.0.join(name), &to))?;
    }
    let to = dest.join("SKILL.md");
    io(&to, std::fs::rename(&staged_md, &to))?;

    // What the source had, before the caller changed its frontmatter.
    let mut record = Record::of(dest);
    record.files.retain(|file, _| {
        let top = file.split('/').next().unwrap_or(file);
        top == "SKILL.md" || installed.bundled.iter().any(|name| name == top)
    });
    if let Ok(original) = load_skill(skill_md) {
        record.targets = hash_targets(&original);
    }
    record.save(dest)?;
    Ok(installed)
}

struct Copier<'a> {
    /// Canonical root of the skill. Nothing outside it is copied: following
    /// a link out would pull unrelated, possibly private, files into the
    /// cache and from there into agents' context.
    root: &'a Path,
    /// Canonical directories being copied right now, to stop link cycles.
    open: Vec<PathBuf>,
    skipped_links: Vec<PathBuf>,
}

impl Copier<'_> {
    fn copy(&mut self, from: &Path, to: &Path, relative: &Path) -> Result<()> {
        if from
            .file_name()
            .is_some_and(|name| JUNK.iter().any(|junk| name == *junk))
        {
            return Ok(());
        }
        let is_link = io(from, from.symlink_metadata())?.file_type().is_symlink();
        let real = match from.canonicalize() {
            Ok(real) if !is_link || real.starts_with(self.root) => real,
            Err(source) if !is_link => {
                return Err(SkillError::Io {
                    path: from.to_path_buf(),
                    source,
                });
            }
            _ => {
                self.skipped_links.push(relative.to_path_buf());
                return Ok(());
            }
        };

        if real.is_file() {
            return io(from, std::fs::copy(&real, to).map(drop));
        }
        if !real.is_dir() {
            return Ok(()); // a socket or device; not content
        }
        // The Cache Directory Tagging Standard: `target/`, `.pytest_cache/`
        // and friends mark themselves as safe to leave behind.
        if real.join("CACHEDIR.TAG").is_file() {
            return Ok(());
        }
        if self.open.contains(&real) {
            self.skipped_links.push(relative.to_path_buf());
            return Ok(());
        }

        io(to, std::fs::create_dir_all(to))?;
        self.open.push(real.clone());
        for entry in io(&real, std::fs::read_dir(&real))? {
            let name = io(&real, entry)?.file_name();
            self.copy(&real.join(&name), &to.join(&name), &relative.join(&name))?;
        }
        self.open.pop();
        Ok(())
    }
}

fn remove_any(path: &Path) -> Result<()> {
    match path.symlink_metadata() {
        Ok(m) if m.is_dir() => io(path, std::fs::remove_dir_all(path)),
        Ok(_) => io(path, std::fs::remove_file(path)),
        Err(_) => Ok(()),
    }
}

fn io<T>(path: &Path, result: std::io::Result<T>) -> Result<T> {
    result.map_err(|source| SkillError::Io {
        path: path.to_path_buf(),
        source,
    })
}

/// A scratch directory that is deleted however the install ends.
struct Staging(PathBuf);

impl Drop for Staging {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(root: &Path, relative: &str, text: &str) {
        let path = root.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn fixture() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source");
        let dest = dir.path().join("cache/foo");
        write(&source, "SKILL.md", "see rules/a.md");
        (dir, source, dest)
    }

    #[test]
    fn everything_the_body_can_refer_to_is_installed_and_junk_is_not() {
        let (_dir, source, dest) = fixture();
        for keep in ["rules/a.md", "AGENTS.md", "lib/deep/b.js"] {
            write(&source, keep, "x");
        }
        for junk in [
            ".git/HEAD",
            ".env",
            "lib/node_modules/p/i.js",
            "target/CACHEDIR.TAG",
        ] {
            write(&source, junk, "x");
        }

        let md = source.join("SKILL.md");
        let installed = install_skill(&md, None, &dest, Contents::WholeDirectory).unwrap();

        assert_eq!(installed.bundled, ["AGENTS.md", "lib", "rules"]);
        assert!(dest.join("rules/a.md").is_file());
        assert!(dest.join("lib/deep/b.js").is_file());
        assert!(!dest.join("lib/node_modules").exists());
        assert!(!dest.join(".env").exists());
    }

    #[test]
    fn a_loose_skill_file_does_not_drag_its_neighbours_in() {
        let (_dir, source, dest) = fixture();
        write(&source, "tax-return.pdf", "private");
        write(&source, "scripts/run.sh", "x");

        let md = source.join("SKILL.md");
        let installed = install_skill(&md, None, &dest, Contents::SpecDirectories).unwrap();

        assert_eq!(installed.bundled, ["scripts"]);
        assert!(!dest.join("tax-return.pdf").exists());
    }

    #[cfg(unix)]
    #[test]
    fn links_are_followed_inside_the_skill_and_never_out_of_it() {
        use std::os::unix::fs::symlink;
        let (dir, source, dest) = fixture();
        write(dir.path(), "secret", "private");
        write(&source, "rules/a.md", "rule");
        symlink("../secret", source.join("leak")).unwrap();
        symlink("missing", source.join("broken")).unwrap();
        symlink("rules", source.join("alias")).unwrap();
        symlink("..", source.join("rules/loop")).unwrap();

        let md = source.join("SKILL.md");
        let installed = install_skill(&md, None, &dest, Contents::WholeDirectory).unwrap();

        assert_eq!(installed.bundled, ["alias", "rules"]);
        assert_eq!(
            std::fs::read_to_string(dest.join("alias/a.md")).unwrap(),
            "rule"
        );
        let skipped = ["alias/loop", "broken", "leak", "rules/loop"].map(PathBuf::from);
        assert_eq!(installed.skipped_links, skipped);
    }
}
