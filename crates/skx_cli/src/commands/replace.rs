//! Works out what `skx add` does to a skill that is already installed.

use std::collections::BTreeMap;
use std::path::Path;

use skx_core::{Contents, Record, is_junk};

use super::update::Staged;

/// What installing a version over the copy on disk comes to.
#[derive(Default)]
pub struct Plan {
    /// Files to write or delete, as `update::apply` takes them.
    pub changes: BTreeMap<String, &'static str>,
    /// Those in `changes` that would lose something the user wrote.
    pub conflicts: Vec<String>,
    /// Files the user edited that the source hasn't changed.
    pub kept: Vec<String>,
    /// Files the source doesn't have, kept because they are or may be the
    /// user's.
    pub leftovers: Vec<String>,
}

/// Compares `new` with the copy in `dest`.
///
/// `base` is the version that was installed there. Without it any
/// difference might be the user's doing, so all of them count as conflicts.
pub fn plan(
    base: Option<&Record>,
    new: &Staged,
    dest: &Path,
    contents: Contents,
    force: bool,
) -> Plan {
    let installed = Record::of(dest).files;
    let was = |file: &str| base.and_then(|base| base.files.get(file));
    let new_files = &new.record.files;
    // The source has these, just not in a form skx could copy.
    let skipped = |file: &str| {
        let links = &new.copied.skipped_links;
        links.iter().any(|link| Path::new(file).starts_with(link))
    };
    let mut plan = Plan::default();

    for (file, hash) in new_files {
        let Some(now) = installed.get(file) else {
            plan.changes.insert(file.clone(), "added");
            // Where case is ignored, `Notes.md` is in the way of `notes.md`,
            // unless it's an old name for the same file.
            let renamed = installed
                .iter()
                .any(|(other, now)| other.eq_ignore_ascii_case(file) && was(other) == Some(now));
            if dest.join(file).is_file() && !renamed {
                plan.conflicts.push(file.clone());
            }
            continue;
        };
        if now == hash {
            continue;
        }
        if was(file) == Some(hash) && !force {
            plan.kept.push(file.clone());
            continue;
        }
        plan.changes.insert(file.clone(), "changed");
        if was(file) != Some(now) {
            plan.conflicts.push(file.clone());
        }
    }

    for (file, now) in installed.iter().filter(|f| !new_files.contains_key(f.0)) {
        let mut parts = file.split('/');
        let top = parts.next().unwrap_or(file);
        // Given one file, skx didn't look at what else is beside it.
        if !contents.covers(top) || is_junk(top) || parts.any(is_junk) || skipped(file) {
            continue;
        }
        match was(file) {
            Some(was) if was == now => {
                plan.changes.insert(file.clone(), "removed");
            }
            Some(_) => plan.leftovers.push(file.clone()),
            None if base.is_none() => plan.leftovers.push(file.clone()),
            // Never part of the skill, so there is nothing to say about it.
            None => {}
        }
    }
    plan
}
