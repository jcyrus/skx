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
    /// Overwrite user content rather than reporting it as a conflict.
    pub force: bool,
}

/// A destination left alone because writing it would destroy user content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Conflict {
    pub skill: String,
    pub target: &'static str,
    pub path: PathBuf,
    /// `true` if skx wrote this and it was edited since; `false` if skx has
    /// no record of it at all.
    pub was_ours: bool,
}

/// Something that didn't happen, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    pub skill: String,
    pub target: &'static str,
    pub message: String,
}

/// Everything a sync did and declined to do.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SyncReport {
    pub written: usize,
    /// `(skill, relative path)` of files moved into the cache. skx moved
    /// files nobody asked it to move, so callers must say so.
    pub adopted: Vec<(String, PathBuf)>,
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

/// Compiles `skills` through every adapter and writes the results, updating
/// `state` to match. The caller saves `state`, and should do so whatever the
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

    for (index, (entry, skill)) in skills.iter().enumerate() {
        if !on_skill(&entry.name, index) {
            break;
        }
        let cache = skx_core::skill_dir(entry.scope, options.root, options.home, &entry.name);
        let ctx = CompileCtx {
            root: options.export_to.unwrap_or(options.root),
            home: options.home,
            // A portable bundle has no notion of "global".
            scope: match options.export_to {
                Some(_) => Scope::Local,
                None => entry.scope,
            },
            cache: &cache,
        };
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
        target,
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
            Ok(Written::Blocked { was_ours }) => report.conflicts.push(Conflict {
                skill: entry.name.clone(),
                target,
                path: artifact.path().to_path_buf(),
                was_ours,
            }),
            Err(e) => report.failures.push(problem(e.to_string())),
        }
    }
}

enum Written {
    Done(skx_core::WriteResult),
    Blocked { was_ours: bool },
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
        Preflight::Modified if !force => return Ok(Written::Blocked { was_ours: true }),
        Preflight::Foreign if !force => return Ok(Written::Blocked { was_ours: false }),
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
