# `skx` (Skill eXchange)

> The universal AI skill manager, cross-agent compiler, and TUI cockpit.

`skx` provides a single source of truth for all your AI agent instructions, context rules, and toolsets. Define your skills once in a canonical format, and `skx` handles compilation, syncing, symlinking, and drift detection across **Google Antigravity**, **Claude Code**, **GitHub Copilot**, **Cursor**, and local **MCP runtimes** (VS Code, Claude Code, Goose).

A working Rust implementation — four crates, 90+ tests, zero clippy warnings. See "Architecture Overview" below for the crate layout and "Development" at the end to build it yourself.

---

## ⚡ Top-Level Features

- **Spec-compliant frontmatter:** Implements the [Agent Skills spec](https://agentskills.io/specification) — `name`, `description`, `license`, `compatibility`, `allowed-tools` and `metadata` — alongside `skx`'s own `triggers`, `targets` and `mcp_dependencies`. Any key `skx` doesn't model is **preserved verbatim** through a round-trip rather than silently dropped, which matters because `skx` symlinks its rendered copy over the original.
- **Universal Skill Engine:** Write standard canonical markdown (`SKILL.md`) with rich frontmatter. `skx` translates triggers and globs into each target agent's own dialect — a Cursor `glob` override wins when present, otherwise canonical `triggers` are translated for you.
- **A skill is a directory:** `SKILL.md` plus everything beside it, not only the spec's `scripts/`, `references/` and `assets/`. Hidden files, `node_modules` and similar are left out, as are links leading outside the skill. The rest is cached and linked together, so relative file references in a skill body resolve wherever the skill is synced or exported to.
- **Sync, Symlinks & Static Export:** Zero-copy symlinks for targets whose format *is* the canonical one (Antigravity, Claude Code) — instant updates, no double-editing. `skx export` compiles everything into standalone static files instead, for committing to a team repo or feeding to CI, where a symlink back into `~/.config/skx` wouldn't survive the trip.
- **Interactive TUI Cockpit:** Keyboard-driven dashboard (`k9s`/`btop`/`lazygit` style) — a workspace drift-and-token meter across the top, a full-width skill table (author, version, **approximate context cost**, and a per-target status column) above a **markdown-rendered** preview and a live agent matrix. `/` filters, `j`/`k` navigate, `Tab` switches pane, `Space` toggles a target on/off, `s` syncs, `?` shows the key map.
- **MCP Tool Bundling:** Pair markdown instructions with the Model Context Protocol servers they depend on — `skx` merges each one into the target runtime's config at its own key, never clobbering servers other skills or the user configured directly.
- **Drift Detection:** `skx audit` fingerprints every artifact it writes and tells apart five states — in sync, never synced, user-modified (edited by hand — never silently overwritten), stale (the skill changed upstream and needs a re-sync), and orphaned (recorded but no longer produced by any installed skill).
- **Ecosystem Adapters:** Native compilation targets for Antigravity (`agy`), Claude Code, Cursor (`.mdc` rules with translated globs), GitHub Copilot (a marked region inside `copilot-instructions.md`, safe to share with hand-written content), and MCP-capable runtimes (VS Code, Claude Code, Goose).

---

## 📁 Architecture Overview

```
                    [ Central Cache (global) ]   [ Workspace Cache (local) ]
                ~/.config/skx/skills/<name>/     .skx/skills/<name>/
                  SKILL.md + scripts/ + references/ + assets/
                                               │
                   ┌──────────────────────────────────────────────────────┐
                   │     skx_core / skx_adapters / skx_cli / skx_tui      │
                   └──────────────────────────────────────────────────────┘
                                               │
         ▼                  ▼                  ▼                  ▼                  ▼
  [ Antigravity ]    [ Claude Code ]       [ Cursor ]     [ GitHub Copilot ]  [ MCP runtime ]
  .agents/skills/    .claude/skills/     .cursor/rules/    .github/copilot-   .mcp.json
     <name>/            <name>/             <name>.mdc      instructions.md   or Goose config
  (dir symlink)      (dir symlink)         (compiled)      (marked region)     (merged JSON)
```

---

## 🚀 Quick Start

### Installation

**Homebrew** (macOS and Linux):

```bash
brew install jcyrus/tap/skx
```

**Prebuilt binaries** for macOS, Linux and Windows are attached to each [release](https://github.com/jcyrus/skx/releases). Unpack the archive for your machine and put `skx` somewhere on your `PATH`. `SHA256SUMS` lists each archive's checksum.

The binaries aren't signed yet, so macOS blocks one downloaded with a browser. To allow it:

```bash
xattr -d com.apple.quarantine ./skx
```

**From source**, with Rust 1.88 or later (skx isn't on crates.io yet):

```bash
cargo install --locked --git https://github.com/jcyrus/skx skx_cli
```

### 1. Initialize `skx` in a project

```bash
# Detects existing .claude/, .cursor/, .github/, .agents/, .mcp.json
# folders in the current directory and creates skx.toml
skx init
```

### 2. Install a skill

```bash
# From a Git repository: a whole repo, or a link to a folder in one
skx add https://github.com/anthropics/skills --skill pdf
skx add https://github.com/anthropics/skills/tree/main/skills/pdf

# From a local path, into this workspace (.skx/skills/)
skx add ../my-skills/rust-expert

# Install into the global cache (~/.config/skx/skills/) instead
skx add ../my-skills/rust-expert --global
```

A skill's own `targets:` block in its frontmatter decides which agents it compiles to — see the spec below. Most published skills don't have one, since it's specific to `skx`, so choose the agents yourself:

```bash
skx add ../my-skills/rust-expert --agent claude_code,cursor
```

Your choice is kept when you `add` the skill again to update it.

#### Installing from Git

- `skx.toml` records the exact commit installed, and nothing updates by itself. `--ref` picks a branch, tag or full commit hash.
- If a repository has several skills, `skx add` lists them and stops. Choose with `--skill one,two`, or `--all`.
- It uses your own `git`, so private repositories work if `git` can already reach them.
- **Read a skill before you sync it.** Agents follow what it says, and it can set up MCP servers, whose commands `skx add` shows you.
- A repository can't replace a skill you installed from somewhere else, and links leading out of it aren't followed.

#### Updating

```bash
skx update --dry-run --diff   # see what would change, line by line
skx update                    # update every skill installed from Git
skx update pdf                # or just one
```

- Look before you update: agents that link to a skill, like Claude Code, read the new version at once. Cursor and Copilot get it at the next `skx sync`.
- If you and the repository both changed a file, skx leaves that skill alone and exits with 1. `--force` takes the repository's version. Other edits, files you added, and your choice of agents are kept.
- A skill follows the branch or tag it came from. One installed with `--ref <commit hash>` stays there.
- Running `skx add` again also gets the newest version, with the same protection for your edits. That is how to update a skill from a local path.

### 3. Compile it into your agent configs

```bash
skx sync    # write/symlink into every target the skill declares
skx audit   # check for drift: never synced, hand-edited, or stale
```

### 4. Launch the TUI Cockpit

```bash
skx tui
# or simply
skx
```

```
 skx  v0.2.0   ~/Projects/opensource/skx
 ██████████████ 100%  │  53 skills  ·  171k tokens  ·  55 synced
╭ Skills 53 ─────────────────────────────────────────────────────────────────────╮
│    NAME                    AUTHOR         VER      TOKENS         AG CL CU CP MC│
│● G graphify                Graphify-Labs  1.2.0     10.3k         ·  ●  ·  ·  · │
│● G ai-seo                  —              0.1.0      6.8k         ·  ●  ·  ·  · │
│▲ L my-local-thing          jcyrus         0.1.0      1.2k         ·  ▲  ●  ·  · │
╰─────────────────────────────────────────────────────────────────────────────────╯
╭ Preview  11/425 ──────────────────────────╮╭ Agent Matrix ──────────────────────╮
│graphify                                   ││   antigrav ░░░  not declared       │
│▌ Initial Assessment                       ││   claude   ███  in sync            │
╰───────────────────────────────────────────╯╰────────────────────────────────────╯
 j/k  move    tab  pane    /  filter    space  toggle    s  sync    ?  help
```

**Columns.** `AUTHOR` comes from the spec's `metadata.author`; skills that don't
declare one show `—` rather than a guess, because inferring an author from a file
path confidently misattributes vendored skills. `VER` prefers the skill's own
frontmatter over the manifest's install-time snapshot. `AG CL CU CP MC` are the
five targets — two letters each, because `claude`, `cursor` and `copilot` all
start with `C`. Columns drop by priority as the terminal narrows, so a 40-column
window still shows status and name.

**`TOKENS` is the point of the table.** Skills are spent from the context window,
so that is the resource worth watching — the same way `btop` watches CPU. The
column is an approximation (`chars / 4`) and the header totals the workspace: 53
skills is ~171k tokens, and a single large one can be 10k on its own. Counts are
coloured against fixed thresholds rather than relative to the largest skill, so
"expensive" doesn't change meaning when you uninstall something bigger.

**The health meter** is the fraction of *declared targets* in sync, so one skill
drifting on one of four targets moves it by a quarter of a skill rather than the
whole thing. Every status colour — row dot, matrix bar, header count — runs
through one shared success→danger severity ramp, so the same hue always means the
same degree of wrong.

#### Keys

One motion vocabulary at every level: `j`/`k` moves inside whatever pane holds
focus, including scrolling the preview. `Esc` backs out one level and **never
quits** — `q` and `Ctrl-C` are the only two ways out.

| Key | Action |
| --- | --- |
| `j` / `k`, `↓` / `↑` | Move within the focused pane |
| `g` / `G` | Jump to first / last |
| `Tab` / `⇧Tab` | Cycle focus: Table → Preview → Matrix |
| `Ctrl-d` / `Ctrl-u`, `PgDn` / `PgUp` | Half-page scroll |
| `/` | Filter — fuzzy on the name, literal substring on description or author |
| `Esc` | Back out one level (overlay → filter → focus) |
| `Space` | Toggle the selected target (focuses the Matrix if it isn't) |
| `s` | Sync the **selected** skill |
| `S` | Sync **everything** — asks first |
| `d` | Discover unmanaged skills on disk |
| `?` / `F1` | Toggle the key map |
| `q` | Quit — confirms first |
| `Ctrl-C` | Quit immediately, no prompt |
| `Ctrl-Z` | Suspend to the shell (`fg` to resume) |

The mouse works where the terminal reports it: click a pane to focus it, click a
row to select it, and the wheel scrolls whatever is under the pointer. Only
left-click and the wheel are wired — reacting to drags fights the terminal's own
text selection, which is how people copy things out of it.

Effort scales with consequence: `s` touches only the row under the cursor, while
`S` writes across every declared target and shows a confirmation. Syncing runs on
a worker thread with a determinate progress bar, so the interface keeps
responding instead of freezing for the duration.

### Configuration

Preferences live at `~/.config/skx/config.toml` and every key is optional:

```toml
theme = "auto"             # "light" | "dark" | "auto"
confirm_quit = true        # ask before quitting even when nothing is pending
mouse = true               # click to focus and select, wheel to scroll
set_terminal_title = true
```

Keys `skx` doesn't recognise are preserved, so a config written by a newer
version survives a round-trip through an older one. A malformed config is an
error rather than a silent fallback — quietly ignoring a typo and behaving
differently than the file says is worse than refusing to start.

`skx` asks before quitting whenever there is something to lose: unsynced target
changes, or a sync still running. That happens regardless of `confirm_quit`,
which only governs the quiet case. `Ctrl-C` always exits immediately —
a confirmation on the universal abort key is the one place a prompt is wrong.

### Theming & accessibility

Two themes ship, and every text token is verified at **≥4.5:1 (WCAG AA)** against
its own background, with borders at **≥3:1** per WCAG 1.4.11. A test asserts this
on every build, so the palette can't silently regress.

```bash
SKX_THEME=light skx     # or dark
```

`SKX_HOME` relocates everything skx keeps in your home directory — the global
cache and `config.toml` — which is useful for keeping config on another volume,
and is what makes skx sandboxable at all on Windows, where the home directory is
resolved through a Win32 API that no environment variable can redirect.

Resolution order is `SKX_THEME` → `COLORFGBG` → dark. There is no portable way to
*ask* a terminal for its background colour — the OSC 11 query needs a raw-mode
read with a timeout and several emulators ignore it silently — so the explicit
setting stays authoritative rather than being a mere override.

`NO_COLOR` is honoured: any non-empty value drops the palette to the terminal's
own defaults. Nothing becomes unreadable, because every state the cockpit encodes
in colour is also encoded in glyph or position.

Colour depth is detected from `COLORTERM`/`TERM` and the palette is quantised once
at startup. The 16-colour surfaces are hand-authored rather than derived: sixteen
colours cannot express three near-black backgrounds, so a generic mapping
collapses them onto one and destroys the distinction between a table header and
the selected row.

---

### Upgrading from an earlier sync

Earlier versions linked `SKILL.md` alone and left the surrounding directory
real, so anything a skill shipped lived at the destination and nowhere else.
The first `skx sync` after upgrading migrates that layout, and reports it:

```
$ skx sync
  adopted .agent_version into the cache for graphify
  adopted references/notes.md into the cache for graphify
Synced 1 skill(s), wrote/linked 1 artifact(s).
```

Any real file at the destination that skx didn't write is copied into the
cache before the directory is replaced by a link. Symlinks are skipped —
those are skx's own prior artifacts — and existing cache entries always win,
so re-running can't overwrite the canonical copy with a stale one.

If a file there *differs* from the cached one, there is no safe way to merge
them, so `skx` leaves the whole directory alone and says so. Move your version
aside, or run `skx sync <name> --force` to replace it.

---

## 🛠 Command Reference

| Command             | Alias    | Description                                                                    |
| ------------------- | -------- | ------------------------------------------------------------------------------ |
| `skx add <source>`   | `skx a`  | Install skills from a Git repository or a local path. `--skill` or `--all` chooses among several, and `--ref` picks a branch, tag or commit. `--agent claude_code,cursor` compiles it for exactly those agents, whatever it declares. `-g`/`--global` installs into the shared cache instead of this workspace. Adding a skill again updates it, and keeps files you edited unless you pass `--force`. |
| `skx update [name…]` | `skx up` | Update skills installed from Git (all by default) to the newest version of their branch or tag. `--dry-run` previews, `--diff` shows the changed lines, and files you edited are kept unless you pass `--force`. |
| `skx remove <name>` | `skx rm` | Unlink every artifact the skill produced, strip it from shared files, and remove it from the cache and manifest. A global skill is only deregistered from this workspace; add `-g`/`--global` to delete it everywhere. Hand-edited files are kept unless you pass `--force`. |
| `skx discover [path…]` | —     | Report skills on disk that skx doesn't manage yet, including linked ones and `~/.agents/skills`, plus any it can't parse. Import them with `d` in `skx tui`. |
| `skx list`          | `skx ls` | List installed skills, their scopes (global/local), and where they came from.  |
| `skx sync [name…]`  | `skx s`  | Compile installed skills (all by default) through every target they declare — symlink where the format allows, write/merge where it doesn't. Files you edited or wrote yourself are kept and reported, with a non-zero exit; `--force` overwrites them. Anything a skill no longer produces, such as after turning off a target, is removed. |
| `skx audit`         | —        | Report drift per artifact: not yet synced, hand-edited, stale (skill changed upstream), missing, or orphaned. Exits with 1 if there is any. |
| `skx export [name…]` | `skx ex` | Compile installed skills into standalone static files under `-o`/`--out` (default `skx-export/`) — always real files, never symlinks, for committing to a repo or feeding to CI. Existing files it didn't export are kept unless you pass `--force`. |
| `skx tui`           | —        | Open the full-screen interactive TUI dashboard (also the default when `skx` is run with no subcommand). |

### Scripting

| Exit code | Meaning |
| --------- | ------- |
| `0` | Everything is as it should be. |
| `1` | `audit` found drift, or `sync`, `export` or `remove` left something undone. |
| `2` | skx couldn't do what was asked: bad arguments, no such skill, an unreadable `skx.toml`. |

- `--dry-run` (`-n`) on `sync`, `update` and `export` shows what would be created, updated and removed, and writes nothing. It exits as the real run would, so pending changes alone are still `0`; use `skx audit` to detect those. It can't foresee problems that only writing reveals, such as a full disk.
- `--json` on `list`, `discover`, `audit`, `sync`, `update` and `export` prints one JSON object to stdout. When the exit code is `2`, stdout is empty and the error is on stderr.

```bash
skx audit --json | jq -r '.issues[] | "\(.status)\t\(.path)"'
```

`audit` compares against what skx recorded on *this* machine, in `.skx/state.toml`. On a fresh checkout nothing is recorded yet, so everything reads as not synced until `skx sync` has run.

Searching for and installing skills from an online registry is on the roadmap, not implemented yet.

---

## 📄 Canonical `SKILL.md` Specification

Skills managed by `skx` use standard YAML frontmatter to support heterogeneous agent features without vendor lock-in:

```markdown
---
name: rust-systems-expert
description: Deep systems architectural conventions, memory layout, and concurrency patterns
version: 1.0.0
triggers:
  - "*.rs"
  - "Cargo.toml"
targets:
  antigravity:
    scope: workspace
    auto_activate: true
  claude_code:
    enabled: true
  cursor:
    glob: "**/*.rs"
  copilot:
    enabled: true
mcp_dependencies:
  - name: rust-analyzer-mcp
    command: rust-analyzer-mcp
    args: ["--stdio"]
---

# Rust Systems Engineering Instructions

- Prefer zero-cost abstractions and enforce explicit lifetime annotations where ambiguity arises.
- Structure error types using `thiserror` for internal libraries and `anyhow` for application boundaries.
```

A skill only compiles to a target if its own frontmatter declares that target's block — there's no implicit "compile everywhere." Adding an empty `cursor: {}` block is enough to opt in without an override; a per-target override (like Cursor's `glob`) takes precedence over the top-level `triggers` when both are present, otherwise `triggers` is translated for you. With neither, the Cursor rule is left to its description, and Cursor decides when to load it. `mcp_dependencies` is separate from `targets` — it applies to whatever MCP-capable runtime is configured, with no `targets.mcp` block needed.

---

## 🔌 Supported Agent Matrix

| Agent / Tool        | Global Config Path         | Workspace Config Path             | Generated Format                        |
| -------------------- | -------------------------- | --------------------------------- | ---------------------------------------- |
| **Antigravity**      | `~/.gemini/config/skills/` | `.agents/skills/<name>/SKILL.md`  | Canonical `SKILL.md`, symlinked          |
| **Claude Code**      | `~/.claude/skills/`        | `.claude/skills/<name>/`          | Canonical `SKILL.md`, symlinked          |
| **Cursor**           | `~/.config/cursor/rules/`  | `.cursor/rules/<name>.mdc`        | `.mdc` rule, compiled (`description`/`globs`/`alwaysApply`) |
| **GitHub Copilot**   | — (workspace only)         | `.github/copilot-instructions.md` | Marked region merged into a shared file  |
| **MCP runtime**      | Goose's `config.yaml`, if Goose is set up | `.mcp.json`, read by VS Code (Copilot) and Claude Code | One entry merged per MCP dependency |

Antigravity and Claude Code get a real symlink back to the cached `SKILL.md` — edit the cache once, both stay current, and there's nothing to re-sync until the skill itself changes. Cursor, Copilot, and MCP configs are genuine format translations (or share a file with content you wrote by hand), so those are always written, never linked — `skx sync` re-runs the translation each time, but never over a file you edited directly unless you pass `--force`.

---

## 🧑‍💻 Development

A Cargo workspace with four crates:

| Crate           | Responsibility                                                                 |
| --------------- | ------------------------------------------------------------------------------- |
| `skx_core`      | Canonical schema, YAML frontmatter parser, `skx.toml` manifest, cache path resolution, the write/symlink engine, and drift detection. |
| `skx_adapters`  | The `SkillAdapter` trait plus one implementation per target (Antigravity, Claude Code, Cursor, Copilot, MCP), and the sync engine the CLI and TUI share. |
| `skx_cli`       | The `skx` binary: argument parsing and thin orchestration over `skx_core`/`skx_adapters`. |
| `skx_tui`       | The ratatui cockpit — a pure, unit-testable `App` data model plus a separate rendering layer. |

```bash
cargo build --workspace          # build everything
cargo test --workspace           # 90+ tests: unit tests in skx_core/skx_adapters/skx_tui,
                                  # plus subprocess integration tests in skx_cli/tests/cli.rs
                                  # that drive the real binary against a temp workspace + fake HOME
cargo clippy --workspace --all-targets
cargo fmt --all
```

`skx_core`'s tests are the ones to read first if you're touching the write engine — they cover the byte-stability guarantee sync/drift detection depends on, symlink vs. compiled writes, region/JSON-pointer merging without clobbering hand-written content, and the audit states themselves.
