//! Fetching skills from Git repositories.
//!
//! This runs the user's own `git` rather than linking a library, so their
//! SSH keys, credential helpers and proxies work the way they already do.
//!
//! Everything fetched is untrusted: whoever wrote a repository doesn't get to
//! choose what runs here, or which of the user's files are read.

use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};

use crate::error::{Result, SkillError};

/// The only transports `git` may use, redirects included. Notably absent
/// are `ext`, which runs a command, and `http`, which anyone on the network
/// can rewrite.
const PROTOCOLS: &str = "https:ssh:file";

/// Where in a repository an installed skill came from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitOrigin {
    /// The exact commit installed, whatever branch or tag was asked for.
    pub commit: String,
    /// The branch, tag or commit asked for. The default branch if absent.
    #[serde(default, rename = "ref", skip_serializing_if = "Option::is_none")]
    pub reference: Option<String>,
    /// The skill's directory in the repository, `/`-separated. Absent when
    /// the repository is the skill.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

/// A repository to install from, and optionally what to use in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteSource {
    pub url: String,
    pub reference: Option<String>,
    pub path: Option<PathBuf>,
}

impl RemoteSource {
    /// Reads `source` as a repository, or returns `None` if it can only be a
    /// local path.
    ///
    /// Links to a folder or `SKILL.md` copied from GitHub or GitLab work too.
    /// Those don't say where a branch name ends and the path begins, so the
    /// branch is taken to be one segment; [`Self::with_reference`] is the
    /// way to name one with a slash in it.
    pub fn parse(source: &str) -> Option<Result<Self>> {
        let plain = |url: &str| Self {
            url: url.to_string(),
            reference: None,
            path: None,
        };
        let Some((scheme, rest)) = source.split_once("://") else {
            // `git@host:owner/repo`, but not `C:\skills` or `./a@b:c`.
            let (host, _) = source.split_once(':')?;
            let is_scp = host.contains('@') && !host.contains(['/', '\\']);
            return is_scp.then(|| {
                if source.starts_with('-') {
                    return Err(invalid(source, "it starts with a dash"));
                }
                Ok(plain(source))
            });
        };

        let authority = rest.split('/').next().unwrap_or_default();
        let user = authority.rsplit_once('@').map(|(user, _)| user);
        let problem = match (scheme, user) {
            ("https", Some(_)) => Some(
                "it contains credentials, which would be saved in skx.toml; \
                 use a Git credential helper or SSH instead",
            ),
            ("ssh", Some(user)) if user.contains(':') => {
                Some("it contains a password, which would be saved in skx.toml; use an SSH key")
            }
            ("http" | "git", _) => {
                Some("that connection can be tampered with; use https or ssh instead")
            }
            ("https" | "ssh" | "file", _) => None,
            _ => Some("expected an https, ssh or file URL"),
        };
        if let Some(reason) = problem {
            // Not echoing what might be a password.
            let shown = source.replace(&format!("{}@", user.unwrap_or_default()), "");
            return Some(Err(invalid(&shown, reason)));
        }
        if scheme != "https" {
            return Some(Ok(plain(source)));
        }
        Some(Self::parse_https(source, rest))
    }

    fn parse_https(source: &str, rest: &str) -> Result<Self> {
        let rest = rest.split(['?', '#']).next().unwrap_or_default();
        let parts: Vec<&str> = rest.split('/').filter(|part| !part.is_empty()).collect();
        let (repo, view) = match parts.as_slice() {
            ["github.com" | "www.github.com", _, _, view @ ..] => (&parts[..3], view),
            _ => match parts.iter().position(|part| *part == "-") {
                Some(dash) => (&parts[..dash], &parts[dash + 1..]),
                None => (&parts[..], &[][..]),
            },
        };
        let url = format!("https://{}", repo.join("/"));
        let (reference, path) = match view {
            [] => (None, None),
            ["tree" | "blob", reference, path @ ..] => {
                let path = match path {
                    [dir @ .., "SKILL.md"] => dir,
                    path => path,
                };
                let path: PathBuf = path.iter().collect();
                if !path.components().all(|c| matches!(c, Component::Normal(_))) {
                    return Err(invalid(source, "its path leaves the repository"));
                }
                (
                    Some((*reference).to_string()),
                    (path != Path::new("")).then_some(path),
                )
            }
            _ => {
                return Err(invalid(
                    source,
                    "that page isn't a repository or a folder in one",
                ));
            }
        };
        let parsed = Self {
            url,
            reference: None,
            path,
        };
        match reference {
            Some(reference) => parsed.with_reference(&reference),
            None => Ok(parsed),
        }
    }

    /// Uses the branch, tag or full commit hash `reference`.
    pub fn with_reference(mut self, reference: &str) -> Result<Self> {
        // Anything else would be read as an option or a refspec.
        let is_name = !reference.is_empty()
            && !reference.starts_with(['-', '+', '^'])
            && !reference.contains([':', '*', '?', '[', '\\', '~', '^', ' '])
            && !reference.contains(char::is_control);
        if !is_name {
            return Err(invalid(reference, "it isn't a branch, tag or commit"));
        }
        self.reference = Some(reference.to_string());
        Ok(self)
    }

    /// Checks out the repository's files into the empty directory `into`,
    /// without its history, and returns the commit they are from.
    pub fn fetch(&self, into: &Path) -> Result<String> {
        // Not `clone`, which can't be given a commit.
        self.git(into, &["init", "--quiet", "--template="])?;
        let wanted = self.reference.as_deref().unwrap_or("HEAD");
        self.git(
            into,
            &[
                "fetch",
                "--quiet",
                "--depth=1",
                "--no-tags",
                "--no-recurse-submodules",
                "--",
                &self.url,
                wanted,
            ],
        )?;
        self.git(into, &["checkout", "--quiet", "--detach", "FETCH_HEAD"])?;
        let commit = self.git(into, &["rev-parse", "HEAD"])?;
        Ok(commit.trim().to_string())
    }

    fn git(&self, dir: &Path, args: &[&str]) -> Result<String> {
        let failed = |message: String| SkillError::Git {
            url: self.url.clone(),
            message,
        };
        let output = Command::new("git")
            // Files should arrive as committed, not with CRLFs on Windows.
            .args(["-c", "core.autocrlf=false"])
            .args(args)
            .current_dir(dir)
            .env("GIT_ALLOW_PROTOCOL", PROTOCOLS)
            // GitHub answers for a missing repository as for a private one,
            // so this would ask for a password after every typo. Credential
            // helpers still work.
            .env("GIT_TERMINAL_PROMPT", "0")
            // Set when skx runs from a Git hook, and would redirect all of
            // this into the user's own repository.
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_OBJECT_DIRECTORY")
            .stdin(Stdio::null())
            .output()
            .map_err(|e| match e.kind() {
                std::io::ErrorKind::NotFound => {
                    failed("installing from a repository needs `git`, which isn't installed".into())
                }
                _ => failed(format!("could not run git: {e}")),
            })?;
        if output.status.success() {
            return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
        }
        let stderr = String::from_utf8_lossy(&output.stderr);
        let mut message = printable(stderr.trim());
        if stderr.contains("could not read Username") || stderr.contains("Repository not found") {
            message =
                "no such repository, or it's private and Git has no credentials for it".into();
        } else if stderr.contains("couldn't find remote ref") {
            message = format!(
                "it has no branch or tag called {:?} (a commit must be given in full)",
                self.reference.as_deref().unwrap_or("HEAD")
            );
        }
        Err(failed(message))
    }
}

/// The differences between two directories as a patch, safe to print.
pub fn diff_dirs(old: &Path, new: &Path) -> Result<String> {
    let failed = |message: String| SkillError::Git {
        url: "the differences".to_string(),
        message,
    };
    let output = Command::new("git")
        .args(["-c", "core.quotePath=false", "diff", "--no-index"])
        // The user's settings could make this run other programs.
        .args(["--no-ext-diff", "--no-textconv", "--no-color", "--"])
        .args([old, new])
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .stdin(Stdio::null())
        .output()
        .map_err(|e| failed(format!("could not run git: {e}")))?;
    // 1 means that there are some.
    if !matches!(output.status.code(), Some(0 | 1)) {
        return Err(failed(printable(&String::from_utf8_lossy(&output.stderr))));
    }
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    // Where the two happen to be is noise.
    for dir in [old, new] {
        let dir = dir.to_string_lossy().replace('\\', "/");
        text = text.replace(&format!("{}/", dir.trim_start_matches('/')), "");
    }
    let lines: Vec<String> = text
        .lines()
        .map(|line| {
            let parts: Vec<String> = line.split('\t').map(printable).collect();
            parts.join("\t")
        })
        .collect();
    Ok(lines.join("\n"))
}

fn invalid(source: &str, reason: &str) -> SkillError {
    SkillError::InvalidSource {
        source_text: source.to_string(),
        reason: reason.to_string(),
    }
}

/// `text` with control characters made harmless, for showing anything a
/// repository's author wrote. Raw escape sequences can rewrite the terminal,
/// hiding what the user is being asked to review.
pub fn printable(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            '\n' | '\t' => ' ',
            // Bidirectional overrides reorder text the same way.
            '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' => '\u{fffd}',
            c if c.is_control() => '\u{fffd}',
            c => c,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(source: &str) -> RemoteSource {
        RemoteSource::parse(source).unwrap().unwrap()
    }

    #[test]
    fn local_paths_are_left_alone() {
        for path in [
            "skill",
            "./a/b",
            "/abs/SKILL.md",
            r"C:\skills\a",
            "C:/a",
            "./me@x:y",
        ] {
            assert!(RemoteSource::parse(path).is_none(), "{path}");
        }
    }

    #[test]
    fn repositories_and_links_into_them_are_understood() {
        for (source, url, reference, path) in [
            (
                "https://github.com/o/r",
                "https://github.com/o/r",
                None,
                None,
            ),
            (
                "https://github.com/o/r/",
                "https://github.com/o/r",
                None,
                None,
            ),
            (
                "https://github.com/o/r.git?tab=x#y",
                "https://github.com/o/r.git",
                None,
                None,
            ),
            (
                "https://github.com/o/r/tree/main",
                "https://github.com/o/r",
                Some("main"),
                None,
            ),
            (
                "https://github.com/o/r/tree/v1/skills/pdf",
                "https://github.com/o/r",
                Some("v1"),
                Some("skills/pdf"),
            ),
            (
                "https://github.com/o/r/blob/main/skills/pdf/SKILL.md",
                "https://github.com/o/r",
                Some("main"),
                Some("skills/pdf"),
            ),
            (
                "https://gitlab.com/group/sub/r/-/tree/main/pdf",
                "https://gitlab.com/group/sub/r",
                Some("main"),
                Some("pdf"),
            ),
            (
                "git@github.com:o/r.git",
                "git@github.com:o/r.git",
                None,
                None,
            ),
            ("ssh://git@host:22/o/r", "ssh://git@host:22/o/r", None, None),
        ] {
            let parsed = parse(source);
            assert_eq!(parsed.url, url, "{source}");
            assert_eq!(parsed.reference.as_deref(), reference, "{source}");
            assert_eq!(parsed.path.as_deref(), path.map(Path::new), "{source}");
        }
    }

    #[test]
    fn unsafe_sources_are_refused() {
        for source in [
            "ext::sh -c touch% x://",
            "http://example.com/r",
            "git://example.com/r",
            "https://github.com/o/r/tree/main/../../x",
            "https://github.com/o/r/tree/--upload-pack=x",
            "https://github.com/o/r/issues/1",
            "-oProxyCommand=x@y:z",
        ] {
            assert!(
                matches!(RemoteSource::parse(source), Some(Err(_))),
                "{source}"
            );
        }
        for reference in ["", "-x", "+main", "a:b", "main^", "a b"] {
            assert!(
                parse("https://h/r").with_reference(reference).is_err(),
                "{reference:?}"
            );
        }
    }

    #[test]
    fn credentials_are_refused_without_being_repeated() {
        for source in [
            "https://me:hunter2@host/r",
            "https://hunter2@host/r",
            "ssh://me:hunter2@host/r",
        ] {
            let error = RemoteSource::parse(source)
                .unwrap()
                .unwrap_err()
                .to_string();
            assert!(!error.contains("hunter2"), "{error}");
        }
    }

    #[test]
    fn untrusted_text_cannot_control_the_terminal() {
        assert_eq!(
            printable("a\x1b[2Kb\nc\u{202e}d"),
            "a\u{fffd}[2Kb c\u{fffd}d"
        );
    }
}
