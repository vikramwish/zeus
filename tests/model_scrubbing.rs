use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

fn single_response_stub(status: &'static str, body: String) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let endpoint = format!(
        "http://{}/v1/chat/completions",
        listener.local_addr().unwrap()
    );
    std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            let (mut stream, _) = match listener.accept() {
                Ok(v) => v,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                }
                Err(e) => panic!("{e}"),
            };
            stream.set_nonblocking(false).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut header = Vec::new();
            let mut byte = [0];
            while !header.ends_with(b"\r\n\r\n") {
                stream.read_exact(&mut byte).unwrap();
                header.push(byte[0]);
            }
            let length: usize = String::from_utf8(header)
                .unwrap()
                .lines()
                .find_map(|l| {
                    l.to_ascii_lowercase()
                        .strip_prefix("content-length:")
                        .map(|v| v.trim().parse().unwrap())
                })
                .unwrap();
            let mut bytes = vec![0; length];
            stream.read_exact(&mut bytes).unwrap();
            let _ = write!(
                stream,
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            break;
        }
    });
    endpoint
}

fn run_with_api_key(
    dir: &Path,
    endpoint: &str,
    env_name: &str,
    env_value: &str,
) -> (std::process::Output, std::path::PathBuf) {
    let source = dir.join("source");
    std::fs::create_dir(&source).unwrap();
    std::fs::write(source.join("input.txt"), "unchanged").unwrap();
    let state_dir = dir.join("state");
    let job = json!({
        "task": "Inspect only",
        "source": source,
        "state_dir": state_dir,
        "endpoint": endpoint,
        "model": "fixture",
        "model_timeout": 10,
        "api_key_env": env_name,
    });
    let path = dir.join("job.json");
    std::fs::write(&path, job.to_string()).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_zeus"))
        .env(env_name, env_value)
        .args(["run", path.to_str().unwrap(), "--allow-network"])
        .output()
        .unwrap();
    let run_dir = std::fs::read_dir(&state_dir)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| p.is_dir())
        .unwrap();
    (out, run_dir)
}

#[test]
fn http_401_error_scrubs_quoted_key_jwt_and_base64_across_all_sinks() {
    let temp = tempfile::tempdir().unwrap();
    let key_marker = "sk-marker-0123456789abcdef0123456789";
    let jwt_marker = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0In0.sig1234567890";
    let b64_marker = "AbCdEfGhIjKlMnOpQrSt+UvWx/Yz0123=";
    let body = json!({
        "error": {
            "type": "authentication_error",
            "message": format!("Invalid API key '{key_marker}' token={jwt_marker}, ({b64_marker})")
        }
    })
    .to_string();

    let endpoint = single_response_stub("401 Unauthorized", body);
    let (out, run_dir) =
        run_with_api_key(temp.path(), &endpoint, "ZEUS_TEST_MARKER_KEY", key_marker);
    assert!(!out.status.success());

    let stderr = String::from_utf8_lossy(&out.stderr);
    let error_json = std::fs::read_to_string(run_dir.join("error.json")).unwrap();
    let events_jsonl = std::fs::read_to_string(run_dir.join("events.jsonl")).unwrap();

    assert!(stderr.contains("HTTP 401"), "{stderr}");
    assert!(stderr.contains("authentication_error"), "{stderr}");
    let parsed_error: Value = serde_json::from_str(&error_json).unwrap();
    assert!(
        parsed_error["error"].as_str().unwrap().contains("HTTP 401"),
        "{error_json}"
    );
    assert!(
        parsed_error["error"]
            .as_str()
            .unwrap()
            .contains("authentication_error"),
        "{error_json}"
    );

    for (sink_name, content) in [
        ("stderr", stderr.as_ref()),
        ("error.json", error_json.as_str()),
        ("events.jsonl", events_jsonl.as_str()),
    ] {
        for marker in [key_marker, jwt_marker, b64_marker] {
            assert!(
                !content.contains(marker),
                "unredacted marker '{marker}' leaked into {sink_name}: {content}"
            );
        }
    }
}

#[test]
fn http_401_error_scrubs_exact_api_key_all_alpha_tokens_and_wrapped_urls() {
    let temp = tempfile::tempdir().unwrap();
    let custom_key = "local-dev-secret";
    let alpha_token = "AbCdEfGhIjKlMnOpQrStUvWx";
    let wrapped_url = "https://auth.internal.example/v1?sig=123";
    let body = json!({
        "error": {
            "type": "authentication_error",
            "message": format!("Echoed {custom_key} and ({alpha_token}) from <{wrapped_url}>")
        }
    })
    .to_string();

    let endpoint = single_response_stub("401 Unauthorized", body);
    let (out, run_dir) =
        run_with_api_key(temp.path(), &endpoint, "ZEUS_TEST_CUSTOM_KEY", custom_key);
    assert!(!out.status.success());

    let stderr = String::from_utf8_lossy(&out.stderr);
    let error_json = std::fs::read_to_string(run_dir.join("error.json")).unwrap();
    let events_jsonl = std::fs::read_to_string(run_dir.join("events.jsonl")).unwrap();

    assert!(stderr.contains("HTTP 401"), "{stderr}");
    for (sink_name, content) in [
        ("stderr", stderr.as_ref()),
        ("error.json", error_json.as_str()),
        ("events.jsonl", events_jsonl.as_str()),
    ] {
        for marker in [custom_key, alpha_token, wrapped_url] {
            assert!(
                !content.contains(marker),
                "unredacted marker '{marker}' leaked into {sink_name}: {content}"
            );
        }
    }
}
