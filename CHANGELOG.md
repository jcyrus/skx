# Changelog

All notable changes to this project are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project
adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- **Prebuilt binaries** for macOS, Linux and Windows with every release.
- **Scripting support.** `--json` on `list`, `discover`, `audit`, `sync` and
  `export`, and `--dry-run` on `sync` and `export`.
- **Agent Skills spec compliance.** `license`, `compatibility`,
  `allowed-tools` and `metadata` are now parsed, and any frontmatter key skx
  doesn't model is preserved verbatim through a round-trip.
- **Skill table** with author, version and approximate context cost, plus a
  description column and a per-target status column.
- **Markdown-rendered preview**, with headings, lists, emphasis and
  syntax-highlighted code blocks.
- **Filtering** with `/` — fuzzy on names, literal substring on descriptions
  and authors.
- **Light and dark themes**, selectable with `--theme` or `SKX_THEME`, plus
  `NO_COLOR` support and 256/16-colour fallbacks.
- **Mouse support** — click to focus and select, wheel to scroll.
- **Background sync** on a worker thread with a determinate progress bar.
- **Quit confirmation**, always shown when work is unsynced or a sync is
  running, and configurable for the quiet case.
- **Config file** at `~/.config/skx/config.toml`, and `SKX_HOME` to relocate
  everything skx keeps in the home directory.
- **Artifacts pane** showing where the selected skill was actually written.
- `Ctrl-Z` suspends and resumes cleanly instead of leaving the terminal in
  raw mode.

- **`skx add --agent`** now works: it compiles a skill for exactly the agents
  named, including skills that declare none. The choice survives re-adding.
- `skx add` warns about unknown targets, and `add`, `sync` and `audit` name any
  skill that declares no agent instead of reporting success.
- `skx discover` finds symlinked skills and `~/.agents/skills`, and lists
  skills it can't parse.

### Changed

- **`skx add` installs everything beside `SKILL.md`**, not only `scripts/`,
  `references/` and `assets/`. Hidden files, dependencies and caches are left
  out, and links are never followed outside the skill.
- A Cursor target with no `glob` or `triggers` now compiles to a rule Cursor
  applies by description, instead of failing.
- **A skill is now a directory, not a file.** Symlinking targets link the
  whole skill directory rather than just `SKILL.md`, so `scripts/`,
  `references/` and `assets/` travel with it. `skx add` copies those spec
  directories into the cache; `skx export` mirrors them as real files.

  Workspaces synced by an earlier version are migrated automatically on the
  next `skx sync`. Any file sitting in the destination directory that skx
  didn't write — a hand-edited `references/`, an agent's own state file — is
  copied into the cache before the directory is replaced, and each rescued
  file is reported. Nothing is deleted silently.

- **`skx sync` never overwrites your files.** A destination that was edited by
  hand, or that skx never wrote, is kept and reported, and the command exits
  non-zero. `--force` overwrites, and `skx sync <name>` limits it to one skill.
  `skx export` and `skx remove` follow the same rule.
- **`skx remove` on a global skill only deregisters it from this workspace.**
  Its cache and links are shared, so deleting them broke every other workspace
  using it. `skx remove <name> --global` deletes it everywhere.
- `skx sync` and `skx export` exit non-zero when anything could not be written.

### Fixed

- `skx audit` exited with 0 even when it found drift. It now exits with 1, and
  errors in any command exit with 2 rather than 1.
- One unreadable file stopped `skx audit` from reporting on the rest.
- Syncing twice removed blank lines from `copilot-instructions.md`.
- Piping output to something that stops reading, like `head`, crashed skx.
- A crash or full disk while skx was writing could leave a file cut short,
  including shared ones like `.mcp.json` and Goose's `config.yaml`. Files are
  now replaced whole or not at all, keeping their permissions and any symlink.
- An interruption while moving your files into the skill cache could lose one.
- Updated dependencies with known vulnerabilities (`serde_json`,
  `pulldown-cmark`), and replaced the unmaintained `serde_yaml`.
- MCP servers were written where nothing read them. A workspace skill's now go
  to the root `.mcp.json`, which Copilot in VS Code and Claude Code read, and a
  global skill's to Goose's `config.yaml` if Goose is set up. The next
  `skx sync` removes the old entries.
- MCP server names containing `/` were split into nested keys.
- Editing a shared JSON file sorted all of its keys alphabetically.
- Turning off a target, or moving a skill between local and global, left the
  old files active in the agent. `skx sync` and `skx export` now remove them,
  and the TUI marks the target as needing attention until then.
- An MCP server shared by several skills was deleted when any one of them was
  removed.
- Skills with list-style `allowed-tools`, nested `metadata` or by-name
  `mcp_dependencies` were rejected. They now load, and keep those fields as
  written.
- Importing a skill in the TUI copied only its `SKILL.md`.
- Adding a skill through skx's own link to it truncated the cached `SKILL.md`
  to nothing and deleted its scripts. Installs are now staged, then swapped in.
- A name such as `../../victim` in `skx.toml` made `skx remove` delete that
  directory. Manifests naming a path are now rejected.
- One unreadable config, such as an `mcp.json` with comments, aborted the sync
  before its state was saved, orphaning everything already written.
- Re-exporting copied the previous export's leftovers into the cache, bringing
  back files that had been deleted upstream.
- A directory copied instead of linked always audited as hand-edited.
- When an agent's skills directory was itself a link to skx's cache, syncing
  deleted the cached skill.
- Installing a spec-compliant skill silently destroyed its `license`,
  `compatibility`, `allowed-tools` and `metadata` — including the author —
  and reset an explicit version to the `0.1.0` default. Because skx symlinks
  its rendered copy over the original, that loss was unrecoverable.
- The palette was authored for a dark terminal and no background was ever
  painted, so on a light profile eight of ten colour tokens fell below WCAG
  minimums, with body text at 1.55:1.
- The table header and the selected row shared a background colour and were
  indistinguishable.
- Syncing blocked the render loop, freezing the interface for the duration
  with no progress indication.
- `Esc` quit the application when no filter was set.
- `Space` refused to toggle a target unless the Agent Matrix already held
  focus, despite the footer advertising it unconditionally.
- Skill names were validated against skx's own rules rather than the spec's:
  up to 128 characters instead of 64, and consecutive hyphens were accepted.
  Both would install a skill the downstream agents then reject.
- Bundled `scripts/`, `references/` and `assets/` were left behind entirely:
  only `SKILL.md` was cached and linked, so every relative file reference in
  a skill body dangled the moment it was exported or synced anywhere other
  than its original directory.
- `skx export` resolved a skill's cache location from the output scope it
  had just overridden, so exporting a globally-installed skill looked for it
  in a local cache that had never existed.
- Syncing on Windows failed outright for accounts without Developer Mode or
  an elevated prompt, because every symlink creation was rejected. skx now
  falls back to a copy there and records it as one, so drift detection stays
  accurate.
