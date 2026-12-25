//! Approved host integrations; approval is enforced by the caller, not MCP data.
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::{io::AsRawFd, process::CommandExt};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const MAX_BYTES: usize = 2 * 1024 * 1024;
const MAX_PARALLEL_CONNECT: usize = 24;
pub const DEFAULT_TIMEOUT_SECONDS: u64 = 30;

enum ConnectError {
    Failed(String),
    Aborted,
}
impl From<String> for ConnectError {
    fn from(message: String) -> Self {
        Self::Failed(message)
    }
}
impl From<&str> for ConnectError {
    fn from(message: &str) -> Self {
        Self::Failed(message.into())
    }
}
impl ConnectError {
    fn into_message(self) -> String {
        match self {
            Self::Failed(message) => message,
            Self::Aborted => "MCP startup aborted".into(),
        }
    }
}
fn check_abort(abort: Option<&AtomicBool>) -> Result<(), ConnectError> {
    crate::cancel::check().map_err(ConnectError::Failed)?;
    if abort.is_some_and(|flag| flag.load(Ordering::SeqCst)) {
        return Err(ConnectError::Aborted);
    }
    Ok(())
}

/// Per-request deadline bound for one server: handshake, each discovery page
/// set and each tool call. A slow analyzer gets a larger value in its own
/// entry; the transport limits stay fixed.
pub fn validate_timeout(seconds: u64) -> Result<(), String> {
    if !(1..=600).contains(&seconds) {
        return Err("MCP timeout_seconds must be 1..600".into());
    }
    Ok(())
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct McpConfig {
    pub name: String,
    pub command: Vec<String>,
    pub allowed_tools: Vec<String>,
    pub timeout_seconds: u64,
}

pub struct McpClient {
    child: Child,
    stdin: ChildStdin,
    stdout: Option<Receiver<Result<Vec<u8>, String>>>,
    stopped: bool,
    next_id: u64,
    schemas: Vec<Value>,
    allowed_tools: HashSet<String>,
    timeout: Duration,
}
impl McpClient {
    pub fn connect(config: &McpConfig) -> Result<Self, String> {
        Self::connect_inner(config, None).map_err(ConnectError::into_message)
    }
    fn connect_inner(config: &McpConfig, abort: Option<&AtomicBool>) -> Result<Self, ConnectError> {
        check_abort(abort)?;
        validate_timeout(config.timeout_seconds)?;
        let timeout = Duration::from_secs(config.timeout_seconds);
        let deadline = Instant::now() + timeout;
        let executable = config.command.first().ok_or("empty MCP command")?;
        let mut command = Command::new(executable);
        command
            .args(&config.command[1..])
            .env_clear()
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            // /dev/null drains stderr without retaining or exposing server secrets.
            .stderr(Stdio::null());
        for key in ["PATH", "HOME", "TMPDIR"] {
            if let Some(value) = std::env::var_os(key) {
                command.env(key, value);
            }
        }
        let mut child = command.spawn().map_err(|_| "MCP spawn failed")?;
        let (stdin, stdout) = match (child.stdin.take(), child.stdout.take()) {
            (Some(stdin), Some(stdout)) => (stdin, stdout),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("MCP pipe setup failed".into());
            }
        };
        let (tx, rx) = mpsc::sync_channel(1);
        let mut client = Self {
            child,
            stdin,
            stdout: Some(rx),
            stopped: false,
            next_id: 1,
            schemas: vec![],
            allowed_tools: HashSet::new(),
            timeout,
        };
        let fd = client.stdin.as_raw_fd();
        // Nonblocking writes ensure a server that stops reading cannot defeat the deadline.
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFL);
            if flags < 0 || libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
                return Err("MCP pipe setup failed".into());
            }
        }
        std::thread::Builder::new()
            .name("mcp-stdout".into())
            .spawn(move || {
                let mut reader = BufReader::new(stdout);
                loop {
                    let mut line = Vec::new();
                    let read = reader
                        .by_ref()
                        .take((MAX_BYTES + 1) as u64)
                        .read_until(b'\n', &mut line);
                    let result = match read {
                        Ok(0) => Err("MCP stdout closed".into()),
                        Ok(_) if line.len() > MAX_BYTES => Err("MCP line limit exceeded".into()),
                        Ok(_) if line.last() != Some(&b'\n') => {
                            Err("unterminated MCP message".into())
                        }
                        Ok(_) => Ok(line),
                        Err(_) => Err("MCP read failed".into()),
                    };
                    let failed = result.is_err();
                    if tx.send(result).is_err() || failed {
                        break;
                    }
                }
            })
            .map_err(|_| "MCP reader setup failed")?;
        let init = client.request_inner("initialize", json!({"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"zeus","version":"0.1.0"}}), deadline, abort)?;
        if init["protocolVersion"] != "2024-11-05" || !init["capabilities"]["tools"].is_object() {
            return Err("unsupported MCP initialization".into());
        }
        client.send_until(
            json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
            deadline,
            abort,
        )?;
        let mut cursors = std::collections::HashSet::new();
        let mut names = std::collections::HashSet::new();
        let mut params = json!({});
        let mut discovery_bytes = 0;
        for _ in 0..64 {
            let result = client.request_inner("tools/list", params, deadline, abort)?;
            discovery_bytes += serde_json::to_vec(&result)
                .map_err(|_| "invalid MCP tool list")?
                .len();
            if discovery_bytes > MAX_BYTES {
                return Err("MCP discovery limit exceeded".into());
            }
            for tool in result["tools"].as_array().ok_or("invalid tool list")? {
                let name = tool["name"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .ok_or("invalid tool name")?;
                if !names.insert(name.to_owned()) {
                    return Err("duplicate MCP tool".into());
                }
                if config.allowed_tools.iter().any(|n| n == name) {
                    if !tool["inputSchema"].is_object() || tool["inputSchema"]["type"] != "object" {
                        return Err("invalid tool schema".into());
                    }
                    client.allowed_tools.insert(name.to_owned());
                    client.schemas.push(json!({"type":"function","function":{"name":name,"description":tool["description"].as_str().unwrap_or(""),"parameters":tool["inputSchema"]}}));
                }
            }
            match result.get("nextCursor") {
                None => {
                    if config.allowed_tools.iter().any(|n| !names.contains(n)) {
                        return Err("allowed MCP tool missing".into());
                    }
                    return Ok(client);
                }
                Some(cursor) => {
                    let cursor = cursor
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .ok_or("invalid MCP cursor")?;
                    if !cursors.insert(cursor.to_owned()) {
                        return Err("MCP pagination loop".into());
                    }
                    params = json!({"cursor":cursor});
                }
            }
        }
        Err("MCP page limit exceeded".into())
    }
    pub fn schemas(&self) -> &[Value] {
        &self.schemas
    }
    pub fn call(&mut self, name: &str, args: Value) -> Result<Value, String> {
        if !self.allowed_tools.contains(name) {
            return Err("MCP tool not allowed".into());
        }
        if !args.is_object() {
            return Err("MCP arguments must be an object".into());
        }
        let result = self.request("tools/call", json!({"name":name,"arguments":args}))?;
        if !result["content"].is_array() || result.get("isError").is_some_and(|v| !v.is_boolean()) {
            self.stop();
            return Err("invalid MCP tool result".into());
        }
        if result["isError"] == true {
            return Err("MCP tool reported an error".into());
        }
        Ok(result)
    }
    fn send_until(
        &mut self,
        message: Value,
        deadline: Instant,
        abort: Option<&AtomicBool>,
    ) -> Result<(), ConnectError> {
        if self.stopped {
            return Err("MCP connection closed".into());
        }
        let mut bytes = serde_json::to_vec(&message).map_err(|_| "MCP serialization failed")?;
        bytes.push(b'\n');
        if bytes.len() > MAX_BYTES {
            return Err("MCP request limit exceeded".into());
        }
        let mut remaining = bytes.as_slice();
        while !remaining.is_empty() {
            check_abort(abort)?;
            if Instant::now() >= deadline {
                return Err("MCP request timed out".into());
            }
            match self.stdin.write(remaining) {
                Ok(0) => return Err("MCP stdin closed".into()),
                Ok(n) => remaining = &remaining[n..],
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(2))
                }
                Err(_) => return Err("MCP write failed".into()),
            }
        }
        Ok(())
    }
    fn request(&mut self, method: &str, params: Value) -> Result<Value, String> {
        let result = self
            .request_inner(method, params, Instant::now() + self.timeout, None)
            .map_err(ConnectError::into_message);
        if result.is_err() {
            self.stop();
        }
        result
    }
    fn request_inner(
        &mut self,
        method: &str,
        params: Value,
        deadline: Instant,
        abort: Option<&AtomicBool>,
    ) -> Result<Value, ConnectError> {
        let id = self.next_id;
        self.next_id += 1;
        self.send_until(
            json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}),
            deadline,
            abort,
        )?;
        let mut received = 0;
        loop {
            check_abort(abort)?;
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .ok_or("MCP request timed out")?;
            // Wake periodically so a cancellation signal or sibling failure is honored mid-wait.
            let line = match self
                .stdout
                .as_ref()
                .ok_or("MCP connection closed")?
                .recv_timeout(remaining.min(Duration::from_millis(50)))
            {
                Ok(line) => line?,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err("MCP response timed out or closed".into())
                }
            };
            received += line.len();
            if received > MAX_BYTES {
                return Err("MCP response limit exceeded".into());
            }
            let response: Value = serde_json::from_slice(&line).map_err(|_| "invalid MCP JSON")?;
            if response["jsonrpc"] != "2.0" {
                return Err("invalid MCP envelope".into());
            }
            if response.get("id").is_none() && response["method"].is_string() {
                continue;
            }
            if response["id"] != id || response.get("method").is_some() {
                return Err("unexpected MCP response id".into());
            }
            if response.get("error").is_some() {
                return Err("MCP request failed".into());
            }
            return response
                .get("result")
                .filter(|v| v.is_object())
                .cloned()
                .ok_or_else(|| "invalid MCP result".into());
        }
    }
    fn stop(&mut self) {
        if self.stopped {
            return;
        }
        self.stopped = true;
        // Kill the group before reaping its leader, preventing PID reuse here.
        unsafe {
            libc::kill(-(self.child.id() as i32), libc::SIGKILL);
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        self.stdout.take();
    }
}
impl Drop for McpClient {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Connects a batch of MCP servers concurrently with bounded parallelism,
/// returning clients in exact input order. Any failure or cancellation aborts
/// in-flight siblings and drops all already-connected clients cleanly.
pub(crate) fn connect_many(
    configs: &[McpConfig],
    format_error: impl Fn(usize, String) -> String + Sync,
) -> Result<Vec<McpClient>, String> {
    use std::panic::{catch_unwind, AssertUnwindSafe};

    if configs.is_empty() {
        return Ok(Vec::new());
    }
    if configs.len() == 1 {
        crate::cancel::check()?;
        let client = McpClient::connect(&configs[0]).map_err(|e| format_error(0, e))?;
        return Ok(vec![client]);
    }
    struct Queue {
        next: usize,
        results: Vec<Option<Result<McpClient, ConnectError>>>,
    }
    let abort = AtomicBool::new(false);
    let queue = Mutex::new(Queue {
        next: 0,
        results: (0..configs.len()).map(|_| None).collect(),
    });
    let workers = configs.len().min(MAX_PARALLEL_CONNECT);
    let mut launch_error = None;
    std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(workers);
        for _ in 0..workers {
            let (queue, abort) = (&queue, &abort);
            match std::thread::Builder::new()
                .name("mcp-connect".into())
                .spawn_scoped(scope, move || loop {
                    let index = {
                        let Ok(mut state) = queue.lock() else {
                            abort.store(true, Ordering::SeqCst);
                            return;
                        };
                        if abort.load(Ordering::SeqCst) || state.next == configs.len() {
                            return;
                        }
                        let index = state.next;
                        state.next += 1;
                        index
                    };
                    let result = catch_unwind(AssertUnwindSafe(|| {
                        McpClient::connect_inner(&configs[index], Some(abort))
                    }))
                    .unwrap_or_else(|_| Err(ConnectError::Failed("MCP connect panicked".into())));
                    if result.is_err() {
                        abort.store(true, Ordering::SeqCst);
                    }
                    if let Ok(mut state) = queue.lock() {
                        state.results[index] = Some(result);
                    }
                }) {
                Ok(handle) => handles.push(handle),
                Err(error) => {
                    abort.store(true, Ordering::SeqCst);
                    launch_error = Some(format!("cannot start MCP connect worker: {error}"));
                    break;
                }
            }
        }
        for handle in handles {
            let _ = handle.join();
        }
    });
    let results = queue
        .into_inner()
        .map_err(|_| "MCP connect lock poisoned")?
        .results;
    if let Err(cancel_error) = crate::cancel::check() {
        drop(results);
        return Err(cancel_error);
    }
    let mut clients = Vec::with_capacity(configs.len());
    let mut first_error = None;
    let mut aborted = false;
    for (index, slot) in results.into_iter().enumerate() {
        match slot {
            Some(Ok(client)) => clients.push(client),
            Some(Err(ConnectError::Failed(message))) => {
                if first_error.is_none() {
                    first_error = Some(format_error(index, message));
                }
            }
            Some(Err(ConnectError::Aborted)) | None => {
                aborted = true;
            }
        }
    }
    if let Some(error) = first_error {
        drop(clients);
        return Err(error);
    }
    if let Some(error) = launch_error {
        drop(clients);
        return Err(error);
    }
    if aborted {
        drop(clients);
        return Err("MCP startup aborted".into());
    }
    Ok(clients)
}
