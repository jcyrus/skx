# Changelog

All notable changes to this project are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project
adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.3.0] - 2026-12-24

skx can now update skills from Git, and adding a skill again keeps your edits.

### Added

- **`skx update`** brings skills installed from Git up to date:

  ```bash
  skx update --dry-run --diff   # see what would change, line by line
  skx update                    # update them all, or name the ones you want
  ```

  Each skill follows the branch or tag it came from. One installed with
  `--ref <commit hash>` stays there.
- If you and the repository both changed a file, `skx update` leaves that skill
  alone and exits with 1. `--force` takes the repository's version. Your other
  edits, files you added and your choice of agents are kept.

### Changed

- **`skx add` no longer overwrites your edits** when a skill is already
  installed, or deletes files you added to it. It follows the same rules as
  `skx update`, with the same `--force`.
- `skx add` keeps the agents you chose, even if the skill declares its own.

### Fixed

- Adding a skill again removes files that its source has deleted.

### Upgrading

skx now records what it installs, which it didn't before. The first time you
add a changed skill again from a local path, it can't tell your edits from the
source's, so it asks for `--force`. If a script runs `skx add` to refresh local
skills, add `--force` to it to always take the source's version.

## [0.2.0] - 2026-12-24

skx can now install skills straight from Git repositories.

### Added

- **Installing from Git.** `skx add` takes a repository URL, or a link to a
  folder on GitHub or GitLab:

  ```bash
  skx add https://github.com/anthropics/skills --skill pdf
  ```

  It uses your own `git`, so private repositories work if `git` can already
  reach them.
- `--ref` picks a branch, tag or commit. `skx.toml` records the exact commit
  installed, and nothing updates until you run `skx add` again. skx then lists
  the files that changed.
- `--skill` and `--all` choose from a source holding several skills. Without
  either, skx lists them and stops.
- skx installs with Homebrew: `brew install jcyrus/tap/skx`.

### Safety

Agents follow what a skill says, so read one before you sync it.

- `skx add` shows any MCP server commands a skill from Git would run.
- A repository can't replace a skill you installed from somewhere else, and
  links leading out of it aren't followed.
- Plain `http` URLs, and URLs containing a password or token, are refused.

### Known limits

- Updating a skill you've already synced reaches Claude Code and Antigravity
  at once, because they link to it. The changed files are listed afterwards.
- skx 0.1.0 can read a `skx.toml` with skills from Git, but drops the recorded
  commits when it saves the file. Update skx everywhere you share one.

## [0.1.0] - 2026-12-24

The first release. skx installs AI agent skills (`SKILL.md` files) once and
compiles them into the format each agent reads.

### Agents

- **Claude Code** and **Antigravity**: the whole skill directory is linked, so
  an update reaches them at once.
- **Cursor**: compiled to an `.mdc` rule, with `triggers` translated to globs.
- **GitHub Copilot**: a marked section in `.github/copilot-instructions.md`,
  beside your own text.
- **MCP servers** a skill depends on: added to `.mcp.json`, which Copilot in
  VS Code and Claude Code read, or to Goose's `config.yaml` for global skills.

### Commands

- `skx add` installs a skill from a local path, for one workspace or globally.
  `--agent` chooses which agents get it, whatever the skill declares.
- `skx sync` writes skills to your agents, and removes what they no longer
  need, such as after you turn an agent off.
- `skx audit` reports anything that has drifted, and exits with 1 if so.
- `skx export` writes standalone files, for committing or for CI.
- `skx discover` finds skills already on your machine that skx doesn't manage.
- `skx tui`, or just `skx`, opens a full-screen interface to browse, preview,
  filter, import and sync skills, with light and dark themes and mouse support.
- `--dry-run` previews `sync` and `export`. `--json` gives machine-readable
  output from `list`, `discover`, `audit`, `sync` and `export`.

### Your files

- skx never overwrites or deletes a file you wrote or edited unless you pass
  `--force`. It keeps the file, says so, and exits with 1.
- Files are replaced whole or not at all, so a crash can't leave one cut short.
  Permissions and symlinks are kept.
- Frontmatter fields skx doesn't know are kept as written.

### Known limits

- Skills install from local paths only, not from URLs or a registry.
- MCP servers of global skills reach Goose, but not the user-level settings of
  Claude Code or Copilot.
- Copilot has no global target, so it only receives workspace skills.
- The binaries aren't signed. macOS blocks one downloaded with a browser until
  you run `xattr -d com.apple.quarantine ./skx`.

### Upgrading from a build made from source

Run `skx sync` once. It turns older file links into directory links, first
copying any files of yours it finds there into the skill cache, and moves MCP
servers out of `.vscode/mcp.json`, where nothing read them. Two commands also
behave differently:

- `skx audit` now exits with 1 when it finds drift, and errors in any command
  exit with 2.
- `skx remove` on a global skill only affects the current workspace. Add
  `--global` to delete it everywhere.
