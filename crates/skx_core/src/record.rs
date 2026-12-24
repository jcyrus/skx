//! Remembers what installing a skill put in the cache, so that a later
//! install can tell the user's edits from the source's changes.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{Result, SkillError};
use crate::fsutil::write_file;
use crate::model::Skill;
use crate::parser::{load_skill, render_skill};
use crate::state::hash_content;

/// A version of a skill, as its source had it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    /// The agents the source chose, as a hash. Kept apart from `files`
    /// because skx itself writes the user's choice into `SKILL.md`.
    pub targets: String,
    /// The hash of every file, by its `/`-separated path. `SKILL.md` is
    /// hashed without its targets.
    pub files: BTreeMap<String, String>,
}

impl Record {
    /// Describes the skill in `dir` as it is now.
    pub fn of(dir: &Path) -> Self {
        let mut files = fingerprint(dir);
        let skill = load_skill(&dir.join("SKILL.md")).ok();
        if let Some(skill) = &skill
            && let Some(hash) = hash_without_targets(skill)
        {
            files.insert("SKILL.md".to_string(), hash);
        }
        Self {
            targets: skill.as_ref().map(hash_targets).unwrap_or_default(),
            files,
        }
    }

    /// Beside the installed skills rather than inside one, where agents
    /// would read it.
    fn path(skill_dir: &Path) -> PathBuf {
        let name = skill_dir.file_name().unwrap_or_default().to_string_lossy();
        let caches = skill_dir.parent().unwrap_or(Path::new("."));
        caches.join(".records").join(format!("{name}.toml"))
    }

    /// The record for the skill installed in `skill_dir`. `None` if an older
    /// skx installed it, or the record can't be read: both mean not knowing.
    pub fn load(skill_dir: &Path) -> Option<Self> {
        toml::from_str(&std::fs::read_to_string(Self::path(skill_dir)).ok()?).ok()
    }

    pub fn save(&self, skill_dir: &Path) -> Result<()> {
        let path = Self::path(skill_dir);
        let text = toml::to_string(self).map_err(|source| SkillError::SerializeState {
            path: path.clone(),
            source,
        })?;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|source| SkillError::Io {
                path: dir.to_path_buf(),
                source,
            })?;
        }
        write_file(&path, text)
    }

    pub fn delete(skill_dir: &Path) {
        let _ = std::fs::remove_file(Self::path(skill_dir));
    }
}

pub fn hash_targets(skill: &Skill) -> String {
    let text = serde_yaml::to_string(&skill.frontmatter.targets).unwrap_or_default();
    hash_content(text.as_bytes())
}

fn hash_without_targets(skill: &Skill) -> Option<String> {
    let mut bare = skill.clone();
    bare.frontmatter.targets.clear();
    bare.body = bare.body.trim().to_string();
    Some(hash_content(render_skill(&bare).ok()?.as_bytes()))
}

/// Every file under `dir`, by its `/`-separated path, with a hash of its
/// exact content.
pub fn fingerprint(dir: &Path) -> BTreeMap<String, String> {
    walkdir::WalkDir::new(dir)
        .into_iter()
        .flatten()
        .filter(|entry| !entry.file_type().is_dir())
        .filter_map(|entry| {
            let bytes = std::fs::read(entry.path()).ok()?;
            let relative = entry.path().strip_prefix(dir).ok()?;
            let parts: Vec<_> = relative.iter().map(|p| p.to_string_lossy()).collect();
            Some((parts.join("/"), hash_content(&bytes)))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn choosing_agents_is_not_an_edit_but_changing_the_text_is() {
        let dir = tempfile::tempdir().unwrap();
        let skill = dir.path().join("a");
        std::fs::create_dir(&skill).unwrap();
        let write = |targets: &str, body: &str| {
            let text = format!("---\nname: a\ndescription: d\ntargets: {targets}\n---\n{body}");
            std::fs::write(skill.join("SKILL.md"), text).unwrap();
            Record::of(&skill)
        };
        let original = write("{}", "body\n");
        let chosen = write("{cursor: {}}", "\nbody\n");
        assert_eq!(original.files, chosen.files);
        assert_ne!(original.targets, chosen.targets);
        assert_ne!(original.files, write("{}", "other\n").files);

        assert_eq!(Record::load(&skill), None);
        original.save(&skill).unwrap();
        assert_eq!(Record::load(&skill), Some(original));
        Record::delete(&skill);
        assert_eq!(Record::load(&skill), None);
    }
}
