use std::path::{Path, PathBuf};

use serde_json::json;
use skx_core::{McpDependency, Scope, Skill};

use crate::{
    AdapterError, Artifact, CompileCtx, CompiledOutput, LinkStrategy, Result, SkillAdapter,
};

/// Configures each of a skill's `mcp_dependencies` as an MCP server.
///
/// - Workspace: the root `.mcp.json`, the portable format that both Copilot
///   in VS Code and Claude Code read. `.vscode/mcp.json` is a different
///   format, under a `servers` key, that VS Code has deprecated.
/// - Global: Goose's `config.yaml`, and only where Goose is already set up.
///   Creating the file would leave Goose with a config that has no model.
///
/// Unlike Antigravity/Claude Code/Cursor/Copilot, this isn't gated on a
/// `targets.*` block — `mcp_dependencies` is a top-level list that applies
/// wherever an MCP-capable runtime is configured. One artifact per server,
/// never a whole-file write, since both files are shared with servers from
/// other skills and ones the user configured directly.
pub struct McpAdapter;

impl SkillAdapter for McpAdapter {
    fn target_name(&self) -> &'static str {
        "mcp"
    }

    fn link_strategy(&self) -> LinkStrategy {
        LinkStrategy::Compile
    }

    fn compile(&self, skill: &Skill, ctx: &CompileCtx) -> Result<CompiledOutput> {
        let mut servers = skill.frontmatter.mcp_servers().peekable();
        if servers.peek().is_none() {
            return Ok(CompiledOutput::default());
        }
        let artifacts = match ctx.scope {
            Scope::Local => servers.map(|dep| portable(dep, ctx.root)).collect(),
            Scope::Global => {
                let config = goose_config(ctx.home);
                if !config.is_file() {
                    return Err(AdapterError::Unsupported {
                        target: self.target_name(),
                        skill: skill.frontmatter.name.to_string(),
                        reason: format!(
                            "global MCP servers are written for Goose, which isn't set up here \
                             (no {})",
                            config.display()
                        ),
                    });
                }
                servers.map(|dep| goose(dep, &config)).collect()
            }
        };
        Ok(CompiledOutput { artifacts })
    }
}

fn portable(dep: &McpDependency, root: &Path) -> Artifact {
    let mut value = json!({
        "type": "stdio",
        "command": dep.command,
        "args": dep.args,
    });
    if !dep.env.is_empty() {
        value["env"] = json!(dep.env);
    }
    // Copilot makes no tools available without this. It doesn't approve
    // them: that is still up to the user.
    value["tools"] = json!(["*"]);
    Artifact::MergeJson {
        path: root.join(".mcp.json"),
        // `/` separates JSON pointer segments, and scoped names have one.
        pointer: format!(
            "/mcpServers/{}",
            dep.name.replace('~', "~0").replace('/', "~1")
        ),
        value,
    }
}

fn goose_config(home: &Path) -> PathBuf {
    home.join(if cfg!(windows) {
        "AppData/Roaming/Block/goose/config/config.yaml"
    } else {
        ".config/goose/config.yaml"
    })
}

fn goose(dep: &McpDependency, config: &Path) -> Artifact {
    Artifact::MergeYaml {
        path: config.to_path_buf(),
        section: "extensions".to_string(),
        key: dep.name.clone(),
        value: json!({
            "type": "stdio",
            "name": dep.name,
            "enabled": true,
            "cmd": dep.command,
            "args": dep.args,
            "envs": dep.env,
            "timeout": 300,
        }),
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use skx_core::parse_skill;

    use super::*;

    fn ctx(scope: Scope) -> CompileCtx<'static> {
        CompileCtx {
            root: Path::new("/workspace"),
            home: Path::new("/home/user"),
            scope,
            cache: Path::new("/cache/t"),
        }
    }

    #[test]
    fn skips_when_no_dependencies() {
        let skill = parse_skill(
            "---\nname: t\ndescription: d\n---\nbody\n",
            Path::new("SKILL.md"),
        )
        .unwrap();
        let output = McpAdapter.compile(&skill, &ctx(Scope::Local)).unwrap();
        assert!(output.artifacts.is_empty());
    }

    #[test]
    fn produces_one_merge_per_dependency() {
        let skill = parse_skill(
            "---\nname: t\ndescription: d\nmcp_dependencies:\n  - name: rust-analyzer-mcp\n    command: rust-analyzer-mcp\n    args: [\"--stdio\"]\n  - name: other\n    command: other-cmd\n    env:\n      KEY: value\n---\nbody\n",
            Path::new("SKILL.md"),
        )
        .unwrap();
        let output = McpAdapter.compile(&skill, &ctx(Scope::Local)).unwrap();
        assert_eq!(output.artifacts.len(), 2);

        let Artifact::MergeJson {
            path,
            pointer,
            value,
        } = &output.artifacts[0]
        else {
            panic!("expected a MergeJson artifact");
        };
        assert_eq!(path, Path::new("/workspace/.mcp.json"));
        assert_eq!(value["type"], "stdio");
        assert_eq!(pointer, "/mcpServers/rust-analyzer-mcp");
        assert_eq!(value["command"], "rust-analyzer-mcp");
        assert_eq!(value["args"][0], "--stdio");
        assert!(value.get("env").is_none());

        let Artifact::MergeJson { value, .. } = &output.artifacts[1] else {
            panic!("expected a MergeJson artifact");
        };
        assert_eq!(value["env"]["KEY"], "value");
    }

    #[test]
    fn a_scoped_server_name_stays_one_key() {
        let skill = parse_skill(
            "---\nname: t\ndescription: d\nmcp_dependencies:\n  - name: '@scope/pkg'\n    command: c\n---\nbody\n",
            Path::new("SKILL.md"),
        )
        .unwrap();
        let output = McpAdapter.compile(&skill, &ctx(Scope::Local)).unwrap();
        let Artifact::MergeJson { pointer, .. } = &output.artifacts[0] else {
            panic!("expected a MergeJson artifact");
        };
        assert_eq!(pointer, "/mcpServers/@scope~1pkg");
    }

    #[test]
    fn global_servers_go_to_goose_only_where_it_is_set_up() {
        let skill = parse_skill(
            "---\nname: t\ndescription: d\nmcp_dependencies:\n  - name: m\n    command: c\n---\nbody\n",
            Path::new("SKILL.md"),
        )
        .unwrap();
        let home = tempfile::tempdir().unwrap();
        let ctx = CompileCtx {
            home: home.path(),
            ..ctx(Scope::Global)
        };
        let result = McpAdapter.compile(&skill, &ctx);
        assert!(matches!(result, Err(AdapterError::Unsupported { .. })));

        let config = goose_config(home.path());
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        std::fs::write(&config, "GOOSE_MODEL: x\n").unwrap();
        let output = McpAdapter.compile(&skill, &ctx).unwrap();
        let Artifact::MergeYaml { path, value, .. } = &output.artifacts[0] else {
            panic!("expected a MergeYaml artifact");
        };
        assert_eq!(*path, config);
        assert_eq!(value["cmd"], "c");
    }
}
