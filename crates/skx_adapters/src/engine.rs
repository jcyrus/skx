//! The one implementation of "write these skills out" and "take this skill
//! back", shared by `skx sync`, `skx export`, `skx remove` and the TUI.
//!
//! It lives here rather than in `skx_core` because it drives every
//! registered adapter, and core knows nothing about adapters.
//!
//! Two rules hold for every caller:
//!
//! - Nothing skx didn't write, or that was edited since, is overwritten or
//!   deleted unless the caller passes `force`. It is reported instead.
//! - One bad file never stops the run. Failures are collected, so the state
//!   always covers everything that did reach disk.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use skx_core::{
    ArtifactKind, ArtifactRecord, CompileCtx, DriftStatus, LinkStrategy, ManifestEntry, Preflight,
    Scope, Skill, StateFile, artifact_kind_and_sub_key,
};

use crate::{AdapterError, Artifact, KNOWN_TARGET_IDS, SkillAdapter, default_adapters};

/// Whether `skill` names no agent skx can compile for, and so installs
/// without ever reaching one. True of most published skills, since `targets`
/// is skx's own field. Callers should say so rather than report success.
pub fn reaches_no_agent(skill: &Skill) -> bool {
    let targets = &skill.frontmatter.targets;
    !KNOWN_TARGET_IDS.iter().any(|id| targets.contains_key(*id))
        && skill.frontmatter.mcp_servers().next().is_none()
}

/// Where a sync writes, and how insistent it is.
pub struct SyncOptions<'a> {
    /// Workspace root, which also locates locally-cached skills.
    pub root: &'a Path,
    pub home: &'a Path,
    /// Write standalone files under this directory instead of linking into
    /// the live workspace. This is what `skx export` does.
    pub export_to: Option<&'a Path>,
    /// Every skill in the manifest, including ones not being synced. A
    /// file one skill gives up may still be wanted by another.
    pub installed: &'a [ManifestEntry],
    /// Overwrite user content rather than reporting it as a conflict.
    pub force: bool,
}

impl SyncOptions<'_> {
    fn cache_of(&self, entry: &ManifestEntry) -> PathBuf {
        skx_core::skill_dir(entry.scope, self.root, self.home, &entry.name)
    }

    fn context<'c>(&'c self, entry: &ManifestEntry, cache: &'c Path) -> CompileCtx<'c> {
        CompileCtx {
            root: self.export_to.unwrap_or(self.root),
            home: self.home,
            // A portable bundle has no notion of "global".
            scope: match self.export_to {
                Some(_) => Scope::Local,
                None => entry.scope,
            },
            cache,
        }
    }
}

/// Why a destination was left alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictKind {
    /// skx wrote it, and it was edited since.
    Edited,
    /// skx has no record of writing it.
    Foreign,
    /// The skill no longer targets this agent, but the file was edited, so
    /// it is still there and the agent still reads it.
    EditedButUnwanted,
}

/// A destination left alone because writing it would destroy user content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Conflict {
    pub skill: String,
    pub target: String,
    pub path: PathBuf,
    pub kind: ConflictKind,
}

/// Something that didn't happen, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    pub skill: String,
    pub target: String,
    pub message: String,
}

/// An artifact a sync deleted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Removed {
    pub skill: String,
    pub path: PathBuf,
    /// Only the skill's part of a shared file went; the file is still there.
    pub from_shared_file: bool,
}

/// Everything a sync did and declined to do.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SyncReport {
    pub written: usize,
    /// `(skill, relative path)` of files moved into the cache. skx moved
    /// files nobody asked it to move, so callers must say so.
    pub adopted: Vec<(String, PathBuf)>,
    /// Artifacts deleted because the skill no longer produces them: a
    /// target was turned off, or its scope changed.
    pub removed: Vec<Removed>,
    /// `(skill, path)` of global artifacts this workspace stopped using.
    /// Other workspaces may still need them, so they were left in place.
    pub left_shared: Vec<(String, PathBuf)>,
    pub conflicts: Vec<Conflict>,
    /// Targets that can't represent the skill, e.g. Copilot at global
    /// scope. Expected, so it doesn't make the run a failure.
    pub unsupported: Vec<Problem>,
    pub failures: Vec<Problem>,
}

impl SyncReport {
    /// Whether every supported target was written.
    pub fn is_clean(&self) -> bool {
        self.conflicts.is_empty() && self.failures.is_empty()
    }
}

/// Compiles `skills` through every adapter and writes the results, removes
/// what they no longer produce, and updates `state` to match. The caller saves `state`, and should do so whatever the
/// report says.
///
/// `on_skill` is called with each skill's name and position before it is
/// written; returning `false` stops the run there.
pub fn sync_skills(
    skills: &[(ManifestEntry, Skill)],
    state: &mut StateFile,
    options: &SyncOptions,
    mut on_skill: impl FnMut(&str, usize) -> bool,
) -> SyncReport {
    let adapters = default_adapters();
    let mut report = SyncReport::default();

    // Before writing, not after: where one agent's directory is a link to
    // another's, both targets share a path, and removing the disabled one
    // last would take the enabled one with it.
    prune(skills, state, options, &mut report);

    for (index, (entry, skill)) in skills.iter().enumerate() {
        if !on_skill(&entry.name, index) {
            break;
        }
        let cache = options.cache_of(entry);
        let ctx = options.context(entry, &cache);
        for adapter in &adapters {
            sync_target(
                adapter.as_ref(),
                entry,
                skill,
                &ctx,
                state,
                options,
                &mut report,
            );
        }
    }
    report
}

/// Identifies an artifact the way state does.
type Key = (PathBuf, Option<String>);

/// What a set of skills wants on disk right now.
#[derive(Default)]
struct Claims {
    owners: HashMap<Key, Vec<String>>,
    /// `(skill, target)` pairs that failed to compile. What they want is
    /// unknown, which is no reason to delete what they have.
    unknown: HashSet<(String, String)>,
}

impl Claims {
    fn add(&mut self, entry: &ManifestEntry, skill: &Skill, options: &SyncOptions) {
        let cache = options.cache_of(entry);
        let ctx = options.context(entry, &cache);
        for adapter in default_adapters() {
            match adapter.compile(skill, &ctx) {
                Ok(output) => {
                    for artifact in &output.artifacts {
                        let (_, sub_key) = artifact_kind_and_sub_key(artifact);
                        self.owners
                            .entry((artifact.path().to_path_buf(), sub_key))
                            .or_default()
                            .push(entry.name.clone());
                    }
                }
                Err(AdapterError::Unsupported { .. }) => {}
                Err(_) => {
                    self.unknown
                        .insert((entry.name.clone(), adapter.target_name().to_string()));
                }
            }
        }
    }

    /// Whether `record` is still wanted, handing it to another skill if the
    /// one that wrote it has let go.
    fn keep(&self, record: &mut ArtifactRecord) -> bool {
        let key = (record.path.clone(), record.sub_key.clone());
        match self.owners.get(&key) {
            Some(owners) => {
                if !owners.contains(&record.skill) {
                    record.skill.clone_from(&owners[0]);
                }
                true
            }
            None => self
                .unknown
                .contains(&(record.skill.clone(), record.target.clone())),
        }
    }
}

/// Removes artifacts recorded for `skills` that they no longer produce.
fn prune(
    skills: &[(ManifestEntry, Skill)],
    state: &mut StateFile,
    options: &SyncOptions,
    report: &mut SyncReport,
) {
    let mut claims = Claims::default();
    for (entry, skill) in skills {
        claims.add(entry, skill, options);
    }
    for entry in options.installed {
        if !skills.iter().any(|(synced, _)| synced.name == entry.name)
            && let Ok(skill) = skx_core::load_skill(&options.cache_of(entry).join("SKILL.md"))
        {
            claims.add(entry, &skill, options);
        }
    }

    let mut kept = Vec::with_capacity(state.artifacts.len());
    for mut record in std::mem::take(&mut state.artifacts) {
        let Some((entry, _)) = skills.iter().find(|(entry, _)| entry.name == record.skill) else {
            kept.push(record);
            continue;
        };
        if options
            .export_to
            .is_some_and(|out| !is_exported_to(&record.path, out))
            || claims.keep(&mut record)
        {
            kept.push(record);
            continue;
        }
        let named = (record.skill.clone(), record.path.clone());
        if is_inside(&record.path, &options.cache_of(entry)) {
            // Reached through a linked directory, this is the cached skill
            // itself. Stop tracking it; deleting it would destroy the skill.
            continue;
        }
        if options.export_to.is_none()
            && entry.scope == Scope::Local
            && !record.path.starts_with(options.root)
        {
            if record.path.symlink_metadata().is_ok() {
                report.left_shared.push(named);
            }
            continue;
        }
        match remove_one(&record, options.force) {
            Ok(Removal::Removed) => report.removed.push(Removed {
                from_shared_file: record.sub_key.is_some(),
                skill: record.skill,
                path: record.path,
            }),
            Ok(Removal::AlreadyGone) => {}
            Ok(Removal::Kept) => {
                report.conflicts.push(Conflict {
                    skill: record.skill.clone(),
                    target: record.target.clone(),
                    path: record.path.clone(),
                    kind: ConflictKind::EditedButUnwanted,
                });
                kept.push(record);
            }
            Err(e) => {
                report.failures.push(Problem {
                    skill: record.skill.clone(),
                    target: record.target.clone(),
                    message: e.to_string(),
                });
                kept.push(record);
            }
        }
    }
    state.artifacts = kept;
}

/// Whether `path` was exported to `out` itself, rather than to another
/// export directory nested beneath it. Everything skx exports sits under a
/// dot-directory (`.claude/`, `.cursor/`) at the top of the bundle.
fn is_exported_to(path: &Path, out: &Path) -> bool {
    path.strip_prefix(out).is_ok_and(|relative| {
        relative
            .components()
            .next()
            .is_some_and(|top| top.as_os_str().to_string_lossy().starts_with('.'))
    })
}

/// Whether `path` really lives in `dir`, following links in its parents but
/// not `path` itself: a link *to* the cache is ours to delete.
fn is_inside(path: &Path, dir: &Path) -> bool {
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return false;
    };
    match (parent.canonicalize(), dir.canonicalize()) {
        (Ok(parent), Ok(dir)) => parent.join(name).starts_with(dir),
        _ => false,
    }
}

/// Splits off the records another installed skill still wants, such as an
/// MCP server two skills depend on, handing those over in `state`. Returns
/// the rest, which are safe to delete.
pub fn release_shared(
    records: Vec<ArtifactRecord>,
    state: &mut StateFile,
    options: &SyncOptions,
) -> Vec<ArtifactRecord> {
    let mut claims = Claims::default();
    for entry in options.installed {
        if let Ok(skill) = skx_core::load_skill(&options.cache_of(entry).join("SKILL.md")) {
            claims.add(entry, &skill, options);
        }
    }
    let mut unclaimed = Vec::new();
    for mut record in records {
        if claims.keep(&mut record) {
            state.upsert(record);
        } else {
            unclaimed.push(record);
        }
    }
    unclaimed
}

fn sync_target(
    adapter: &dyn SkillAdapter,
    entry: &ManifestEntry,
    skill: &Skill,
    ctx: &CompileCtx,
    state: &mut StateFile,
    options: &SyncOptions,
    report: &mut SyncReport,
) {
    let target = adapter.target_name();
    let problem = |message: String| Problem {
        skill: entry.name.clone(),
        target: target.to_string(),
        message,
    };

    let output = match adapter.compile(skill, ctx) {
        Ok(output) => output,
        Err(e @ AdapterError::Unsupported { .. }) => {
            report.unsupported.push(problem(e.to_string()));
            return;
        }
        Err(e) => {
            report.failures.push(problem(e.to_string()));
            return;
        }
    };

    let strategy = match options.export_to {
        Some(_) => LinkStrategy::Compile,
        None => adapter.link_strategy(),
    };
    for artifact in &output.artifacts {
        match write_artifact(artifact, strategy, ctx, state, options.force) {
            Ok(Written::Done(write)) => {
                let (kind, sub_key) = artifact_kind_and_sub_key(artifact);
                if kind == ArtifactKind::OwnedDir {
                    // An older skx tracked `<dir>/SKILL.md` on its own. That
                    // path now resolves into the cache, so acting on the
                    // stale record would delete the cached skill.
                    let dir = artifact.path();
                    state
                        .artifacts
                        .retain(|r| r.path == dir || !r.path.starts_with(dir));
                }
                state.upsert(ArtifactRecord {
                    path: artifact.path().to_path_buf(),
                    sub_key,
                    skill: entry.name.clone(),
                    skill_version: skill.frontmatter.version.clone(),
                    target: target.to_string(),
                    kind,
                    content_hash: write.content_hash,
                    symlink_target: write.symlink_target,
                });
                report.written += 1;
                report
                    .adopted
                    .extend(write.adopted.into_iter().map(|p| (entry.name.clone(), p)));
            }
            Ok(Written::Blocked(kind)) => report.conflicts.push(Conflict {
                skill: entry.name.clone(),
                target: target.to_string(),
                path: artifact.path().to_path_buf(),
                kind,
            }),
            Err(e) => report.failures.push(problem(e.to_string())),
        }
    }
}

enum Written {
    Done(skx_core::WriteResult),
    Blocked(ConflictKind),
}

fn write_artifact(
    artifact: &Artifact,
    strategy: LinkStrategy,
    ctx: &CompileCtx,
    state: &StateFile,
    force: bool,
) -> skx_core::Result<Written> {
    let skill_md = ctx.cache.join("SKILL.md");
    let cache_source = (strategy == LinkStrategy::Symlink).then_some(skill_md.as_path());
    let (_, sub_key) = artifact_kind_and_sub_key(artifact);
    let record = state.record_for(artifact.path(), sub_key.as_deref());

    match skx_core::preflight(artifact, strategy, cache_source, record)? {
        Preflight::Clear => {}
        Preflight::Untouched => {
            // An untouched directory holds only skx's own copy (Windows
            // without symlinks). `apply` would adopt files from it that
            // were since deleted upstream, so clear it first.
            if let Artifact::OwnedDir { path, source } = artifact
                && path.canonicalize().ok() != source.canonicalize().ok()
            {
                skx_core::remove_owned_dir(path)?;
            }
        }
        Preflight::Modified if !force => return Ok(Written::Blocked(ConflictKind::Edited)),
        Preflight::Foreign if !force => return Ok(Written::Blocked(ConflictKind::Foreign)),
        Preflight::Modified | Preflight::Foreign => {}
    }
    skx_core::apply(artifact, strategy, cache_source).map(Written::Done)
}

/// What [`remove_artifacts`] did with each record.
#[derive(Debug, Default)]
pub struct RemoveReport {
    pub removed: usize,
    /// Edited since skx wrote them, so left in place and no longer tracked.
    pub kept: Vec<PathBuf>,
    /// Couldn't be removed. The caller should keep tracking these.
    pub failures: Vec<(ArtifactRecord, skx_core::SkillError)>,
}

/// Deletes the artifacts behind `records`, leaving anything that was edited
/// by hand unless `force` is set.
pub fn remove_artifacts(records: Vec<ArtifactRecord>, force: bool) -> RemoveReport {
    let mut report = RemoveReport::default();
    for record in records {
        match remove_one(&record, force) {
            Ok(Removal::Removed) => report.removed += 1,
            Ok(Removal::Kept) => report.kept.push(record.path),
            Ok(Removal::AlreadyGone) => {}
            Err(e) => report.failures.push((record, e)),
        }
    }
    report
}

enum Removal {
    Removed,
    Kept,
    AlreadyGone,
}

fn remove_one(record: &ArtifactRecord, force: bool) -> skx_core::Result<Removal> {
    match skx_core::audit_record(record, None)? {
        DriftStatus::Missing => return Ok(Removal::AlreadyGone),
        DriftStatus::UserModified if !force => return Ok(Removal::Kept),
        _ => {}
    }
    let sub_key = record.sub_key.as_deref().unwrap_or_default();
    match record.kind {
        ArtifactKind::OwnedFile => skx_core::remove_owned_file(&record.path)?,
        ArtifactKind::OwnedDir => skx_core::remove_owned_dir(&record.path)?,
        ArtifactKind::Region => skx_core::remove_region(&record.path, sub_key)?,
        ArtifactKind::MergeJson => skx_core::remove_json_pointer(&record.path, sub_key)?,
        ArtifactKind::MergeYaml => skx_core::remove_yaml_entry(&record.path, sub_key)?,
    }
    Ok(Removal::Removed)
}

/// Records for the global artifacts `skill` would produce, whether or not
/// this workspace wrote them.
///
/// Global artifacts are shared but state is per-workspace, so the workspace
/// removing a global skill may hold no record of its links.
/// [`remove_artifacts`] still checks each against disk, so one that differs
/// from what skx would write is kept.
pub fn global_records(skill: &Skill, root: &Path, home: &Path) -> Vec<ArtifactRecord> {
    let name = skill.frontmatter.name.as_str();
    let cache = skx_core::skill_dir(Scope::Global, root, home, name);
    let skill_md = cache.join("SKILL.md");
    let ctx = CompileCtx {
        root,
        home,
        scope: Scope::Global,
        cache: &cache,
    };
    let mut records = Vec::new();
    for adapter in default_adapters() {
        let strategy = adapter.link_strategy();
        let Ok(output) = adapter.compile(skill, &ctx) else {
            continue;
        };
        for artifact in &output.artifacts {
            let cache_source = (strategy == LinkStrategy::Symlink).then_some(skill_md.as_path());
            let Ok(content_hash) = skx_core::fresh_hash(artifact, strategy, cache_source) else {
                continue;
            };
            let is_link = artifact
                .path()
                .symlink_metadata()
                .is_ok_and(|m| m.file_type().is_symlink());
            let (kind, sub_key) = artifact_kind_and_sub_key(artifact);
            records.push(ArtifactRecord {
                path: artifact.path().to_path_buf(),
                sub_key,
                skill: name.to_string(),
                skill_version: skill.frontmatter.version.clone(),
                target: adapter.target_name().to_string(),
                kind,
                content_hash,
                symlink_target: (is_link && kind == ArtifactKind::OwnedDir).then(|| cache.clone()),
            });
        }
    }
    records
}
