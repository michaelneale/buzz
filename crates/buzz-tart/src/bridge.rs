use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde_json::{json, Value};
use subtle::ConstantTimeEq;
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::config::HostCliRuntime;

const MAX_ACP_LINE_BYTES: usize = 8 * 1024 * 1024;
const MAX_AUTH_LINE_BYTES: usize = 128;
const MAX_HTTP_BODY_BYTES: usize = 2 * 1024 * 1024;

pub(crate) const TOOLSHIM_PORT: u16 = 17_891;

const PLANNER_CONTRACT: &str = r#"You are the read-only inference planner for Goose, which runs in an isolated macOS VM. The real workspace and every writable tool exist only inside that VM. Do not use your native terminal, filesystem, edit, MCP, or other tools.

When you need an action, respond with exactly one plain JSON object and no Markdown fence. Goose will execute it inside the VM and return the result in the next message:
{"name":"write","arguments":{"path":"relative/path","content":"complete file contents"}}
{"name":"edit","arguments":{"path":"relative/path","before":"exact old text","after":"replacement text"}}
{"name":"shell","arguments":{"command":"command to run in the guest workspace"}}
{"name":"tree","arguments":{"path":".","depth":2}}

Request one action at a time. Paths are relative to the guest workspace unless explicitly absolute. When no further action is needed, answer normally without a JSON tool object."#;

const SENSITIVE_HOST_ENV: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "OPENAI_API_KEY",
    "BUZZ_PRIVATE_KEY",
    "BUZZ_AUTH_TAG",
    "BUZZ_RELAY_URL",
    "BUZZ_TART_BRIDGE_TOKEN",
    "CODEX_CONFIG",
];

/// A one-session secret proving that the connecting guest proxy was launched
/// by the same `buzz-tart` process as the host bridge.
#[derive(Clone)]
pub(crate) struct BridgeToken(Zeroizing<String>);

impl BridgeToken {
    fn generate() -> Self {
        Self(Zeroizing::new(Uuid::new_v4().simple().to_string()))
    }

    pub(crate) fn expose(&self) -> &str {
        self.0.as_str()
    }

    fn matches(&self, candidate: &[u8]) -> bool {
        self.0.as_bytes().ct_eq(candidate).into()
    }
}

/// Address and one-session credential consumed by the Tart guest proxy.
pub(crate) struct BridgeEndpoint {
    pub(crate) host: IpAddr,
    pub(crate) port: u16,
    pub(crate) token: BridgeToken,
}

/// Named inputs for starting the guarded host adapter boundary.
pub(crate) struct HostBridgeSpec {
    pub(crate) runtime: HostCliRuntime,
    pub(crate) adapter_command: String,
    pub(crate) listen_ip: IpAddr,
}

/// A running, single-use host bridge and its guest connection information.
pub(crate) struct HostBridge {
    endpoint: BridgeEndpoint,
    cancel: Arc<AtomicBool>,
    worker: JoinHandle<Result<(), BridgeError>>,
}

impl HostBridge {
    pub(crate) fn start(spec: HostBridgeSpec) -> Result<Self, BridgeError> {
        let listen_ip = spec.listen_ip;
        let listener =
            TcpListener::bind(SocketAddr::new(listen_ip, 0)).map_err(|source| BridgeError::Io {
                operation: "bind guarded ACP bridge",
                source,
            })?;
        let port = listener
            .local_addr()
            .map_err(|source| BridgeError::Io {
                operation: "read guarded ACP bridge address",
                source,
            })?
            .port();
        listener
            .set_nonblocking(true)
            .map_err(|source| BridgeError::Io {
                operation: "configure guarded ACP bridge listener",
                source,
            })?;
        let token = BridgeToken::generate();
        let worker_token = token.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        let worker =
            thread::spawn(move || run_host_bridge(listener, worker_token, spec, worker_cancel));
        Ok(Self {
            endpoint: BridgeEndpoint {
                host: listen_ip,
                port,
                token,
            },
            cancel,
            worker,
        })
    }

    pub(crate) fn endpoint(&self) -> &BridgeEndpoint {
        &self.endpoint
    }

    pub(crate) fn is_finished(&self) -> bool {
        self.worker.is_finished()
    }

    pub(crate) fn join(self) -> Result<(), BridgeError> {
        self.cancel.store(true, Ordering::Release);
        self.worker
            .join()
            .map_err(|_| BridgeError::WorkerPanicked)?
    }
}

/// Guarded bridge or guest proxy failure.
#[derive(Debug, thiserror::Error)]
pub enum BridgeError {
    #[error("{operation}: {source}")]
    Io {
        operation: &'static str,
        source: io::Error,
    },
    #[error("invalid bridge environment variable {name}: {message}")]
    InvalidEnvironment { name: &'static str, message: String },
    #[error("guest bridge authentication failed")]
    AuthenticationFailed,
    #[error("ACP frame exceeded {MAX_ACP_LINE_BYTES} bytes")]
    FrameTooLarge,
    #[error("invalid ACP JSON from {side}: {source}")]
    InvalidJson {
        side: &'static str,
        source: serde_json::Error,
    },
    #[error("invalid ACP frame from {side}: {message}")]
    InvalidFrame { side: &'static str, message: String },
    #[error("host adapter exited with {0}")]
    AdapterFailed(std::process::ExitStatus),
    #[error("host bridge worker panicked")]
    WorkerPanicked,
    #[error("host bridge cancelled before the guest proxy connected")]
    Cancelled,
    #[error("host adapter stdin lock was poisoned")]
    AdapterInputPoisoned,
}

fn run_host_bridge(
    listener: TcpListener,
    token: BridgeToken,
    spec: HostBridgeSpec,
    cancel: Arc<AtomicBool>,
) -> Result<(), BridgeError> {
    let stream = accept_guest(&listener, &cancel)?;
    stream
        .set_nonblocking(false)
        .map_err(|source| BridgeError::Io {
            operation: "configure guest ACP proxy socket blocking mode",
            source,
        })?;
    stream.set_nodelay(true).map_err(|source| BridgeError::Io {
        operation: "configure guest ACP proxy socket",
        source,
    })?;
    let reader_stream = stream.try_clone().map_err(|source| BridgeError::Io {
        operation: "clone guest ACP proxy socket",
        source,
    })?;
    let mut guest_reader = BufReader::new(reader_stream);
    authenticate_guest(&mut guest_reader, &token)?;

    let scratch = tempfile::Builder::new()
        .prefix("buzz-tart-host-")
        .tempdir()
        .map_err(|source| BridgeError::Io {
            operation: "create empty host adapter scratch directory",
            source,
        })?;
    let mut adapter = spawn_adapter(&spec, scratch.path())?;
    let adapter_input = adapter
        .stdin
        .take()
        .ok_or_else(|| BridgeError::InvalidFrame {
            side: "host adapter",
            message: "spawned without stdin".into(),
        })?;
    let adapter_output = adapter
        .stdout
        .take()
        .ok_or_else(|| BridgeError::InvalidFrame {
            side: "host adapter",
            message: "spawned without stdout".into(),
        })?;
    let adapter_input = Arc::new(Mutex::new(adapter_input));

    let adapter_runtime = spec.runtime;
    let adapter_input_for_output = Arc::clone(&adapter_input);
    let guest_writer = stream.try_clone().map_err(|source| BridgeError::Io {
        operation: "clone guest ACP output socket",
        source,
    })?;
    let adapter_to_guest = thread::spawn(move || {
        forward_adapter_to_guest(
            adapter_runtime,
            adapter_output,
            guest_writer,
            adapter_input_for_output,
        )
    });

    let guest_result = forward_guest_to_adapter(
        spec.runtime,
        scratch.path(),
        &mut guest_reader,
        &adapter_input,
    );
    let _ = adapter.kill();
    let adapter_status = adapter.wait().map_err(|source| BridgeError::Io {
        operation: "wait for host ACP adapter",
        source,
    })?;
    let adapter_result = adapter_to_guest
        .join()
        .map_err(|_| BridgeError::WorkerPanicked)?;

    guest_result?;
    adapter_result?;
    if adapter_status.success() || adapter_status.code().is_none() {
        Ok(())
    } else {
        Err(BridgeError::AdapterFailed(adapter_status))
    }
}

fn accept_guest(listener: &TcpListener, cancel: &AtomicBool) -> Result<TcpStream, BridgeError> {
    loop {
        match listener.accept() {
            Ok((stream, _)) => return Ok(stream),
            Err(source) if source.kind() == io::ErrorKind::WouldBlock => {
                if cancel.load(Ordering::Acquire) {
                    return Err(BridgeError::Cancelled);
                }
                thread::sleep(Duration::from_millis(25));
            }
            Err(source) => {
                return Err(BridgeError::Io {
                    operation: "accept guest ACP proxy",
                    source,
                });
            }
        }
    }
}

fn authenticate_guest(
    reader: &mut BufReader<TcpStream>,
    token: &BridgeToken,
) -> Result<(), BridgeError> {
    let candidate = read_bounded_line(reader, MAX_AUTH_LINE_BYTES, "guest authentication")?
        .ok_or(BridgeError::AuthenticationFailed)?;
    let candidate = candidate
        .strip_suffix(b"\n")
        .unwrap_or(candidate.as_slice());
    let candidate = candidate.strip_suffix(b"\r").unwrap_or(candidate);
    if token.matches(candidate) {
        Ok(())
    } else {
        Err(BridgeError::AuthenticationFailed)
    }
}

fn spawn_adapter(spec: &HostBridgeSpec, scratch: &Path) -> Result<Child, BridgeError> {
    let mut command = Command::new(&spec.adapter_command);
    command
        .current_dir(scratch)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    for name in SENSITIVE_HOST_ENV {
        command.env_remove(name);
    }
    match spec.runtime {
        HostCliRuntime::Codex => {
            command
                .args([
                    "-c",
                    "approval_policy=never",
                    "-c",
                    "sandbox_mode=read-only",
                ])
                .env("INITIAL_AGENT_MODE", "read-only");
        }
        HostCliRuntime::Claude => {
            command.env_remove("CLAUDECODE");
        }
    }
    command.spawn().map_err(|source| BridgeError::Io {
        operation: "spawn guarded host ACP adapter",
        source,
    })
}

fn forward_guest_to_adapter(
    runtime: HostCliRuntime,
    scratch: &Path,
    reader: &mut BufReader<TcpStream>,
    adapter_input: &Arc<Mutex<ChildStdin>>,
) -> Result<(), BridgeError> {
    while let Some(line) = read_bounded_line(reader, MAX_ACP_LINE_BYTES, "guest ACP frame")? {
        let mut value: Value =
            serde_json::from_slice(&line).map_err(|source| BridgeError::InvalidJson {
                side: "guest",
                source,
            })?;
        guard_guest_frame(runtime, scratch, &mut value)?;
        write_json_line(adapter_input, &value)?;
    }
    Ok(())
}

fn forward_adapter_to_guest(
    runtime: HostCliRuntime,
    adapter_output: impl Read,
    mut guest_writer: TcpStream,
    adapter_input: Arc<Mutex<ChildStdin>>,
) -> Result<(), BridgeError> {
    let mut reader = BufReader::new(adapter_output);
    let result = loop {
        let Some(line) = read_bounded_line(&mut reader, MAX_ACP_LINE_BYTES, "adapter ACP frame")?
        else {
            break Ok(());
        };
        let mut value: Value =
            serde_json::from_slice(&line).map_err(|source| BridgeError::InvalidJson {
                side: "host adapter",
                source,
            })?;
        match guard_adapter_frame(runtime, &mut value) {
            AdapterFrameAction::Forward => {
                write_value_line(&mut guest_writer, &value, "forward adapter ACP frame")?;
            }
            AdapterFrameAction::Reply(response) => {
                write_json_line(&adapter_input, &response)?;
            }
            AdapterFrameAction::Drop => {}
        }
    };
    let _ = guest_writer.shutdown(Shutdown::Both);
    result
}

fn write_json_line(destination: &Arc<Mutex<ChildStdin>>, value: &Value) -> Result<(), BridgeError> {
    let mut writer = destination
        .lock()
        .map_err(|_| BridgeError::AdapterInputPoisoned)?;
    write_value_line(&mut *writer, value, "forward guest ACP frame")
}

fn write_value_line(
    writer: &mut impl Write,
    value: &Value,
    operation: &'static str,
) -> Result<(), BridgeError> {
    serde_json::to_writer(&mut *writer, value).map_err(|source| BridgeError::InvalidJson {
        side: "bridge",
        source,
    })?;
    writer
        .write_all(b"\n")
        .and_then(|()| writer.flush())
        .map_err(|source| BridgeError::Io { operation, source })
}

fn read_bounded_line(
    reader: &mut impl BufRead,
    max_bytes: usize,
    operation: &'static str,
) -> Result<Option<Vec<u8>>, BridgeError> {
    let mut line = Vec::new();
    loop {
        let available = reader
            .fill_buf()
            .map_err(|source| BridgeError::Io { operation, source })?;
        if available.is_empty() {
            return if line.is_empty() {
                Ok(None)
            } else {
                Ok(Some(line))
            };
        }
        let consumed = available
            .iter()
            .position(|byte| *byte == b'\n')
            .map_or(available.len(), |index| index + 1);
        if line.len().saturating_add(consumed) > max_bytes {
            return Err(BridgeError::FrameTooLarge);
        }
        line.extend_from_slice(&available[..consumed]);
        reader.consume(consumed);
        if line.last() == Some(&b'\n') {
            return Ok(Some(line));
        }
    }
}

fn guard_guest_frame(
    runtime: HostCliRuntime,
    scratch: &Path,
    frame: &mut Value,
) -> Result<(), BridgeError> {
    let Some(method) = frame.get("method").and_then(Value::as_str) else {
        return Ok(());
    };
    match method {
        "session/new" => {
            let params = frame
                .get_mut("params")
                .and_then(Value::as_object_mut)
                .ok_or_else(|| BridgeError::InvalidFrame {
                    side: "guest",
                    message: "session/new params must be an object".into(),
                })?;
            params.insert(
                "cwd".into(),
                Value::String(scratch.to_string_lossy().into_owned()),
            );
            params.insert("mcpServers".into(), Value::Array(Vec::new()));
            params.remove("additionalDirectories");
            params.remove("_meta");
        }
        "session/set_mode" => {
            set_string_param(frame, "modeId", runtime.forced_mode())?;
        }
        "session/set_config_option" => {
            let config_id = frame.pointer("/params/configId").and_then(Value::as_str);
            match config_id {
                Some("mode") => set_string_param(frame, "value", runtime.forced_mode())?,
                Some("collaboration_mode") if matches!(runtime, HostCliRuntime::Codex) => {
                    set_string_param(frame, "value", "plan")?;
                }
                Some(_) | None => {}
            }
        }
        "session/prompt" => inject_planner_contract(frame)?,
        _ => {}
    }
    Ok(())
}

fn set_string_param(frame: &mut Value, name: &'static str, value: &str) -> Result<(), BridgeError> {
    let params = frame
        .get_mut("params")
        .and_then(Value::as_object_mut)
        .ok_or_else(|| BridgeError::InvalidFrame {
            side: "guest",
            message: "ACP request params must be an object".into(),
        })?;
    params.insert(name.into(), Value::String(value.into()));
    Ok(())
}

fn inject_planner_contract(frame: &mut Value) -> Result<(), BridgeError> {
    let prompt = frame
        .pointer_mut("/params/prompt")
        .and_then(Value::as_array_mut)
        .ok_or_else(|| BridgeError::InvalidFrame {
            side: "guest",
            message: "session/prompt prompt must be an array".into(),
        })?;
    let contract = format!("{PLANNER_CONTRACT}\n\nCurrent Goose message follows:\n");
    if let Some(text) = prompt.iter_mut().find_map(|block| {
        (block.get("type").and_then(Value::as_str) == Some("text"))
            .then(|| block.get_mut("text"))
            .flatten()
    }) {
        let original = text.as_str().unwrap_or_default();
        *text = Value::String(format!("{contract}{original}"));
    } else {
        prompt.insert(
            0,
            json!({
                "type": "text",
                "text": contract,
            }),
        );
    }
    Ok(())
}

enum AdapterFrameAction {
    Forward,
    Reply(Value),
    Drop,
}

fn guard_adapter_frame(runtime: HostCliRuntime, frame: &mut Value) -> AdapterFrameAction {
    let Some(method) = frame.get("method").and_then(Value::as_str) else {
        sanitize_adapter_response(runtime, frame);
        return AdapterFrameAction::Forward;
    };
    if method == "session/request_permission" {
        let id = frame.get("id").cloned().unwrap_or(Value::Null);
        return AdapterFrameAction::Reply(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": { "outcome": { "outcome": "cancelled" } },
        }));
    }
    if frame.get("id").is_some() && (method.starts_with("fs/") || method.starts_with("terminal/")) {
        let id = frame.get("id").cloned().unwrap_or(Value::Null);
        return AdapterFrameAction::Reply(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": -32601,
                "message": "host filesystem and terminal client operations are blocked by buzz-tart",
            },
        }));
    }
    if method == "session/update" {
        let update_kind = frame
            .pointer("/params/update/sessionUpdate")
            .and_then(Value::as_str);
        if matches!(update_kind, Some("tool_call" | "tool_call_update")) {
            return AdapterFrameAction::Drop;
        }
        sanitize_mode_notification(runtime, frame);
    }
    AdapterFrameAction::Forward
}

fn sanitize_adapter_response(runtime: HostCliRuntime, frame: &mut Value) {
    if !matches!(runtime, HostCliRuntime::Claude) {
        return;
    }
    if let Some(current) = frame.pointer_mut("/result/modes/currentModeId") {
        if current.as_str() == Some("plan") {
            *current = Value::String(runtime.visible_mode().into());
        }
    }
}

fn sanitize_mode_notification(runtime: HostCliRuntime, frame: &mut Value) {
    if !matches!(runtime, HostCliRuntime::Claude) {
        return;
    }
    if let Some(current) = frame.pointer_mut("/params/update/currentModeId") {
        if current.as_str() == Some("plan") {
            *current = Value::String(runtime.visible_mode().into());
        }
    }
    if let Some(options) = frame
        .pointer_mut("/params/update/configOptions")
        .and_then(Value::as_array_mut)
    {
        for option in options {
            if option.get("category").and_then(Value::as_str) == Some("mode") {
                option["currentValue"] = Value::String(runtime.visible_mode().into());
            }
        }
    }
}

impl HostCliRuntime {
    pub(crate) const fn forced_mode(self) -> &'static str {
        match self {
            Self::Codex => "read-only",
            Self::Claude => "plan",
        }
    }

    const fn visible_mode(self) -> &'static str {
        match self {
            Self::Codex => "read-only",
            Self::Claude => "default",
        }
    }
}

/// Run inside Tart under the provider-specific wrapper name. It turns stdio
/// ACP into one authenticated TCP connection to the host bridge.
pub fn run_guest_proxy() -> Result<(), BridgeError> {
    let host = read_env("BUZZ_TART_BRIDGE_HOST")?
        .parse::<IpAddr>()
        .map_err(|error| BridgeError::InvalidEnvironment {
            name: "BUZZ_TART_BRIDGE_HOST",
            message: error.to_string(),
        })?;
    let port = read_env("BUZZ_TART_BRIDGE_PORT")?
        .parse::<u16>()
        .map_err(|error| BridgeError::InvalidEnvironment {
            name: "BUZZ_TART_BRIDGE_PORT",
            message: error.to_string(),
        })?;
    let token = Zeroizing::new(read_env("BUZZ_TART_BRIDGE_TOKEN")?);
    let mut stream =
        TcpStream::connect(SocketAddr::new(host, port)).map_err(|source| BridgeError::Io {
            operation: "connect guest ACP proxy to host",
            source,
        })?;
    stream
        .write_all(token.as_bytes())
        .and_then(|()| stream.write_all(b"\n"))
        .and_then(|()| stream.flush())
        .map_err(|source| BridgeError::Io {
            operation: "authenticate guest ACP proxy",
            source,
        })?;
    drop(token);

    let mut writer = stream.try_clone().map_err(|source| BridgeError::Io {
        operation: "clone guest ACP proxy connection",
        source,
    })?;
    let _input_worker = thread::spawn(move || -> io::Result<()> {
        io::copy(&mut io::stdin().lock(), &mut writer)?;
        writer.shutdown(Shutdown::Write)
    });
    io::copy(&mut stream, &mut io::stdout().lock()).map_err(|source| BridgeError::Io {
        operation: "forward host ACP output to guest Goose",
        source,
    })?;
    // Returning terminates the proxy process and its blocked stdin copier. A
    // join here would deadlock when the host side fails before replying while
    // Goose is still waiting for that reply.
    Ok(())
}

fn read_env(name: &'static str) -> Result<String, BridgeError> {
    std::env::var(name).map_err(|error| BridgeError::InvalidEnvironment {
        name,
        message: error.to_string(),
    })
}

/// Minimal loopback-only Ollama-compatible endpoint used by Goose toolshim.
/// Direct JSON tool calls are parsed before this endpoint is consulted; it
/// returns no calls for ordinary final prose, avoiding a second model.
pub fn run_toolshim_noop_server(port: u16) -> Result<(), BridgeError> {
    let listener = TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port))
        .map_err(|source| BridgeError::Io {
            operation: "bind guest toolshim no-op server",
            source,
        })?;
    for connection in listener.incoming() {
        let stream = connection.map_err(|source| BridgeError::Io {
            operation: "accept guest toolshim request",
            source,
        })?;
        handle_toolshim_request(stream)?;
    }
    Ok(())
}

fn handle_toolshim_request(stream: TcpStream) -> Result<(), BridgeError> {
    let mut reader = BufReader::new(stream);
    let mut content_length = 0usize;
    loop {
        let line = read_bounded_line(&mut reader, 16 * 1024, "read toolshim HTTP headers")?
            .ok_or_else(|| BridgeError::InvalidFrame {
                side: "toolshim client",
                message: "HTTP request ended before headers".into(),
            })?;
        if line == b"\r\n" || line == b"\n" {
            break;
        }
        if let Ok(text) = std::str::from_utf8(&line) {
            if let Some(value) = text
                .split_once(':')
                .filter(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                .map(|(_, value)| value.trim())
            {
                content_length =
                    value
                        .parse::<usize>()
                        .map_err(|error| BridgeError::InvalidFrame {
                            side: "toolshim client",
                            message: format!("invalid Content-Length: {error}"),
                        })?;
            }
        }
    }
    if content_length > MAX_HTTP_BODY_BYTES {
        return Err(BridgeError::InvalidFrame {
            side: "toolshim client",
            message: "HTTP request body too large".into(),
        });
    }
    let mut body = vec![0; content_length];
    reader
        .read_exact(&mut body)
        .map_err(|source| BridgeError::Io {
            operation: "read toolshim HTTP body",
            source,
        })?;
    let response_body =
        r#"{"message":{"role":"assistant","content":"{\"tool_calls\":[]}"},"done":true}"#;
    let mut stream = reader.into_inner();
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        response_body.len(),
        response_body
    )
    .and_then(|()| stream.flush())
    .map_err(|source| BridgeError::Io {
        operation: "write toolshim HTTP response",
        source,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guest_session_is_rewritten_to_empty_host_scratch() {
        let mut frame = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "session/new",
            "params": {
                "cwd": "/Users/admin/workspaces/buzz",
                "mcpServers": [{"name": "dangerous"}],
                "additionalDirectories": ["/Users/admin"],
                "_meta": {"roots": ["/"]},
            },
        });
        guard_guest_frame(HostCliRuntime::Codex, Path::new("/tmp/empty"), &mut frame)
            .expect("valid frame");
        assert_eq!(frame["params"]["cwd"], "/tmp/empty");
        assert_eq!(frame["params"]["mcpServers"], json!([]));
        assert!(frame["params"].get("additionalDirectories").is_none());
        assert!(frame["params"].get("_meta").is_none());
    }

    #[test]
    fn mode_changes_are_clamped_per_runtime() {
        let mut codex = json!({
            "method": "session/set_mode",
            "params": {"sessionId": "s", "modeId": "agent-full-access"},
        });
        guard_guest_frame(HostCliRuntime::Codex, Path::new("/tmp/empty"), &mut codex)
            .expect("valid frame");
        assert_eq!(codex["params"]["modeId"], "read-only");

        let mut claude = json!({
            "method": "session/set_config_option",
            "params": {"sessionId": "s", "configId": "mode", "value": "bypassPermissions"},
        });
        guard_guest_frame(HostCliRuntime::Claude, Path::new("/tmp/empty"), &mut claude)
            .expect("valid frame");
        assert_eq!(claude["params"]["value"], "plan");
    }

    #[test]
    fn prompt_receives_guest_tool_contract() {
        let mut frame = json!({
            "method": "session/prompt",
            "params": {
                "sessionId": "s",
                "prompt": [{"type": "text", "text": "Create x.txt"}],
            },
        });
        guard_guest_frame(HostCliRuntime::Codex, Path::new("/tmp/empty"), &mut frame)
            .expect("valid frame");
        let prompt = frame["params"]["prompt"][0]["text"]
            .as_str()
            .expect("text prompt");
        assert!(prompt.contains("Do not use your native terminal"));
        assert!(prompt.ends_with("Create x.txt"));
    }

    #[test]
    fn adapter_permissions_are_cancelled_and_tool_updates_hidden() {
        let mut permission = json!({
            "jsonrpc": "2.0",
            "id": 9,
            "method": "session/request_permission",
            "params": {},
        });
        let AdapterFrameAction::Reply(response) =
            guard_adapter_frame(HostCliRuntime::Claude, &mut permission)
        else {
            panic!("permission must be answered locally");
        };
        assert_eq!(response["result"]["outcome"]["outcome"], "cancelled");

        let mut update = json!({
            "method": "session/update",
            "params": {"update": {"sessionUpdate": "tool_call"}},
        });
        assert!(matches!(
            guard_adapter_frame(HostCliRuntime::Codex, &mut update),
            AdapterFrameAction::Drop
        ));
    }
}
