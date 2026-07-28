use std::fs::File;
use std::io::{self, Cursor, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::thread;
use std::time::Duration;

use zeroize::Zeroizing;

use crate::bridge::{BridgeError, HostBridge, HostBridgeSpec, TOOLSHIM_PORT};
use crate::config::{GooseBinary, HostCliRuntime, InferenceConfig, ValidatedConfig};
use crate::plan::{
    api_launch_action, permission_yaml, ApiLaunchSpec, COPY_GOOSE_SCRIPT, HOST_CLI_GUEST_SCRIPT,
};

const PROXY_WRAPPER: &[u8] = br#"#!/bin/sh
set -eu
exec "${BUZZ_TART_GUEST_PROXY:?}" guest-proxy
"#;

const GUEST_SECRET_ENV: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "OPENAI_API_KEY",
    "BUZZ_PRIVATE_KEY",
    "BUZZ_AUTH_TAG",
    "BUZZ_RELAY_URL",
    "CODEX_CONFIG",
];

/// Failure while preparing or running the Tart-hosted Goose process.
#[derive(Debug, thiserror::Error)]
pub enum RunError {
    /// The named host credential is absent.
    #[error("required credential environment variable {0} is not set")]
    MissingCredential(String),
    /// The credential cannot be safely represented by the one-line stdin prelude.
    #[error("credential environment variable {0} is empty or contains a newline")]
    InvalidCredential(String),
    /// A configured host input cannot be opened.
    #[error("failed to open {purpose} at {path}: {source}")]
    OpenHostFile {
        /// Description of the file being copied.
        purpose: &'static str,
        /// Configured source path.
        path: PathBuf,
        /// Underlying I/O error.
        source: io::Error,
    },
    /// The currently-running launcher cannot be located for JIT guest copying.
    #[error("failed to locate current buzz-tart executable: {0}")]
    CurrentExecutable(io::Error),
    /// A process or pipe operation failed.
    #[error("{operation}: {source}")]
    Io {
        /// Operation being attempted.
        operation: &'static str,
        /// Underlying I/O error.
        source: io::Error,
    },
    /// A preparation command exited unsuccessfully.
    #[error("{operation} exited with {status}")]
    ProcessFailed {
        /// Preparation operation.
        operation: &'static str,
        /// Child exit status.
        status: ExitStatus,
    },
    /// Guarded host adapter bridge failure.
    #[error(transparent)]
    Bridge(#[from] BridgeError),
    /// The host adapter completed while its guest ACP server was still running.
    #[error("guarded host adapter bridge ended before the Tart guest ACP server")]
    BridgeEndedEarly,
}

/// Run either configured inference path and return the guest `tart exec` status.
pub fn run(config: &ValidatedConfig) -> Result<ExitStatus, RunError> {
    match &config.get().inference {
        InferenceConfig::ApiKey { .. } => run_api_key(config),
        InferenceConfig::HostCli { .. } => run_host_cli(config),
    }
}

fn run_api_key(config: &ValidatedConfig) -> Result<ExitStatus, RunError> {
    let config = config.get();
    let InferenceConfig::ApiKey {
        provider,
        model,
        credential_from_env,
    } = &config.inference
    else {
        return Err(RunError::Io {
            operation: "select API-key inference",
            source: io::Error::new(io::ErrorKind::InvalidInput, "not an API-key configuration"),
        });
    };

    let secret = std::env::var(credential_from_env)
        .map(Zeroizing::new)
        .map_err(|_| RunError::MissingCredential(credential_from_env.clone()))?;
    if secret.is_empty() || secret.contains(['\r', '\n']) {
        return Err(RunError::InvalidCredential(credential_from_env.clone()));
    }

    let credential_env_names = [
        credential_from_env.as_str(),
        provider.guest_credential_name(),
    ];
    prepare_goose(config, &credential_env_names)?;

    let action = api_launch_action(ApiLaunchSpec {
        config,
        provider: *provider,
        model,
        credential_from_env,
    });
    let mut child = spawn_guest_action(&action.command, &credential_env_names)?;
    let mut child_stdin = take_child_stdin(&mut child, "open Tart API guest stdin")?;
    child_stdin
        .write_all(secret.as_bytes())
        .and_then(|()| child_stdin.write_all(b"\n"))
        .and_then(|()| child_stdin.flush())
        .map_err(|source| RunError::Io {
            operation: "send credential prelude to Tart guest",
            source,
        })?;
    drop(secret);
    forward_host_stdin(child_stdin);

    child.wait().map_err(|source| RunError::Io {
        operation: "wait for Tart API guest Goose",
        source,
    })
}

fn run_host_cli(config: &ValidatedConfig) -> Result<ExitStatus, RunError> {
    let config = config.get();
    let InferenceConfig::HostCli {
        runtime,
        adapter_command,
        host_gateway,
    } = &config.inference
    else {
        return Err(RunError::Io {
            operation: "select host CLI inference",
            source: io::Error::new(io::ErrorKind::InvalidInput, "not a host CLI configuration"),
        });
    };

    prepare_goose(config, GUEST_SECRET_ENV)?;
    let proxy = prepare_guest_proxy(config, *runtime)?;
    let bridge = HostBridge::start(HostBridgeSpec {
        runtime: *runtime,
        adapter_command: adapter_command.clone(),
        listen_ip: *host_gateway,
    })?;
    let endpoint = bridge.endpoint();
    let permission_yaml = permission_yaml(&config.outer.always_allow);
    let command = host_cli_guest_command(HostCliGuestSpec {
        config,
        runtime: *runtime,
        proxy: &proxy,
        bridge_host: endpoint.host,
        bridge_port: endpoint.port,
        permission_yaml: &permission_yaml,
    });
    let token = endpoint.token.clone();
    let mut child = spawn_guest_action(&command, GUEST_SECRET_ENV)?;
    let mut child_stdin = take_child_stdin(&mut child, "open Tart host-CLI guest stdin")?;
    child_stdin
        .write_all(token.expose().as_bytes())
        .and_then(|()| child_stdin.write_all(b"\n"))
        .and_then(|()| child_stdin.flush())
        .map_err(|source| RunError::Io {
            operation: "send host bridge credential to Tart guest",
            source,
        })?;
    drop(token);
    forward_host_stdin(child_stdin);

    wait_for_host_cli_session(&mut child, bridge)
}

fn wait_for_host_cli_session(
    child: &mut std::process::Child,
    bridge: HostBridge,
) -> Result<ExitStatus, RunError> {
    loop {
        if bridge.is_finished() {
            let bridge_result = bridge.join();
            let _ = child.kill();
            let _ = child.wait();
            bridge_result?;
            return Err(RunError::BridgeEndedEarly);
        }
        if let Some(status) = child.try_wait().map_err(|source| RunError::Io {
            operation: "poll Tart host-CLI guest Goose",
            source,
        })? {
            bridge.join()?;
            return Ok(status);
        }
        thread::sleep(Duration::from_millis(25));
    }
}

fn spawn_guest_action(
    command: &[String],
    removed_env: &[&str],
) -> Result<std::process::Child, RunError> {
    let (program, args) = command.split_first().ok_or_else(|| RunError::Io {
        operation: "build Tart guest command",
        source: io::Error::new(io::ErrorKind::InvalidInput, "empty command"),
    })?;
    let mut process = Command::new(program);
    process
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    for name in removed_env {
        process.env_remove(name);
    }
    process.spawn().map_err(|source| RunError::Io {
        operation: "spawn Tart guest Goose",
        source,
    })
}

fn take_child_stdin(
    child: &mut std::process::Child,
    operation: &'static str,
) -> Result<std::process::ChildStdin, RunError> {
    child.stdin.take().ok_or_else(|| RunError::Io {
        operation,
        source: io::Error::new(io::ErrorKind::BrokenPipe, "child stdin was not piped"),
    })
}

fn forward_host_stdin(mut child_stdin: std::process::ChildStdin) {
    thread::spawn(move || {
        let mut stdin = io::stdin().lock();
        let _ = io::copy(&mut stdin, &mut child_stdin);
    });
}

fn prepare_goose(
    config: &crate::config::SandboxConfig,
    removed_env: &[&str],
) -> Result<(), RunError> {
    let GooseBinary::CopyHost {
        source,
        destination,
    } = &config.guest.goose
    else {
        return Ok(());
    };
    copy_host_file_to_guest(GuestFileCopy {
        vm_name: &config.vm.name,
        source,
        destination,
        purpose: "host Goose binary",
        operation: "Tart Goose copy",
        removed_env,
    })
}

struct GuestProxyPaths {
    binary: PathBuf,
    wrapper_dir: PathBuf,
}

fn prepare_guest_proxy(
    config: &crate::config::SandboxConfig,
    runtime: HostCliRuntime,
) -> Result<GuestProxyPaths, RunError> {
    let source = std::env::current_exe().map_err(RunError::CurrentExecutable)?;
    let binary = config.guest.state_root.join("bin/buzz-tart");
    let wrapper_dir = config.guest.state_root.join("provider-bin");
    copy_host_file_to_guest(GuestFileCopy {
        vm_name: &config.vm.name,
        source: &source,
        destination: &binary,
        purpose: "buzz-tart guest proxy binary",
        operation: "Tart guest proxy copy",
        removed_env: GUEST_SECRET_ENV,
    })?;
    let wrapper = wrapper_dir.join(runtime.proxy_name());
    let mut bytes = Cursor::new(PROXY_WRAPPER);
    copy_reader_to_guest(GuestReaderCopy {
        vm_name: &config.vm.name,
        destination: &wrapper,
        reader: &mut bytes,
        operation: "Tart provider wrapper install",
        removed_env: GUEST_SECRET_ENV,
    })?;
    Ok(GuestProxyPaths {
        binary,
        wrapper_dir,
    })
}

struct GuestFileCopy<'a> {
    vm_name: &'a str,
    source: &'a Path,
    destination: &'a Path,
    purpose: &'static str,
    operation: &'static str,
    removed_env: &'a [&'a str],
}

fn copy_host_file_to_guest(spec: GuestFileCopy<'_>) -> Result<(), RunError> {
    let mut file = File::open(spec.source).map_err(|source| RunError::OpenHostFile {
        purpose: spec.purpose,
        path: spec.source.to_path_buf(),
        source,
    })?;
    copy_reader_to_guest(GuestReaderCopy {
        vm_name: spec.vm_name,
        destination: spec.destination,
        reader: &mut file,
        operation: spec.operation,
        removed_env: spec.removed_env,
    })
}

struct GuestReaderCopy<'a> {
    vm_name: &'a str,
    destination: &'a Path,
    reader: &'a mut dyn Read,
    operation: &'static str,
    removed_env: &'a [&'a str],
}

fn copy_reader_to_guest(spec: GuestReaderCopy<'_>) -> Result<(), RunError> {
    let mut command = Command::new("tart");
    command
        .args([
            "exec",
            "-i",
            spec.vm_name,
            "/bin/sh",
            "-c",
            COPY_GOOSE_SCRIPT,
            "buzz-tart-copy",
        ])
        .arg(spec.destination)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());
    for name in spec.removed_env {
        command.env_remove(name);
    }
    let mut child = command.spawn().map_err(|source| RunError::Io {
        operation: "spawn Tart guest file copy",
        source,
    })?;
    let mut child_stdin = take_child_stdin(&mut child, "open Tart copy stdin")?;
    io::copy(spec.reader, &mut child_stdin).map_err(|source| RunError::Io {
        operation: "stream host file into Tart guest",
        source,
    })?;
    drop(child_stdin);
    let status = child.wait().map_err(|source| RunError::Io {
        operation: "wait for Tart guest file copy",
        source,
    })?;
    if status.success() {
        Ok(())
    } else {
        Err(RunError::ProcessFailed {
            operation: spec.operation,
            status,
        })
    }
}

struct HostCliGuestSpec<'a> {
    config: &'a crate::config::SandboxConfig,
    runtime: HostCliRuntime,
    proxy: &'a GuestProxyPaths,
    bridge_host: std::net::IpAddr,
    bridge_port: u16,
    permission_yaml: &'a str,
}

fn host_cli_guest_command(spec: HostCliGuestSpec<'_>) -> Vec<String> {
    vec![
        "tart".into(),
        "exec".into(),
        "-i".into(),
        spec.config.vm.name.clone(),
        "/bin/sh".into(),
        "-c".into(),
        HOST_CLI_GUEST_SCRIPT.into(),
        "buzz-tart-host-cli".into(),
        spec.runtime.goose_provider_name().into(),
        spec.config.guest.workspace.display().to_string(),
        spec.config.guest.goose.guest_path().display().to_string(),
        spec.config.guest.state_root.display().to_string(),
        spec.proxy.binary.display().to_string(),
        spec.proxy.wrapper_dir.display().to_string(),
        spec.bridge_host.to_string(),
        spec.bridge_port.to_string(),
        TOOLSHIM_PORT.to_string(),
        spec.permission_yaml.into(),
    ]
}
