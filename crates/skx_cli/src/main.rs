use std::process::ExitCode;

use anyhow::{Context, Result};
use clap::{Args, Parser, Subcommand};

mod commands;

use commands::RunMode;

#[derive(Parser)]
#[command(
    name = "skx",
    version,
    about = "The universal AI skill manager, cross-agent compiler, and TUI cockpit",
    after_help = "Exit codes: 0 all good, 1 drift found or something left undone, 2 error."
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,

    /// Force a colour theme for the TUI, overriding config and detection.
    ///
    /// Set `NO_COLOR` in the environment to disable colour entirely.
    #[arg(long, global = true, value_name = "light|dark|auto")]
    theme: Option<String>,
}

/// Options shared by `sync`, `update` and `export`.
#[derive(Args)]
struct RunArgs {
    /// Overwrite files that were edited by hand or not written by skx.
    #[arg(long)]
    force: bool,
    /// Show what would change without writing anything.
    #[arg(short = 'n', long)]
    dry_run: bool,
    /// Print the result as JSON.
    #[arg(long)]
    json: bool,
}

impl RunArgs {
    fn mode(&self) -> RunMode {
        RunMode {
            force: self.force,
            dry_run: self.dry_run,
            json: self.json,
        }
    }
}

#[derive(Subcommand)]
enum Command {
    /// Detect active agents in the current directory and create skx.toml.
    Init,
    /// Install skills from a local path or a Git repository.
    #[command(alias = "a")]
    Add {
        /// A directory, a SKILL.md, a repository URL, or a link to a folder
        /// on GitHub or GitLab.
        source: String,
        #[arg(short = 'g', long)]
        global: bool,
        /// Compile for exactly these agents, whatever the skill declares:
        /// antigravity, claude_code, cursor, copilot. Repeat or separate
        /// with commas.
        #[arg(long = "agent", value_delimiter = ',')]
        agents: Vec<String>,
        /// Branch, tag or full commit hash to install from a repository.
        #[arg(long = "ref", value_name = "REF")]
        reference: Option<String>,
        /// Which skill to install, where there are several. Repeat or
        /// separate with commas.
        #[arg(long = "skill", value_name = "NAME", value_delimiter = ',')]
        skills: Vec<String>,
        /// Install every skill found.
        #[arg(long, conflicts_with = "skills")]
        all: bool,
        /// Replace files you edited in a skill that's already installed.
        #[arg(long)]
        force: bool,
    },
    /// Update skills installed from Git to the newest version of the branch
    /// or tag they came from.
    #[command(alias = "up")]
    Update {
        /// Only update these skills (default: all of them).
        names: Vec<String>,
        /// Show what changed in each file.
        #[arg(long)]
        diff: bool,
        #[command(flatten)]
        run: RunArgs,
    },
    /// Cleanly remove a skill and unlink across all target agent configs.
    #[command(alias = "rm")]
    Remove {
        name: String,
        /// Delete a globally-installed skill for every workspace, not just
        /// deregister it from this one.
        #[arg(short = 'g', long)]
        global: bool,
        /// Also delete compiled files that were edited by hand.
        #[arg(long)]
        force: bool,
    },
    /// Report SKILL.md files on disk that aren't tracked by skx yet
    /// (report-only — use `skx tui` and press 'd' to actually import).
    Discover {
        /// Extra directories to scan recursively, beyond the global caches
        /// and this workspace's own .claude/skills / .agents/skills.
        paths: Vec<String>,
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// List installed skills, their scopes, and target links.
    #[command(alias = "ls")]
    List {
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Reconcile symlinks, compile outputs, and fix configuration drift.
    #[command(alias = "s")]
    Sync {
        /// Only sync these skills (default: all of them).
        names: Vec<String>,
        #[command(flatten)]
        run: RunArgs,
    },
    /// Report drift: artifacts not synced, edited, stale, missing or left
    /// over. Exits with 1 if there is any.
    Audit {
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Compile canonical skills into standalone static files.
    #[command(alias = "ex")]
    Export {
        /// Only export these skills (default: all of them).
        names: Vec<String>,
        /// Directory to write the exported files into.
        #[arg(short = 'o', long, default_value = "skx-export")]
        out: String,
        #[command(flatten)]
        run: RunArgs,
    },
    /// Open the full-screen interactive TUI dashboard.
    Tui,
}

fn home_dir() -> Result<std::path::PathBuf> {
    skx_core::home_dir().context("could not determine the current user's home directory")
}

fn main() -> ExitCode {
    // Logs go to stderr: stdout may be JSON.
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_writer(std::io::stderr)
        .init();
    match run(Cli::parse()) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(1),
        Err(e) => {
            eprintln!("Error: {e:?}");
            // The same code clap uses for arguments it can't parse.
            ExitCode::from(2)
        }
    }
}

fn run(cli: Cli) -> commands::Outcome {
    let root = std::env::current_dir().context("could not determine the current directory")?;

    match cli.command {
        Some(Command::Init) => commands::init(&root),
        Some(Command::Add {
            source,
            global,
            agents,
            reference,
            skills,
            all,
            force,
        }) => commands::add(
            &root,
            &home_dir()?,
            &commands::AddRequest {
                source,
                global,
                agents,
                reference,
                skills,
                all,
                force,
            },
        ),
        Some(Command::Update { names, diff, run }) => {
            commands::update(&root, &home_dir()?, &names, run.mode(), diff)
        }
        Some(Command::Remove {
            name,
            global,
            force,
        }) => commands::remove(&root, &home_dir()?, &name, global, force),
        Some(Command::Discover { paths, json }) => {
            let extra_roots: Vec<std::path::PathBuf> =
                paths.into_iter().map(std::path::PathBuf::from).collect();
            commands::discover(&root, &home_dir()?, &extra_roots, json)
        }
        Some(Command::List { json }) => commands::list(&root, json),
        Some(Command::Sync { names, run }) => {
            commands::sync(&root, &home_dir()?, &names, run.mode())
        }
        Some(Command::Audit { json }) => commands::audit(&root, &home_dir()?, json),
        Some(Command::Export { names, out, run }) => commands::export(
            &root,
            &home_dir()?,
            std::path::Path::new(&out),
            &names,
            run.mode(),
        ),
        Some(Command::Tui) | None => skx_tui::run(cli.theme.as_deref()).map(|()| true),
    }
}
