//! Implementations behind each CLI subcommand. Thin orchestration only:
//! all the actual parsing/writing/drift logic lives in `skx_core`, and
//! target-specific compilation lives in `skx_adapters`.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};
use skx_adapters::engine::{
    ConflictKind, Problem, SyncOptions, SyncReport, global_records, reaches_no_agent,
    release_shared, remove_artifacts, sync_skills,
};
use skx_adapters::{AdapterError, KNOWN_TARGET_IDS};
use skx_core::{
    Change, CompileCtx, Contents, DriftStatus, GitOrigin, LinkStrategy, Manifest, ManifestEntry,
    Record, RemoteSource, Scope, Skill, SkillName, StateFile, artifact_kind_and_sub_key,
    default_pick, fingerprint, group_by_name, manifest_path, printable, scan_for_unmanaged_skills,
    state_path, unknown_targets,
};

/// `println!`, except that a reader who has seen enough (`skx list | head`)
/// ends the output instead of crashing skx partway through its work.
macro_rules! say {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stdout(), $($arg)*);
    }};
}

mod replace;
mod update;
use update::Staged;
pub use update::update;

/// Whether everything asked for is as it should be. `false` is an answer,
/// not an error: `main` turns it into exit code 1, and errors into 2.
pub type Outcome = Result<bool>;

/// How `sync` and `export` run.
#[derive(Clone, Copy)]
pub struct RunMode {
    pub force: bool,
    pub dry_run: bool,
    pub json: bool,
}

fn print_json(value: &Value) {
    say!("{value:#}");
}

/// Paths and scopes as JSON strings. A path that isn't UTF-8 is written
/// lossily rather than failing the whole report.
fn path_json(path: &Path) -> Value {
    path.to_string_lossy().into()
}

fn scope_json(scope: Scope) -> &'static str {
    match scope {
        Scope::Global => "global",
        Scope::Local => "local",
    }
}

pub fn init(root: &Path) -> Outcome {
    let path = manifest_path(root);
    if path.exists() {
        say!("{} already exists; leaving it untouched.", path.display());
        return Ok(true);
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
        say!(
            "Initialized {} (no existing agent folders detected).",
            path.display()
        );
    } else {
        say!(
            "Initialized {} — detected targets: {}",
            path.display(),
            detected.join(", ")
        );
    }
    Ok(true)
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

/// What `skx add` was asked to install.
pub struct AddRequest {
    pub source: String,
    pub global: bool,
    pub agents: Vec<String>,
    /// A branch, tag or commit, for a repository.
    pub reference: Option<String>,
    /// Which skills to install from a source holding several.
    pub skills: Vec<String>,
    pub all: bool,
    /// Replace files of an installed skill that the user edited.
    pub force: bool,
}

pub fn add(root: &Path, home: &Path, request: &AddRequest) -> Outcome {
    let agents = parse_agents(&request.agents)?;
    let scope = if request.global {
        Scope::Global
    } else {
        Scope::Local
    };
    let target = Destination {
        root,
        home,
        scope,
        agents,
        force: request.force,
    };
    let mut complete = true;

    let Some(remote) = RemoteSource::parse(&request.source) else {
        if request.reference.is_some() {
            bail!(
                "--ref only applies to a Git repository, and {} is a path",
                request.source
            );
        }
        let base = Path::new(&request.source);
        for skill_md in choose_skills(base, request)? {
            // The path as given, unless it led to something inside it.
            let source = match skill_md.parent() {
                Some(dir) if base.is_dir() && dir != base => dir.display().to_string(),
                _ => request.source.clone(),
            };
            target.check_replaceable(&skill_md, &source, false)?;
            complete &= target.install(&skill_md, source, None)?;
        }
        return Ok(complete);
    };

    let mut remote = remote?;
    if let Some(reference) = &request.reference {
        if let Some(linked) = remote.reference {
            bail!("that link already names {linked:?}, so --ref {reference:?} is ambiguous");
        }
        remote = remote.with_reference(reference)?;
    }
    eprintln!("Fetching {} …", remote.url);
    let temp = tempfile::tempdir().context("could not create a temporary directory")?;
    // Resolved, so that what's inside can be compared with it.
    let checkout = temp.path().canonicalize()?;
    // Unresolved here: Windows resolves to a `\\?\` path, which git rejects.
    let commit = remote.fetch(temp.path())?;

    let base = match &remote.path {
        Some(path) => checkout.join(path),
        None => checkout.clone(),
    };
    if !base
        .canonicalize()
        .is_ok_and(|real| real.starts_with(&checkout))
    {
        bail!(
            "{} has no {} at {}",
            remote.url,
            remote.path.unwrap_or_default().display(),
            &commit[..7]
        );
    }
    let chosen = choose_skills(&base, request).map_err(|error| {
        // The checkout is gone by the time anyone reads this.
        let text = format!("{error:#}");
        anyhow!(text.replace(&*checkout.to_string_lossy(), &remote.url))
    })?;
    // All of them first, so a refusal doesn't leave half installed.
    for skill_md in &chosen {
        if !skill_md.canonicalize()?.starts_with(&checkout) {
            bail!(
                "{} links out of its repository; not following it",
                remote.url
            );
        }
        target.check_replaceable(skill_md, &remote.url, true)?;
    }
    for skill_md in chosen {
        let dir = skill_md.parent().unwrap_or(&checkout);
        let path = slashed(dir.strip_prefix(&checkout).unwrap_or(dir));
        let origin = GitOrigin {
            commit: commit.clone(),
            reference: remote.reference.clone(),
            path: (!path.is_empty()).then_some(path),
        };
        complete &= target.install(&skill_md, remote.url.clone(), Some(origin))?;
    }
    Ok(complete)
}

fn slashed(path: &Path) -> String {
    let parts: Vec<_> = path.iter().map(|part| part.to_string_lossy()).collect();
    parts.join("/")
}

/// The `SKILL.md` files `request` means, among those under `base`.
///
/// Never guesses: a source with several skills has to be told which, since
/// each one is instructions an agent will follow.
fn choose_skills(base: &Path, request: &AddRequest) -> Result<Vec<PathBuf>> {
    let selecting = request.all || !request.skills.is_empty();
    if base.is_file() {
        if selecting {
            bail!("--skill and --all need a directory or repository, not a file");
        }
        return Ok(vec![base.to_path_buf()]);
    }
    let own = base.join("SKILL.md");
    if !selecting && own.is_file() {
        return Ok(vec![own]);
    }
    if !base.is_dir() {
        bail!("no SKILL.md found at {}", base.display());
    }

    let mut paths = skx_core::discover_skills(base)?;
    paths.retain(|path| !path.iter().any(|part| part == ".git"));
    // A skill's own files may include others, as examples or templates.
    let dirs: Vec<PathBuf> = paths
        .iter()
        .filter_map(|path| path.parent())
        .filter(|dir| *dir != base)
        .map(Path::to_path_buf)
        .collect();
    paths.retain(|path| {
        let above = path.parent().and_then(Path::parent);
        !above.is_some_and(|above| above.ancestors().any(|dir| dirs.iter().any(|d| d == dir)))
    });
    // Repositories often keep copies of a skill for particular agents, under
    // `.claude/` or a plugin. This puts the one meant for people first.
    paths.sort_by_key(|path| {
        let relative = path.strip_prefix(base).unwrap_or(path);
        let hidden = relative
            .iter()
            .any(|part| part.to_string_lossy().starts_with('.'));
        (
            hidden,
            relative.components().count(),
            relative.to_path_buf(),
        )
    });
    let mut found: BTreeMap<String, Vec<(PathBuf, Skill)>> = BTreeMap::new();
    let mut unreadable = Vec::new();
    for path in paths {
        match skx_core::load_skill(&path) {
            Ok(skill) => found
                .entry(skill.frontmatter.name.to_string())
                .or_default()
                .push((path, skill)),
            Err(e) => {
                let shown = path
                    .strip_prefix(base)
                    .unwrap_or(&path)
                    .display()
                    .to_string();
                let error = e.to_string().replace(&path.display().to_string(), &shown);
                unreadable.push(printable(&error));
            }
        }
    }
    for error in &unreadable {
        eprintln!("  skipped: {error}");
    }
    if found.is_empty() {
        bail!("no usable SKILL.md found in {}", base.display());
    }

    let listed = |found: &BTreeMap<String, Vec<(PathBuf, Skill)>>| {
        let lines: Vec<String> = found
            .iter()
            .map(|(name, copies)| {
                let about = printable(&copies[0].1.frontmatter.description);
                let short: String = about.chars().take(80).collect();
                let more = if short.len() < about.len() { "…" } else { "" };
                format!("  {name} — {short}{more}")
            })
            .collect();
        lines.join("\n")
    };
    let names: Vec<String> = if request.all {
        found.keys().cloned().collect()
    } else if !request.skills.is_empty() {
        request.skills.clone()
    } else if found.len() == 1 {
        found.keys().cloned().collect()
    } else {
        bail!(
            "{} has {} skills. Choose with `--skill <name>`, or install them all with \
             `--all`:\n{}",
            base.display(),
            found.len(),
            listed(&found)
        );
    };

    let mut chosen = Vec::new();
    for name in names {
        let Some(copies) = found.get(&name) else {
            bail!("no skill named {name:?} there. It has:\n{}", listed(&found));
        };
        let (first, skill) = &copies[0];
        if copies
            .iter()
            .any(|(_, other)| other.frontmatter != skill.frontmatter || other.body != skill.body)
        {
            let places: Vec<String> = copies
                .iter()
                .map(|(path, _)| format!("  {}", printable(&path.display().to_string())))
                .collect();
            bail!(
                "there are different skills named {name:?}. Give the path or link of the one \
                 you want:\n{}",
                places.join("\n")
            );
        }
        if !chosen.contains(first) {
            chosen.push(first.clone());
        }
    }
    Ok(chosen)
}

/// Says which files an update changed. Agents a skill is linked into read
/// the new version straight away, so this is the moment to look.
fn report_changes(name: &str, before: &BTreeMap<String, String>, after: &BTreeMap<String, String>) {
    let mut lines = Vec::new();
    for (file, hash) in after {
        match before.get(file) {
            None => lines.push(format!("  added {}", printable(file))),
            Some(old) if old != hash => lines.push(format!("  changed {}", printable(file))),
            Some(_) => {}
        }
    }
    for file in before.keys().filter(|file| !after.contains_key(*file)) {
        lines.push(format!("  removed {}", printable(file)));
    }
    if lines.is_empty() {
        say!("{name} was already up to date.");
    } else {
        say!("Replaced the installed {name}:\n{}", lines.join("\n"));
    }
}

/// What each MCP server `skill` sets up would run, a line for each.
fn mcp_commands(skill: &Skill) -> Vec<String> {
    skill
        .frontmatter
        .mcp_servers()
        .map(|server| {
            let command = [&[server.command.clone()][..], &server.args].concat();
            let env: String = server
                .env
                .iter()
                .map(|(key, value)| format!("{key}={value} "))
                .collect();
            printable(&format!("{}: {env}{}", server.name, command.join(" ")))
        })
        .collect()
}

/// Where `skx add` installs to, and for which agents.
struct Destination<'a> {
    root: &'a Path,
    home: &'a Path,
    scope: Scope,
    agents: Vec<&'static str>,
    force: bool,
}

impl Destination<'_> {
    /// Refuses to swap a skill for one of the same name from elsewhere when
    /// a repository is involved. Names aren't owned by anyone, and agents
    /// already trust the installed one.
    fn check_replaceable(&self, skill_md: &Path, source: &str, from_git: bool) -> Result<()> {
        let skill = skx_core::load_skill(skill_md)?;
        let name = skill.frontmatter.name.as_str();
        let manifest = Manifest::load(&manifest_path(self.root))?;
        let same = |a: &str, b: &str| {
            let tidy = |url: &str| {
                url.trim_end_matches('/')
                    .trim_end_matches(".git")
                    .to_string()
            };
            tidy(a) == tidy(b)
        };
        if let Some(entry) = manifest.get(name)
            && (from_git || entry.git.is_some())
            && !same(&entry.source, source)
        {
            bail!(
                "{name} is already installed from {}. To replace it, run `skx remove {name}` first.",
                entry.source
            );
        }
        Ok(())
    }

    /// The agents to compile `new` for, over the `installed` copy.
    fn targets(
        &self,
        new: &Skill,
        installed: Option<&Skill>,
        base: Option<&Record>,
    ) -> BTreeMap<String, serde_yaml::Value> {
        // A choice made in the TUI, or with `--agent`, outlives an update.
        // The author's is followed for as long as the user hasn't made one.
        if self.agents.is_empty()
            && !self.force
            && let (Some(installed), Some(base)) = (installed, base)
            && skx_core::hash_targets(installed) != base.targets
        {
            return installed.frontmatter.targets.clone();
        }
        choose_targets(new, installed, &self.agents)
    }

    /// Returns whether it was installed, rather than held back to keep the
    /// user's edits.
    fn install(&self, skill_md: &Path, source: String, git: Option<GitOrigin>) -> Result<bool> {
        let mut skill = skx_core::load_skill(skill_md)
            .with_context(|| format!("no usable SKILL.md found at {}", skill_md.display()))?;
        let name = skill.frontmatter.name.to_string();
        let scope = self.scope;
        let dest_dir = skx_core::skill_dir(scope, self.root, self.home, &name);
        let dest = dest_dir.join("SKILL.md");

        // Reached through one of skx's own links, the "source" is the
        // installed copy. There is nothing to install, and recording the link
        // as where the skill came from would lose the real origin.
        let real_source = skill_md.canonicalize()?;
        if dest.canonicalize().is_ok_and(|to| to == real_source) {
            bail!("{source} is already skx's installed copy of {name}; nothing to add");
        }

        // Given a file rather than a directory, only trust its surroundings
        // to be the skill if the directory is named for it, as the spec
        // requires.
        let is_skill_dir = git.is_some()
            || !Path::new(&source).is_file()
            || real_source
                .parent()
                .and_then(Path::file_name)
                .is_some_and(|dir| dir == name.as_str());
        let contents = if is_skill_dir {
            Contents::WholeDirectory
        } else {
            Contents::SpecDirectories
        };
        let path = manifest_path(self.root);
        let mut manifest = Manifest::load(&path)?;

        // Copied elsewhere first: the source may reach into the installed
        // copy through a link.
        let staged = Staged::new(skill_md, contents)?;
        let installed = skx_core::load_skill(&dest).ok();
        let before = fingerprint(&dest_dir);
        let base = if dest_dir.exists() {
            Record::load(&dest_dir)
                .or_else(|| manifest.get(&name).and_then(update::installed_version))
        } else {
            None
        };
        let mut plan = replace::plan(base.as_ref(), &staged, &dest_dir, contents, self.force);
        if !plan.conflicts.is_empty() && !self.force {
            say!("{name} was not replaced, to keep your changes to:");
            for file in &plan.conflicts {
                say!("  {}", printable(file));
            }
            if base.is_none() {
                say!(
                    "It was installed before skx kept a record of that, so these may only be \
                     changes in the source."
                );
            }
            say!("Add it again with `--force` to replace your version.");
            return Ok(false);
        }

        let targets = self.targets(&skill, installed.as_ref(), base.as_ref());
        if self.agents.is_empty() && targets != skill.frontmatter.targets {
            let kept: Vec<&str> = targets.keys().map(String::as_str).collect();
            say!("Kept the installed copy's targets: {}", kept.join(", "));
        }
        let writes_skill = plan.changes.contains_key("SKILL.md");
        if let Some(installed) = &installed
            && !writes_skill
        {
            // It's the user's text that stays, whoever it's compiled for.
            skill = installed.clone();
        }
        if targets != skill.frontmatter.targets {
            skill.frontmatter.targets = targets;
            std::fs::write(staged.dir.join("SKILL.md"), skx_core::render_skill(&skill)?)?;
            plan.changes
                .entry("SKILL.md".to_string())
                .or_insert("changed");
        }
        update::apply(&plan.changes, &staged.dir, &dest_dir)?;
        staged.record.save(&dest_dir)?;

        let copied = &staged.copied;
        if !copied.bundled.is_empty() {
            say!("Bundled: {}", printable(&copied.bundled.join(", ")));
        }
        for link in &copied.skipped_links {
            eprintln!(
                "  skipped {} — a link that leads outside the skill, loops, or is broken",
                printable(&link.display().to_string())
            );
        }

        let version = skill.frontmatter.effective_version().to_string();
        manifest.upsert(ManifestEntry {
            name: name.clone(),
            source: source.clone(),
            scope,
            version: version.clone(),
            git: git.clone(),
        });
        manifest.save(&path)?;

        let at = git
            .as_ref()
            .map(|git| format!(" at commit {}", &git.commit[..7]))
            .unwrap_or_default();
        say!(
            "Added {name} v{}{at} ({scope:?} scope) → {}",
            printable(&version),
            dest.display()
        );
        if git.is_some() {
            if installed.is_some() {
                report_changes(&name, &before, &fingerprint(&dest_dir));
            }
            let servers = mcp_commands(&skill);
            if !servers.is_empty() {
                say!(
                    "It sets up MCP servers, which run these commands on your machine:\n  {}",
                    servers.join("\n  ")
                );
            }
        }
        if !plan.kept.is_empty() {
            say!("Kept your changes to {}", printable(&plan.kept.join(", ")));
        }
        if !plan.leftovers.is_empty() {
            say!(
                "Kept {} in the installed copy, though the source doesn't have it. Delete \
                 what you don't need from {}",
                printable(&plan.leftovers.join(", ")),
                dest_dir.display()
            );
        }
        for unknown in unknown_targets(&skill.frontmatter, KNOWN_TARGET_IDS) {
            eprintln!(
                "warning: {name} declares an unknown target {unknown:?}; known targets are {}",
                KNOWN_TARGET_IDS.join(", ")
            );
        }
        if reaches_no_agent(&skill) {
            say!(
                "It declares no agent to compile for, so `skx sync` won't write it anywhere \
                 yet. Add it again with `--agent claude_code` (or {}).",
                KNOWN_TARGET_IDS
                    .iter()
                    .filter(|id| **id != "claude_code")
                    .copied()
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        } else if git.is_some() {
            say!(
                "Agents follow what a skill says, so read it first. Then run `skx sync` to \
                 compile it into your agent configs."
            );
        } else {
            say!("Run `skx sync` to compile it into your agent configs.");
        }
        Ok(true)
    }
}

fn unreachable<'a>(skills: impl Iterator<Item = &'a Skill>) -> Vec<&'a str> {
    skills
        .filter(|skill| reaches_no_agent(skill))
        .map(|skill| skill.frontmatter.name.as_str())
        .collect()
}

/// Names the skills that are installed but reach no agent, so that a run
/// which wrote nothing for them doesn't read as success.
fn note_unreachable(names: &[&str]) {
    if !names.is_empty() {
        say!(
            "note: {} skill(s) declare no agent, so nothing is compiled for them: {}",
            names.len(),
            names.join(", ")
        );
        say!("Choose agents with `skx add <path> --agent <agent>`, or Space in `skx tui`.");
    }
}

pub fn list(root: &Path, json: bool) -> Outcome {
    let manifest = Manifest::load(&manifest_path(root))?;
    if json {
        let skills: Vec<Value> = manifest
            .skills
            .iter()
            .map(|entry| {
                json!({
                    "name": entry.name,
                    "version": entry.version,
                    "scope": scope_json(entry.scope),
                    "source": entry.source,
                    "git": entry.git,
                })
            })
            .collect();
        print_json(&json!({ "skills": skills }));
        return Ok(true);
    }
    if manifest.skills.is_empty() {
        say!("No skills installed. Run `skx add <path>` first.");
        return Ok(true);
    }
    for entry in &manifest.skills {
        say!(
            "{} v{} ({:?}) — {}{}",
            entry.name,
            printable(&entry.version),
            entry.scope,
            entry.source,
            entry
                .git
                .as_ref()
                .map(|git| format!(" at {}", git.commit.get(..7).unwrap_or(&git.commit)))
                .unwrap_or_default()
        );
    }
    Ok(true)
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
pub fn discover(root: &Path, home: &Path, extra_roots: &[PathBuf], json: bool) -> Outcome {
    let manifest = Manifest::load(&manifest_path(root))?;
    let scan = scan_for_unmanaged_skills(&manifest, root, home, extra_roots);
    if json {
        let found: Vec<Value> = scan
            .found
            .iter()
            .map(|skill| {
                json!({
                    "name": skill.skill.frontmatter.name.as_str(),
                    "version": skill.skill.frontmatter.effective_version(),
                    "scope": scope_json(skill.scope_hint),
                    "path": path_json(&skill.path),
                })
            })
            .collect();
        let unreadable: Vec<String> = scan.unreadable.iter().map(ToString::to_string).collect();
        print_json(&json!({ "found": found, "unreadable": unreadable }));
        return Ok(true);
    }
    for error in &scan.unreadable {
        eprintln!("unreadable: {error}");
    }
    let found = scan.found;

    if found.is_empty() {
        say!("No unmanaged skills found.");
        return Ok(true);
    }

    let groups = group_by_name(&found);
    let conflicts = groups.values().filter(|g| g.len() > 1).count();

    for indices in groups.values() {
        if indices.len() == 1 {
            let skill = &found[indices[0]];
            say!(
                "{} v{} ({:?}){} — {}",
                skill.skill.frontmatter.name,
                skill.skill.frontmatter.effective_version(),
                skill.scope_hint,
                target_hint(skill),
                skill.path.display()
            );
        } else {
            let pick = default_pick(&found, indices);
            say!(
                "{} — {} candidates found, conflict:",
                found[indices[0]].skill.frontmatter.name,
                indices.len()
            );
            for &i in indices {
                let skill = &found[i];
                let marker = if i == pick { "*" } else { " " };
                say!(
                    "  {marker} v{} ({:?}){} — {}",
                    skill.skill.frontmatter.effective_version(),
                    skill.scope_hint,
                    target_hint(skill),
                    skill.path.display()
                );
            }
        }
    }

    say!(
        "\n{} unmanaged skill(s) found ({conflicts} naming conflict(s), marked with * for the default pick).",
        found.len()
    );
    say!("Run `skx tui` and press 'd' to review and import them.");
    Ok(true)
}

/// Skills whose cached copy couldn't be read, and why.
type Unreadable = Vec<(String, String)>;

fn load_entries(
    entries: &[ManifestEntry],
    root: &Path,
    home: &Path,
) -> (Vec<(ManifestEntry, Skill)>, Unreadable) {
    let mut loaded = Vec::new();
    let mut unreadable = Vec::new();
    for entry in entries {
        let cache_file = skx_core::skill_path(entry.scope, root, home, &entry.name);
        match skx_core::load_skill(&cache_file) {
            Ok(skill) => loaded.push((entry.clone(), skill)),
            Err(e) => unreadable.push((entry.name.clone(), e.to_string())),
        }
    }
    (loaded, unreadable)
}

fn sync_json(
    skills: &[(ManifestEntry, Skill)],
    report: &SyncReport,
    unreadable: &Unreadable,
    clean: bool,
    dry_run: bool,
) -> Value {
    let pairs = |pairs: &[(String, PathBuf)]| -> Vec<Value> {
        pairs
            .iter()
            .map(|(skill, path)| json!({ "skill": skill, "path": path_json(path) }))
            .collect()
    };
    let problems = |problems: &[Problem]| -> Vec<Value> {
        problems
            .iter()
            .map(|p| json!({ "skill": p.skill, "target": p.target, "message": p.message }))
            .collect()
    };
    json!({
        "dry_run": dry_run,
        "clean": clean,
        "skills": skills.iter().map(|(entry, _)| &entry.name).collect::<Vec<_>>(),
        "artifacts": report.written.iter().map(|w| json!({
            "skill": w.skill,
            "target": w.target,
            "path": path_json(&w.path),
            "change": match w.change {
                Change::Create => "create",
                Change::Update => "update",
                Change::Unchanged => "unchanged",
            },
        })).collect::<Vec<_>>(),
        "removed": report.removed.iter().map(|r| json!({
            "skill": r.skill,
            "path": path_json(&r.path),
            "from_shared_file": r.from_shared_file,
        })).collect::<Vec<_>>(),
        "adopted": pairs(&report.adopted),
        "left_shared": pairs(&report.left_shared),
        "conflicts": report.conflicts.iter().map(|c| json!({
            "skill": c.skill,
            "target": c.target,
            "path": path_json(&c.path),
            "kind": match c.kind {
                ConflictKind::Edited => "edited",
                ConflictKind::Foreign => "foreign",
                ConflictKind::EditedButUnwanted => "edited_but_unwanted",
            },
        })).collect::<Vec<_>>(),
        "unsupported": problems(&report.unsupported),
        "failures": problems(&report.failures),
        "unreadable": unreadable.iter()
            .map(|(skill, message)| json!({ "skill": skill, "message": message }))
            .collect::<Vec<_>>(),
        "unreachable": unreachable(skills.iter().map(|(_, skill)| skill)),
    })
}

/// Prints everything a sync did, or in a dry run would do, that the user
/// should know about. `summary` describes a real run.
fn finish_sync(
    skills: &[(ManifestEntry, Skill)],
    report: &SyncReport,
    unreadable: &Unreadable,
    command: &str,
    summary: &str,
    mode: RunMode,
) -> bool {
    let undone = report.conflicts.len() + report.failures.len() + unreadable.len();
    let clean = undone == 0;
    if mode.json {
        print_json(&sync_json(skills, report, unreadable, clean, mode.dry_run));
        return clean;
    }

    for (skill, message) in unreadable {
        eprintln!("skipping {skill}: {message}");
    }
    let count = |change| report.written.iter().filter(|w| w.change == change).count();
    if mode.dry_run {
        for write in &report.written {
            let verb = match write.change {
                Change::Create => "create",
                Change::Update => "update",
                Change::Unchanged => continue,
            };
            say!(
                "  would {verb} {} — {} ({})",
                write.path.display(),
                write.skill,
                write.target
            );
        }
        say!(
            "Dry run, nothing written: {} to create, {} to update, {} to remove, {} unchanged.",
            count(Change::Create),
            count(Change::Update),
            report.removed.len(),
            count(Change::Unchanged)
        );
    } else {
        say!("{summary}");
    }
    note_unreachable(&unreachable(skills.iter().map(|(_, skill)| skill)));

    let (adopted, removed, left, kept) = if mode.dry_run {
        ("would adopt", "would remove", "would leave", "would keep")
    } else {
        ("adopted", "removed", "left", "kept")
    };
    for (skill, file) in &report.adopted {
        say!("  {adopted} {} into the cache for {skill}", file.display());
    }
    for item in &report.removed {
        let (skill, path) = (&item.skill, item.path.display());
        if item.from_shared_file {
            say!("  {removed} {skill}'s entry from {path}");
        } else {
            say!("  {removed} {path} — {skill} no longer produces it");
        }
    }
    for (skill, path) in &report.left_shared {
        say!(
            "  {left} {} — {skill}'s global copy, which other workspaces may use",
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
            "  [{} / {}] {kept} {} — {why}",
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
    if !clean {
        let verb = if mode.dry_run {
            "would not be"
        } else {
            "were not"
        };
        eprintln!("{undone} item(s) {verb} written");
    }
    clean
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

pub fn sync(root: &Path, home: &Path, names: &[String], mode: RunMode) -> Outcome {
    let manifest = Manifest::load(&manifest_path(root))?;
    let entries = select_entries(&manifest, names)?;
    if manifest.skills.is_empty() && !mode.json {
        say!("No skills installed. Run `skx add <path>` first.");
        return Ok(true);
    }

    let mut state = StateFile::load(&state_path(root))?;
    let (skills, unreadable) = load_entries(&entries, root, home);
    let options = SyncOptions {
        root,
        home,
        export_to: None,
        installed: &manifest.skills,
        force: mode.force,
        dry_run: mode.dry_run,
    };
    let report = sync_skills(&skills, &mut state, &options, |_, _| true);
    // Saved before anything is reported, so a partly failed run still
    // tracks every artifact that reached disk.
    if !mode.dry_run && !manifest.skills.is_empty() {
        state.save(&state_path(root))?;
    }

    let summary = format!(
        "Synced {} skill(s), wrote/linked {} artifact(s).",
        skills.len(),
        report.written.len()
    );
    Ok(finish_sync(
        &skills,
        &report,
        &unreadable,
        "sync",
        &summary,
        mode,
    ))
}

/// The absolute form of `out`, which need not exist yet: its deepest
/// existing ancestor with links resolved, then the rest. Matches what
/// `canonicalize` returns once the directory has been created.
fn resolve_out(out: &Path) -> Result<PathBuf> {
    let absolute = std::path::absolute(out)?;
    for ancestor in absolute.ancestors() {
        if let Ok(real) = ancestor.canonicalize() {
            return Ok(real.join(absolute.strip_prefix(ancestor)?));
        }
    }
    Ok(absolute)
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
pub fn export(root: &Path, home: &Path, out: &Path, names: &[String], mode: RunMode) -> Outcome {
    let manifest = Manifest::load(&manifest_path(root))?;
    let entries = select_entries(&manifest, names)?;
    if manifest.skills.is_empty() && !mode.json {
        say!("No skills installed. Run `skx add <path>` first.");
        return Ok(true);
    }

    let writes = !mode.dry_run && !manifest.skills.is_empty();
    if writes {
        std::fs::create_dir_all(out)?;
    }
    // Absolute, so records from different output directories stay distinct.
    let target_root = resolve_out(out)?;
    let export_state_path = root.join(".skx/export-state.toml");
    let mut state = StateFile::load(&export_state_path)?;
    let (skills, unreadable) = load_entries(&entries, root, home);
    let options = SyncOptions {
        root,
        home,
        export_to: Some(&target_root),
        installed: &manifest.skills,
        force: mode.force,
        dry_run: mode.dry_run,
    };
    let report = sync_skills(&skills, &mut state, &options, |_, _| true);
    if writes {
        state.save(&export_state_path)?;
    }

    let summary = format!(
        "Exported {} skill(s), wrote {} file(s) to {}",
        skills.len(),
        report.written.len(),
        out.display()
    );
    Ok(finish_sync(
        &skills,
        &report,
        &unreadable,
        "export",
        &summary,
        mode,
    ))
}

/// Uninstalls `name`.
///
/// A global skill's cache and links are shared by every workspace that
/// installed it, and skx has no list of those. So removing one only
/// deregisters it here unless `global` says to delete it everywhere.
pub fn remove(root: &Path, home: &Path, name: &str, global: bool, force: bool) -> Outcome {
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
            say!("No installed skill named {name}.");
            return Ok(true);
        }
    };
    let cache_dir = skx_core::skill_dir(scope, root, home, name);
    if entry.is_none() && !cache_dir.exists() {
        say!("No global skill named {name}.");
        return Ok(true);
    }

    let mut state = StateFile::load(&state_path(root))?;
    let mut records = state.remove_skill(name);

    if scope == Scope::Global && !global {
        manifest.remove(name);
        manifest.save(&path)?;
        state.save(&state_path(root))?;
        say!("Removed {name} from this workspace.");
        say!(
            "Its global copy and links were kept, since other workspaces may use them. \
             To delete it everywhere: `skx remove {name} --global`."
        );
        return Ok(true);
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
        dry_run: false,
    };
    let records = release_shared(records, &mut state, &options);
    let report = remove_artifacts(records, force);
    for kept in &report.kept {
        say!(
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
        eprintln!("{count} artifact(s) could not be removed, so {name} is still installed");
        return Ok(false);
    }

    if cache_dir.exists() {
        std::fs::remove_dir_all(&cache_dir)?;
        Record::delete(&cache_dir);
    }
    manifest.remove(name);
    manifest.save(&path)?;
    state.save(&state_path(root))?;
    say!("Removed {name} ({} artifact(s) unlinked).", report.removed);
    Ok(true)
}

/// Something `audit` found out of place.
struct Issue {
    skill: String,
    target: Option<String>,
    path: Option<PathBuf>,
    /// Stable, for `--json`.
    status: &'static str,
    message: String,
}

/// Compares what is on disk with what a sync would leave there.
///
/// One unreadable file is an issue like any other, so it can't hide the
/// state of everything else.
fn find_issues(
    manifest: &Manifest,
    state: &StateFile,
    root: &Path,
    home: &Path,
) -> (Vec<Issue>, Vec<Skill>) {
    let adapters = skx_adapters::default_adapters();
    let mut seen: HashSet<(PathBuf, Option<String>)> = HashSet::new();
    let mut failed: HashSet<(String, String)> = HashSet::new();
    let mut issues = Vec::new();
    let mut loaded = Vec::new();

    for entry in &manifest.skills {
        let cache = skx_core::skill_dir(entry.scope, root, home, &entry.name);
        let cache_file = cache.join("SKILL.md");
        let skill = match skx_core::load_skill(&cache_file) {
            Ok(skill) => skill,
            Err(e) => {
                issues.push(Issue {
                    skill: entry.name.clone(),
                    target: None,
                    path: Some(cache_file),
                    status: "unreadable",
                    message: format!("cache missing or invalid: {e}"),
                });
                continue;
            }
        };

        let ctx = CompileCtx {
            root,
            home,
            scope: entry.scope,
            cache: &cache,
        };
        for adapter in &adapters {
            let mut issue = |path: Option<&Path>, status, message: String| {
                issues.push(Issue {
                    skill: entry.name.clone(),
                    target: Some(adapter.target_name().to_string()),
                    path: path.map(Path::to_path_buf),
                    status,
                    message,
                });
            };
            let output = match adapter.compile(&skill, &ctx) {
                Ok(output) => output,
                Err(AdapterError::Unsupported { .. }) => continue,
                Err(e) => {
                    failed.insert((entry.name.clone(), adapter.target_name().to_string()));
                    issue(None, "error", e.to_string());
                    continue;
                }
            };
            for artifact in &output.artifacts {
                let (_, sub_key) = artifact_kind_and_sub_key(artifact);
                let path = artifact.path();
                seen.insert((path.to_path_buf(), sub_key.clone()));

                let Some(record) = state.record_for(path, sub_key.as_deref()) else {
                    issue(Some(path), "not_synced", "not yet synced".to_string());
                    continue;
                };
                let cache_source = matches!(adapter.link_strategy(), LinkStrategy::Symlink)
                    .then_some(cache_file.as_path());
                let status = skx_core::fresh_hash(artifact, adapter.link_strategy(), cache_source)
                    .and_then(|fresh| skx_core::audit_record(record, Some(&fresh)));
                match status {
                    Ok(DriftStatus::InSync) => {}
                    Ok(drift) => {
                        let status = match drift {
                            DriftStatus::InSync => "in_sync",
                            DriftStatus::UpstreamChanged => "upstream_changed",
                            DriftStatus::UserModified => "user_modified",
                            DriftStatus::Missing => "missing",
                        };
                        issue(Some(path), status, format!("{drift:?}"));
                    }
                    Err(e) => issue(Some(path), "error", e.to_string()),
                }
            }
        }
        loaded.push(skill);
    }

    for record in &state.artifacts {
        let key = (record.path.clone(), record.sub_key.clone());
        // What a target that fails to compile wants is unknown, and `sync`
        // leaves its files alone.
        if seen.contains(&key) || failed.contains(&(record.skill.clone(), record.target.clone())) {
            continue;
        }
        let unreadable = issues
            .iter()
            .any(|i| i.status == "unreadable" && i.skill == record.skill);
        let (status, message) = if unreadable {
            continue;
        } else if manifest.get(&record.skill).is_some() {
            (
                "unwanted",
                "no longer produced by this skill; `skx sync` removes it",
            )
        } else {
            (
                "orphaned",
                "orphaned record (not produced by any installed skill)",
            )
        };
        issues.push(Issue {
            skill: record.skill.clone(),
            target: Some(record.target.clone()),
            path: Some(record.path.clone()),
            status,
            message: message.to_string(),
        });
    }
    (issues, loaded)
}

pub fn audit(root: &Path, home: &Path, json: bool) -> Outcome {
    let manifest = Manifest::load(&manifest_path(root))?;
    let state = StateFile::load(&state_path(root))?;
    let (issues, loaded) = find_issues(&manifest, &state, root, home);
    let clean = issues.is_empty();
    let unreachable = unreachable(loaded.iter());

    if json {
        let issues: Vec<Value> = issues
            .iter()
            .map(|issue| {
                json!({
                    "skill": issue.skill,
                    "target": issue.target,
                    "path": issue.path.as_deref().map(path_json),
                    "status": issue.status,
                    "message": issue.message,
                })
            })
            .collect();
        print_json(&json!({ "clean": clean, "issues": issues, "unreachable": unreachable }));
        return Ok(clean);
    }

    for issue in &issues {
        let target = issue.target.as_ref().map(|t| format!(" / {t}"));
        let place = match (&issue.target, &issue.path) {
            (Some(_), Some(path)) => format!("{} — ", path.display()),
            _ => String::new(),
        };
        say!(
            "[{}{}] {place}{}",
            issue.skill,
            target.unwrap_or_default(),
            issue.message
        );
    }
    note_unreachable(&unreachable);
    if clean {
        say!("Everything in sync.");
    } else {
        say!("{} issue(s) found.", issues.len());
    }
    Ok(clean)
}
