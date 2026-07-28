use std::collections::BTreeMap;

use serde::Serialize;

use crate::config::{ApiProvider, GooseBinary, HostCliRuntime, InferenceConfig, ValidatedConfig};

pub(crate) const COPY_GOOSE_SCRIPT: &str = r#"set -eu
destination=$1
umask 077
mkdir -p "$(dirname "$destination")"
cat > "$destination"
chmod 700 "$destination""#;

pub(crate) const API_GUEST_SCRIPT: &str = r#"set -eu
credential_name=$1
provider=$2
model=$3
workspace=$4
goose_bin=$5
state_root=$6
permission_yaml=$7

IFS= read -r BUZZ_INFERENCE_SECRET || exit 64
[ -n "$BUZZ_INFERENCE_SECRET" ] || exit 64
export "$credential_name=$BUZZ_INFERENCE_SECRET"
unset BUZZ_INFERENCE_SECRET

umask 077
mkdir -p "$state_root/config"
printf '%s\n' "$permission_yaml" > "$state_root/config/permission.yaml"

export GOOSE_PROVIDER="$provider"
export GOOSE_MODEL="$model"
export GOOSE_MODE=approve
export GOOSE_TOOLSHIM=false
export GOOSE_PATH_ROOT="$state_root"
cd "$workspace"
exec "$goose_bin" acp --with-builtin developer"#;

pub(crate) const HOST_CLI_GUEST_SCRIPT: &str = r#"set -eu
provider=$1
workspace=$2
goose_bin=$3
state_root=$4
proxy_bin=$5
proxy_dir=$6
host_gateway=$7
bridge_port=$8
toolshim_port=$9
permission_yaml=${10}

IFS= read -r BUZZ_TART_BRIDGE_TOKEN || exit 64
[ -n "$BUZZ_TART_BRIDGE_TOKEN" ] || exit 64
export BUZZ_TART_BRIDGE_TOKEN
export BUZZ_TART_BRIDGE_HOST="$host_gateway"
export BUZZ_TART_BRIDGE_PORT="$bridge_port"
export BUZZ_TART_GUEST_PROXY="$proxy_bin"

umask 077
mkdir -p "$state_root/config"
printf '%s\n' "$permission_yaml" > "$state_root/config/permission.yaml"

"$proxy_bin" toolshim-noop --port "$toolshim_port" </dev/null >/dev/null 2>&1 &
toolshim_pid=$!
cleanup() {
  kill "$toolshim_pid" 2>/dev/null || true
  wait "$toolshim_pid" 2>/dev/null || true
}
trap cleanup EXIT HUP INT TERM

export PATH="$proxy_dir:/usr/bin:/bin:/usr/sbin:/sbin"
export GOOSE_PROVIDER="$provider"
export GOOSE_MODEL=current
export GOOSE_MODE=approve
export GOOSE_TOOLSHIM=true
export GOOSE_TOOLSHIM_BACKEND=ollama
export GOOSE_TOOLSHIM_OLLAMA_MODEL=buzz-direct-json
export OLLAMA_HOST="http://127.0.0.1:$toolshim_port"
export GOOSE_PATH_ROOT="$state_root"
cd "$workspace"
"$goose_bin" acp --with-builtin developer"#;

/// Whether every stage in a generated plan is implemented by this spike.
#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanReadiness {
    /// `buzz-tart run` can execute this plan against a running Tart VM.
    Runnable,
    /// The path is implemented as research code but has not passed its live
    /// end-to-end acceptance test and must not be treated as supported.
    ResearchOnly,
}

/// Where the stdin for a planned command comes from.
#[derive(Clone, Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum StdinSource {
    /// No input is supplied.
    None,
    /// Bytes are copied from a host file.
    HostFile {
        /// File path on the host.
        path: String,
    },
    /// A secret is read from the named host environment variable, sent as one
    /// prelude line, and followed by the normal Buzz ACP byte stream.
    SecretPreludeThenAcp {
        /// Host environment variable read only at execution time.
        from_env: String,
        /// Fixed environment variable populated inside the guest.
        guest_name: String,
    },
    /// Normal Buzz ACP stdin/stdout after an authenticated bridge is connected.
    AcpViaGuardedBridge,
}

/// One host-side process action in launch order.
#[derive(Clone, Debug, Serialize)]
pub struct PlanAction {
    /// Short action identifier.
    pub id: String,
    /// Program and argument vector, with no shell interpolation on the host.
    pub command: Vec<String>,
    /// Planned stdin source.
    pub stdin: StdinSource,
    /// Human-readable reason for the action.
    pub purpose: String,
}

/// Redacted, serializable launch contract derived from outside configuration.
#[derive(Clone, Debug, Serialize)]
pub struct LaunchPlan {
    /// Whether the current spike can execute every action.
    pub readiness: PlanReadiness,
    /// Ordered host-side actions.
    pub actions: Vec<PlanAction>,
    /// Non-secret Goose environment created inside the guest.
    pub guest_environment: BTreeMap<String, String>,
    /// Security properties the launch path is designed to preserve.
    pub security_boundaries: Vec<String>,
    /// Missing implementation required before the plan is runnable.
    pub open_work: Vec<String>,
}

impl LaunchPlan {
    /// Derive a redacted launch plan without reading credential values.
    pub fn build(config: &ValidatedConfig) -> Self {
        let config = config.get();
        let mut actions = copy_action(config);
        let mut guest_environment = common_guest_environment(config);

        match &config.inference {
            InferenceConfig::ApiKey {
                provider,
                model,
                credential_from_env,
            } => {
                guest_environment.insert("GOOSE_PROVIDER".into(), provider.goose_name().into());
                guest_environment.insert("GOOSE_MODEL".into(), model.clone());
                guest_environment.insert("GOOSE_TOOLSHIM".into(), "false".into());
                actions.push(api_launch_action(ApiLaunchSpec {
                    config,
                    provider: *provider,
                    model,
                    credential_from_env,
                }));
                Self {
                    readiness: PlanReadiness::ResearchOnly,
                    actions,
                    guest_environment,
                    security_boundaries: vec![
                        format!(
                            "the YAML names {credential_from_env}; it never contains the credential value"
                        ),
                        format!(
                            "the credential crosses stdin once and becomes {} only inside the guest",
                            provider.guest_credential_name()
                        ),
                        "Goose owns the workspace and all write-capable tools inside Tart".into(),
                        "no host project directory is mounted into the guest".into(),
                    ],
                    open_work: vec![
                        "make Buzz own a per-agent VM lease and stop it when the ACP wrapper ends; a terminated tart exec can otherwise leave Goose running in the guest"
                            .into(),
                        "add startup reaping for managed VMs left running after a Desktop crash"
                            .into(),
                    ],
                }
            }
            InferenceConfig::HostCli {
                runtime,
                adapter_command,
                host_gateway,
            } => {
                guest_environment.insert(
                    "GOOSE_PROVIDER".into(),
                    runtime.goose_provider_name().into(),
                );
                guest_environment.insert("GOOSE_MODEL".into(), "current".into());
                guest_environment.insert("GOOSE_TOOLSHIM".into(), "true".into());
                actions.extend(host_cli_actions(
                    config,
                    *runtime,
                    adapter_command,
                    *host_gateway,
                ));
                let clamp = match runtime {
                    HostCliRuntime::Codex => "Codex read-only sandbox mode",
                    HostCliRuntime::Claude => "Claude plan mode",
                };
                Self {
                    readiness: PlanReadiness::Runnable,
                    actions,
                    guest_environment,
                    security_boundaries: vec![
                        "Codex/Claude authentication and provider credentials remain on macOS".into(),
                        format!("the host adapter is clamped to {clamp}"),
                        "the adapter cwd is rewritten to a fresh empty host scratch directory".into(),
                        "adapter permission requests and ACP filesystem/terminal callbacks are rejected locally"
                            .into(),
                        "Goose owns the real workspace and enacts accepted textual tool calls inside Tart"
                            .into(),
                    ],
                    open_work: vec![
                        "complete real Codex and Claude turns; the guarded host-CLI path has not passed live end-to-end validation"
                            .into(),
                        "add an OS-level host read allowlist before claiming that absolute host paths are confidential from the planner process"
                            .into(),
                        "make Buzz own a per-agent VM lease and stop it when the ACP wrapper ends"
                            .into(),
                    ],
                }
            }
        }
    }

    /// Render a compact human-readable plan. Use serialization for machine use.
    pub fn render_text(&self) -> String {
        let mut output = format!("readiness: {:?}\n", self.readiness);
        for (index, action) in self.actions.iter().enumerate() {
            output.push_str(&format!(
                "{}. {}\n   purpose: {}\n   command: {}\n   stdin: {:?}\n",
                index + 1,
                action.id,
                action.purpose,
                render_argv(&action.command),
                action.stdin
            ));
        }
        output.push_str("guest environment:\n");
        for (name, value) in &self.guest_environment {
            output.push_str(&format!("  {name}={value}\n"));
        }
        output.push_str("security boundaries:\n");
        for item in &self.security_boundaries {
            output.push_str(&format!("  - {item}\n"));
        }
        if !self.open_work.is_empty() {
            output.push_str("open work:\n");
            for item in &self.open_work {
                output.push_str(&format!("  - {item}\n"));
            }
        }
        output
    }
}

pub(crate) struct ApiLaunchSpec<'a> {
    pub(crate) config: &'a crate::config::SandboxConfig,
    pub(crate) provider: ApiProvider,
    pub(crate) model: &'a str,
    pub(crate) credential_from_env: &'a str,
}

pub(crate) fn api_launch_action(spec: ApiLaunchSpec<'_>) -> PlanAction {
    let ApiLaunchSpec {
        config,
        provider,
        model,
        credential_from_env,
    } = spec;
    let permission_yaml = permission_yaml(&config.outer.always_allow);
    PlanAction {
        id: "launch-goose-acp".into(),
        command: vec![
            "tart".into(),
            "exec".into(),
            "-i".into(),
            config.vm.name.clone(),
            "/bin/sh".into(),
            "-c".into(),
            API_GUEST_SCRIPT.into(),
            "buzz-tart-api".into(),
            provider.guest_credential_name().into(),
            provider.goose_name().into(),
            model.into(),
            config.guest.workspace.display().to_string(),
            config.guest.goose.guest_path().display().to_string(),
            config.guest.state_root.display().to_string(),
            permission_yaml,
        ],
        stdin: StdinSource::SecretPreludeThenAcp {
            from_env: credential_from_env.into(),
            guest_name: provider.guest_credential_name().into(),
        },
        purpose: "inject one API credential through stdin, then exec guest Goose as the ACP server"
            .into(),
    }
}

fn copy_action(config: &crate::config::SandboxConfig) -> Vec<PlanAction> {
    let GooseBinary::CopyHost {
        source,
        destination,
    } = &config.guest.goose
    else {
        return Vec::new();
    };
    vec![PlanAction {
        id: "jit-copy-goose".into(),
        command: vec![
            "tart".into(),
            "exec".into(),
            "-i".into(),
            config.vm.name.clone(),
            "/bin/sh".into(),
            "-c".into(),
            COPY_GOOSE_SCRIPT.into(),
            "buzz-tart-copy".into(),
            destination.display().to_string(),
        ],
        stdin: StdinSource::HostFile {
            path: source.display().to_string(),
        },
        purpose: "copy the host-built macOS Goose binary into the guest without a bind mount"
            .into(),
    }]
}

fn common_guest_environment(config: &crate::config::SandboxConfig) -> BTreeMap<String, String> {
    BTreeMap::from([
        ("GOOSE_MODE".into(), "approve".into()),
        (
            "GOOSE_PATH_ROOT".into(),
            config.guest.state_root.display().to_string(),
        ),
    ])
}

fn host_cli_actions(
    config: &crate::config::SandboxConfig,
    runtime: HostCliRuntime,
    adapter_command: &str,
    host_gateway: std::net::IpAddr,
) -> Vec<PlanAction> {
    vec![
        PlanAction {
            id: "start-guarded-host-acp-bridge".into(),
            command: vec![
                "buzz-tart".into(),
                "bridge".into(),
                "--adapter".into(),
                adapter_command.into(),
                "--runtime".into(),
                format!("{runtime:?}").to_ascii_lowercase(),
                "--listen".into(),
                "0.0.0.0:0".into(),
            ],
            stdin: StdinSource::None,
            purpose: "run the real authenticated adapter in a guarded empty host scratch".into(),
        },
        PlanAction {
            id: "launch-goose-acp-through-host-proxy".into(),
            command: vec![
                "tart".into(),
                "exec".into(),
                "-i".into(),
                config.vm.name.clone(),
                "buzz-tart".into(),
                "guest".into(),
                "--workspace".into(),
                config.guest.workspace.display().to_string(),
                "--goose".into(),
                config.guest.goose.guest_path().display().to_string(),
                "--proxy-name".into(),
                runtime.proxy_name().into(),
                "--host".into(),
                host_gateway.to_string(),
                "--port".into(),
                "<ephemeral-port>".into(),
                "--token-stdin".into(),
            ],
            stdin: StdinSource::AcpViaGuardedBridge,
            purpose:
                "run Goose in Tart while its inner ACP provider reaches the guarded host adapter"
                    .into(),
        },
    ]
}

pub(crate) fn permission_yaml(always_allow: &[String]) -> String {
    let mut yaml = String::from("user:\n  always_allow:\n");
    for tool in always_allow {
        yaml.push_str(&format!("    - {tool}\n"));
    }
    yaml.push_str("  ask_before: []\n  never_allow: []\n");
    yaml
}

fn render_argv(argv: &[String]) -> String {
    argv.iter()
        .map(|arg| {
            if arg
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || "_./:-".contains(ch))
            {
                arg.clone()
            } else {
                format!("{:?}", arg)
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SandboxConfig;

    #[test]
    fn api_plan_is_runnable_and_redacted() {
        let config = SandboxConfig::from_yaml(
            r#"
version: 1
vm: { name: buzz-agent }
guest:
  workspace: /Users/admin/work/buzz
  state_root: /Users/admin/.state/buzz
  goose: { type: installed, path: /usr/local/bin/goose }
outer: { always_allow: [tree, write, edit] }
inference:
  type: api_key
  provider: open_ai
  model: gpt-5.4
  credential_from_env: MY_OPENAI_KEY
"#,
        )
        .expect("valid config");
        let plan = LaunchPlan::build(&config);
        assert!(matches!(plan.readiness, PlanReadiness::ResearchOnly));
        let json = serde_json::to_string(&plan).expect("serialize plan");
        assert!(json.contains("MY_OPENAI_KEY"));
        assert!(json.contains("OPENAI_API_KEY"));
        assert!(!json.contains("sk-test-secret"));
        assert_eq!(
            plan.actions[0].command[0..4],
            ["tart", "exec", "-i", "buzz-agent"]
        );
    }

    #[test]
    fn host_cli_plan_keeps_api_credentials_out_of_guest_environment() {
        let config = SandboxConfig::from_yaml(
            r#"
version: 1
vm: { name: buzz-agent }
guest:
  workspace: /Users/admin/work/buzz
  state_root: /Users/admin/.state/buzz
  goose:
    type: copy_host
    source: /opt/homebrew/bin/goose
    destination: /Users/admin/.cache/buzz/goose
outer: { always_allow: [tree, write, edit] }
inference:
  type: host_cli
  runtime: claude
  adapter_command: claude-agent-acp
  host_gateway: 192.168.64.1
"#,
        )
        .expect("valid config");
        let plan = LaunchPlan::build(&config);
        assert!(matches!(plan.readiness, PlanReadiness::Runnable));
        assert!(!plan.guest_environment.contains_key("ANTHROPIC_API_KEY"));
        assert!(!plan.guest_environment.contains_key("OPENAI_API_KEY"));
        assert_eq!(plan.guest_environment["GOOSE_PROVIDER"], "claude-acp");
        assert!(plan
            .open_work
            .iter()
            .any(|item| item.contains("host read allowlist")));
    }
}
