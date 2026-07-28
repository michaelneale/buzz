use std::fs;
use std::net::IpAddr;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

const CURRENT_CONFIG_VERSION: u8 = 1;

/// Complete outside-the-VM configuration for one Tart-hosted Goose agent.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SandboxConfig {
    /// Configuration schema version. The only supported value is currently `1`.
    pub version: u8,
    /// Existing, running Tart VM to enter.
    pub vm: VmConfig,
    /// Guest filesystem and Goose binary configuration.
    pub guest: GuestConfig,
    /// Tools owned and permissioned by the outer Goose loop.
    pub outer: OuterLoopConfig,
    /// Source of model inference for the inner planner.
    pub inference: InferenceConfig,
}

/// A Tart VM selected by name.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct VmConfig {
    /// Tart VM name. The spike expects the VM to already be running.
    pub name: String,
}

/// Files and executable paths inside the Tart guest.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GuestConfig {
    /// Guest-owned project checkout. No host bind mount is used.
    pub workspace: PathBuf,
    /// Isolated Goose state and permission root inside the guest.
    pub state_root: PathBuf,
    /// How the Goose binary becomes available inside the guest.
    pub goose: GooseBinary,
}

/// Source of the Goose executable used inside the guest.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum GooseBinary {
    /// Use a Goose binary already installed in the guest.
    Installed {
        /// Absolute path to Goose inside the guest.
        path: PathBuf,
    },
    /// Copy a host Goose binary into the guest immediately before launch.
    CopyHost {
        /// Absolute path to a macOS guest-compatible Goose binary on the host.
        source: PathBuf,
        /// Absolute destination path inside the guest.
        destination: PathBuf,
    },
}

impl GooseBinary {
    pub(crate) fn guest_path(&self) -> &Path {
        match self {
            Self::Installed { path } => path,
            Self::CopyHost { destination, .. } => destination,
        }
    }
}

/// Permission policy for tools executed by the outer Goose loop.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct OuterLoopConfig {
    /// Developer-extension tools that may run without an interactive approval.
    /// Other tools retain Goose's normal approval behavior and therefore fail
    /// closed in a headless Buzz session.
    pub always_allow: Vec<String>,
}

/// Model inference source, with credentials either entering the guest or
/// remaining entirely on the host.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum InferenceConfig {
    /// Goose calls a model provider API directly from inside the Tart guest.
    ApiKey {
        /// Direct API provider.
        provider: ApiProvider,
        /// Provider model identifier.
        model: String,
        /// Name of the host environment variable containing the API key.
        /// The value is never stored in this configuration.
        credential_from_env: String,
    },
    /// Goose delegates inference to an authenticated CLI on the macOS host.
    HostCli {
        /// Authenticated host CLI family.
        runtime: HostCliRuntime,
        /// Host command for the ACP adapter.
        adapter_command: String,
        /// Host address reachable from a NAT-networked Tart guest.
        host_gateway: IpAddr,
    },
}

/// Direct provider supported by the API-key launch path.
#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ApiProvider {
    /// OpenAI API using `OPENAI_API_KEY` inside the guest.
    OpenAi,
    /// Anthropic API using `ANTHROPIC_API_KEY` inside the guest.
    Anthropic,
}

impl ApiProvider {
    pub(crate) const fn goose_name(self) -> &'static str {
        match self {
            Self::OpenAi => "openai",
            Self::Anthropic => "anthropic",
        }
    }

    pub(crate) const fn guest_credential_name(self) -> &'static str {
        match self {
            Self::OpenAi => "OPENAI_API_KEY",
            Self::Anthropic => "ANTHROPIC_API_KEY",
        }
    }
}

/// Authenticated host CLI supported by the planned guarded ACP bridge.
#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HostCliRuntime {
    /// Codex CLI via `codex-acp`.
    Codex,
    /// Claude Code via `claude-agent-acp`.
    Claude,
}

impl HostCliRuntime {
    pub(crate) const fn goose_provider_name(self) -> &'static str {
        match self {
            Self::Codex => "codex-acp",
            Self::Claude => "claude-acp",
        }
    }

    pub(crate) const fn proxy_name(self) -> &'static str {
        match self {
            Self::Codex => "codex-acp",
            Self::Claude => "claude-agent-acp",
        }
    }
}

/// A configuration that has passed all structural safety checks.
#[derive(Clone, Debug)]
pub struct ValidatedConfig(SandboxConfig);

impl ValidatedConfig {
    /// Access the validated configuration.
    pub fn get(&self) -> &SandboxConfig {
        &self.0
    }
}

/// Configuration loading or validation failure.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    /// The configuration file could not be read.
    #[error("failed to read configuration {path}: {source}")]
    Read {
        /// Path that could not be read.
        path: PathBuf,
        /// Underlying I/O error.
        source: std::io::Error,
    },
    /// YAML could not be decoded into the typed schema.
    #[error("invalid configuration YAML: {0}")]
    Yaml(#[from] serde_yaml::Error),
    /// The schema version is not understood by this binary.
    #[error("unsupported configuration version {0}; expected {CURRENT_CONFIG_VERSION}")]
    UnsupportedVersion(u8),
    /// A required text field is empty or malformed.
    #[error("invalid {field}: {message}")]
    InvalidValue {
        /// Logical field name.
        field: &'static str,
        /// Human-readable validation detail.
        message: String,
    },
    /// A host or guest path that must be absolute was relative.
    #[error("{field} must be an absolute path: {path}")]
    RelativePath {
        /// Logical field name.
        field: &'static str,
        /// Invalid path.
        path: PathBuf,
    },
}

impl SandboxConfig {
    /// Load YAML configuration from disk and validate it.
    pub fn load(path: impl AsRef<Path>) -> Result<ValidatedConfig, ConfigError> {
        let path = path.as_ref();
        let yaml = fs::read_to_string(path).map_err(|source| ConfigError::Read {
            path: path.to_path_buf(),
            source,
        })?;
        Self::from_yaml(&yaml)
    }

    /// Decode YAML configuration and validate it.
    pub fn from_yaml(yaml: &str) -> Result<ValidatedConfig, ConfigError> {
        let config: Self = serde_yaml::from_str(yaml)?;
        config.validate()
    }

    /// Validate all fields and return a type accepted by launch planning and execution.
    pub fn validate(self) -> Result<ValidatedConfig, ConfigError> {
        if self.version != CURRENT_CONFIG_VERSION {
            return Err(ConfigError::UnsupportedVersion(self.version));
        }
        validate_non_empty("vm.name", &self.vm.name)?;
        validate_absolute("guest.workspace", &self.guest.workspace)?;
        validate_absolute("guest.state_root", &self.guest.state_root)?;
        match &self.guest.goose {
            GooseBinary::Installed { path } => validate_absolute("guest.goose.path", path)?,
            GooseBinary::CopyHost {
                source,
                destination,
            } => {
                validate_absolute("guest.goose.source", source)?;
                validate_absolute("guest.goose.destination", destination)?;
            }
        }
        if self.outer.always_allow.is_empty() {
            return Err(ConfigError::InvalidValue {
                field: "outer.always_allow",
                message: "at least one explicitly allowed outer tool is required".into(),
            });
        }
        for tool in &self.outer.always_allow {
            validate_identifier("outer.always_allow", tool, IdentifierSyntax::ToolName)?;
        }
        match &self.inference {
            InferenceConfig::ApiKey {
                model,
                credential_from_env,
                ..
            } => {
                validate_non_empty("inference.model", model)?;
                validate_identifier(
                    "inference.credential_from_env",
                    credential_from_env,
                    IdentifierSyntax::EnvironmentVariable,
                )?;
            }
            InferenceConfig::HostCli {
                adapter_command, ..
            } => validate_non_empty("inference.adapter_command", adapter_command)?,
        }
        Ok(ValidatedConfig(self))
    }
}

fn validate_absolute(field: &'static str, path: &Path) -> Result<(), ConfigError> {
    if path.is_absolute() {
        Ok(())
    } else {
        Err(ConfigError::RelativePath {
            field,
            path: path.to_path_buf(),
        })
    }
}

fn validate_non_empty(field: &'static str, value: &str) -> Result<(), ConfigError> {
    if !value.trim().is_empty() && !value.contains('\0') {
        Ok(())
    } else {
        Err(ConfigError::InvalidValue {
            field,
            message: "must be non-empty and contain no NUL byte".into(),
        })
    }
}

#[derive(Clone, Copy)]
enum IdentifierSyntax {
    EnvironmentVariable,
    ToolName,
}

fn validate_identifier(
    field: &'static str,
    value: &str,
    syntax: IdentifierSyntax,
) -> Result<(), ConfigError> {
    let mut chars = value.chars();
    let valid_first = chars
        .next()
        .is_some_and(|ch| ch == '_' || ch.is_ascii_alphabetic());
    let valid_rest = chars.all(|ch| match syntax {
        IdentifierSyntax::EnvironmentVariable => ch == '_' || ch.is_ascii_alphanumeric(),
        IdentifierSyntax::ToolName => {
            ch == '_' || ch == '-' || ch == '.' || ch.is_ascii_alphanumeric()
        }
    });
    if valid_first && valid_rest {
        Ok(())
    } else {
        Err(ConfigError::InvalidValue {
            field,
            message: format!("invalid identifier {value:?}"),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: &str = r#"
version: 1
vm:
  name: buzz-agent
guest:
  workspace: /Users/admin/work/buzz
  state_root: /Users/admin/.local/state/buzz-agent
  goose:
    type: installed
    path: /usr/local/bin/goose
outer:
  always_allow: [tree, write, edit]
"#;

    #[test]
    fn accepts_api_key_mode_without_a_secret_value() {
        let yaml = format!(
            "{BASE}inference:\n  type: api_key\n  provider: open_ai\n  model: gpt-5.4\n  credential_from_env: OPENAI_API_KEY\n"
        );
        let config = SandboxConfig::from_yaml(&yaml).expect("valid API config");
        assert!(matches!(
            config.get().inference,
            InferenceConfig::ApiKey {
                provider: ApiProvider::OpenAi,
                ..
            }
        ));
        assert!(!yaml.contains("sk-"));
    }

    #[test]
    fn accepts_host_cli_mode() {
        let yaml = format!(
            "{BASE}inference:\n  type: host_cli\n  runtime: codex\n  adapter_command: codex-acp\n  host_gateway: 192.168.64.1\n"
        );
        let config = SandboxConfig::from_yaml(&yaml).expect("valid host CLI config");
        assert!(matches!(
            config.get().inference,
            InferenceConfig::HostCli {
                runtime: HostCliRuntime::Codex,
                ..
            }
        ));
    }

    #[test]
    fn rejects_relative_guest_paths() {
        let yaml = format!(
            "{}inference:\n  type: api_key\n  provider: anthropic\n  model: claude-sonnet-4-6\n  credential_from_env: ANTHROPIC_API_KEY\n",
            BASE.replace("/Users/admin/work/buzz", "work/buzz")
        );
        let error = SandboxConfig::from_yaml(&yaml).expect_err("relative path must fail");
        assert!(matches!(error, ConfigError::RelativePath { .. }));
    }

    #[test]
    fn rejects_malformed_environment_variable_names() {
        let yaml = format!(
            "{BASE}inference:\n  type: api_key\n  provider: open_ai\n  model: gpt-5.4\n  credential_from_env: 'OPENAI_API_KEY; echo nope'\n"
        );
        let error = SandboxConfig::from_yaml(&yaml).expect_err("invalid env name must fail");
        assert!(matches!(error, ConfigError::InvalidValue { .. }));
    }
}
