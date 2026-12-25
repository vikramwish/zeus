use serde_json::{json, Value};
use std::process::{Command, Output};

fn cli(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_zeus"))
        .args(args)
        .output()
        .unwrap()
}
fn json_output(output: Output) -> Value {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn console(job: &std::path::Path, flags: &[&str], input: &str) -> Output {
    use std::io::Write;
    use std::process::Stdio;
    let mut child = Command::new(env!("CARGO_BIN_EXE_zeus"))
        .arg("console")
        .arg(job)
        .args(flags)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    if let Err(err) = child.stdin.take().unwrap().write_all(input.as_bytes()) {
        assert_eq!(err.kind(), std::io::ErrorKind::BrokenPipe, "{err}");
    }
    child.wait_with_output().unwrap()
}

fn job_file(temp: &tempfile::TempDir, endpoint: &str) -> std::path::PathBuf {
    let source = temp.path().join("source");
    std::fs::create_dir(&source).unwrap();
    std::fs::write(source.join("input.txt"), "original").unwrap();
    let job = temp.path().join("job.json");
    std::fs::write(&job, json!({"task":"configured task", "source":source,"state_dir":temp.path().join("state"),"endpoint":endpoint,"model":"scripted-fixture","max_turns":1}).to_string()).unwrap();
    job
}

#[test]
fn console_runs_independent_tasks_and_retains_browsable_proof() {
    use std::io::{Read, Write};
    let temp = tempfile::tempdir().unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let job = job_file(
        &temp,
        &format!(
            "http://{}/v1/chat/completions",
            listener.local_addr().unwrap()
        ),
    );
    let server = std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
        let mut requests = Vec::new();
        while requests.len() < 2 && std::time::Instant::now() < deadline {
            let (mut stream, _) = match listener.accept() {
                Ok(v) => v,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                    continue;
                }
                Err(e) => panic!("{e}"),
            };
            stream.set_nonblocking(false).unwrap();
            stream
                .set_read_timeout(Some(std::time::Duration::from_secs(3)))
                .unwrap();
            let mut header = Vec::new();
            let mut byte = [0];
            while !header.ends_with(b"\r\n\r\n") {
                stream.read_exact(&mut byte).unwrap();
                header.push(byte[0]);
                assert!(header.len() < 65536);
            }
            let length: usize = String::from_utf8(header)
                .unwrap()
                .lines()
                .find_map(|line| {
                    line.to_ascii_lowercase()
                        .strip_prefix("content-length:")
                        .map(|v| v.trim().parse().unwrap())
                })
                .unwrap();
            let mut body = vec![0; length];
            stream.read_exact(&mut body).unwrap();
            requests.push(serde_json::from_slice::<Value>(&body).unwrap());
            let body = json!({"choices":[{"message":{"role":"assistant","content":"fixture response, not model quality proof"},"finish_reason":"stop"}]}).to_string();
            write!(stream,"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",body.len(),body).unwrap();
        }
        requests
    });
    let out = console(
        &job,
        &["--allow-network"],
        "/help\n/run\nsecond independent task\n/list\n/quit\n",
    );
    let requests = server.join().unwrap();
    assert_eq!(
        requests.len(),
        2,
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !out.status.success(),
        "unverified tasks must not become success"
    );
    assert!(String::from_utf8_lossy(&out.stderr).contains("not transcript resume"));
    assert!(requests[0]["messages"][1]["content"]
        .as_str()
        .unwrap()
        .contains("configured task"));
    assert!(requests[1]["messages"][1]["content"]
        .as_str()
        .unwrap()
        .contains("second independent task"));
    assert!(!requests[1].to_string().contains("fixture response"));
    let list = json_output(cli(&[
        "sessions",
        "list",
        temp.path().join("state").to_str().unwrap(),
    ]));
    assert_eq!(list["sessions"].as_array().unwrap().len(), 2);
    for run in list["sessions"].as_array().unwrap() {
        assert_eq!(run["status"], "unverified");
    }
    assert_eq!(
        std::fs::read_to_string(temp.path().join("source/input.txt")).unwrap(),
        "original"
    );
    assert!(!temp.path().join("state/policy.json").exists());
}

#[test]
fn console_requires_approvals_and_does_not_run_on_entry() {
    let temp = tempfile::tempdir().unwrap();
    let job = job_file(&temp, "http://127.0.0.1:9/v1/chat/completions");
    let denied = console(&job, &[], "/run\n");
    assert!(!denied.status.success());
    assert!(String::from_utf8_lossy(&denied.stderr).contains("--allow-network"));
    let idle = console(&job, &["--allow-network"], "/help\n/quit\n");
    assert!(
        idle.status.success(),
        "{}",
        String::from_utf8_lossy(&idle.stderr)
    );
    assert!(!temp.path().join("state").exists());
    for (field, value, permission) in [
        ("verifier", json!(["/usr/bin/true"]), "--allow-exec"),
        (
            "mcp",
            json!([{"name":"fixture", "command":["/usr/bin/false"],"allowed_tools":["read"]}]),
            "--allow-mcp",
        ),
    ] {
        let mut data: Value = serde_json::from_slice(&std::fs::read(&job).unwrap()).unwrap();
        data.as_object_mut().unwrap().remove("verifier");
        data[field] = value;
        std::fs::write(&job, data.to_string()).unwrap();
        let out = console(&job, &["--allow-network"], "/run\n");
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains(permission));
        assert!(!temp.path().join("state").exists());
    }
}

#[test]
fn browse_and_search_existing_run_artifacts_without_approvals() {
    let temp = tempfile::tempdir().unwrap();
    let state = temp.path().to_str().unwrap();
    let run = temp.path().join("run-123-456");
    std::fs::create_dir(&run).unwrap();
    std::fs::write(run.join("events.jsonl"), format!("{}\n", json!({"kind":"start","data":{"task":"Investigate parser","source":"/fixture/source","model":"fixture"}}))).unwrap();
    std::fs::write(
        run.join("report.json"),
        json!({"status":"unverified","summary":"Parser inspected","policy_updated":false})
            .to_string(),
    )
    .unwrap();
    let list = json_output(cli(&["sessions", "list", state]));
    assert_eq!(list["sessions"][0]["id"], "run-123-456");
    assert_eq!(list["sessions"][0]["task"], "Investigate parser");
    assert_eq!(list["sessions"][0]["status"], "unverified");
    let found = json_output(cli(&["sessions", "search", state, "PARSER"]));
    assert_eq!(found["sessions"].as_array().unwrap().len(), 1);
    let absent = json_output(cli(&["sessions", "search", state, "absent"]));
    assert!(absent["sessions"].as_array().unwrap().is_empty());
    let shown = json_output(cli(&["sessions", "show", state, "run-123-456"]));
    assert_eq!(shown["report"]["summary"], "Parser inspected");
    assert!(!temp.path().join("run.lock").exists());
    assert!(!temp.path().join("policy.json").exists());
}

#[test]
fn browsing_rejects_traversal_symlinks_corrupt_and_oversized_artifacts() {
    let temp = tempfile::tempdir().unwrap();
    let state = temp.path().to_str().unwrap();
    let run = temp.path().join("run-1-1");
    std::fs::create_dir(&run).unwrap();
    assert_eq!(
        json_output(cli(&["sessions", "show", state, "run-1-1"]))["status"],
        "incomplete"
    );
    for id in [
        "../run-1-1",
        "/run-1-1",
        "run-1-1/../run-1-1",
        "run-1",
        "run-1-x",
    ] {
        assert!(!cli(&["sessions", "show", state, id]).status.success());
    }
    std::fs::write(run.join("report.json"), "{").unwrap();
    assert!(!cli(&["sessions", "show", state, "run-1-1"])
        .status
        .success());
    std::fs::write(run.join("report.json"), vec![b' '; 1024 * 1024 + 1]).unwrap();
    let oversized = cli(&["sessions", "show", state, "run-1-1"]);
    assert!(!oversized.status.success());
    assert!(String::from_utf8_lossy(&oversized.stderr).contains("read limit"));
    std::fs::remove_file(run.join("report.json")).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret.json"), "{}").unwrap();
        symlink(outside.path().join("secret.json"), run.join("report.json")).unwrap();
        assert!(!cli(&["sessions", "show", state, "run-1-1"])
            .status
            .success());
        symlink(outside.path(), temp.path().join("run-2-2")).unwrap();
        assert!(!cli(&["sessions", "list", state]).status.success());
    }
}

#[test]
fn sessions_list_skips_learning_json_while_show_still_validates_it() {
    let temp = tempfile::tempdir().unwrap();
    let state = temp.path().to_str().unwrap();

    // Valid run with a large learning.json (~900 KiB)
    let run_valid = temp.path().join("run-100-1");
    std::fs::create_dir(&run_valid).unwrap();
    std::fs::write(
        run_valid.join("events.jsonl"),
        format!(
            "{}\n",
            json!({"kind":"start","data":{"task":"Large learning run","source":"/src/a","extra":{"nested":[1,2,3]}}})
        ),
    )
    .unwrap();
    std::fs::write(
        run_valid.join("report.json"),
        json!({"status":"verified","summary":"All checks passed","details":"x".repeat(4096)})
            .to_string(),
    )
    .unwrap();
    std::fs::write(
        run_valid.join("learning.json"),
        json!({"policy_updated":false,"payload":"a".repeat(900 * 1024)}).to_string(),
    )
    .unwrap();

    // Run with an oversized (>1 MiB) and corrupt learning.json
    let run_oversized = temp.path().join("run-200-2");
    std::fs::create_dir(&run_oversized).unwrap();
    std::fs::write(
        run_oversized.join("events.jsonl"),
        format!(
            "{}\n",
            json!({"kind":"start","data":{"task":"Oversized learning run","source":"/src/b"}})
        ),
    )
    .unwrap();
    std::fs::write(
        run_oversized.join("report.json"),
        json!({"status":"unverified","summary":"Pending review"}).to_string(),
    )
    .unwrap();
    std::fs::write(
        run_oversized.join("learning.json"),
        vec![b'{'; 1024 * 1024 + 64],
    )
    .unwrap();

    // sessions list skips learning.json and returns both runs in reverse sorted order
    let list = json_output(cli(&["sessions", "list", state]));
    let sessions = list["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 2);
    assert_eq!(sessions[0]["id"], "run-200-2");
    assert_eq!(sessions[0]["status"], "unverified");
    assert_eq!(sessions[0]["task"], "Oversized learning run");
    assert_eq!(sessions[0]["source"], "/src/b");
    assert_eq!(sessions[0]["summary"], "Pending review");
    assert!(sessions[0].get("learning").is_none());
    assert!(sessions[0].get("start").is_none());
    assert!(sessions[0].get("report").is_none());
    assert!(sessions[0].get("error").is_none());

    assert_eq!(sessions[1]["id"], "run-100-1");
    assert_eq!(sessions[1]["status"], "verified");
    assert_eq!(sessions[1]["task"], "Large learning run");
    assert_eq!(sessions[1]["source"], "/src/a");
    assert_eq!(sessions[1]["summary"], "All checks passed");

    // sessions show still loads learning.json for valid runs and rejects oversized learning.json
    let shown_valid = json_output(cli(&["sessions", "show", state, "run-100-1"]));
    assert_eq!(shown_valid["learning"]["policy_updated"], false);
    assert_eq!(shown_valid["report"]["summary"], "All checks passed");

    let shown_oversized = cli(&["sessions", "show", state, "run-200-2"]);
    assert!(!shown_oversized.status.success());
    assert!(String::from_utf8_lossy(&shown_oversized.stderr).contains("read limit"));
}

#[test]
fn sessions_list_rejects_non_object_json_malformed_json_symlinks_and_limits() {
    let temp = tempfile::tempdir().unwrap();
    let state = temp.path().to_str().unwrap();
    let run = temp.path().join("run-10-1");
    std::fs::create_dir(&run).unwrap();

    // Non-object JSON payloads must fail with "expected JSON object" across all summary artifacts
    for file in ["events.jsonl", "report.json", "error.json"] {
        for payload in ["[]", "[1, 2]", "123", "\"hello\"", "true", "null", "  [1]"] {
            std::fs::write(run.join(file), format!("{payload}\n")).unwrap();
            let out = cli(&["sessions", "list", state]);
            assert!(!out.status.success(), "{file} with {payload} must fail");
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(
                stderr.contains("expected JSON object"),
                "expected 'expected JSON object' for {file} ({payload}), got: {stderr}"
            );
        }
        // Malformed JSON must still fail with "invalid JSON"
        for malformed in ["[invalid", "{", "123 trailing"] {
            std::fs::write(run.join(file), format!("{malformed}\n")).unwrap();
            let out = cli(&["sessions", "list", state]);
            assert!(!out.status.success(), "{file} with {malformed} must fail");
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(
                stderr.contains("invalid JSON"),
                "expected 'invalid JSON' for {file} ({malformed}), got: {stderr}"
            );
        }
        std::fs::remove_file(run.join(file)).unwrap();
    }

    // First audit event kind != "start" must be rejected
    std::fs::write(
        run.join("events.jsonl"),
        format!("{}\n", json!({"kind":"other","data":{"task":"t"}})),
    )
    .unwrap();
    let bad_kind = cli(&["sessions", "list", state]);
    assert!(!bad_kind.status.success());
    assert!(String::from_utf8_lossy(&bad_kind.stderr).contains("first audit event is not start"));

    // First line exceeding 128 KiB limit must be rejected
    std::fs::write(
        run.join("events.jsonl"),
        format!(
            "{{\"kind\":\"start\",\"data\":{{\"task\":\"{}\"}}}}\n",
            "x".repeat(128 * 1024)
        ),
    )
    .unwrap();
    let big_line = cli(&["sessions", "list", state]);
    assert!(!big_line.status.success());
    assert!(String::from_utf8_lossy(&big_line.stderr).contains("read limit"));
    std::fs::remove_file(run.join("events.jsonl")).unwrap();

    // report.json exceeding 1 MiB limit must be rejected
    std::fs::write(run.join("report.json"), vec![b' '; 1024 * 1024 + 1]).unwrap();
    let big_report = cli(&["sessions", "list", state]);
    assert!(!big_report.status.success());
    assert!(String::from_utf8_lossy(&big_report.stderr).contains("read limit"));
    std::fs::remove_file(run.join("report.json")).unwrap();

    // Symlinked artifact must be rejected by sessions list
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("report.json"), "{}").unwrap();
        symlink(outside.path().join("report.json"), run.join("report.json")).unwrap();
        let sym_out = cli(&["sessions", "list", state]);
        assert!(!sym_out.status.success());
        assert!(String::from_utf8_lossy(&sym_out.stderr).contains("not a symlink"));
        std::fs::remove_file(run.join("report.json")).unwrap();
    }
}

#[test]
fn sessions_list_matches_show_fallbacks_for_missing_null_and_non_string_fields() {
    let temp = tempfile::tempdir().unwrap();
    let state = temp.path().to_str().unwrap();

    // Run 1: non-object data, non-string status/summary in report, non-string status in error
    let run1 = temp.path().join("run-10-1");
    std::fs::create_dir(&run1).unwrap();
    std::fs::write(
        run1.join("events.jsonl"),
        format!("{}\n", json!({"kind":"start","data":"not-an-object"})),
    )
    .unwrap();
    std::fs::write(
        run1.join("report.json"),
        json!({"status":42,"summary":["a","b"]}).to_string(),
    )
    .unwrap();
    std::fs::write(run1.join("error.json"), json!({"status":null}).to_string()).unwrap();

    // Run 2: non-string task/source, escaped key in data, missing error.json, non-string report status
    let run2 = temp.path().join("run-20-2");
    std::fs::create_dir(&run2).unwrap();
    std::fs::write(
        run2.join("events.jsonl"),
        "{\"kind\":\"start\",\"data\":{\"\\u0074ask\":123,\"source\":true,\"ignored\\\"key\":[1,2]}}\n",
    )
    .unwrap();
    std::fs::write(run2.join("report.json"), json!({"status":999}).to_string()).unwrap();

    let list = json_output(cli(&["sessions", "list", state]));
    for entry in list["sessions"].as_array().unwrap() {
        let id = entry["id"].as_str().unwrap();
        let mut shown = json_output(cli(&["sessions", "show", state, id]));
        let obj = shown.as_object_mut().unwrap();
        for key in ["start", "report", "error", "learning"] {
            obj.remove(key);
        }
        assert_eq!(entry, &shown, "list and show summary diverged for {id}");
    }
}

#[test]
fn console_rejects_oversized_input_unknown_commands_and_flags_without_a_run() {
    let temp = tempfile::tempdir().unwrap();
    let job = job_file(&temp, "http://127.0.0.1:9/v1/chat/completions");
    for input in [
        format!("{}\n", "x".repeat(32769)),
        "/resume\n/quit\n".into(),
        "/allow-network\n/quit\n".into(),
    ] {
        let out = console(&job, &["--allow-network"], &input);
        assert!(!out.status.success());
        assert!(!temp.path().join("state").exists());
    }
    let out = console(&job, &["--allow-network", "--unknown"], "");
    assert!(!out.status.success());
    assert!(!temp.path().join("state").exists());
}

#[test]
fn console_failure_is_retained_and_does_not_block_browsing_or_train_policy() {
    let temp = tempfile::tempdir().unwrap();
    let job = job_file(&temp, "http://127.0.0.1:9/v1/chat/completions");
    let out = console(&job, &["--allow-network"], "/run\n/list\n/quit\n");
    assert!(!out.status.success());
    let list: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(list["sessions"][0]["status"], "infrastructure_error");
    let id = list["sessions"][0]["id"].as_str().unwrap();
    let shown = json_output(cli(&[
        "sessions",
        "show",
        temp.path().join("state").to_str().unwrap(),
        id,
    ]));
    assert_eq!(shown["error"]["policy_updated"], false);
    assert!(!temp.path().join("state/policy.json").exists());
    assert!(!temp.path().join("state/run.lock").exists());
}

#[cfg(target_os = "macos")]
#[test]
fn console_preserves_successful_external_verifier_outcome() {
    let temp = tempfile::tempdir().unwrap();
    let job = job_file(&temp, "http://127.0.0.1:9/v1/chat/completions");
    let mut data: Value = serde_json::from_slice(&std::fs::read(&job).unwrap()).unwrap();
    data["verifier"] = json!(["/usr/bin/true"]);
    std::fs::write(&job, data.to_string()).unwrap();
    let out = console(&job, &["--allow-network", "--allow-exec"], "/run\n/quit\n");
    let report = json_output(out);
    assert_eq!(report["status"], "already_verified");
    // This deliberately trivial fixture proves status plumbing, not useful task verification.
    assert_eq!(report["policy_updated"], false);
}
