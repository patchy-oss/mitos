//! ACP agent profile and policy configuration under `[editor.acp]`.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Policy for applying `fs/write_text_file` edits to open editor buffers.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AcpWritePolicy {
    /// Apply AI edits as an undoable buffer transaction on top of current buffer text.
    #[default]
    ApplyToBuffer,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", default, deny_unknown_fields)]
pub struct AcpAgentConfig {
    pub command: String,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub default_mode: Option<String>,
    pub advertise_fs: bool,
    pub advertise_terminal: bool,
}

impl Default for AcpAgentConfig {
    fn default() -> Self {
        Self {
            command: String::new(),
            args: Vec::new(),
            env: BTreeMap::new(),
            default_mode: None,
            advertise_fs: true,
            advertise_terminal: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", default, deny_unknown_fields)]
pub struct AcpConfig {
    pub default_agent: Option<String>,
    pub agents: BTreeMap<String, AcpAgentConfig>,
    pub write_policy: AcpWritePolicy,
    pub auto_save_ai_writes: bool,
    pub allow_outside_workspace: bool,
}

impl Default for AcpConfig {
    fn default() -> Self {
        Self {
            default_agent: None,
            agents: BTreeMap::new(),
            write_policy: AcpWritePolicy::default(),
            auto_save_ai_writes: true,
            allow_outside_workspace: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::Config;

    #[test]
    fn parses_acp_config_and_rejects_unknown_fields() {
        let cfg: Config = toml::from_str(
            r#"
            [acp]
            default-agent = "antigravity"
            auto-save-ai-writes = true
            allow-outside-workspace = false

            [acp.agents.antigravity]
            command = "agy"
            args = ["acp"]
            default-mode = "default"
            advertise-fs = true
            advertise-terminal = true
            "#,
        )
        .unwrap();

        assert_eq!(cfg.acp.default_agent.as_deref(), Some("antigravity"));
        assert!(cfg.acp.auto_save_ai_writes);
        assert!(!cfg.acp.allow_outside_workspace);
        let agy = &cfg.acp.agents["antigravity"];
        assert_eq!(agy.command, "agy");
        assert_eq!(agy.args, vec!["acp"]);
        assert_eq!(agy.default_mode.as_deref(), Some("default"));
        assert!(agy.advertise_fs);
        assert!(agy.advertise_terminal);

        let err = toml::from_str::<Config>(
            r#"
            [acp]
            unknown-field = true
            "#,
        );
        assert!(err.is_err());
    }
}
