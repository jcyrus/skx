# Changelog

All notable changes to this project are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project
adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- **Installing from Git.** `skx add` takes a repository URL, or a link to a
  folder on GitHub or GitLab, and records the exact commit in `skx.toml`.
  `--ref` picks a branch, tag or commit.
- `skx add --skill` and `--all` choose from a source holding several skills.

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
