//! `skx update`: brings skills installed from Git up to date.
//!
//! Three versions are compared: the commit that was installed, the newest
//! one, and the copy on disk. That tells the repository's changes apart from
//! the user's, so theirs are only ever replaced with `--force`.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};
use skx_core::{
    Contents, GitOrigin, Manifest, ManifestEntry, RemoteSource, Skill, manifest_path, printable,
};
use tempfile::TempDir;

use super::{
    AddRequest, Outcome, RunMode, choose_skills, fingerprint, mcp_commands, print_json, slashed,
};

/// What became of one skill.
enum Status {
    Updated(Update),
    UpToDate,
    /// Installed at a commit asked for by hash, so there is nothing newer.
    Pinned,
    /// The user edited files that the update would replace.
    HeldBack(Update),
}

struct Update {
    commit: String,
    /// Every file that differs, and how.
    changes: BTreeMap<String, &'static str>,
    /// Those the user has edited too.
    edited: Vec<String>,
    /// The installed commit can't be fetched any more, so any difference
    /// might be the user's.
    base_missing: bool,
    /// MCP server commands that weren't in the installed version.
    new_commands: Vec<String>,
    diff: Option<String>,
}

pub fn update(root: &Path, home: &Path, names: &[String], mode: RunMode, diff: bool) -> Outcome {
    let path = manifest_path(root);
    let mut manifest = Manifest::load(&path)?;
    for name in names {
        match manifest.get(name) {
            None => bail!("no skill named {name:?} is installed here"),
            Some(entry) if entry.git.is_none() => bail!(
                "{name} was installed from a path. To update it, run `skx add {}` again.",
                entry.source
            ),
            Some(_) => {}
        }
    }
    let entries: Vec<(ManifestEntry, GitOrigin)> = manifest
        .skills
        .iter()
        .filter(|entry| names.is_empty() || names.contains(&entry.name))
        .filter_map(|entry| Some((entry.clone(), entry.git.clone()?)))
        .collect();

    let mut checkouts = Checkouts::default();
    let mut complete = true;
    let mut updated = false;
    let mut report = Vec::new();
    for (entry, origin) in entries {
        let dest = skx_core::skill_dir(entry.scope, root, home, &entry.name);
        let job = Job {
            entry: &entry,
            origin: &origin,
            dest: &dest,
            mode,
            diff,
        };
        let result = job.run(&mut checkouts).and_then(|(status, new)| {
            if let Some(new) = new {
                manifest.upsert(new);
                manifest.save(&path)?;
            }
            Ok(status)
        });
        complete &= !matches!(result, Err(_) | Ok(Status::HeldBack(_)));
        updated |= matches!(result, Ok(Status::Updated(_)));
        if mode.json {
            report.push(to_json(&entry, &origin, &result));
        } else {
            print(&entry, &origin, &result, mode.dry_run);
        }
    }

    if mode.json {
        print_json(&json!({ "dry_run": mode.dry_run, "skills": report }));
        return Ok(complete);
    }
    let local = manifest.skills.iter().filter(|s| s.git.is_none()).count();
    if names.is_empty() && local > 0 {
        say!("{local} skill(s) installed from a path weren't checked; `skx add` them again.");
    } else if manifest.skills.is_empty() {
        say!("No skills installed. Run `skx add <source>` first.");
    }
    if updated && !mode.dry_run {
        say!("Run `skx sync` to update your agent configs.");
    }
    Ok(complete)
}

/// Repositories fetched so far. Skills often share one.
#[derive(Default)]
struct Checkouts(HashMap<(String, Option<String>), Result<Checkout, String>>);

struct Checkout {
    /// Deletes the files when dropped.
    _temp: TempDir,
    /// Resolved, so that what's inside can be compared with it.
    dir: PathBuf,
    commit: String,
}

impl Checkouts {
    fn get(&mut self, url: &str, reference: Option<&str>) -> Result<&Checkout> {
        let key = (url.to_string(), reference.map(str::to_string));
        self.0
            .entry(key)
            .or_insert_with(|| fetch(url, reference).map_err(|e| format!("{e:#}")))
            .as_ref()
            .map_err(|e| anyhow!(e.clone()))
    }
}

fn fetch(url: &str, reference: Option<&str>) -> Result<Checkout> {
    // Checked again, as `skx.toml` may have come from someone else.
    let mut remote = RemoteSource::parse(url)
        .with_context(|| format!("{url:?} in skx.toml isn't a repository"))??;
    if let Some(reference) = reference {
        remote = remote.with_reference(reference)?;
    }
    let temp = tempfile::tempdir().context("could not create a temporary directory")?;
    let commit = remote.fetch(temp.path())?;
    Ok(Checkout {
        dir: temp.path().canonicalize()?,
        _temp: temp,
        commit,
    })
}

impl Checkout {
    /// The `SKILL.md` in the directory `path`, if it is there.
    fn skill_at(&self, path: Option<&str>) -> Option<PathBuf> {
        let file = self.dir.join(path.unwrap_or_default()).join("SKILL.md");
        let inside = file.canonicalize().ok()?.starts_with(&self.dir);
        (inside && file.is_file()).then_some(file)
    }

    /// Where the skill called `name` is, which may not be where it was.
    fn find(&self, name: &str, path: Option<&str>) -> Result<PathBuf> {
        if let Some(file) = self.skill_at(path) {
            let skill = skx_core::load_skill(&file).map_err(|e| {
                let dir = self.dir.display().to_string();
                anyhow!(
                    "the new version can't be read: {}",
                    e.to_string().replace(&dir, "")
                )
            })?;
            if skill.frontmatter.name.as_str() == name {
                return Ok(file);
            }
        }
        let request = AddRequest {
            source: String::new(),
            global: false,
            agents: Vec::new(),
            reference: None,
            skills: vec![name.to_string()],
            all: false,
        };
        choose_skills(&self.dir, &request)
            .ok()
            .and_then(|found| found.into_iter().next())
            .filter(|file| file.canonicalize().is_ok_and(|f| f.starts_with(&self.dir)))
            .context("it's no longer in the repository; it may have been renamed or removed")
    }
}

/// A version of a skill as installing it would leave it.
struct Staged {
    _temp: TempDir,
    dir: PathBuf,
    skill: Skill,
    files: BTreeMap<String, String>,
}

impl Staged {
    fn new(skill_md: &Path) -> Result<Self> {
        let temp = tempfile::tempdir().context("could not create a temporary directory")?;
        let dir = temp.path().join("skill");
        // The same rules as `skx add` for what belongs to a skill, and the
        // same refusal to follow links out of it.
        skx_core::install_skill(skill_md, None, &dir, Contents::WholeDirectory)?;
        Ok(Self {
            skill: skx_core::load_skill(&dir.join("SKILL.md"))?,
            files: fingerprint(&dir),
            dir,
            _temp: temp,
        })
    }
}

/// One skill to update.
struct Job<'a> {
    entry: &'a ManifestEntry,
    origin: &'a GitOrigin,
    dest: &'a Path,
    mode: RunMode,
    diff: bool,
}

impl Job<'_> {
    /// Also returns the manifest entry to record, if anything was written.
    fn run(&self, checkouts: &mut Checkouts) -> Result<(Status, Option<ManifestEntry>)> {
        let (entry, origin) = (self.entry, self.origin);
        let installed_md = self.dest.join("SKILL.md");
        if !installed_md.is_file() {
            let reference = origin.reference.as_ref();
            bail!(
                "it isn't installed on this machine; run `skx add {} --skill {}{}{}`",
                entry.source,
                entry.name,
                reference.map(|r| format!(" --ref {r}")).unwrap_or_default(),
                match entry.scope {
                    skx_core::Scope::Global => " --global",
                    skx_core::Scope::Local => "",
                }
            );
        }
        if origin.reference.as_deref().is_some_and(is_commit) {
            return Ok((Status::Pinned, None));
        }

        let latest = checkouts.get(&entry.source, origin.reference.as_deref())?;
        if latest.commit == origin.commit {
            return Ok((Status::UpToDate, None));
        }
        let commit = latest.commit.clone();
        let new_md = latest.find(&entry.name, origin.path.as_deref())?;
        let new_dir = new_md.parent().unwrap_or(&latest.dir);
        let new_path = slashed(new_dir.strip_prefix(&latest.dir).unwrap_or(new_dir));
        let new = Staged::new(&new_md)?;
        // Unavailable if the repository's history was rewritten.
        let old = checkouts
            .get(&entry.source, Some(&origin.commit))
            .ok()
            .and_then(|checkout| checkout.skill_at(origin.path.as_deref()))
            .and_then(|skill_md| Staged::new(&skill_md).ok());

        let installed = fingerprint(self.dest);
        let none = BTreeMap::new();
        let before = old.as_ref().map_or(&installed, |old| &old.files);
        let base = old.as_ref().map_or(&none, |old| &old.files);
        let mut changes = BTreeMap::new();
        for (file, hash) in &new.files {
            match before.get(file) {
                None => changes.insert(file.clone(), "added"),
                Some(was) if was != hash => changes.insert(file.clone(), "changed"),
                Some(_) => None,
            };
        }
        // Without the old version, a file that's only here may be the user's.
        for file in base.keys().filter(|file| !new.files.contains_key(*file)) {
            changes.insert(file.clone(), "removed");
        }
        let skill = skx_core::load_skill(&installed_md).ok();
        if old.is_none()
            && skill
                .as_ref()
                .is_some_and(|s| same_but_targets(s, &new.skill))
        {
            changes.remove("SKILL.md");
        }
        if changes.is_empty() {
            return Ok((Status::UpToDate, None));
        }

        let edited: Vec<String> = changes
            .keys()
            .filter(|file| {
                let Some(now) = installed.get(*file) else {
                    // Where case is ignored, `Notes.md` is in the way of
                    // `notes.md`, unless the update renames it.
                    return self.dest.join(file).is_file()
                        && !changes.iter().any(|(other, change)| {
                            *change == "removed" && other.eq_ignore_ascii_case(file)
                        });
                };
                if Some(now) == base.get(*file) || Some(now) == new.files.get(*file) {
                    return false;
                }
                // skx itself writes the chosen agents into `SKILL.md`.
                let known = [old.as_ref().map(|old| &old.skill), Some(&new.skill)];
                *file != "SKILL.md"
                    || !skill.as_ref().is_some_and(|skill| {
                        known
                            .into_iter()
                            .flatten()
                            .any(|k| same_but_targets(skill, k))
                    })
            })
            .cloned()
            .collect();

        let had = old
            .as_ref()
            .map(|old| &old.skill)
            .or(skill.as_ref())
            .map(mcp_commands)
            .unwrap_or_default();
        let result = Update {
            commit: commit.clone(),
            base_missing: old.is_none(),
            new_commands: mcp_commands(&new.skill)
                .into_iter()
                .filter(|command| !had.contains(command))
                .collect(),
            diff: match self.diff {
                true => {
                    let from = old.as_ref().map_or(self.dest, |old| &old.dir);
                    Some(skx_core::diff_dirs(from, &new.dir)?)
                }
                false => None,
            },
            changes,
            edited,
        };
        if !result.edited.is_empty() && !self.mode.force {
            return Ok((Status::HeldBack(result), None));
        }
        if self.mode.dry_run {
            return Ok((Status::Updated(result), None));
        }

        // The user's choice of agents outlives an update; the author's own
        // choice is followed for as long as the user hasn't changed it.
        if let Some(skill) = skill {
            let chosen = skill.frontmatter.targets;
            let followed = old
                .as_ref()
                .is_some_and(|old| old.skill.frontmatter.targets == chosen);
            if !followed && chosen != new.skill.frontmatter.targets {
                let mut kept = new.skill.clone();
                kept.frontmatter.targets = chosen;
                let text = skx_core::render_skill(&kept)?;
                std::fs::write(new.dir.join("SKILL.md"), text)?;
            }
        }
        apply(&result.changes, &new.dir, self.dest)?;
        let recorded = ManifestEntry {
            version: new.skill.frontmatter.effective_version().to_string(),
            git: Some(GitOrigin {
                commit,
                reference: origin.reference.clone(),
                path: (!new_path.is_empty()).then_some(new_path),
            }),
            ..entry.clone()
        };
        Ok((Status::Updated(result), Some(recorded)))
    }
}

fn is_commit(reference: &str) -> bool {
    matches!(reference.len(), 40 | 64) && reference.chars().all(|c| c.is_ascii_hexdigit())
}

fn same_but_targets(a: &Skill, b: &Skill) -> bool {
    let bare = |skill: &Skill| {
        let mut frontmatter = skill.frontmatter.clone();
        frontmatter.targets.clear();
        frontmatter
    };
    bare(a) == bare(b) && a.body.trim() == b.body.trim()
}

/// Clears `leftovers`, entries of the installed copy at `dest` that the
/// version just installed over it doesn't have. Returns those it kept
/// because they might be the user's.
///
/// `previous` is where the copy it replaced came from. Without that there is
/// nothing to say who put them there.
pub(super) fn clear_leftovers(
    dest: &Path,
    leftovers: &[String],
    previous: Option<&ManifestEntry>,
) -> Result<Vec<String>> {
    if leftovers.is_empty() {
        return Ok(Vec::new());
    }
    let old = previous.and_then(|entry| {
        let origin = entry.git.as_ref()?;
        let checkout = fetch(&entry.source, Some(&origin.commit)).ok()?;
        Staged::new(&checkout.skill_at(origin.path.as_deref())?).ok()
    });
    let Some(old) = old else {
        return Ok(leftovers.to_vec());
    };
    let mut unwanted = BTreeMap::new();
    let mut kept = Vec::new();
    for (file, hash) in fingerprint(dest) {
        let top = file.split('/').next().unwrap_or(&file);
        if !leftovers.iter().any(|name| name == top) {
            continue;
        }
        match old.files.get(&file) {
            Some(was) if *was == hash => {
                unwanted.insert(file, "removed");
            }
            Some(_) => kept.push(file),
            // Never part of the skill, so there is nothing to say about it.
            None => {}
        }
    }
    apply(&unwanted, &old.dir, dest)?;
    Ok(kept)
}

/// Makes `changes` in `dest`, leaving everything else there alone.
///
/// Each file is replaced whole. If this stops partway, running it again
/// finishes the job: files already at the new version aren't seen as edits.
fn apply(changes: &BTreeMap<String, &str>, from: &Path, dest: &Path) -> Result<()> {
    // Removals first, since a directory can take the place of a file.
    for file in changes
        .iter()
        .filter(|(_, c)| **c == "removed")
        .map(|c| c.0)
    {
        let path = dest.join(file);
        match std::fs::remove_file(&path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                return Err(e).with_context(|| format!("could not remove {}", path.display()));
            }
            _ => {}
        }
        for dir in path.ancestors().skip(1).take_while(|dir| *dir != dest) {
            // Fails on one that still holds something, which is the point.
            if std::fs::remove_dir(dir).is_err() {
                break;
            }
        }
    }
    let mut written: Vec<&String> = changes
        .iter()
        .filter(|(_, change)| **change != "removed")
        .map(|(file, _)| file)
        .collect();
    // Last, so the instructions never mention files that aren't there yet.
    written.sort_by_key(|file| *file == "SKILL.md");
    for file in written {
        let path = dest.join(file);
        let dir = path.parent().unwrap_or(dest);
        let temp = dir.join(format!(".skx-update-{}", std::process::id()));
        // Copied rather than written, to bring the executable bit along.
        let result = std::fs::create_dir_all(dir)
            .and_then(|()| std::fs::copy(from.join(file), &temp))
            .and_then(|_| std::fs::rename(&temp, &path));
        if let Err(e) = result {
            let _ = std::fs::remove_file(&temp);
            return Err(e).with_context(|| format!("could not write {}", path.display()));
        }
    }
    Ok(())
}

fn short(commit: &str) -> &str {
    commit.get(..7).unwrap_or(commit)
}

fn print(entry: &ManifestEntry, origin: &GitOrigin, result: &Result<Status>, dry_run: bool) {
    let name = &entry.name;
    let was = printable(short(&origin.commit));
    let update = match result {
        Err(error) => {
            eprintln!("{name}: {}", printable(&format!("{error:#}")));
            return;
        }
        Ok(Status::UpToDate) => return say!("{name} is up to date ({was})"),
        Ok(Status::Pinned) => return say!("{name} is pinned to commit {was}"),
        Ok(Status::HeldBack(update)) => {
            say!("{name} was not updated, to keep your changes:");
            update
        }
        Ok(Status::Updated(update)) => {
            let verb = if dry_run { "would update" } else { "updated" };
            say!("{name} {verb}: {was} → {}", short(&update.commit));
            update
        }
    };
    for (file, change) in &update.changes {
        let edited = update.edited.contains(file);
        let note = match result {
            Ok(Status::HeldBack(_)) if edited => " (you changed this too)",
            _ if edited && dry_run => " (would replace your changes)",
            _ if edited => " (replaced your changes)",
            _ => "",
        };
        say!("  {change} {}{note}", printable(file));
    }
    if matches!(result, Ok(Status::HeldBack(_))) {
        if update.base_missing {
            say!(
                "  The installed commit is gone from the repository, so skx can't tell its changes from yours."
            );
        }
        say!("  `skx update {name} --force` replaces your version.");
    }
    if !update.new_commands.is_empty() {
        say!(
            "  New MCP servers, which run these commands on your machine:\n    {}",
            update.new_commands.join("\n    ")
        );
    }
    if let Some(diff) = &update.diff {
        say!("\n{diff}");
    }
}

fn to_json(entry: &ManifestEntry, origin: &GitOrigin, result: &Result<Status>) -> Value {
    let (status, update, error) = match result {
        Ok(Status::Updated(update)) => ("updated", Some(update), None),
        Ok(Status::UpToDate) => ("up_to_date", None, None),
        Ok(Status::Pinned) => ("pinned", None, None),
        Ok(Status::HeldBack(update)) => ("held_back", Some(update), None),
        Err(error) => ("failed", None, Some(format!("{error:#}"))),
    };
    let changes: Vec<Value> = update
        .iter()
        .flat_map(|update| {
            update.changes.iter().map(|(path, change)| {
                json!({
                    "path": path,
                    "change": change,
                    "edited": update.edited.contains(path),
                })
            })
        })
        .collect();
    json!({
        "name": entry.name,
        "status": status,
        "from": origin.commit,
        "to": update.map(|update| &update.commit),
        "changes": changes,
        "new_mcp_commands": update.map(|update| &update.new_commands),
        "diff": update.and_then(|update| update.diff.as_ref()),
        "error": error,
    })
}
