//! Implementations behind each CLI subcommand. Thin orchestration only:
//! all the actual parsing/writing/drift logic lives in `skx_core`, and
//! target-specific compilation lives in `skx_adapters`.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use skx_adapters::engine::{
    SyncOptions, SyncReport, global_records, remove_artifacts, sync_skills,
};
use skx_core::{
    CompileCtx, DriftStatus, LinkStrategy, Manifest, ManifestEntry, Scope, Skill, SkillName,
    StateFile, artifact_kind_and_sub_key, default_pick, group_by_name, manifest_path,
    scan_for_unmanaged_skills, state_path,
};

pub fn init(root: &Path) -> Result<()> {
    let path = manifest_path(root);
    if path.exists() {
        println!("{} already exists; leaving it untouched.", path.display());
        return Ok(());
    }

    let mut detected = Vec::new();
    if root.join(".claude").is_dir() {
        detected.push("claude_code".to_string());
    }
    if root.join(".cursor").is_dir() {
        detected.push("cursor".to_string());
    }
    if root.join(".github/copilot-instructions.md").is_file() {
        detected.push("copilot".to_string());
    }
    if root.join(".agents").is_dir() {
        detected.push("antigravity".to_string());
    }
    if root.join(".vscode/mcp.json").is_file() {
        detected.push("mcp".to_string());
    }

    let manifest = Manifest {
        detected_targets: detected.clone(),
        skills: Vec::new(),
    };
    manifest.save(&path)?;

    if detected.is_empty() {
        println!(
            "Initialized {} (no existing agent folders detected).",
            path.display()
        );
    } else {
        println!(
            "Initialized {} — detected targets: {}",
            path.display(),
            detected.join(", ")
        );
    }
    Ok(())
}

/// Directories the Agent Skills spec defines alongside `SKILL.md`.
///
/// An allowlist rather than "copy everything": a skill is often authored
/// inside a git checkout, and mirroring the whole directory would drag
/// `.git/`, editor state and build output into the cache.
const BUNDLED_DIRS: &[&str] = &["scripts", "references", "assets"];

/// Copies a skill into the cache, returning which spec directories it had.
///
/// Everything is copied to a staging directory before the installed copy is
/// touched. `source` may reach into `dest_dir` through a link, and replacing
/// files in place then truncated the very file being read. It also means a
/// copy that fails halfway leaves the installed skill as it was.
fn install_into_cache(skill_md: &Path, dest_dir: &Path) -> Result<Vec<String>> {
    let caches = dest_dir
        .parent()
        .context("the cached skill has no parent directory")?;
    std::fs::create_dir_all(caches)?;
    let staging = Staging(caches.join(format!(".staging-{}", std::process::id())));
    std::fs::create_dir(&staging.0)?;

    std::fs::copy(skill_md, staging.0.join("SKILL.md"))?;
    let mut bundled = Vec::new();
    if let Some(source_dir) = skill_md.parent() {
        for name in BUNDLED_DIRS {
            let from = source_dir.join(name);
            if from.is_dir() {
                copy_tree(&from, &staging.0.join(name))?;
                bundled.push((*name).to_string());
            }
        }
    }

    std::fs::create_dir_all(dest_dir)?;
    for name in &bundled {
        // Replace rather than merge, so a file deleted upstream doesn't
        // linger in the cache and keep resolving.
        let to = dest_dir.join(name);
        if to.exists() {
            std::fs::remove_dir_all(&to)?;
        }
        std::fs::rename(staging.0.join(name), &to)?;
    }
    std::fs::rename(staging.0.join("SKILL.md"), dest_dir.join("SKILL.md"))?;
    Ok(bundled)
}

/// A scratch directory that is deleted however the install ends.
struct Staging(PathBuf);

impl Drop for Staging {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn copy_tree(source: &Path, dest: &Path) -> Result<()> {
    std::fs::create_dir_all(dest)?;
    for entry in walkdir::WalkDir::new(source).min_depth(1) {
        let entry = entry?;
        let relative = entry.path().strip_prefix(source).unwrap_or(entry.path());
        let target = dest.join(relative);
        if entry.file_type().is_dir() {
            std::fs::create_dir_all(&target)?;
        } else {
            std::fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
}

pub fn add(root: &Path, home: &Path, source: &str, global: bool) -> Result<()> {
    if source.contains("://") {
        bail!(
            "URL sources aren't supported yet — pass a local path to a SKILL.md \
             file or a directory containing one."
        );
    }

    let source_path = Path::new(source);
    let skill_md_path = if source_path.is_dir() {
        source_path.join("SKILL.md")
    } else {
        source_path.to_path_buf()
    };
    if !skill_md_path.is_file() {
        bail!("no SKILL.md found at {}", skill_md_path.display());
    }

    let skill = skx_core::load_skill(&skill_md_path)?;
    let scope = if global { Scope::Global } else { Scope::Local };
    let dest_dir = skx_core::skill_dir(scope, root, home, skill.frontmatter.name.as_str());
    let dest = dest_dir.join("SKILL.md");

    // Reached through one of skx's own links, the "source" is the installed
    // copy. There is nothing to install, and recording the link as where the
    // skill came from would lose the real origin.
    if let (Ok(from), Ok(to)) = (skill_md_path.canonicalize(), dest.canonicalize())
        && from == to
    {
        bail!(
            "{} is already skx's installed copy of {}; nothing to add",
            source,
            skill.frontmatter.name
        );
    }

    // A skill is a directory: the spec allows `scripts/`, `references/` and
    // `assets/` beside `SKILL.md`, and the body refers to them by relative
    // path. Copying only `SKILL.md` left those behind, so every such
    // reference dangled the moment the skill was linked anywhere other than
    // its original directory.
    let bundled = install_into_cache(&skill_md_path, &dest_dir)?;
    if !bundled.is_empty() {
        println!("Bundled: {}", bundled.join(", "));
    }

    let path = manifest_path(root);
    let mut manifest = Manifest::load(&path)?;
    manifest.upsert(ManifestEntry {
        name: skill.frontmatter.name.to_string(),
        source: source.to_string(),
        scope,
        version: skill.frontmatter.version.clone(),
    });
    manifest.save(&path)?;

    println!(
        "Added {} v{} ({scope:?} scope) → {}",
        skill.frontmatter.name,
        skill.frontmatter.version,
        dest.display()
    );
    println!("Run `skx sync` to compile it into your agent configs.");
    Ok(())
}

pub fn list(root: &Path) -> Result<()> {
    let manifest = Manifest::load(&manifest_path(root))?;
    if manifest.skills.is_empty() {
        println!("No skills installed. Run `skx add <path>` first.");
        return Ok(());
    }
    for entry in &manifest.skills {
        println!(
            "{} v{} ({:?}) — {}",
            entry.name, entry.version, entry.scope, entry.source
        );
    }
    Ok(())
}

/// The " (would declare X on import)" suffix shown next to a candidate
/// that doesn't yet declare the target matching where it was found —
/// informational only, since this command never actually imports anything.
fn target_hint(skill: &skx_core::DiscoveredSkill) -> String {
    match skill.found_in.default_target_key() {
        Some(key) if !skill.skill.frontmatter.targets.contains_key(key) => {
            format!(" (would declare {key} on import)")
        }
        _ => String::new(),
    }
}

/// Reports `SKILL.md` files that already exist on disk (in the global
/// caches, this workspace's own `.claude/skills`/`.agents/skills`, or any
/// `extra_roots`) but aren't yet tracked by skx — the case of someone
/// who's been hand-managing skills since before installing skx.
///
/// Report-only, on purpose: this never writes to `skx.toml` or copies
/// anything into the cache, so running it in CI or by habit can't
/// silently change what's installed. To actually bring skills in, open
/// `skx tui` and press `d`.
pub fn discover(root: &Path, home: &Path, extra_roots: &[PathBuf]) -> Result<()> {
    let manifest = Manifest::load(&manifest_path(root))?;
    let found = scan_for_unmanaged_skills(&manifest, root, home, extra_roots);

    if found.is_empty() {
        println!("No unmanaged skills found.");
        return Ok(());
    }

    let groups = group_by_name(&found);
    let conflicts = groups.values().filter(|g| g.len() > 1).count();

    for indices in groups.values() {
        if indices.len() == 1 {
            let skill = &found[indices[0]];
            println!(
                "{} v{} ({:?}){} — {}",
                skill.skill.frontmatter.name,
                skill.skill.frontmatter.version,
                skill.scope_hint,
                target_hint(skill),
                skill.path.display()
            );
        } else {
            let pick = default_pick(&found, indices);
            println!(
                "{} — {} candidates found, conflict:",
                found[indices[0]].skill.frontmatter.name,
                indices.len()
            );
            for &i in indices {
                let skill = &found[i];
                let marker = if i == pick { "*" } else { " " };
                println!(
                    "  {marker} v{} ({:?}){} — {}",
                    skill.skill.frontmatter.version,
                    skill.scope_hint,
                    target_hint(skill),
                    skill.path.display()
                );
            }
        }
    }

    println!(
        "\n{} unmanaged skill(s) found ({conflicts} naming conflict(s), marked with * for the default pick).",
        found.len()
    );
    println!("Run `skx tui` and press 'd' to review and import them.");
    Ok(())
}

/// Loads the cached copy of every entry, reporting the ones that can't be
/// read. The second value is how many that was.
fn load_entries(
    entries: &[ManifestEntry],
    root: &Path,
    home: &Path,
) -> (Vec<(ManifestEntry, Skill)>, usize) {
    let mut loaded = Vec::new();
    let mut unreadable = 0usize;
    for entry in entries {
        let cache_file = skx_core::skill_path(entry.scope, root, home, &entry.name);
        match skx_core::load_skill(&cache_file) {
            Ok(skill) => loaded.push((entry.clone(), skill)),
            Err(e) => {
                eprintln!("skipping {}: {e}", entry.name);
                unreadable += 1;
            }
        }
    }
    (loaded, unreadable)
}

/// Prints everything a sync did that the user should know about, and turns
/// anything left undone into an error so scripts can see it.
fn finish_sync(report: &SyncReport, unreadable: usize, command: &str) -> Result<()> {
    for (skill, file) in &report.adopted {
        println!("  adopted {} into the cache for {skill}", file.display());
    }
    for problem in report.unsupported.iter().chain(&report.failures) {
        eprintln!("  [{}] {}", problem.target, problem.message);
    }
    for conflict in &report.conflicts {
        let why = if conflict.was_ours {
            "edited since skx wrote it"
        } else {
            "not written by skx"
        };
        eprintln!(
            "  [{} / {}] kept {} — {why}",
            conflict.skill,
            conflict.target,
            conflict.path.display()
        );
    }
    if !report.conflicts.is_empty() {
        eprintln!("To replace a kept file with skx's version: `skx {command} <name> --force`.");
    }

    let undone = report.conflicts.len() + report.failures.len() + unreadable;
    if undone > 0 {
        bail!("{undone} item(s) were not written");
    }
    Ok(())
}

/// The manifest entries called `names`, or all of them if none are given.
fn select_entries(manifest: &Manifest, names: &[String]) -> Result<Vec<ManifestEntry>> {
    if names.is_empty() {
        return Ok(manifest.skills.clone());
    }
    names
        .iter()
        .map(|name| {
            manifest
                .get(name)
                .cloned()
                .with_context(|| format!("no installed skill named {name}"))
        })
        .collect()
}

pub fn sync(root: &Path, home: &Path, names: &[String], force: bool) -> Result<()> {
    let manifest = Manifest::load(&manifest_path(root))?;
    if manifest.skills.is_empty() {
        println!("No skills installed. Run `skx add <path>` first.");
        return Ok(());
    }

    let entries = select_entries(&manifest, names)?;
    let mut state = StateFile::load(&state_path(root))?;
    let (skills, unreadable) = load_entries(&entries, root, home);
    let options = SyncOptions {
        root,
        home,
        export_to: None,
        force,
    };
    let report = sync_skills(&skills, &mut state, &options, |_, _| true);
    // Saved before anything is reported, so a partly failed run still
    // tracks every artifact that reached disk.
    state.save(&state_path(root))?;

    println!(
        "Synced {} skill(s), wrote/linked {} artifact(s).",
        skills.len(),
        report.written
    );
    finish_sync(&report, unreadable, "sync")
}

/// Compiles installed skills into standalone static files under `out`, for
/// committing to a team repo or feeding to CI/CD — unlike `sync`, this never
/// depends on `~/.config/skx` or `.skx/` being present wherever the output
/// ends up.
///
/// `out` is often an existing repository, so it gets the same protection as
/// a workspace: files skx didn't export are kept. What was exported is
/// tracked in `.skx/export-state.toml`, in *this* workspace, so the bundle
/// itself stays free of skx bookkeeping.
pub fn export(root: &Path, home: &Path, out: &Path, names: &[String], force: bool) -> Result<()> {
    let manifest = Manifest::load(&manifest_path(root))?;
    if manifest.skills.is_empty() {
        println!("No skills installed. Run `skx add <path>` first.");
        return Ok(());
    }

    let entries = select_entries(&manifest, names)?;
    std::fs::create_dir_all(out)?;
    // Absolute, so records from different output directories stay distinct.
    let target_root = out.canonicalize()?;
    let export_state_path = root.join(".skx/export-state.toml");
    let mut state = StateFile::load(&export_state_path)?;
    let (skills, unreadable) = load_entries(&entries, root, home);
    let options = SyncOptions {
        root,
        home,
        export_to: Some(&target_root),
        force,
    };
    let report = sync_skills(&skills, &mut state, &options, |_, _| true);
    state.save(&export_state_path)?;

    println!(
        "Exported {} skill(s), wrote {} file(s) to {}",
        skills.len(),
        report.written,
        out.display()
    );
    finish_sync(&report, unreadable, "export")
}

/// Uninstalls `name`.
///
/// A global skill's cache and links are shared by every workspace that
/// installed it, and skx has no list of those. So removing one only
/// deregisters it here unless `global` says to delete it everywhere.
pub fn remove(root: &Path, home: &Path, name: &str, global: bool, force: bool) -> Result<()> {
    let path = manifest_path(root);
    let mut manifest = Manifest::load(&path)?;
    let entry = manifest.get(name).cloned();
    let scope = match (&entry, global) {
        (Some(entry), true) if entry.scope == Scope::Local => {
            bail!("{name} is installed in this workspace, not globally; run without --global")
        }
        (Some(entry), _) => entry.scope,
        // Not registered here, but the global copy can still be deleted.
        (None, true) if SkillName::parse(name).is_ok() => Scope::Global,
        (None, _) => {
            println!("No installed skill named {name}.");
            return Ok(());
        }
    };
    let cache_dir = skx_core::skill_dir(scope, root, home, name);
    if entry.is_none() && !cache_dir.exists() {
        println!("No global skill named {name}.");
        return Ok(());
    }

    let mut state = StateFile::load(&state_path(root))?;
    let mut records = state.remove_skill(name);

    if scope == Scope::Global && !global {
        manifest.remove(name);
        manifest.save(&path)?;
        state.save(&state_path(root))?;
        println!("Removed {name} from this workspace.");
        println!(
            "Its global copy and links were kept, since other workspaces may use them. \
             To delete it everywhere: `skx remove {name} --global`."
        );
        return Ok(());
    }

    if scope == Scope::Global
        && let Ok(skill) = skx_core::load_skill(&cache_dir.join("SKILL.md"))
    {
        for record in global_records(&skill, root, home) {
            if !records
                .iter()
                .any(|r| r.path == record.path && r.sub_key == record.sub_key)
            {
                records.push(record);
            }
        }
    }

    let report = remove_artifacts(records, force);
    for kept in &report.kept {
        println!(
            "  kept {} — it was changed outside skx, which no longer tracks it",
            kept.display()
        );
    }
    if !report.failures.is_empty() {
        let count = report.failures.len();
        for (record, error) in report.failures {
            eprintln!("  [{}] {error}", record.target);
            state.upsert(record);
        }
        // Still installed: the cache and manifest entry stay so the user
        // can fix the cause and run this again.
        state.save(&state_path(root))?;
        bail!("{count} artifact(s) could not be removed, so {name} is still installed");
    }

    if cache_dir.exists() {
        std::fs::remove_dir_all(&cache_dir)?;
    }
    manifest.remove(name);
    manifest.save(&path)?;
    state.save(&state_path(root))?;
    println!("Removed {name} ({} artifact(s) unlinked).", report.removed);
    Ok(())
}

pub fn audit(root: &Path, home: &Path) -> Result<()> {
    let manifest = Manifest::load(&manifest_path(root))?;
    let state = StateFile::load(&state_path(root))?;
    let adapters = skx_adapters::default_adapters();

    let mut seen: HashSet<(PathBuf, Option<String>)> = HashSet::new();
    let mut issues = 0usize;

    for entry in &manifest.skills {
        let cache_file = skx_core::skill_path(entry.scope, root, home, &entry.name);
        let skill = match skx_core::load_skill(&cache_file) {
            Ok(skill) => skill,
            Err(e) => {
                println!("[{}] cache missing or invalid: {e}", entry.name);
                issues += 1;
                continue;
            }
        };

        let ctx = CompileCtx {
            root,
            home,
            scope: entry.scope,
            cache: &skx_core::skill_dir(entry.scope, root, home, &entry.name),
        };
        for adapter in &adapters {
            let Ok(output) = adapter.compile(&skill, &ctx) else {
                continue;
            };
            for artifact in &output.artifacts {
                let (_, sub_key) = artifact_kind_and_sub_key(artifact);
                seen.insert((artifact.path().to_path_buf(), sub_key.clone()));

                let Some(record) = state.record_for(artifact.path(), sub_key.as_deref()) else {
                    println!(
                        "[{} / {}] {} — not yet synced",
                        entry.name,
                        adapter.target_name(),
                        artifact.path().display()
                    );
                    issues += 1;
                    continue;
                };

                let cache_source = matches!(adapter.link_strategy(), LinkStrategy::Symlink)
                    .then_some(cache_file.as_path());
                let fresh = skx_core::fresh_hash(artifact, adapter.link_strategy(), cache_source)?;
                let status = skx_core::audit_record(record, Some(&fresh))?;
                if status != DriftStatus::InSync {
                    issues += 1;
                    println!(
                        "[{} / {}] {} — {status:?}",
                        entry.name,
                        adapter.target_name(),
                        artifact.path().display()
                    );
                }
            }
        }
    }

    for record in &state.artifacts {
        let key = (record.path.clone(), record.sub_key.clone());
        if !seen.contains(&key) {
            issues += 1;
            println!(
                "[{} / {}] {} — orphaned record (not produced by any installed skill)",
                record.skill,
                record.target,
                record.path.display()
            );
        }
    }

    if issues == 0 {
        println!("Everything in sync.");
    } else {
        println!("{issues} issue(s) found.");
    }
    Ok(())
}
