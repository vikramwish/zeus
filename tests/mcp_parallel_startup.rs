//! Deterministic local fixtures for parallel and deferred MCP/plugin startup.
mod common;
use serde_json::{json, Value};
use std::{
    fs,
    io::{Read, Write},
    net::TcpListener,
    path::{Path, PathBuf},
    process::{Command, Output},
    time::{Duration, Instant},
};

const DELAYED_MCP_SCRIPT: &str = r#"
import json, os, sys, time
name, tool, delay, spawn_log, pid_dir = sys.argv[1:]
if spawn_log:
    with open(spawn_log, "a") as f:
        f.write(f"{name}\n")
if pid_dir:
    with open(os.path.join(pid_dir, f"{name}.pid"), "w") as f:
        f.write(str(os.getpid()))
for line in sys.stdin:
    req = json.loads(line)
    method = req["method"]
    if method == "notifications/initialized":
        continue
    if method == "initialize":
        if float(delay) > 0:
            time.sleep(float(delay))
        result = {"protocolVersion": "2024-11-05", "capabilities": {"tools": {}}}
    elif method == "tools/list":
        result = {"tools": [{"name": tool, "inputSchema": {"type": "object"}}]}
    elif method == "tools/call":
        result = {"content": [{"type": "text", "text": json.dumps({"server": name, "tool": req["params"]["name"]})}]}
    print(json.dumps({"jsonrpc": "2.0", "id": req["id"], "result": result}), flush=True)
"#;

const HOOK_PLUGIN_SCRIPT: &str = r#"
import json, os, sys, time
name, tool, delay, hook_log, spawn_log = sys.argv[1:]
if spawn_log:
    with open(spawn_log, "a") as f:
        f.write(f"{name}\n")
for line in sys.stdin:
    req = json.loads(line)
    method = req["method"]
    if method == "notifications/initialized":
        continue
    if method == "initialize":
        if float(delay) > 0:
            time.sleep(float(delay))
        result = {"protocolVersion": "2024-11-05", "capabilities": {"tools": {}}}
    elif method == "tools/list":
        tools = [{"name": n, "inputSchema": {"type": "object"}} for n in [tool, "started", "ended", "failed"]]
        result = {"tools": tools}
    elif method == "tools/call":
        called = req["params"]["name"]
        if hook_log:
            with open(hook_log, "a") as f:
                f.write(f"{name}:{called}\n")
        result = {"content": [{"type": "text", "text": json.dumps({"plugin": name, "tool": called})}]}
    print(json.dumps({"jsonrpc": "2.0", "id": req["id"], "result": result}), flush=True)
"#;

fn write_source(root: &Path) {
    fs::create_dir_all(root.join("source")).unwrap();
    fs::write(root.join("source/input.txt"), "original").unwrap();
}

fn write_script(root: &Path, filename: &str, body: &str) -> PathBuf {
    let path = root.join(filename);
    fs::write(&path, body).unwrap();
    path
}

fn mcp_entry(
    script: &Path,
    name: &str,
    tool: &str,
    delay: &str,
    spawn_log: &str,
    pid_dir: &str,
) -> Value {
    json!({
        "name": name,
        "command": [common::python3(), "-I", script, name, tool, delay, spawn_log, pid_dir],
        "allowed_tools": [tool],
        "timeout_seconds": 30
    })
}

#[allow(clippy::too_many_arguments)]
fn write_plugin_manifest(
    root: &Path,
    script: &Path,
    name: &str,
    tool: &str,
    delay: &str,
    hook_log: &str,
    spawn_log: &str,
    with_hooks: bool,
) -> PathBuf {
    let dir = root.join(format!("plugin_{name}"));
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("guide.md"), format!("SKILL_{name}")).unwrap();
    let manifest_path = dir.join("plugin.json");
    let mut manifest = json!({
        "version": 1,
        "name": name,
        "command": [common::python3(), "-I", script, name, tool, delay, hook_log, spawn_log],
        "tools": [tool, "started", "ended", "failed"],
        "skills": [{"name": "guide", "path": "guide.md"}],
    });
    if with_hooks {
        manifest["hooks"] =
            json!({"run_start": "started", "run_end": "ended", "run_error": "failed"});
    }
    fs::write(&manifest_path, manifest.to_string()).unwrap();
    manifest_path
}

fn reply_once(listener: &TcpListener, respond: impl FnOnce(Value) -> Value) {
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut stream = loop {
        match listener.accept() {
            Ok((s, _)) => break s,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                assert!(
                    Instant::now() < deadline,
                    "CLI never connected to mock HTTP"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(e) => panic!("{e}"),
        }
    };
    stream.set_nonblocking(false).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut header = Vec::new();
    while !header.ends_with(b"\r\n\r\n") {
        let mut b = [0];
        stream.read_exact(&mut b).unwrap();
        header.push(b[0]);
        assert!(header.len() < 65536);
    }
    let header = String::from_utf8(header).unwrap();
    let length: usize = header
        .lines()
        .find_map(|l| {
            l.to_ascii_lowercase()
                .strip_prefix("content-length:")
                .map(|v| v.trim().parse().unwrap())
        })
        .unwrap();
    let mut body = vec![0; length];
    stream.read_exact(&mut body).unwrap();
    let response =
        json!({"choices": [{"message": respond(serde_json::from_slice(&body).unwrap())}]})
            .to_string();
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        response.len(),
        response
    )
    .unwrap();
}

fn run_zeus(job_path: &Path, flags: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_zeus"))
        .arg("run")
        .arg(job_path)
        .args(flags)
        .output()
        .unwrap()
}

fn wait_for_pid_exit(pid: i32) {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let alive = unsafe { libc::kill(pid, 0) } == 0;
        let esrch = std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
        if !alive && esrch {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "child process {pid} is still alive after parallel connect failure/cancellation"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn parallel_startup_connects_delayed_mcp_servers_and_plugins_concurrently() {
    let temp = tempfile::tempdir().unwrap();
    write_source(temp.path());
    let mcp_script = write_script(temp.path(), "mcp.py", DELAYED_MCP_SCRIPT);
    let plugin_script = write_script(temp.path(), "plugin.py", HOOK_PLUGIN_SCRIPT);

    let mcp = json!([
        mcp_entry(&mcp_script, "m0", "t0", "0.45", "", ""),
        mcp_entry(&mcp_script, "m1", "t1", "0.45", "", ""),
        mcp_entry(&mcp_script, "m2", "t2", "0.45", "", ""),
    ]);
    let p0 = write_plugin_manifest(
        temp.path(),
        &plugin_script,
        "p0",
        "t0",
        "0.45",
        "",
        "",
        false,
    );
    let p1 = write_plugin_manifest(
        temp.path(),
        &plugin_script,
        "p1",
        "t1",
        "0.45",
        "",
        "",
        false,
    );
    let plugins = json!([
        {"manifest": p0, "allowed_tools": ["t0"]},
        {"manifest": p1, "allowed_tools": ["t1"]},
    ]);

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let endpoint = format!("http://{}/", listener.local_addr().unwrap());

    let job_path = temp.path().join("job.json");
    fs::write(
        &job_path,
        json!({
            "task": "Parallel startup latency check",
            "source": "source",
            "state_dir": "state",
            "endpoint": endpoint,
            "model": "fixture",
            "strategy": "direct",
            "mcp": mcp,
            "plugins": plugins
        })
        .to_string(),
    )
    .unwrap();

    let server = std::thread::spawn(move || {
        reply_once(&listener, |request| {
            let names: Vec<_> = request["tools"]
                .as_array()
                .unwrap()
                .iter()
                .map(|t| t["function"]["name"].as_str().unwrap().to_owned())
                .collect();
            for expected in [
                "plugin__p0__t0",
                "plugin__p1__t1",
                "mcp__m0__t0",
                "mcp__m1__t1",
                "mcp__m2__t2",
            ] {
                assert!(
                    names.contains(&expected.to_owned()),
                    "missing {expected} in {names:?}"
                );
            }
            json!({"role": "assistant", "content": "done"})
        });
    });

    let start = Instant::now();
    let out = run_zeus(
        &job_path,
        &["--allow-network", "--allow-mcp", "--allow-plugins"],
    );
    let elapsed = start.elapsed();
    server.join().unwrap();

    assert!(
        !out.stdout.is_empty(),
        "expected JSON report, stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    // 5 delayed processes * 0.45s = 2.25s serial; parallel should finish well under 1.8s.
    assert!(
        elapsed < Duration::from_millis(1800),
        "expected parallel startup (~0.45s + overhead), took {elapsed:?}"
    );
}

#[test]
fn already_verified_skips_standalone_mcp_and_tool_only_plugins_while_running_hooks() {
    let temp = tempfile::tempdir().unwrap();
    write_source(temp.path());
    let mcp_script = write_script(temp.path(), "mcp.py", DELAYED_MCP_SCRIPT);
    let plugin_script = write_script(temp.path(), "plugin.py", HOOK_PLUGIN_SCRIPT);

    let mcp_spawn_log = temp.path().join("mcp_spawned.log");
    let tool_plugin_spawn_log = temp.path().join("tool_plugin_spawned.log");
    let hook_log = temp.path().join("hooks.log");

    let verifier = temp.path().join("verify.py");
    fs::write(
        &verifier,
        "from pathlib import Path\nassert Path('input.txt').read_text() == 'original'\n",
    )
    .unwrap();

    let mcp = json!([
        mcp_entry(
            &mcp_script,
            "m0",
            "t0",
            "0",
            mcp_spawn_log.to_str().unwrap(),
            ""
        ),
        mcp_entry(
            &mcp_script,
            "m1",
            "t1",
            "0",
            mcp_spawn_log.to_str().unwrap(),
            ""
        ),
    ]);
    let p_tool = write_plugin_manifest(
        temp.path(),
        &plugin_script,
        "toolonly",
        "t0",
        "0",
        "",
        tool_plugin_spawn_log.to_str().unwrap(),
        false,
    );
    let p_hook = write_plugin_manifest(
        temp.path(),
        &plugin_script,
        "hooked",
        "t1",
        "0",
        hook_log.to_str().unwrap(),
        "",
        true,
    );
    let plugins = json!([
        {"manifest": p_tool, "allowed_tools": ["t0"]},
        {"manifest": p_hook, "allowed_hooks": ["run_start", "run_end"]},
    ]);

    let job_path = temp.path().join("job.json");
    fs::write(
        &job_path,
        json!({
            "task": "Already verified fast path",
            "source": "source",
            "state_dir": "state",
            "endpoint": "http://127.0.0.1:9/",
            "model": "unused-fixture",
            "verifier": [common::python3(), "-I", verifier],
            "verifier_timeout": 10,
            "mcp": mcp,
            "plugins": plugins
        })
        .to_string(),
    )
    .unwrap();

    let out = run_zeus(
        &job_path,
        &[
            "--allow-network",
            "--allow-exec",
            "--allow-mcp",
            "--allow-plugins",
        ],
    );
    assert!(
        out.status.success(),
        "expected already_verified exit 0, stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["status"], "already_verified");
    assert!(
        !mcp_spawn_log.exists(),
        "standalone MCP server should not have spawned on already_verified"
    );
    assert!(
        !tool_plugin_spawn_log.exists(),
        "tool-only plugin should not have spawned on already_verified"
    );
    let hooks: Vec<String> = fs::read_to_string(&hook_log)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(hooks, vec!["hooked:started", "hooked:ended"]);
}

#[test]
fn out_of_order_handshakes_preserve_deterministic_tool_schema_and_hook_order() {
    let temp = tempfile::tempdir().unwrap();
    write_source(temp.path());
    let mcp_script = write_script(temp.path(), "mcp.py", DELAYED_MCP_SCRIPT);
    let plugin_script = write_script(temp.path(), "plugin.py", HOOK_PLUGIN_SCRIPT);
    let hook_log = temp.path().join("hooks.log");

    // Deliberately make earlier entries slower than later entries so handshakes finish out of order.
    let mcp = json!([
        mcp_entry(&mcp_script, "m0", "t0", "0.35", "", ""),
        mcp_entry(&mcp_script, "m1", "t1", "0.18", "", ""),
        mcp_entry(&mcp_script, "m2", "t2", "0.0", "", ""),
    ]);
    let p0 = write_plugin_manifest(
        temp.path(),
        &plugin_script,
        "p0",
        "t0",
        "0.35",
        "",
        "",
        false,
    );
    let p1 = write_plugin_manifest(
        temp.path(),
        &plugin_script,
        "p1",
        "t1",
        "0.35",
        hook_log.to_str().unwrap(),
        "",
        true,
    );
    let p2 = write_plugin_manifest(
        temp.path(),
        &plugin_script,
        "p2",
        "t2",
        "0.0",
        "",
        "",
        false,
    );
    let p3 = write_plugin_manifest(
        temp.path(),
        &plugin_script,
        "p3",
        "t3",
        "0.0",
        hook_log.to_str().unwrap(),
        "",
        true,
    );
    let plugins = json!([
        {"manifest": p0, "allowed_tools": ["t0"]},
        {"manifest": p1, "allowed_tools": ["t1"], "allowed_hooks": ["run_start", "run_end"]},
        {"manifest": p2, "allowed_tools": ["t2"]},
        {"manifest": p3, "allowed_hooks": ["run_start", "run_end"]},
    ]);

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let endpoint = format!("http://{}/", listener.local_addr().unwrap());

    let job_path = temp.path().join("job.json");
    fs::write(
        &job_path,
        json!({
            "task": "Deterministic ordering check",
            "source": "source",
            "state_dir": "state",
            "endpoint": endpoint,
            "model": "fixture",
            "strategy": "direct",
            "mcp": mcp,
            "plugins": plugins
        })
        .to_string(),
    )
    .unwrap();

    let server = std::thread::spawn(move || {
        reply_once(&listener, |request| {
            let names: Vec<String> = request["tools"]
                .as_array()
                .unwrap()
                .iter()
                .map(|t| t["function"]["name"].as_str().unwrap().to_owned())
                .collect();
            let plugin_tools: Vec<&str> = names
                .iter()
                .map(String::as_str)
                .filter(|n| n.starts_with("plugin__"))
                .collect();
            let mcp_tools: Vec<&str> = names
                .iter()
                .map(String::as_str)
                .filter(|n| n.starts_with("mcp__"))
                .collect();
            assert_eq!(
                plugin_tools,
                vec!["plugin__p0__t0", "plugin__p1__t1", "plugin__p2__t2"]
            );
            assert_eq!(mcp_tools, vec!["mcp__m0__t0", "mcp__m1__t1", "mcp__m2__t2"]);
            json!({"role": "assistant", "content": "done"})
        });
    });

    let out = run_zeus(
        &job_path,
        &["--allow-network", "--allow-mcp", "--allow-plugins"],
    );
    server.join().unwrap();
    assert!(
        !out.stdout.is_empty(),
        "expected JSON report, stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let hooks: Vec<String> = fs::read_to_string(&hook_log)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(
        hooks,
        vec!["p1:started", "p3:started", "p1:ended", "p3:ended"]
    );
}

#[test]
fn parallel_connect_failure_terminates_sibling_child_processes_promptly() {
    let temp = tempfile::tempdir().unwrap();
    write_source(temp.path());
    let mcp_script = write_script(temp.path(), "mcp.py", DELAYED_MCP_SCRIPT);
    let fail_script = write_script(
        temp.path(),
        "fail.py",
        "import sys, time\ntime.sleep(0.15)\nsys.exit(1)\n",
    );
    let pid_dir = temp.path().join("pids");
    fs::create_dir(&pid_dir).unwrap();

    let mcp = json!([
        mcp_entry(&mcp_script, "slow0", "t0", "20", "", pid_dir.to_str().unwrap()),
        {
            "name": "broken",
            "command": [common::python3(), "-I", fail_script],
            "allowed_tools": ["t1"],
            "timeout_seconds": 30
        },
        mcp_entry(&mcp_script, "slow2", "t2", "20", "", pid_dir.to_str().unwrap()),
    ]);

    let job_path = temp.path().join("job.json");
    fs::write(
        &job_path,
        json!({
            "task": "Sibling cleanup on connect failure",
            "source": "source",
            "state_dir": "state",
            "endpoint": "http://127.0.0.1:9/",
            "model": "unused-fixture",
            "mcp": mcp
        })
        .to_string(),
    )
    .unwrap();

    let start = Instant::now();
    let out = run_zeus(&job_path, &["--allow-network", "--allow-mcp"]);
    let elapsed = start.elapsed();

    assert!(!out.status.success());
    assert!(
        elapsed < Duration::from_secs(4),
        "sibling failure should abort promptly instead of waiting 20s, took {elapsed:?}"
    );
    let pid_files: Vec<_> = fs::read_dir(&pid_dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert!(
        !pid_files.is_empty(),
        "expected at least one slow sibling to have started before failure"
    );
    for pid_file in pid_files {
        let pid: i32 = fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        wait_for_pid_exit(pid);
    }
}

#[test]
fn parallel_connect_honors_job_deadline_and_cleans_up_siblings() {
    let temp = tempfile::tempdir().unwrap();
    write_source(temp.path());
    let mcp_script = write_script(temp.path(), "mcp.py", DELAYED_MCP_SCRIPT);
    let pid_dir = temp.path().join("pids");
    fs::create_dir(&pid_dir).unwrap();

    let mcp = json!([
        mcp_entry(
            &mcp_script,
            "slow0",
            "t0",
            "20",
            "",
            pid_dir.to_str().unwrap()
        ),
        mcp_entry(
            &mcp_script,
            "slow1",
            "t1",
            "20",
            "",
            pid_dir.to_str().unwrap()
        ),
    ]);

    let job_path = temp.path().join("job.json");
    fs::write(
        &job_path,
        json!({
            "task": "Job deadline during parallel connect",
            "source": "source",
            "state_dir": "state",
            "endpoint": "http://127.0.0.1:9/",
            "model": "unused-fixture",
            "max_job_seconds": 1,
            "mcp": mcp
        })
        .to_string(),
    )
    .unwrap();

    let start = Instant::now();
    let out = run_zeus(&job_path, &["--allow-network", "--allow-mcp"]);
    let elapsed = start.elapsed();

    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("job deadline exceeded"),
        "expected deadline error, got: {stderr}"
    );
    assert!(
        elapsed < Duration::from_secs(5),
        "deadline should abort promptly instead of waiting 20s, took {elapsed:?}"
    );
    let pid_files: Vec<_> = fs::read_dir(&pid_dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(pid_files.len(), 2, "expected both slow siblings to start");
    for pid_file in pid_files {
        let pid: i32 = fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        wait_for_pid_exit(pid);
    }
}
