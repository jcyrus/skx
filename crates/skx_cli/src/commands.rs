//! Implementations behind each CLI subcommand. Thin orchestration only:
//! all the actual parsing/writing/drift logic lives in `skx_core`, and
//! target-specific compilation lives in `skx_adapters`.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use skx_adapters::KNOWN_TARGET_IDS;
use skx_adapters::engine::{
    ConflictKind, SyncOptions, SyncReport, global_records, reaches_no_agent, release_shared,
    remove_artifacts, sync_skills,
};
use skx_core::{
    CompileCtx, Contents, DriftStatus, LinkStrategy, Manifest, ManifestEntry, Scope, Skill,
    SkillName, StateFile, artifact_kind_and_sub_key, default_pick, group_by_name, manifest_path,
    scan_for_unmanaged_skills, state_path, unknown_targets,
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
    if root.join(".mcp.json").is_file() {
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

/// Resolves `--agent` values to target ids, accepting the spellings people
/// actually type (`claude`, `claude-code`).
fn parse_agents(agents: &[String]) -> Result<Vec<&'static str>> {
    agents
        .iter()
        .map(|raw| {
            let wanted = match raw.trim().to_ascii_lowercase().replace('-', "_").as_str() {
                "claude" => "claude_code".to_string(),
                other => other.to_string(),
            };
            KNOWN_TARGET_IDS
                .iter()
                .find(|id| **id == wanted)
                .copied()
                .with_context(|| {
                    format!(
                        "unknown agent {raw:?}; expected one of: {}",
                        KNOWN_TARGET_IDS.join(", ")
                    )
                })
        })
        .collect()
}

/// The `targets` block to install `skill` with.
///
/// `agents` picks exactly which agents it compiles for, keeping whatever
/// config the skill has for each. Otherwise the skill's own choice stands,
/// and if it makes none, so does the choice already made for the `installed`
/// copy, so updating a skill doesn't silently disconnect it.
fn choose_targets(
    skill: &Skill,
    installed: Option<&Skill>,
    agents: &[&str],
) -> BTreeMap<String, serde_yaml::Value> {
    let own = &skill.frontmatter.targets;
    let previous = installed.map(|s| &s.frontmatter.targets);
    if agents.is_empty() {
        return match previous {
            Some(previous) if own.is_empty() => previous.clone(),
            _ => own.clone(),
        };
    }
    agents
        .iter()
        .map(|agent| {
            let config = own
                .get(*agent)
                .or_else(|| previous.and_then(|p| p.get(*agent)))
                // Asking for an agent by name overrides `enabled: false`.
                .filter(|c| c.get("enabled").and_then(|e| e.as_bool()) != Some(false))
                .cloned()
                .unwrap_or_else(|| serde_yaml::Value::Mapping(Default::default()));
            (agent.to_string(), config)
        })
        .collect()
}

pub fn add(root: &Path, home: &Path, source: &str, global: bool, agents: &[String]) -> Result<()> {
    if source.contains("://") {
        bail!(
            "URL sources aren't supported yet — pass a local path to a SKILL.md \
             file or a directory containing one."
        );
    }
    let agents = parse_agents(agents)?;

    let source_path = Path::new(source);
    let skill_md_path = if source_path.is_dir() {
        source_path.join("SKILL.md")
    } else {
        source_path.to_path_buf()
    };
    if !skill_md_path.is_file() {
        bail!("no SKILL.md found at {}", skill_md_path.display());
    }

    let mut skill = skx_core::load_skill(&skill_md_path)?;
    let name = skill.frontmatter.name.to_string();
    let scope = if global { Scope::Global } else { Scope::Local };
    let dest_dir = skx_core::skill_dir(scope, root, home, &name);
    let dest = dest_dir.join("SKILL.md");

    // Reached through one of skx's own links, the "source" is the installed
    // copy. There is nothing to install, and recording the link as where the
    // skill came from would lose the real origin.
    let real_source = skill_md_path.canonicalize()?;
    if dest.canonicalize().is_ok_and(|to| to == real_source) {
        bail!("{source} is already skx's installed copy of {name}; nothing to add");
    }

    let installed = skx_core::load_skill(&dest).ok();
    let targets = choose_targets(&skill, installed.as_ref(), &agents);
    let rendered = if targets == skill.frontmatter.targets {
        None
    } else {
        if agents.is_empty() {
            let kept: Vec<&str> = targets.keys().map(String::as_str).collect();
            println!("Kept the installed copy's targets: {}", kept.join(", "));
        }
        skill.frontmatter.targets = targets;
        Some(skx_core::render_skill(&skill)?)
    };

    // Given a file rather than a directory, only trust its surroundings to
    // be the skill if the directory is named for it, as the spec requires.
    let is_skill_dir = source_path.is_dir()
        || real_source
            .parent()
            .and_then(Path::file_name)
            .is_some_and(|dir| dir == name.as_str());
    let contents = if is_skill_dir {
        Contents::WholeDirectory
    } else {
        Contents::SpecDirectories
    };
    let copied = skx_core::install_skill(&skill_md_path, rendered.as_deref(), &dest_dir, contents)?;
    if !copied.bundled.is_empty() {
        println!("Bundled: {}", copied.bundled.join(", "));
    }
    for link in &copied.skipped_links {
        eprintln!(
            "  skipped {} — a link that leads outside the skill, loops, or is broken",
            link.display()
        );
    }

    let version = skill.frontmatter.effective_version().to_string();
    let path = manifest_path(root);
    let mut manifest = Manifest::load(&path)?;
    manifest.upsert(ManifestEntry {
        name: name.clone(),
        source: source.to_string(),
        scope,
        version: version.clone(),
    });
    manifest.save(&path)?;

    println!(
        "Added {name} v{version} ({scope:?} scope) → {}",
        dest.display()
    );
    for unknown in unknown_targets(&skill.frontmatter, KNOWN_TARGET_IDS) {
        eprintln!(
            "warning: {name} declares an unknown target {unknown:?}; known targets are {}",
            KNOWN_TARGET_IDS.join(", ")
        );
    }
    if reaches_no_agent(&skill) {
        println!(
            "It declares no agent to compile for, so `skx sync` won't write it anywhere yet. \
             Choose with `skx add {source} --agent claude_code` (or {}).",
            KNOWN_TARGET_IDS
                .iter()
                .filter(|id| **id != "claude_code")
                .copied()
                .collect::<Vec<_>>()
                .join(", ")
        );
    } else {
        println!("Run `skx sync` to compile it into your agent configs.");
    }
    Ok(())
}

/// Names the skills that are installed but reach no agent, so that a run
/// which wrote nothing for them doesn't read as success.
fn note_unreachable<'a>(skills: impl Iterator<Item = &'a Skill>) {
    let names: Vec<&str> = skills
        .filter(|skill| reaches_no_agent(skill))
        .map(|skill| skill.frontmatter.name.as_str())
        .collect();
    if !names.is_empty() {
        println!(
            "note: {} skill(s) declare no agent, so nothing is compiled for them: {}",
            names.len(),
            names.join(", ")
        );
        println!("Choose agents with `skx add <path> --agent <agent>`, or Space in `skx tui`.");
    }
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
    let scan = scan_for_unmanaged_skills(&manifest, root, home, extra_roots);
    for error in &scan.unreadable {
        eprintln!("unreadable: {error}");
    }
    let found = scan.found;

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
                skill.skill.frontmatter.effective_version(),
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
                    skill.skill.frontmatter.effective_version(),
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
    for removed in &report.removed {
        let (skill, path) = (&removed.skill, removed.path.display());
        if removed.from_shared_file {
            println!("  removed {skill}'s entry from {path}");
        } else {
            println!("  removed {path} — {skill} no longer produces it");
        }
    }
    for (skill, path) in &report.left_shared {
        println!(
            "  left {} — {skill}'s global copy, which other workspaces may use",
            path.display()
        );
    }
    for problem in report.unsupported.iter().chain(&report.failures) {
        eprintln!("  [{}] {}", problem.target, problem.message);
    }
    for conflict in &report.conflicts {
        let why = match conflict.kind {
            ConflictKind::Edited => "edited since skx wrote it",
            ConflictKind::Foreign => "not written by skx",
            ConflictKind::EditedButUnwanted => {
                "edited since skx wrote it, so the agent still reads it though the skill \
                 no longer targets it"
            }
        };
        eprintln!(
            "  [{} / {}] kept {} — {why}",
            conflict.skill,
            conflict.target,
            conflict.path.display()
        );
    }
    if !report.conflicts.is_empty() {
        eprintln!(
            "To discard a kept file in favour of skx's result: `skx {command} <name> --force`."
        );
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
        installed: &manifest.skills,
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
    note_unreachable(skills.iter().map(|(_, skill)| skill));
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
        installed: &manifest.skills,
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
    note_unreachable(skills.iter().map(|(_, skill)| skill));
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

    let remaining: Vec<ManifestEntry> = manifest
        .skills
        .iter()
        .filter(|other| other.name != name)
        .cloned()
        .collect();
    let options = SyncOptions {
        root,
        home,
        export_to: None,
        installed: &remaining,
        force,
    };
    let records = release_shared(records, &mut state, &options);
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
    let mut loaded = Vec::new();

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
        loaded.push(skill);
    }

    for record in &state.artifacts {
        let key = (record.path.clone(), record.sub_key.clone());
        if !seen.contains(&key) {
            issues += 1;
            let why = if manifest.get(&record.skill).is_some() {
                "no longer produced by this skill; `skx sync` removes it"
            } else {
                "orphaned record (not produced by any installed skill)"
            };
            println!(
                "[{} / {}] {} — {why}",
                record.skill,
                record.target,
                record.path.display()
            );
        }
    }

    note_unreachable(loaded.iter());
    if issues == 0 {
        println!("Everything in sync.");
    } else {
        println!("{issues} issue(s) found.");
    }
    Ok(())
}
